//! Experimental feedback-to-pacing policy and M4-I.1 decision trace.
//!
//! This is deliberately local to `network-lab`: it establishes measurable
//! policy behavior without making it a production runtime abstraction.

use std::error::Error;
use std::fmt;
use std::time::Duration;

use snail_protocol::{Sequence, VideoFeedback};

const WINDOW_PACKET_TARGET: u64 = 1_024;
const CONGESTED_LOSS_PPM: u64 = 1_000;
const STABLE_LOSS_PPM: u64 = 100;
const CONGESTED_WINDOWS_REQUIRED: u32 = 2;
const STABLE_WINDOWS_REQUIRED: u32 = 4;
const COOLDOWN_WINDOWS: u32 = 3;
pub(crate) const MIN_ADAPTIVE_PACING: Duration = Duration::from_micros(50);
pub(crate) const MAX_ADAPTIVE_PACING: Duration = Duration::from_micros(1_000);

/// Observable state of the experimental controller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdaptivePacingReport {
    pub initial_pacing: Duration,
    pub final_pacing: Duration,
    pub windows_evaluated: u64,
    pub congested_windows: u64,
    pub stable_windows: u64,
    pub neutral_windows: u64,
    pub pacing_increases: u64,
    pub pacing_decreases: u64,
    pub cooldown_windows_remaining: u32,
    pub last_window_loss_ppm: Option<u64>,
    pub last_event: Option<AdaptivePacingEvent>,
}

/// Classification of one complete feedback window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowClassification {
    Congested,
    Stable,
    Neutral,
}

impl WindowClassification {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Congested => "congested",
            Self::Stable => "stable",
            Self::Neutral => "neutral",
        }
    }
}

/// Pacing interval transition applied after one window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PacingAction {
    Hold,
    IncreaseInterval,
    DecreaseInterval,
}

impl PacingAction {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::IncreaseInterval => "increase_interval",
            Self::DecreaseInterval => "decrease_interval",
        }
    }
}

/// Deterministic reason for the action associated with a window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PacingReason {
    Cooldown,
    CongestionEvidence,
    StabilityEvidence,
    NeutralBand,
    CongestionResponse,
    StabilityRecovery,
    MaximumBound,
    MinimumBound,
}

impl PacingReason {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Cooldown => "cooldown",
            Self::CongestionEvidence => "congestion_evidence",
            Self::StabilityEvidence => "stability_evidence",
            Self::NeutralBand => "neutral_band",
            Self::CongestionResponse => "congestion_response",
            Self::StabilityRecovery => "stability_recovery",
            Self::MaximumBound => "maximum_bound",
            Self::MinimumBound => "minimum_bound",
        }
    }
}

/// One complete, immediately consumable controller decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdaptivePacingEvent {
    pub window_index: u64,
    pub ending_feedback_sequence: Sequence,
    pub expected_packets: u64,
    pub missing_packets: u64,
    pub loss_ppm: u64,
    pub classification: WindowClassification,
    pub action: PacingAction,
    pub reason: PacingReason,
    pub pacing_before: Duration,
    pub pacing_after: Duration,
    pub cooldown_before: u32,
    pub cooldown_after: u32,
    pub congested_streak_after: u32,
    pub stable_streak_after: u32,
}

impl fmt::Display for AdaptivePacingEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "window={} feedback_sequence={} expected={} missing={} loss_ppm={} class={} action={} reason={} pacing_before_us={} pacing_after_us={} cooldown_before={} cooldown_after={} congested_streak_after={} stable_streak_after={}",
            self.window_index,
            self.ending_feedback_sequence.get(),
            self.expected_packets,
            self.missing_packets,
            self.loss_ppm,
            self.classification.as_str(),
            self.action.as_str(),
            self.reason.as_str(),
            self.pacing_before.as_micros(),
            self.pacing_after.as_micros(),
            self.cooldown_before,
            self.cooldown_after,
            self.congested_streak_after,
            self.stable_streak_after,
        )
    }
}

/// Why one feedback snapshot could not be consumed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdaptivePacingError {
    InitialPacingOutOfRange,
    CounterRegression,
}

impl fmt::Display for AdaptivePacingError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InitialPacingOutOfRange => write!(
                formatter,
                "adaptive pacing must be between 50 and 1000 microseconds"
            ),
            Self::CounterRegression => {
                write!(formatter, "adaptive feedback counters regressed")
            }
        }
    }
}

impl Error for AdaptivePacingError {}

/// Windowed, hysteretic pacing controller used only by network-lab experiments.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdaptivePacingController {
    previous: Option<VideoFeedback>,
    window_expected_packets: u64,
    window_missing_packets: u64,
    congested_streak: u32,
    stable_streak: u32,
    report: AdaptivePacingReport,
}

impl AdaptivePacingController {
    pub fn new(initial_pacing: Duration) -> Result<Self, AdaptivePacingError> {
        if !(MIN_ADAPTIVE_PACING..=MAX_ADAPTIVE_PACING).contains(&initial_pacing) {
            return Err(AdaptivePacingError::InitialPacingOutOfRange);
        }
        Ok(Self {
            previous: None,
            window_expected_packets: 0,
            window_missing_packets: 0,
            congested_streak: 0,
            stable_streak: 0,
            report: AdaptivePacingReport {
                initial_pacing,
                final_pacing: initial_pacing,
                windows_evaluated: 0,
                congested_windows: 0,
                stable_windows: 0,
                neutral_windows: 0,
                pacing_increases: 0,
                pacing_decreases: 0,
                cooldown_windows_remaining: 0,
                last_window_loss_ppm: None,
                last_event: None,
            },
        })
    }

    pub fn current_pacing(&self) -> Duration {
        self.report.final_pacing
    }

    pub fn report(&self) -> AdaptivePacingReport {
        self.report
    }

    /// Consumes one newer cumulative feedback snapshot.
    ///
    /// The first snapshot establishes a baseline. Later snapshots contribute
    /// deltas until at least 1,024 expected packets form a decision window.
    pub fn observe(
        &mut self,
        current: VideoFeedback,
    ) -> Result<Option<AdaptivePacingEvent>, AdaptivePacingError> {
        let Some(previous) = self.previous.replace(current) else {
            return Ok(None);
        };
        if !counters_are_monotonic(previous, current) {
            self.previous = Some(previous);
            return Err(AdaptivePacingError::CounterRegression);
        }

        let expected_delta = current.expected_packets - previous.expected_packets;
        let received_delta = current.received_packets - previous.received_packets;
        let duplicate_delta = u64::from(current.duplicate_packets - previous.duplicate_packets);
        let unique_received_delta = received_delta.saturating_sub(duplicate_delta);
        let missing_delta = expected_delta.saturating_sub(unique_received_delta);
        self.window_expected_packets = self.window_expected_packets.saturating_add(expected_delta);
        self.window_missing_packets = self.window_missing_packets.saturating_add(missing_delta);

        if self.window_expected_packets < WINDOW_PACKET_TARGET {
            return Ok(None);
        }

        let expected_packets = self.window_expected_packets;
        let missing_packets = self.window_missing_packets;
        let loss_ppm = missing_packets.saturating_mul(1_000_000) / expected_packets;
        self.window_expected_packets = 0;
        self.window_missing_packets = 0;
        Ok(Some(self.evaluate_window(
            current.sequence,
            expected_packets,
            missing_packets,
            loss_ppm,
        )))
    }

    fn evaluate_window(
        &mut self,
        ending_feedback_sequence: Sequence,
        expected_packets: u64,
        missing_packets: u64,
        loss_ppm: u64,
    ) -> AdaptivePacingEvent {
        self.report.windows_evaluated = self.report.windows_evaluated.saturating_add(1);
        self.report.last_window_loss_ppm = Some(loss_ppm);
        let classification = if loss_ppm >= CONGESTED_LOSS_PPM {
            self.report.congested_windows = self.report.congested_windows.saturating_add(1);
            WindowClassification::Congested
        } else if loss_ppm <= STABLE_LOSS_PPM {
            self.report.stable_windows = self.report.stable_windows.saturating_add(1);
            WindowClassification::Stable
        } else {
            self.report.neutral_windows = self.report.neutral_windows.saturating_add(1);
            WindowClassification::Neutral
        };
        let pacing_before = self.report.final_pacing;
        let cooldown_before = self.report.cooldown_windows_remaining;

        let (action, reason) = if cooldown_before != 0 {
            self.report.cooldown_windows_remaining -= 1;
            self.congested_streak = 0;
            self.stable_streak = 0;
            (PacingAction::Hold, PacingReason::Cooldown)
        } else {
            match classification {
                WindowClassification::Congested => {
                    self.congested_streak = self.congested_streak.saturating_add(1);
                    self.stable_streak = 0;
                    if self.congested_streak >= CONGESTED_WINDOWS_REQUIRED {
                        if self.increase_pacing() {
                            (
                                PacingAction::IncreaseInterval,
                                PacingReason::CongestionResponse,
                            )
                        } else {
                            (PacingAction::Hold, PacingReason::MaximumBound)
                        }
                    } else {
                        (PacingAction::Hold, PacingReason::CongestionEvidence)
                    }
                }
                WindowClassification::Stable => {
                    self.stable_streak = self.stable_streak.saturating_add(1);
                    self.congested_streak = 0;
                    if self.stable_streak >= STABLE_WINDOWS_REQUIRED {
                        if self.decrease_pacing() {
                            (
                                PacingAction::DecreaseInterval,
                                PacingReason::StabilityRecovery,
                            )
                        } else {
                            (PacingAction::Hold, PacingReason::MinimumBound)
                        }
                    } else {
                        (PacingAction::Hold, PacingReason::StabilityEvidence)
                    }
                }
                WindowClassification::Neutral => {
                    self.congested_streak = 0;
                    self.stable_streak = 0;
                    (PacingAction::Hold, PacingReason::NeutralBand)
                }
            }
        };

        let event = AdaptivePacingEvent {
            window_index: self.report.windows_evaluated,
            ending_feedback_sequence,
            expected_packets,
            missing_packets,
            loss_ppm,
            classification,
            action,
            reason,
            pacing_before,
            pacing_after: self.report.final_pacing,
            cooldown_before,
            cooldown_after: self.report.cooldown_windows_remaining,
            congested_streak_after: self.congested_streak,
            stable_streak_after: self.stable_streak,
        };
        self.report.last_event = Some(event);
        event
    }

    fn increase_pacing(&mut self) -> bool {
        let current_us = duration_micros(self.report.final_pacing);
        let increment_us = (current_us / 4).max(25);
        let next_us = current_us
            .saturating_add(increment_us)
            .min(duration_micros(MAX_ADAPTIVE_PACING));
        if next_us != current_us {
            self.report.final_pacing = Duration::from_micros(next_us);
            self.report.pacing_increases = self.report.pacing_increases.saturating_add(1);
            self.report.cooldown_windows_remaining = COOLDOWN_WINDOWS;
        }
        self.congested_streak = 0;
        self.stable_streak = 0;
        next_us != current_us
    }

    fn decrease_pacing(&mut self) -> bool {
        let current_us = duration_micros(self.report.final_pacing);
        let decrement_us = (current_us / 10).max(10);
        let next_us = current_us
            .saturating_sub(decrement_us)
            .max(duration_micros(MIN_ADAPTIVE_PACING));
        if next_us != current_us {
            self.report.final_pacing = Duration::from_micros(next_us);
            self.report.pacing_decreases = self.report.pacing_decreases.saturating_add(1);
            self.report.cooldown_windows_remaining = COOLDOWN_WINDOWS;
        }
        self.congested_streak = 0;
        self.stable_streak = 0;
        next_us != current_us
    }
}

fn counters_are_monotonic(previous: VideoFeedback, current: VideoFeedback) -> bool {
    current.expected_packets >= previous.expected_packets
        && current.received_packets >= previous.received_packets
        && current.duplicate_packets >= previous.duplicate_packets
}

fn duration_micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use snail_core::{ClockDomain, TimestampNs};
    use snail_protocol::{Sequence, StreamId, VideoFeedback};

    use super::{
        AdaptivePacingController, AdaptivePacingError, AdaptivePacingEvent, PacingAction,
        PacingReason, WindowClassification,
    };
    use std::time::Duration;

    fn feedback(sequence: u32, expected: u64, received: u64) -> VideoFeedback {
        VideoFeedback {
            sequence: Sequence::new(sequence),
            stream_id: StreamId::new(1).expect("one is a valid stream ID"),
            observed_time: TimestampNs::new(ClockDomain::Headset, u64::from(sequence)),
            expected_packets: expected,
            received_packets: received,
            packet_shortfall: expected.saturating_sub(received),
            duplicate_packets: 0,
            reordered_packets: 0,
            completed_frames: 0,
            dropped_frames: 0,
            maximum_sequence_gap: 0,
        }
    }

    fn start(pacing_us: u64) -> AdaptivePacingController {
        let mut controller =
            AdaptivePacingController::new(Duration::from_micros(pacing_us)).unwrap();
        assert!(controller.observe(feedback(0, 0, 0)).unwrap().is_none());
        controller
    }

    fn window(
        controller: &mut AdaptivePacingController,
        sequence: &mut u32,
        expected: &mut u64,
        received: &mut u64,
        missing: u64,
    ) -> AdaptivePacingEvent {
        *sequence += 1;
        *expected += 1_024;
        *received += 1_024 - missing;
        controller
            .observe(feedback(*sequence, *expected, *received))
            .unwrap()
            .expect("one complete synthetic window emits an event")
    }

    #[test]
    fn one_congested_window_does_not_change_pacing() {
        let mut controller = start(100);
        let (mut sequence, mut expected, mut received) = (0, 0, 0);
        let event = window(
            &mut controller,
            &mut sequence,
            &mut expected,
            &mut received,
            2,
        );
        assert_eq!(controller.current_pacing(), Duration::from_micros(100));
        assert_eq!(controller.report().congested_windows, 1);
        assert_eq!(event.classification, WindowClassification::Congested);
        assert_eq!(event.action, PacingAction::Hold);
        assert_eq!(event.reason, PacingReason::CongestionEvidence);
    }

    #[test]
    fn two_congested_windows_increase_pacing_by_twenty_five_percent() {
        let mut controller = start(100);
        let (mut sequence, mut expected, mut received) = (0, 0, 0);
        for _ in 0..2 {
            window(
                &mut controller,
                &mut sequence,
                &mut expected,
                &mut received,
                2,
            );
        }
        assert_eq!(controller.current_pacing(), Duration::from_micros(125));
        assert_eq!(controller.report().pacing_increases, 1);
        assert_eq!(controller.report().cooldown_windows_remaining, 3);
        assert_eq!(
            controller.report().last_event.map(|event| event.action),
            Some(PacingAction::IncreaseInterval)
        );
        assert_eq!(
            controller.report().last_event.map(|event| event.reason),
            Some(PacingReason::CongestionResponse)
        );
    }

    #[test]
    fn cooldown_blocks_immediate_reaction() {
        let mut controller = start(100);
        let (mut sequence, mut expected, mut received) = (0, 0, 0);
        for _ in 0..5 {
            window(
                &mut controller,
                &mut sequence,
                &mut expected,
                &mut received,
                2,
            );
        }
        assert_eq!(controller.current_pacing(), Duration::from_micros(125));
        assert_eq!(controller.report().cooldown_windows_remaining, 0);
        window(
            &mut controller,
            &mut sequence,
            &mut expected,
            &mut received,
            2,
        );
        assert_eq!(controller.current_pacing(), Duration::from_micros(125));
        window(
            &mut controller,
            &mut sequence,
            &mut expected,
            &mut received,
            2,
        );
        assert_eq!(controller.current_pacing(), Duration::from_micros(156));
    }

    #[test]
    fn four_stable_windows_after_cooldown_reduce_pacing_slowly() {
        let mut controller = start(200);
        let (mut sequence, mut expected, mut received) = (0, 0, 0);
        for _ in 0..2 {
            window(
                &mut controller,
                &mut sequence,
                &mut expected,
                &mut received,
                2,
            );
        }
        for _ in 0..3 {
            window(
                &mut controller,
                &mut sequence,
                &mut expected,
                &mut received,
                0,
            );
        }
        for _ in 0..4 {
            window(
                &mut controller,
                &mut sequence,
                &mut expected,
                &mut received,
                0,
            );
        }
        assert_eq!(controller.current_pacing(), Duration::from_micros(225));
        assert_eq!(controller.report().pacing_increases, 1);
        assert_eq!(controller.report().pacing_decreases, 1);
    }

    #[test]
    fn counter_regression_is_rejected_without_losing_baseline() {
        let mut controller = start(100);
        assert!(controller.observe(feedback(1, 100, 99)).unwrap().is_none());
        assert_eq!(
            controller.observe(feedback(2, 99, 99)),
            Err(AdaptivePacingError::CounterRegression)
        );
        assert!(controller
            .observe(feedback(3, 1_024, 1_023))
            .unwrap()
            .is_some());
        assert_eq!(controller.report().windows_evaluated, 1);
    }

    #[test]
    fn pacing_is_clamped_and_initial_value_is_bounded() {
        assert!(AdaptivePacingController::new(Duration::from_micros(49)).is_err());
        assert!(AdaptivePacingController::new(Duration::from_micros(1_001)).is_err());

        let mut fast = start(50);
        let (mut sequence, mut expected, mut received) = (0, 0, 0);
        for _ in 0..4 {
            window(&mut fast, &mut sequence, &mut expected, &mut received, 0);
        }
        assert_eq!(fast.current_pacing(), Duration::from_micros(50));

        let mut slow = start(1_000);
        let (mut sequence, mut expected, mut received) = (0, 0, 0);
        for _ in 0..2 {
            window(&mut slow, &mut sequence, &mut expected, &mut received, 2);
        }
        assert_eq!(slow.current_pacing(), Duration::from_micros(1_000));
        assert_eq!(
            slow.report().last_event.map(|event| event.reason),
            Some(PacingReason::MaximumBound)
        );
    }

    #[test]
    fn event_has_stable_key_value_rendering_without_history_storage() {
        let mut controller = start(100);
        let (mut sequence, mut expected, mut received) = (0, 0, 0);
        let event = window(
            &mut controller,
            &mut sequence,
            &mut expected,
            &mut received,
            2,
        );
        let rendered = event.to_string();
        assert!(rendered.contains("window=1 feedback_sequence=1"));
        assert!(rendered.contains("expected=1024 missing=2 loss_ppm=1953"));
        assert!(rendered.contains("class=congested action=hold reason=congestion_evidence"));
        assert!(rendered.contains("pacing_before_us=100 pacing_after_us=100"));
    }
}
