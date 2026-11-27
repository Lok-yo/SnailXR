//! Session-scoped validation and latest-state tracking for the M6 PC endpoint.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};

use snail_core::{touch_plus_buttons, ClockDomain, DurationNs, SessionId, TimestampNs};
use snail_protocol::{
    capability_negotiated, decode_message, AudioDirection, CapabilityFlags, ClientTelemetry,
    ClockSyncResponse, ControllerState, Heartbeat, Message, ProtocolVersion, Sequence,
    SswTelemetry, StreamId, TrackingPacket, VideoFeedback,
};
use snail_timing::{
    ClockMapper, ClockMappingError, ClockSyncConfig, ClockSyncError, ClockSyncEstimator,
    ClockSyncSample, ObserveOutcome,
};
use snail_transport::Channel;

use crate::metrics::{FixedNsSamples, NsSummary};

/// Default number of recent samples retained by each M6 diagnostic distribution.
pub const M6_DIAGNOSTIC_SAMPLE_CAPACITY: usize = crate::metrics::MAX_RETAINED_SAMPLES;

/// Session-local M6 tracking and mapping limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReceiverConfig {
    /// Latest tracking is discarded after this much PC-local time without replacement.
    pub tracking_stale_after: DurationNs,
    /// A clock estimate older than this is not used for derived timing.
    pub mapping_max_age: DurationNs,
    /// Bounded clock-estimator configuration.
    pub clock_sync: ClockSyncConfig,
}

impl ReceiverConfig {
    /// Conservative defaults for the M6 measurement endpoint.
    pub fn m6() -> Self {
        Self {
            tracking_stale_after: DurationNs::new(100_000_000),
            mapping_max_age: DurationNs::new(2_000_000_000),
            clock_sync: ClockSyncConfig::new(16, 4, DurationNs::new(2_000_000))
                .expect("M6 clock estimator constants are valid"),
        }
    }

    /// Tolerant live-PCVR defaults resisting Wi-Fi RTT jitter, background scans,
    /// and app load stalls without falsely expiring clock sync or tracking.
    pub fn pcvr() -> Self {
        Self {
            tracking_stale_after: DurationNs::new(4_000_000_000),
            mapping_max_age: DurationNs::new(30_000_000_000),
            clock_sync: ClockSyncConfig::new(16, 4, DurationNs::new(12_000_000))
                .expect("PCVR clock estimator constants are valid"),
        }
    }

    pub(crate) fn validate(self) -> Result<Self, ReceiverError> {
        if self.tracking_stale_after == DurationNs::ZERO {
            return Err(ReceiverError::InvalidConfiguration("tracking_stale_after"));
        }
        if self.mapping_max_age == DurationNs::ZERO {
            return Err(ReceiverError::InvalidConfiguration("mapping_max_age"));
        }
        Ok(self)
    }
}

/// One accepted packet plus PC-local receipt and optional mapped timing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LatestTracking {
    /// Validated v0.4 tracking packet retained by value.
    pub packet: TrackingPacket,
    /// PC receive boundary immediately after the datagram was read.
    pub received_at: TimestampNs,
    /// Headset `observed_time` mapped into the PC clock, when the mapping is valid.
    pub mapped_observed_at: Option<TimestampNs>,
    /// Estimated receive minus observation time; never labelled physical latency.
    pub estimated_uplink_transit: Option<DurationNs>,
    /// Signed target display time minus receive time in the PC clock.
    pub target_lead_ns: Option<i64>,
    /// Mapping revision used for the derived fields.
    pub mapping_revision: Option<u64>,
    /// Conservative uncertainty associated with the derived fields.
    pub mapping_uncertainty: Option<DurationNs>,
}

/// Current validity and quality of the session clock mapping.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MappingReport {
    /// Whether the estimate has enough samples and is still fresh.
    pub valid: bool,
    /// Signed `headset_time = pc_time + offset` estimate.
    pub offset_pc_to_headset_ns: Option<i64>,
    /// Best accepted round-trip time.
    pub best_rtt_ns: Option<u64>,
    /// Conservative uncertainty; never implied to be zero.
    pub uncertainty_ns: Option<u64>,
    /// Estimator revision.
    pub revision: Option<u64>,
    /// Samples contributing to the estimate.
    pub samples_used: Option<u8>,
    /// PC-local age of the newest accepted synchronization sample.
    pub age_ns: Option<u64>,
}

/// Fixed-size report for one network session.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionReport {
    pub session_id: u128,
    pub negotiated_feature_bits: u64,
    pub udp_peer: Option<SocketAddr>,
    pub valid_datagrams: u64,
    pub invalid_datagrams: u64,
    pub heartbeats: u64,
    pub clock_requests: u64,
    pub clock_responses_sent: u64,
    pub clock_response_would_block: u64,
    pub clock_completions: u64,
    pub clock_samples_accepted: u64,
    pub clock_outliers_rejected: u64,
    pub pending_clock_samples_replaced: u64,
    pub tracking_received: u64,
    pub tracking_accepted: u64,
    pub tracking_replaced: u64,
    pub tracking_duplicates: u64,
    pub tracking_reordered: u64,
    pub tracking_sequence_gaps: u64,
    pub reference_generation_changes: u64,
    pub mapping_resets: u64,
    pub tracking_without_mapping: u64,
    pub derived_timing_failures: u64,
    /// Mapping center was ahead of receipt, within its declared uncertainty.
    /// Such a sample has no nonnegative transit diagnostic; its clock mapping
    /// remains intact for the runtime's stricter freshness/uncertainty guards.
    pub negative_uplink_estimates: u64,
    pub stale_state_expirations: u64,
    pub maximum_retained_tracking_age_ns: u64,
    pub last_tracking_sequence: Option<u32>,
    pub last_reference_generation: Option<u32>,
    pub latest_tracking_retained: bool,
    pub mapping: MappingReport,
    pub maximum_derived_uncertainty_ns: Option<u64>,
    pub inter_arrival_jitter: Option<NsSummary>,
    pub estimated_uplink_transit: Option<NsSummary>,
    pub target_lead_at_receive: Option<NsSummary>,
    pub video_feedbacks_received: u64,
    pub client_telemetries_received: u64,
    /// `SswTelemetry` datagrams accepted (`SSW_V1` sessions only).
    pub ssw_telemetries_received: u64,
    /// Microphone `AudioPacket` (`UplinkMic`) datagrams accepted (`MIC_V1` sessions only).
    pub uplink_mic_packets_received: u64,
}

/// Valid incoming realtime message classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DatagramOutcome {
    /// Datagram was malformed, stale, from the wrong source, or unexpected.
    Rejected,
    /// Expected session message was consumed.
    Accepted(Channel),
    /// A valid request requires a response timestamped immediately before send.
    ClockResponse(ClockResponseDirective),
    /// Tracking sequence exactly duplicated the last accepted sequence.
    DuplicateTracking,
    /// Tracking sequence was older or exactly half a serial range away.
    ReorderedTracking,
}

impl DatagramOutcome {
    pub(crate) const fn channel(self) -> Option<Channel> {
        match self {
            Self::Rejected => None,
            Self::Accepted(channel) => Some(channel),
            Self::ClockResponse(_) => Some(Channel::ClockSync),
            Self::DuplicateTracking | Self::ReorderedTracking => Some(Channel::Tracking),
        }
    }
}

/// Validated clock request awaiting the PC response-send timestamp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockResponseDirective {
    sequence: Sequence,
    t1: TimestampNs,
    t2: TimestampNs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PendingClockSample {
    sequence: Sequence,
    t1: TimestampNs,
    t2: TimestampNs,
    t3: TimestampNs,
}

/// Pure, session-scoped M6 receive state. It owns no sockets or runtime backend.
#[derive(Clone, Debug)]
pub struct TrackingReceiver {
    config: ReceiverConfig,
    version: ProtocolVersion,
    session_id: SessionId,
    control_peer_ip: IpAddr,
    negotiated_features: CapabilityFlags,
    udp_peer: Option<SocketAddr>,
    estimator: ClockSyncEstimator,
    pending_clock: Option<PendingClockSample>,
    latest: Option<LatestTracking>,
    last_tracking_sequence: Option<Sequence>,
    last_reference_generation: Option<u32>,
    previous_arrival: Option<TimestampNs>,
    previous_arrival_interval: Option<DurationNs>,
    inter_arrival_jitter: FixedNsSamples,
    estimated_uplink_transit: FixedNsSamples,
    target_lead_at_receive: FixedNsSamples,
    maximum_derived_uncertainty_ns: Option<u64>,
    latest_video_feedback: Option<VideoFeedback>,
    latest_client_telemetry: Option<ClientTelemetry>,
    /// Newest `SswTelemetry`, until the network thread takes it.
    pending_ssw_telemetry: Option<SswTelemetry>,
    /// Newest `PointerMotion` (`POINTER_V1`), until the network thread takes it.
    pending_pointer_motion: Option<snail_protocol::PointerMotion>,
    last_pointer_sequence: Option<Sequence>,
    /// Bounded queue of received headset microphone frames (`MIC_V1`), stored inline
    /// without per-packet heap allocations.
    pending_uplink_mic_frames: VecDeque<UplinkMicFrame>,
    /// Newest `DesktopOverlay` (`DESKTOP_OVERLAY_V1`), until the network thread takes it.
    pending_desktop_overlay: Option<snail_protocol::DesktopOverlay>,
    last_desktop_overlay_sequence: Option<Sequence>,
    report: SessionReport,
}

/// Fixed-capacity received uplink microphone frame (`MIC_V1`) avoiding per-packet heap allocations.
#[derive(Clone, Copy, Debug)]
pub struct UplinkMicFrame {
    pub stream_id: StreamId,
    pub sequence: Sequence,
    pub channels: u8,
    pub frame_samples: u16,
    pub payload_len: usize,
    pub payload: [u8; snail_protocol::MAX_AUDIO_PAYLOAD_BYTES],
}

impl UplinkMicFrame {
    pub fn payload(&self) -> &[u8] {
        &self.payload[..self.payload_len]
    }
}

impl TrackingReceiver {
    /// Starts a fresh receiver for a session negotiated at this build's newest version.
    pub fn new(
        config: ReceiverConfig,
        session_id: SessionId,
        control_peer_ip: IpAddr,
        negotiated_features: CapabilityFlags,
    ) -> Result<Self, ReceiverError> {
        Self::new_negotiated(
            config,
            snail_protocol::current_version(),
            session_id,
            control_peer_ip,
            negotiated_features,
        )
    }

    /// Starts a fresh receiver for exactly one network session negotiated at `version`.
    ///
    /// Datagrams encoded in any other version are rejected (RFC-0006).
    pub fn new_negotiated(
        config: ReceiverConfig,
        version: ProtocolVersion,
        session_id: SessionId,
        control_peer_ip: IpAddr,
        negotiated_features: CapabilityFlags,
    ) -> Result<Self, ReceiverError> {
        let config = config.validate()?;
        if session_id.get() == 0 {
            return Err(ReceiverError::InvalidSession);
        }
        if !negotiated_features.contains(CapabilityFlags::HEAD_POSE) {
            return Err(ReceiverError::MissingHeadTrackingCapability);
        }
        let mut report = SessionReport {
            session_id: session_id.get(),
            negotiated_feature_bits: negotiated_features.bits(),
            ..SessionReport::default()
        };
        report.mapping = MappingReport::default();
        Ok(Self {
            config,
            version,
            session_id,
            control_peer_ip,
            negotiated_features,
            udp_peer: None,
            estimator: ClockSyncEstimator::new(ClockDomain::Pc, config.clock_sync),
            pending_clock: None,
            latest: None,
            last_tracking_sequence: None,
            last_reference_generation: None,
            previous_arrival: None,
            previous_arrival_interval: None,
            inter_arrival_jitter: FixedNsSamples::default(),
            estimated_uplink_transit: FixedNsSamples::default(),
            target_lead_at_receive: FixedNsSamples::default(),
            maximum_derived_uncertainty_ns: None,
            latest_video_feedback: None,
            latest_client_telemetry: None,
            pending_ssw_telemetry: None,
            pending_pointer_motion: None,
            last_pointer_sequence: None,
            pending_uplink_mic_frames: VecDeque::with_capacity(16),
            pending_desktop_overlay: None,
            last_desktop_overlay_sequence: None,
            report,
        })
    }

    /// Returns the newest headset `VideoFeedback` snapshot received over UDP, if any.
    pub fn latest_video_feedback(&self) -> Option<VideoFeedback> {
        self.latest_video_feedback
    }

    /// Returns the newest headset `ClientTelemetry` stage latency snapshot received over UDP.
    pub fn latest_client_telemetry(&self) -> Option<ClientTelemetry> {
        self.latest_client_telemetry
    }

    /// Takes the newest headset `SswTelemetry` received since the last call.
    pub fn take_ssw_telemetry(&mut self) -> Option<SswTelemetry> {
        self.pending_ssw_telemetry.take()
    }

    /// Drains queued microphone uplink frames (`MIC_V1`) received from the headset.
    pub fn drain_uplink_mic_frames(
        &mut self,
    ) -> std::collections::vec_deque::Drain<'_, UplinkMicFrame> {
        self.pending_uplink_mic_frames.drain(..)
    }

    /// Returns the protocol version negotiated for this receiver session.
    pub const fn version(&self) -> ProtocolVersion {
        self.version
    }

    /// Returns the capability flags negotiated for this receiver session.
    pub const fn negotiated_features(&self) -> CapabilityFlags {
        self.negotiated_features
    }

    /// Decodes and classifies one datagram without retaining its byte buffer.
    pub fn receive_datagram(
        &mut self,
        peer: SocketAddr,
        bytes: &[u8],
        received_at: TimestampNs,
    ) -> Result<DatagramOutcome, ReceiverError> {
        ensure_pc_time(received_at)?;
        let envelope = match decode_message(bytes) {
            Ok(envelope)
                if envelope.version == self.version && envelope.session_id == self.session_id =>
            {
                envelope
            }
            Ok(_) | Err(_) => return Ok(self.reject()),
        };
        if peer.ip() != self.control_peer_ip
            || self.udp_peer.is_some_and(|established| established != peer)
        {
            return Ok(self.reject());
        }

        let outcome = match envelope.message {
            Message::Heartbeat(heartbeat) => self.receive_heartbeat(heartbeat),
            Message::ClockSyncRequest(request) => {
                self.report.clock_requests = self.report.clock_requests.saturating_add(1);
                DatagramOutcome::ClockResponse(ClockResponseDirective {
                    sequence: request.sequence,
                    t1: request.t1,
                    t2: received_at,
                })
            }
            Message::ClockSyncComplete(complete) => {
                if self.receive_clock_complete(complete, received_at)? {
                    DatagramOutcome::Accepted(Channel::ClockSync)
                } else {
                    return Ok(self.reject());
                }
            }
            Message::Tracking(packet) => self.receive_tracking(packet, received_at)?,
            Message::VideoFeedback(feedback) => {
                self.latest_video_feedback = Some(feedback);
                self.report.video_feedbacks_received =
                    self.report.video_feedbacks_received.saturating_add(1);
                DatagramOutcome::Accepted(Channel::Telemetry)
            }
            Message::ClientTelemetry(telemetry) => {
                self.latest_client_telemetry = Some(telemetry);
                self.report.client_telemetries_received =
                    self.report.client_telemetries_received.saturating_add(1);
                DatagramOutcome::Accepted(Channel::Telemetry)
            }
            // RFC-0007 §2: only from a v0.8 peer that negotiated SSW_V1.
            Message::SswTelemetry(telemetry)
                if capability_negotiated(
                    self.version,
                    self.negotiated_features,
                    CapabilityFlags::SSW_V1,
                ) =>
            {
                self.pending_ssw_telemetry = Some(telemetry);
                self.report.ssw_telemetries_received =
                    self.report.ssw_telemetries_received.saturating_add(1);
                DatagramOutcome::Accepted(Channel::Telemetry)
            }
            Message::PointerMotion(motion)
                if capability_negotiated(
                    self.version,
                    self.negotiated_features,
                    CapabilityFlags::POINTER_V1,
                ) && motion.u.is_finite()
                    && (0.0..=1.0).contains(&motion.u)
                    && motion.v.is_finite()
                    && (0.0..=1.0).contains(&motion.v) =>
            {
                let newer = self
                    .last_pointer_sequence
                    .is_none_or(|last| motion.sequence.is_newer_than(last));
                if newer {
                    self.last_pointer_sequence = Some(motion.sequence);
                    self.pending_pointer_motion = Some(motion);
                }
                DatagramOutcome::Accepted(Channel::Telemetry)
            }
            Message::AudioPacket(audio)
                if audio.direction == AudioDirection::UplinkMic
                    && audio.payload.len() <= snail_protocol::MAX_AUDIO_PAYLOAD_BYTES
                    && capability_negotiated(
                        self.version,
                        self.negotiated_features,
                        CapabilityFlags::MIC_V1,
                    ) =>
            {
                if self.pending_uplink_mic_frames.len() >= 16 {
                    self.pending_uplink_mic_frames.pop_front();
                }
                let mut payload = [0_u8; snail_protocol::MAX_AUDIO_PAYLOAD_BYTES];
                payload[..audio.payload.len()].copy_from_slice(audio.payload);
                self.pending_uplink_mic_frames.push_back(UplinkMicFrame {
                    stream_id: audio.stream_id,
                    sequence: audio.sequence,
                    channels: audio.channels,
                    frame_samples: audio.frame_samples,
                    payload_len: audio.payload.len(),
                    payload,
                });
                self.report.uplink_mic_packets_received =
                    self.report.uplink_mic_packets_received.saturating_add(1);
                DatagramOutcome::Accepted(Channel::Telemetry)
            }
            Message::DesktopOverlay(overlay)
                if capability_negotiated(
                    self.version,
                    self.negotiated_features,
                    CapabilityFlags::DESKTOP_OVERLAY_V1,
                ) =>
            {
                let newer = self
                    .last_desktop_overlay_sequence
                    .is_none_or(|last| overlay.sequence.is_newer_than(last));
                if newer {
                    self.last_desktop_overlay_sequence = Some(overlay.sequence);
                    self.pending_desktop_overlay = Some(overlay);
                }
                DatagramOutcome::Accepted(Channel::Telemetry)
            }
            _ => return Ok(self.reject()),
        };

        if outcome == DatagramOutcome::Rejected {
            return Ok(outcome);
        }

        self.udp_peer.get_or_insert(peer);
        self.report.udp_peer = self.udp_peer;
        self.report.valid_datagrams = self.report.valid_datagrams.saturating_add(1);
        Ok(outcome)
    }

    /// Builds the response after the network adapter captures its send boundary.
    pub fn clock_response(
        &self,
        directive: ClockResponseDirective,
        t3: TimestampNs,
    ) -> Result<ClockSyncResponse, ReceiverError> {
        ensure_pc_time(t3)?;
        if t3 < directive.t2 {
            return Err(ReceiverError::NonMonotonicPcTime);
        }
        Ok(ClockSyncResponse {
            sequence: directive.sequence,
            t1: directive.t1,
            t2: directive.t2,
            t3,
        })
    }

    /// Commits a synchronization response only after UDP accepted it.
    pub fn record_clock_response_sent(&mut self, response: ClockSyncResponse) {
        if self
            .pending_clock
            .replace(PendingClockSample {
                sequence: response.sequence,
                t1: response.t1,
                t2: response.t2,
                t3: response.t3,
            })
            .is_some()
        {
            self.report.pending_clock_samples_replaced =
                self.report.pending_clock_samples_replaced.saturating_add(1);
        }
        self.report.clock_responses_sent = self.report.clock_responses_sent.saturating_add(1);
    }

    /// Records kernel refusal of a best-effort synchronization response.
    pub fn record_clock_response_would_block(&mut self) {
        self.report.clock_response_would_block =
            self.report.clock_response_would_block.saturating_add(1);
    }

    /// Expires old latest-state data using only the PC receive clock.
    pub fn tick(&mut self, now: TimestampNs) -> Result<(), ReceiverError> {
        ensure_pc_time(now)?;
        if let Some(latest) = self.latest {
            let age = now
                .checked_duration_since(latest.received_at)
                .map_err(|_| ReceiverError::NonMonotonicPcTime)?;
            self.report.maximum_retained_tracking_age_ns = self
                .report
                .maximum_retained_tracking_age_ns
                .max(age.as_nanos());
            if age > self.config.tracking_stale_after {
                self.latest = None;
                self.report.stale_state_expirations =
                    self.report.stale_state_expirations.saturating_add(1);
            }
        }
        Ok(())
    }

    /// Current one-slot tracking value, if it has not expired.
    pub const fn latest(&self) -> Option<LatestTracking> {
        self.latest
    }

    /// Consumes the newest validated `PointerMotion` (`POINTER_V1`), if any.
    pub fn take_pointer_motion(&mut self) -> Option<snail_protocol::PointerMotion> {
        self.pending_pointer_motion.take()
    }

    /// Consumes the newest validated `DesktopOverlay` (`DESKTOP_OVERLAY_V1`), if any.
    pub fn take_desktop_overlay(&mut self) -> Option<snail_protocol::DesktopOverlay> {
        self.pending_desktop_overlay.take()
    }

    pub const fn realtime_peer(&self) -> Option<SocketAddr> {
        self.udp_peer
    }

    pub(crate) fn record_invalid_datagram(&mut self) {
        let _ = self.reject();
    }

    /// Produces a bounded report without exposing estimator history.
    pub fn report(&self, now: TimestampNs) -> Result<SessionReport, ReceiverError> {
        ensure_pc_time(now)?;
        let mut report = self.report.clone();
        report.latest_tracking_retained = self.latest.is_some();
        report.mapping = self.mapping_report(now)?;
        report.maximum_derived_uncertainty_ns = self.maximum_derived_uncertainty_ns;
        report.inter_arrival_jitter = self.inter_arrival_jitter.summary();
        report.estimated_uplink_transit = self.estimated_uplink_transit.summary();
        report.target_lead_at_receive = self.target_lead_at_receive.summary();
        Ok(report)
    }

    fn receive_heartbeat(&mut self, _heartbeat: Heartbeat) -> DatagramOutcome {
        self.report.heartbeats = self.report.heartbeats.saturating_add(1);
        DatagramOutcome::Accepted(Channel::Heartbeat)
    }

    fn receive_clock_complete(
        &mut self,
        complete: snail_protocol::ClockSyncComplete,
        received_at: TimestampNs,
    ) -> Result<bool, ReceiverError> {
        let Some(pending) = self.pending_clock else {
            return Ok(false);
        };
        if complete.sequence != pending.sequence
            || complete.t1 != pending.t1
            || complete.t2 != pending.t2
            || complete.t3 != pending.t3
        {
            return Ok(false);
        }
        self.pending_clock = None;
        let Ok(sample) = ClockSyncSample::new(complete.t1, complete.t2, complete.t3, complete.t4)
        else {
            return Ok(false);
        };
        let Ok(outcome) = self.estimator.observe(sample, received_at) else {
            return Ok(false);
        };
        match outcome {
            ObserveOutcome::Accepted => {
                self.report.clock_samples_accepted =
                    self.report.clock_samples_accepted.saturating_add(1);
            }
            ObserveOutcome::RejectedOutlier { .. } => {
                self.report.clock_outliers_rejected =
                    self.report.clock_outliers_rejected.saturating_add(1);
            }
        }
        self.report.clock_completions = self.report.clock_completions.saturating_add(1);
        Ok(true)
    }

    fn receive_tracking(
        &mut self,
        mut packet: TrackingPacket,
        received_at: TimestampNs,
    ) -> Result<DatagramOutcome, ReceiverError> {
        self.report.tracking_received = self.report.tracking_received.saturating_add(1);
        if !self
            .negotiated_features
            .contains(CapabilityFlags::PRIMARY_CONTROLLER_POSE)
            && packet.controllers.iter().any(Option::is_some)
        {
            return Ok(self.reject());
        }
        if !self
            .negotiated_features
            .contains(CapabilityFlags::CONTROLLER_INPUT_SNAPSHOT)
        {
            packet
                .controllers
                .iter_mut()
                .flatten()
                .for_each(clear_input);
        } else if !capability_negotiated(
            self.version,
            self.negotiated_features,
            CapabilityFlags::SPACE_DRAG_V1,
        ) {
            // The synthetic space-drag bits only exist with SPACE_DRAG_V1.
            let drag = touch_plus_buttons::SPACE_DRAG_MASK as u32;
            let drag = drag | (drag << touch_plus_buttons::TOUCH_SHIFT);
            packet
                .controllers
                .iter_mut()
                .flatten()
                .for_each(|c| c.buttons &= !drag);
        }

        if let Some(previous) = self.last_tracking_sequence {
            if packet.sequence == previous {
                self.report.tracking_duplicates = self.report.tracking_duplicates.saturating_add(1);
                return Ok(DatagramOutcome::DuplicateTracking);
            }
            if !packet.sequence.is_newer_than(previous) {
                self.report.tracking_reordered = self.report.tracking_reordered.saturating_add(1);
                return Ok(DatagramOutcome::ReorderedTracking);
            }
            let distance = packet.sequence.get().wrapping_sub(previous.get());
            self.report.tracking_sequence_gaps = self
                .report
                .tracking_sequence_gaps
                .saturating_add(u64::from(distance.saturating_sub(1)));
        }

        let generation = packet
            .reference_space_generation
            .ok_or(ReceiverError::MissingReferenceGeneration)?;
        let generation_changed = self
            .last_reference_generation
            .is_some_and(|previous| previous != generation);
        if generation_changed {
            self.report.reference_generation_changes =
                self.report.reference_generation_changes.saturating_add(1);
            self.estimator.reset()?;
            self.pending_clock = None;
            self.previous_arrival = None;
            self.previous_arrival_interval = None;
            self.report.mapping_resets = self.report.mapping_resets.saturating_add(1);
        }

        if let Some(previous_arrival) = self.previous_arrival {
            let interval = received_at
                .checked_duration_since(previous_arrival)
                .map_err(|_| ReceiverError::NonMonotonicPcTime)?;
            if let Some(previous_interval) = self.previous_arrival_interval {
                self.inter_arrival_jitter
                    .observe(abs_difference(interval, previous_interval));
            }
            self.previous_arrival_interval = Some(interval);
        }
        self.previous_arrival = Some(received_at);

        let derived = self.derive_tracking_timing(packet, received_at);
        let latest = match derived {
            Ok(Some(latest)) => latest,
            Ok(None) => {
                self.report.tracking_without_mapping =
                    self.report.tracking_without_mapping.saturating_add(1);
                LatestTracking {
                    packet,
                    received_at,
                    mapped_observed_at: None,
                    estimated_uplink_transit: None,
                    target_lead_ns: None,
                    mapping_revision: None,
                    mapping_uncertainty: None,
                }
            }
            Err(_) => {
                self.report.derived_timing_failures =
                    self.report.derived_timing_failures.saturating_add(1);
                LatestTracking {
                    packet,
                    received_at,
                    mapped_observed_at: None,
                    estimated_uplink_transit: None,
                    target_lead_ns: None,
                    mapping_revision: None,
                    mapping_uncertainty: None,
                }
            }
        };

        if let Some(previous) = self.latest.replace(latest) {
            self.report.tracking_replaced = self.report.tracking_replaced.saturating_add(1);
            if let Ok(age) = received_at.checked_duration_since(previous.received_at) {
                self.report.maximum_retained_tracking_age_ns = self
                    .report
                    .maximum_retained_tracking_age_ns
                    .max(age.as_nanos());
            }
        }
        self.last_tracking_sequence = Some(packet.sequence);
        self.last_reference_generation = Some(generation);
        self.report.tracking_accepted = self.report.tracking_accepted.saturating_add(1);
        self.report.last_tracking_sequence = Some(packet.sequence.get());
        self.report.last_reference_generation = Some(generation);
        Ok(DatagramOutcome::Accepted(Channel::Tracking))
    }

    fn derive_tracking_timing(
        &mut self,
        packet: TrackingPacket,
        received_at: TimestampNs,
    ) -> Result<Option<LatestTracking>, ClockMappingError> {
        let Some(estimate) = self.estimator.estimate() else {
            return Ok(None);
        };
        let mapper = ClockMapper::new(self.session_id, estimate, self.config.mapping_max_age)?;
        let mapped_observed_at =
            match mapper.headset_to_pc(self.session_id, packet.observed_time, received_at) {
                Ok(value) => value,
                Err(ClockMappingError::Stale { .. }) => return Ok(None),
                Err(error) => return Err(error),
            };
        let mapped_target =
            mapper.headset_to_pc(self.session_id, packet.target_display_time, received_at)?;
        let estimated_uplink_transit = match received_at.checked_duration_since(mapped_observed_at)
        {
            Ok(transit) => Some(transit),
            Err(_)
                if mapped_observed_at
                    .as_nanos()
                    .saturating_sub(received_at.as_nanos())
                    <= estimate.uncertainty.as_nanos() =>
            {
                // Do not clamp/retimestamp the mapped observation or report a
                // fictitious zero latency. An uncertain center crossing zero
                // is not a broken PC monotonic clock or a lost spatial binding.
                self.report.negative_uplink_estimates =
                    self.report.negative_uplink_estimates.saturating_add(1);
                None
            }
            Err(_) => return Err(ClockMappingError::NonMonotonicUpdateTime),
        };
        let target_lead_ns = signed_difference(mapped_target, received_at)
            .ok_or(ClockMappingError::ArithmeticOverflow)?;

        if let Some(transit) = estimated_uplink_transit {
            self.estimated_uplink_transit.observe(
                i64::try_from(transit.as_nanos())
                    .map_err(|_| ClockMappingError::ArithmeticOverflow)?,
            );
        }
        self.target_lead_at_receive.observe(target_lead_ns);
        self.maximum_derived_uncertainty_ns = Some(
            self.maximum_derived_uncertainty_ns
                .unwrap_or(0)
                .max(estimate.uncertainty.as_nanos()),
        );
        Ok(Some(LatestTracking {
            packet,
            received_at,
            mapped_observed_at: Some(mapped_observed_at),
            estimated_uplink_transit,
            target_lead_ns: Some(target_lead_ns),
            mapping_revision: Some(estimate.revision),
            mapping_uncertainty: Some(estimate.uncertainty),
        }))
    }

    fn mapping_report(&self, now: TimestampNs) -> Result<MappingReport, ReceiverError> {
        let Some(estimate) = self.estimator.estimate() else {
            return Ok(MappingReport::default());
        };
        let age = now
            .checked_duration_since(estimate.updated_at)
            .map_err(|_| ReceiverError::NonMonotonicPcTime)?;
        let valid = ClockMapper::new(self.session_id, estimate, self.config.mapping_max_age)
            .and_then(|mapper| mapper.pc_to_headset(self.session_id, now, now))
            .is_ok();
        Ok(MappingReport {
            valid,
            offset_pc_to_headset_ns: Some(estimate.offset_pc_to_headset.as_nanos()),
            best_rtt_ns: Some(estimate.best_rtt.as_nanos()),
            uncertainty_ns: Some(estimate.uncertainty.as_nanos()),
            revision: Some(estimate.revision),
            samples_used: Some(estimate.samples_used),
            age_ns: Some(age.as_nanos()),
        })
    }

    fn reject(&mut self) -> DatagramOutcome {
        self.report.invalid_datagrams = self.report.invalid_datagrams.saturating_add(1);
        DatagramOutcome::Rejected
    }
}

fn clear_input(controller: &mut ControllerState) {
    controller.buttons = 0;
    controller.trigger = 0.0;
    controller.grip = 0.0;
    controller.thumbstick = [0.0; 2];
}

fn ensure_pc_time(timestamp: TimestampNs) -> Result<(), ReceiverError> {
    if timestamp.domain() != ClockDomain::Pc {
        return Err(ReceiverError::WrongPcClockDomain);
    }
    Ok(())
}

fn abs_difference(left: DurationNs, right: DurationNs) -> i64 {
    let difference = left.as_nanos().abs_diff(right.as_nanos());
    i64::try_from(difference).unwrap_or(i64::MAX)
}

fn signed_difference(left: TimestampNs, right: TimestampNs) -> Option<i64> {
    if left.domain() != right.domain() {
        return None;
    }
    i64::try_from(i128::from(left.as_nanos()) - i128::from(right.as_nanos())).ok()
}

/// Configuration, timing, or session-state failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceiverError {
    InvalidConfiguration(&'static str),
    InvalidSession,
    MissingHeadTrackingCapability,
    MissingReferenceGeneration,
    WrongPcClockDomain,
    NonMonotonicPcTime,
    ClockSync(ClockSyncError),
}

impl core::fmt::Display for ReceiverError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidConfiguration(field) => write!(formatter, "invalid receiver {field}"),
            Self::InvalidSession => formatter.write_str("receiver session must be nonzero"),
            Self::MissingHeadTrackingCapability => {
                formatter.write_str("head tracking was not negotiated")
            }
            Self::MissingReferenceGeneration => {
                formatter.write_str("v0.4 tracking omitted its reference generation")
            }
            Self::WrongPcClockDomain => formatter.write_str("expected a PC clock timestamp"),
            Self::NonMonotonicPcTime => formatter.write_str("PC receive time moved backwards"),
            Self::ClockSync(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ReceiverError {}

impl From<ClockSyncError> for ReceiverError {
    fn from(value: ClockSyncError) -> Self {
        Self::ClockSync(value)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use snail_core::{ClockDomain, DurationNs, Pose, SessionId, TimestampNs};
    use snail_protocol::{
        encode_message, CapabilityFlags, ClockSyncComplete, ClockSyncRequest, Envelope, Message,
        PoseFlags, Sequence, TrackedPose, TrackingPacket, HEADER_LEN, MAX_TRACKING_PAYLOAD_BYTES,
    };
    use snail_timing::ClockSyncConfig;

    use snail_protocol::current_version;

    use super::{DatagramOutcome, ReceiverConfig, TrackingReceiver};

    const SESSION: SessionId = SessionId::new(7);

    fn peer(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    }

    fn receiver(config: ReceiverConfig) -> TrackingReceiver {
        TrackingReceiver::new(
            config,
            SESSION,
            Ipv4Addr::LOCALHOST.into(),
            CapabilityFlags::HEAD_POSE.union(CapabilityFlags::PRIMARY_CONTROLLER_POSE),
        )
        .expect("test receiver is valid")
    }

    fn tracking(sequence: u32, observed: u64, generation: u32) -> TrackingPacket {
        TrackingPacket {
            sequence: Sequence::new(sequence),
            observed_time: TimestampNs::new(ClockDomain::Headset, observed),
            pose_time: TimestampNs::new(ClockDomain::Headset, observed + 10),
            target_display_time: TimestampNs::new(ClockDomain::Headset, observed + 20),
            reference_space_generation: Some(generation),
            head: TrackedPose {
                pose: Pose::IDENTITY,
                flags: PoseFlags::NONE,
            },
            controllers: [None, None],
        }
    }

    fn encode(session_id: SessionId, message: Message<'_>) -> Vec<u8> {
        let mut bytes = [0_u8; HEADER_LEN + MAX_TRACKING_PAYLOAD_BYTES];
        let written = encode_message(
            &Envelope {
                version: current_version(),
                session_id,
                message,
            },
            &mut bytes,
        )
        .expect("test message encodes");
        bytes[..written].to_vec()
    }

    fn receive_tracking(
        receiver: &mut TrackingReceiver,
        source: SocketAddr,
        sequence: u32,
        observed: u64,
        generation: u32,
        received: u64,
    ) -> DatagramOutcome {
        receiver
            .receive_datagram(
                source,
                &encode(
                    SESSION,
                    Message::Tracking(tracking(sequence, observed, generation)),
                ),
                TimestampNs::new(ClockDomain::Pc, received),
            )
            .expect("test receive time is valid")
    }

    #[test]
    fn space_drag_bits_survive_only_with_the_negotiated_capability() {
        use snail_core::{touch_plus_buttons as tb, ControllerId};
        use snail_protocol::ControllerState;

        let hold = tb::SPACE_DRAG_HOLD as u16;
        let wire = tb::pack_wire_buttons(
            tb::X as u16 | hold | tb::SPACE_DRAG_RESET as u16,
            hold | tb::THUMBREST as u16,
        );
        let mut packet = tracking(1, 1_000, 1);
        packet.controllers = [
            Some(ControllerState {
                controller_id: ControllerId::LEFT,
                tracked_pose: TrackedPose {
                    pose: Pose::IDENTITY,
                    flags: PoseFlags::NONE,
                },
                buttons: wire,
                trigger: 0.0,
                grip: 0.0,
                thumbstick: [0.0; 2],
            }),
            None,
        ];
        let at = TimestampNs::new(ClockDomain::Pc, 10_000);
        let base = CapabilityFlags::HEAD_POSE
            .union(CapabilityFlags::PRIMARY_CONTROLLER_POSE)
            .union(CapabilityFlags::CONTROLLER_INPUT_SNAPSHOT);
        let buttons = |version: snail_protocol::ProtocolVersion, features: CapabilityFlags| {
            let mut msg_bytes = [0_u8; HEADER_LEN + MAX_TRACKING_PAYLOAD_BYTES];
            let written = encode_message(
                &Envelope {
                    version,
                    session_id: SESSION,
                    message: Message::Tracking(packet),
                },
                &mut msg_bytes,
            )
            .expect("test message encodes");
            let mut rx = TrackingReceiver::new_negotiated(
                ReceiverConfig::m6(),
                version,
                SESSION,
                Ipv4Addr::LOCALHOST.into(),
                features,
            )
            .unwrap();
            assert_eq!(
                rx.receive_datagram(peer(4000), &msg_bytes[..written], at)
                    .unwrap(),
                DatagramOutcome::Accepted(snail_transport::Channel::Tracking)
            );
            rx.latest().unwrap().packet.controllers[0].unwrap().buttons
        };
        // Without SPACE_DRAG_V1 (or on an older v0.12 session) the synthetic bits
        // (pressed and touched copy) are dropped and the real buttons stay.
        assert_eq!(
            buttons(snail_protocol::ProtocolVersion::new(0, 13), base),
            tb::pack_wire_buttons(tb::X as u16, tb::THUMBREST as u16)
        );
        assert_eq!(
            buttons(
                snail_protocol::ProtocolVersion::new(0, 12),
                base.union(CapabilityFlags::SPACE_DRAG_V1)
            ),
            tb::pack_wire_buttons(tb::X as u16, tb::THUMBREST as u16)
        );
        // Negotiated at v0.13: untouched.
        assert_eq!(
            buttons(
                snail_protocol::ProtocolVersion::new(0, 13),
                base.union(CapabilityFlags::SPACE_DRAG_V1)
            ),
            wire
        );
    }

    #[test]
    fn ssw_telemetry_needs_the_negotiated_capability() {
        let telemetry = snail_protocol::SswTelemetry {
            synth_frames: 5,
            field_lead_us_p50: -300,
            ..Default::default()
        };
        let bytes = encode(SESSION, Message::SswTelemetry(telemetry));
        let at = TimestampNs::new(ClockDomain::Pc, 1_000);
        let mut plain = receiver(ReceiverConfig::m6());
        assert_eq!(
            plain.receive_datagram(peer(4000), &bytes, at).unwrap(),
            DatagramOutcome::Rejected
        );
        assert_eq!(plain.take_ssw_telemetry(), None);
        let mut ssw = TrackingReceiver::new(
            ReceiverConfig::m6(),
            SESSION,
            Ipv4Addr::LOCALHOST.into(),
            CapabilityFlags::HEAD_POSE.union(CapabilityFlags::SSW_V1),
        )
        .unwrap();
        assert_eq!(
            ssw.receive_datagram(peer(4000), &bytes, at).unwrap(),
            DatagramOutcome::Accepted(snail_transport::Channel::Telemetry)
        );
        assert_eq!(ssw.take_ssw_telemetry(), Some(telemetry));
        assert_eq!(ssw.take_ssw_telemetry(), None, "taken once");
    }

    #[test]
    fn latest_state_rejects_duplicate_reorder_and_half_range_ambiguity() {
        let mut receiver = receiver(ReceiverConfig::m6());
        assert_eq!(
            receive_tracking(&mut receiver, peer(4000), 10, 1_000, 1, 10_000),
            DatagramOutcome::Accepted(snail_transport::Channel::Tracking)
        );
        assert_eq!(
            receive_tracking(&mut receiver, peer(4000), 10, 1_010, 1, 20_000),
            DatagramOutcome::DuplicateTracking
        );
        assert_eq!(
            receive_tracking(&mut receiver, peer(4000), 9, 1_020, 1, 30_000),
            DatagramOutcome::ReorderedTracking
        );
        assert_eq!(
            receive_tracking(&mut receiver, peer(4000), 12, 1_030, 1, 40_000),
            DatagramOutcome::Accepted(snail_transport::Channel::Tracking)
        );
        assert_eq!(
            receive_tracking(
                &mut receiver,
                peer(4000),
                12_u32.wrapping_add(1 << 31),
                1_040,
                1,
                50_000,
            ),
            DatagramOutcome::ReorderedTracking
        );

        assert_eq!(
            receiver.latest().unwrap().packet.sequence,
            Sequence::new(12)
        );
        let report = receiver
            .report(TimestampNs::new(ClockDomain::Pc, 50_000))
            .unwrap();
        assert_eq!(report.tracking_received, 5);
        assert_eq!(report.tracking_accepted, 2);
        assert_eq!(report.tracking_replaced, 1);
        assert_eq!(report.tracking_duplicates, 1);
        assert_eq!(report.tracking_reordered, 2);
        assert_eq!(report.tracking_sequence_gaps, 1);
        assert_eq!(report.last_tracking_sequence, Some(12));
    }

    #[test]
    fn uncertain_negative_transit_keeps_mapping_without_fabricating_latency() {
        let mut config = ReceiverConfig::m6();
        config.clock_sync =
            snail_timing::ClockSyncConfig::new(4, 1, DurationNs::new(1_000)).unwrap();
        let mut receiver = receiver(config);
        complete_sync(&mut receiver, 1, 1_000, 2_000, 2_100, 1_300, 2_200);
        receive_tracking(&mut receiver, peer(4000), 1, 2_100, 1, 2_950);
        let latest = receiver.latest().unwrap();
        assert_eq!(latest.mapped_observed_at.unwrap().as_nanos(), 3_000);
        assert!(latest.estimated_uplink_transit.is_none());
        assert!(latest.mapping_revision.is_some());
        let report = receiver
            .report(TimestampNs::new(ClockDomain::Pc, 2_950))
            .unwrap();
        assert_eq!(report.negative_uplink_estimates, 1);
        assert_eq!(report.derived_timing_failures, 0);
        assert!(report.estimated_uplink_transit.is_none());
        // Beyond the mapping uncertainty is still a failed derivation.
        receive_tracking(&mut receiver, peer(4000), 2, 2_250, 1, 3_001);
        assert!(receiver.latest().unwrap().mapped_observed_at.is_none());
        assert_eq!(
            receiver
                .report(TimestampNs::new(ClockDomain::Pc, 3_001))
                .unwrap()
                .derived_timing_failures,
            1
        );
    }

    #[test]
    fn stale_session_and_changed_udp_source_cannot_replace_state() {
        let mut receiver = receiver(ReceiverConfig::m6());
        let stale = encode(SessionId::new(6), Message::Tracking(tracking(1, 1_000, 1)));
        assert_eq!(
            receiver
                .receive_datagram(
                    peer(4000),
                    &stale,
                    TimestampNs::new(ClockDomain::Pc, 10_000)
                )
                .unwrap(),
            DatagramOutcome::Rejected
        );
        assert!(receiver.latest().is_none());

        assert!(matches!(
            receive_tracking(&mut receiver, peer(4000), 1, 1_010, 1, 20_000),
            DatagramOutcome::Accepted(_)
        ));
        assert_eq!(
            receive_tracking(&mut receiver, peer(4001), 2, 1_020, 1, 30_000),
            DatagramOutcome::Rejected
        );
        let wrong_ip = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 2).into(), 4000);
        assert_eq!(
            receive_tracking(&mut receiver, wrong_ip, 3, 1_030, 1, 40_000),
            DatagramOutcome::Rejected
        );

        assert_eq!(receiver.latest().unwrap().packet.sequence, Sequence::new(1));
        let report = receiver
            .report(TimestampNs::new(ClockDomain::Pc, 40_000))
            .unwrap();
        assert_eq!(report.invalid_datagrams, 3);
        assert_eq!(report.udp_peer, Some(peer(4000)));
    }

    #[test]
    fn generation_change_invalidates_clock_mapping_and_keeps_only_new_pose() {
        let config = ReceiverConfig {
            tracking_stale_after: DurationNs::new(100_000_000),
            mapping_max_age: DurationNs::new(2_000_000_000),
            clock_sync: ClockSyncConfig::new(4, 2, DurationNs::new(1_000_000)).unwrap(),
        };
        let mut receiver = receiver(config);
        complete_sync(&mut receiver, 0, 1_000, 100, 110, 1_020, 115);
        complete_sync(&mut receiver, 1, 2_000, 1_100, 1_110, 2_020, 1_115);
        assert!(
            receiver
                .report(TimestampNs::new(ClockDomain::Pc, 1_120))
                .unwrap()
                .mapping
                .valid
        );

        assert!(matches!(
            receive_tracking(&mut receiver, peer(4000), 1, 2_100, 1, 1_210),
            DatagramOutcome::Accepted(_)
        ));
        let mapped = receiver.latest().unwrap();
        assert_eq!(mapped.estimated_uplink_transit, Some(DurationNs::new(15)));
        assert_eq!(mapped.target_lead_ns, Some(5));
        assert!(mapped.mapping_uncertainty.is_some());

        assert!(matches!(
            receive_tracking(&mut receiver, peer(4000), 2, 2_200, 2, 1_310),
            DatagramOutcome::Accepted(_)
        ));
        let latest = receiver.latest().unwrap();
        assert_eq!(latest.packet.reference_space_generation, Some(2));
        assert!(latest.mapped_observed_at.is_none());
        let report = receiver
            .report(TimestampNs::new(ClockDomain::Pc, 1_310))
            .unwrap();
        assert!(!report.mapping.valid);
        assert_eq!(report.reference_generation_changes, 1);
        assert_eq!(report.mapping_resets, 1);
        assert_eq!(report.tracking_without_mapping, 1);
    }

    #[test]
    fn retained_tracking_expires_without_growing_a_queue() {
        let mut receiver = receiver(ReceiverConfig::m6());
        assert!(matches!(
            receive_tracking(&mut receiver, peer(4000), 1, 1_000, 1, 1_000),
            DatagramOutcome::Accepted(_)
        ));
        receiver
            .tick(TimestampNs::new(ClockDomain::Pc, 100_001_001))
            .unwrap();
        assert!(receiver.latest().is_none());
        let report = receiver
            .report(TimestampNs::new(ClockDomain::Pc, 100_001_001))
            .unwrap();
        assert_eq!(report.stale_state_expirations, 1);
        assert!(!report.latest_tracking_retained);
    }

    #[allow(clippy::too_many_arguments)]
    fn complete_sync(
        receiver: &mut TrackingReceiver,
        sequence: u32,
        t1: u64,
        t2: u64,
        t3: u64,
        t4: u64,
        completed_at: u64,
    ) {
        let request = encode(
            SESSION,
            Message::ClockSyncRequest(ClockSyncRequest {
                sequence: Sequence::new(sequence),
                t1: TimestampNs::new(ClockDomain::Headset, t1),
            }),
        );
        let directive = match receiver
            .receive_datagram(peer(4000), &request, TimestampNs::new(ClockDomain::Pc, t2))
            .unwrap()
        {
            DatagramOutcome::ClockResponse(directive) => directive,
            outcome => panic!("unexpected request outcome: {outcome:?}"),
        };
        let response = receiver
            .clock_response(directive, TimestampNs::new(ClockDomain::Pc, t3))
            .unwrap();
        receiver.record_clock_response_sent(response);
        let complete = encode(
            SESSION,
            Message::ClockSyncComplete(ClockSyncComplete {
                sequence: Sequence::new(sequence),
                t1: TimestampNs::new(ClockDomain::Headset, t1),
                t2: TimestampNs::new(ClockDomain::Pc, t2),
                t3: TimestampNs::new(ClockDomain::Pc, t3),
                t4: TimestampNs::new(ClockDomain::Headset, t4),
            }),
        );
        assert_eq!(
            receiver
                .receive_datagram(
                    peer(4000),
                    &complete,
                    TimestampNs::new(ClockDomain::Pc, completed_at),
                )
                .unwrap(),
            DatagramOutcome::Accepted(snail_transport::Channel::ClockSync)
        );
    }

    #[test]
    fn pcvr_config_tolerates_wifi_rtt_jitter_and_longer_sync_gaps() {
        let mut receiver = receiver(ReceiverConfig::pcvr());
        // 4 fast initial Wi-Fi samples (~1.4 ms RTT) establish the clock mapping.
        for seq in 1..=4_u32 {
            let base = u64::from(seq) * 100_000_000;
            complete_sync(
                &mut receiver,
                seq,
                base,
                base + 700_000,
                base + 700_000,
                base + 1_400_000,
                base + 1_500_000,
            );
        }
        // Under heavy HEVC Wi-Fi load, RTT spikes to ~9 ms (7.6 ms above best RTT):
        // PCVR config (12 ms slack) must still accept the sample instead of rejecting it.
        let t_spike = 3_000_000_000_u64;
        complete_sync(
            &mut receiver,
            5,
            t_spike,
            t_spike + 4_500_000,
            t_spike + 4_500_000,
            t_spike + 9_000_000,
            t_spike + 9_100_000,
        );
        // Even 10 s after the last sample (< 30 s mapping_max_age), mapping stays valid.
        let rep = receiver
            .report(TimestampNs::new(ClockDomain::Pc, t_spike + 10_000_000_000))
            .unwrap();
        assert!(rep.mapping.valid);
        assert_eq!(rep.clock_samples_accepted, 5);
        assert_eq!(rep.clock_outliers_rejected, 0);
    }
}
