//! Adaptive XOR-FEC overhead driven by headset `VideoFeedback`.
//!
//! The headset reports cumulative expected/received video packet counts for
//! the current stream generation (parity shares the video sequence space, so
//! it is included). Each new report yields a loss sample over the interval
//! since the previous one. The policy smooths those samples with an asymmetric
//! EWMA (fast rise on bursts, slow decay on clean intervals) and maps them to
//! a parity ratio with [`snail_protocol::fec::ratio_for_loss`]: a 5% floor on
//! a clean link, rising quickly when Wi-Fi starts dropping bursts, capped at 30%.

use snail_protocol::fec::{ratio_for_loss, MIN_FEC_RATIO_PERMILLE};
use snail_protocol::{Sequence, StreamId, VideoFeedback};

/// Intervals with fewer expected packets carry too little signal.
const MIN_SAMPLE_PACKETS: u64 = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Baseline {
    stream_id: StreamId,
    sequence: Sequence,
    expected: u64,
    shortfall: u64,
}

/// Smoothed loss estimate and the parity ratio derived from it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FecPolicy {
    baseline: Option<Baseline>,
    /// Exponentially weighted loss, per-mille.
    loss_permille: u16,
    ratio_permille: u16,
}

impl Default for FecPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl FecPolicy {
    pub const fn new() -> Self {
        Self {
            baseline: None,
            loss_permille: 0,
            ratio_permille: MIN_FEC_RATIO_PERMILLE,
        }
    }

    /// Current parity overhead in per-mille of data shards.
    pub const fn ratio_permille(&self) -> u16 {
        self.ratio_permille
    }

    /// Smoothed observed shard loss in per-mille.
    pub const fn loss_permille(&self) -> u16 {
        self.loss_permille
    }

    /// Folds one feedback snapshot in. Repeated or older snapshots and a new
    /// stream generation (whose counters restart) only move the baseline.
    pub fn observe(&mut self, feedback: VideoFeedback) {
        let current = Baseline {
            stream_id: feedback.stream_id,
            sequence: feedback.sequence,
            expected: feedback.expected_packets,
            shortfall: feedback.packet_shortfall,
        };
        let Some(previous) = self.baseline else {
            self.baseline = Some(current);
            return;
        };
        if previous.stream_id != current.stream_id
            || current.expected < previous.expected
            || current.shortfall < previous.shortfall
        {
            self.baseline = Some(current);
            return;
        }
        if previous.sequence == current.sequence
            || !current.sequence.is_newer_than(previous.sequence)
        {
            return;
        }
        let expected = current.expected - previous.expected;
        if expected < MIN_SAMPLE_PACKETS {
            // Keep accumulating into the same interval.
            return;
        }
        let lost = (current.shortfall - previous.shortfall).min(expected);
        let sample = u16::try_from(lost * 1_000 / expected).unwrap_or(1_000);
        // Rise fast (a burst must be covered by the next frames), decay slowly
        // (avoid oscillating back to the floor between bursts).
        self.loss_permille = if sample > self.loss_permille {
            ((u32::from(self.loss_permille) + 3 * u32::from(sample)) / 4) as u16
        } else {
            ((7 * u32::from(self.loss_permille) + u32::from(sample)) / 8) as u16
        };
        self.ratio_permille = ratio_for_loss(self.loss_permille);
        self.baseline = Some(current);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::{ClockDomain, TimestampNs};
    use snail_protocol::fec::MAX_FEC_RATIO_PERMILLE;

    fn feedback(sequence: u32, expected: u64, shortfall: u64) -> VideoFeedback {
        VideoFeedback {
            sequence: Sequence::new(sequence),
            stream_id: StreamId::new(1).unwrap(),
            observed_time: TimestampNs::new(ClockDomain::Headset, u64::from(sequence)),
            expected_packets: expected,
            received_packets: expected - shortfall,
            packet_shortfall: shortfall,
            duplicate_packets: 0,
            reordered_packets: 0,
            completed_frames: 0,
            dropped_frames: 0,
            maximum_sequence_gap: 0,
        }
    }

    #[test]
    fn clean_link_stays_at_floor() {
        let mut policy = FecPolicy::new();
        for step in 0..10 {
            policy.observe(feedback(step, u64::from(step) * 1_000, 0));
        }
        assert_eq!(policy.ratio_permille(), MIN_FEC_RATIO_PERMILLE);
    }

    #[test]
    fn burst_loss_raises_ratio_quickly_and_decays_slowly() {
        let mut policy = FecPolicy::new();
        policy.observe(feedback(0, 0, 0));
        // 4% loss in one interval.
        policy.observe(feedback(1, 1_000, 40));
        let raised = policy.ratio_permille();
        assert!(raised >= ratio_for_loss(30), "raised={raised}");
        // Clean intervals afterwards decay gradually, not instantly.
        policy.observe(feedback(2, 2_000, 40));
        assert!(policy.ratio_permille() < raised);
        assert!(policy.ratio_permille() > MIN_FEC_RATIO_PERMILLE);
        // Catastrophic loss is capped.
        policy.observe(feedback(3, 3_000, 900));
        policy.observe(feedback(4, 4_000, 1_800));
        assert_eq!(policy.ratio_permille(), MAX_FEC_RATIO_PERMILLE);
    }

    #[test]
    fn duplicates_small_intervals_and_new_streams_do_not_sample() {
        let mut policy = FecPolicy::new();
        policy.observe(feedback(0, 0, 0));
        policy.observe(feedback(0, 1_000, 500)); // same sequence: ignored
        assert_eq!(policy.loss_permille(), 0);
        policy.observe(feedback(1, 10, 5)); // < 64 packets: keep accumulating
        assert_eq!(policy.loss_permille(), 0);
        let mut restarted = feedback(2, 5, 0);
        restarted.stream_id = StreamId::new(2).unwrap();
        policy.observe(restarted); // new generation: rebaseline only
        assert_eq!(policy.loss_permille(), 0);
    }
}
