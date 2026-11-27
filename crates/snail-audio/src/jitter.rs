//! Bounded real-time audio jitter buffer with 15 ms pre-roll, 2-frame decayed
//! linear Packet Loss Concealment (PLC), and ±1-sample clock drift compensation
//! (RFC-0008 §4).

#![forbid(unsafe_code)]

use snail_protocol::{
    AudioPacket, Sequence, StreamId, DEFAULT_AUDIO_FRAME_SAMPLES, MAX_AUDIO_FRAME_SAMPLES,
};

use crate::dsp::{decode_pcm16_le, encode_pcm16_le, mono_to_stereo_pcm16, stereo_to_mono_pcm16};

/// Maximum number of 5 ms frames held by [`AudioJitterBuffer`] (`16 * 5 ms = 80 ms`).
pub const JITTER_SLOTS: usize = 16;

/// Default initial pre-roll depth in 5 ms frames (`3 * 5 ms = 15 ms`).
pub const DEFAULT_TARGET_PREFILL_FRAMES: usize = 3;

/// High-watermark occupancy in frames (`6 * 5 ms = 30 ms`) above which sustained
/// fill triggers a 1-sample drop per frame to absorb sender/receiver clock drift.
pub const HIGH_WATERMARK_FRAMES: usize = 6;

/// Low-watermark occupancy in frames (`1 * 5 ms = 5 ms`) at or below which sustained
/// low occupancy triggers a 1-sample duplication per frame.
pub const LOW_WATERMARK_FRAMES: usize = 1;

/// Maximum consecutive missing frames concealed from the last good frame (`10 ms`).
const MAX_PLC_FRAMES: u32 = 2;

/// Number of consecutive pops above/below watermark before adjusting 1 sample (`50 ms`).
const DRIFT_HOLD_FRAMES: u32 = 10;

const MAX_SLOT_SAMPLES: usize = (MAX_AUDIO_FRAME_SAMPLES as usize) * 2;

/// Cumulative counters for one [`AudioJitterBuffer`] stream generation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AudioBufferStats {
    /// Valid frames accepted into the ring.
    pub received_frames: u64,
    /// Normal frames popped from the ring for playback.
    pub played_frames: u64,
    /// Missing frames concealed via decayed linear tail crossfade.
    pub plc_frames: u64,
    /// Frames popped while the ring was completely empty after pre-roll.
    pub underrun_frames: u64,
    /// Old frames overwritten when the ring exceeded [`JITTER_SLOTS`].
    pub overrun_drops: u64,
    /// Late/out-of-order frames that arrived behind the playhead.
    pub late_drops: u64,
    /// Duplicate sequence numbers ignored.
    pub duplicate_drops: u64,
    /// Single samples per channel dropped to catch up when occupancy stayed above high watermark.
    pub drift_samples_dropped: u64,
    /// Single samples per channel duplicated when occupancy stayed at or below low watermark.
    pub drift_samples_inserted: u64,
    /// Current number of occupied slots in the ring (`0..=16`).
    pub queued_frames: u16,
}

#[derive(Clone, Copy)]
struct Slot {
    occupied: bool,
    sequence: Sequence,
    frame_samples: u16,
    samples: [i16; MAX_SLOT_SAMPLES],
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            occupied: false,
            sequence: Sequence::new(0),
            frame_samples: DEFAULT_AUDIO_FRAME_SAMPLES,
            samples: [0; MAX_SLOT_SAMPLES],
        }
    }
}

/// Bounded allocation-free jitter buffer for 48 kHz `PCM16` audio streams.
pub struct AudioJitterBuffer {
    output_channels: u8,
    target_prefill_frames: usize,
    active_stream_id: Option<StreamId>,
    primed: bool,
    playhead: Option<Sequence>,
    newest_sequence: Option<Sequence>,
    occupied_count: usize,
    consecutive_missing: u32,
    high_watermark_streak: u32,
    low_watermark_streak: u32,
    last_good_samples: [i16; MAX_SLOT_SAMPLES],
    last_good_frame_samples: u16,
    slots: [Slot; JITTER_SLOTS],
    stats: AudioBufferStats,
}

impl AudioJitterBuffer {
    /// Creates a bounded jitter buffer for `output_channels` (`1` = mono, `2` = stereo).
    pub fn new(output_channels: u8, target_prefill_frames: usize) -> Self {
        let output_channels = output_channels.clamp(1, 2);
        let target_prefill_frames = target_prefill_frames.clamp(1, JITTER_SLOTS / 2);
        Self {
            output_channels,
            target_prefill_frames,
            active_stream_id: None,
            primed: false,
            playhead: None,
            newest_sequence: None,
            occupied_count: 0,
            consecutive_missing: 0,
            high_watermark_streak: 0,
            low_watermark_streak: 0,
            last_good_samples: [0; MAX_SLOT_SAMPLES],
            last_good_frame_samples: DEFAULT_AUDIO_FRAME_SAMPLES,
            slots: [Slot::default(); JITTER_SLOTS],
            stats: AudioBufferStats::default(),
        }
    }

    /// Resets the buffer while retaining its channel and pre-roll configuration.
    pub fn reset(&mut self) {
        self.active_stream_id = None;
        self.primed = false;
        self.playhead = None;
        self.newest_sequence = None;
        self.occupied_count = 0;
        self.consecutive_missing = 0;
        self.high_watermark_streak = 0;
        self.low_watermark_streak = 0;
        self.last_good_samples.fill(0);
        self.last_good_frame_samples = DEFAULT_AUDIO_FRAME_SAMPLES;
        for slot in &mut self.slots {
            slot.occupied = false;
        }
        self.stats.queued_frames = 0;
    }

    /// Returns a snapshot of cumulative jitter buffer counters.
    pub const fn stats(&self) -> AudioBufferStats {
        self.stats
    }

    /// Inserts a validated [`AudioPacket`] into the bounded ring without allocating.
    pub fn push_packet(&mut self, packet: &AudioPacket<'_>) {
        self.push_raw(
            packet.stream_id,
            packet.sequence,
            packet.channels,
            packet.frame_samples,
            packet.payload,
        );
    }

    /// Inserts raw little-endian `S16LE` bytes for one frame into the bounded ring.
    pub fn push_raw(
        &mut self,
        stream_id: StreamId,
        sequence: Sequence,
        input_channels: u8,
        frame_samples: u16,
        pcm_le_bytes: &[u8],
    ) {
        if !matches!(input_channels, 1 | 2)
            || frame_samples == 0
            || frame_samples > MAX_AUDIO_FRAME_SAMPLES
        {
            return;
        }
        let expected_bytes =
            (frame_samples as usize) * (input_channels as usize) * core::mem::size_of::<i16>();
        if pcm_le_bytes.len() != expected_bytes {
            return;
        }

        if let Some(active) = self.active_stream_id {
            if stream_id != active {
                // Ignore late UDP stragglers from an older stream_id so they cannot
                // reset the jitter buffer twice.
                if stream_id.get() < active.get() {
                    self.stats.late_drops = self.stats.late_drops.saturating_add(1);
                    return;
                }
                self.reset();
                self.active_stream_id = Some(stream_id);
            }
        } else {
            self.active_stream_id = Some(stream_id);
        }

        if let Some(playhead) = self.playhead {
            if sequence != playhead && !sequence.is_newer_than(playhead) {
                self.stats.late_drops = self.stats.late_drops.saturating_add(1);
                return;
            }
            let distance = sequence.get().wrapping_sub(playhead.get()) as usize;
            if distance >= JITTER_SLOTS {
                if distance > JITTER_SLOTS {
                    // Large sequence jump: clear stale slots and re-anchor playhead
                    // directly on the new sequence instead of stalling through 15 empty slots.
                    for slot in &mut self.slots {
                        if slot.occupied {
                            slot.occupied = false;
                            self.occupied_count = self.occupied_count.saturating_sub(1);
                            self.stats.overrun_drops = self.stats.overrun_drops.saturating_add(1);
                        }
                    }
                    self.playhead = Some(sequence);
                    self.primed = false;
                    self.consecutive_missing = 0;
                    self.stats.queued_frames = 0;
                } else {
                    // Advance playhead by 1 so latency never exceeds JITTER_SLOTS (80 ms).
                    let advance = distance - (JITTER_SLOTS - 1);
                    self.advance_playhead_on_overrun(advance);
                }
            }
        } else {
            self.playhead = Some(sequence);
        }

        let slot_index = (sequence.get() as usize) % JITTER_SLOTS;
        if self.slots[slot_index].occupied {
            if self.slots[slot_index].sequence == sequence {
                self.stats.duplicate_drops = self.stats.duplicate_drops.saturating_add(1);
                return;
            }
            self.stats.overrun_drops = self.stats.overrun_drops.saturating_add(1);
        } else {
            self.occupied_count += 1;
        }

        let mut decoded = [0_i16; MAX_SLOT_SAMPLES];
        let in_samples = (frame_samples as usize) * (input_channels as usize);
        decode_pcm16_le(pcm_le_bytes, &mut decoded[..in_samples]);

        let slot = &mut self.slots[slot_index];
        slot.occupied = true;
        slot.sequence = sequence;
        slot.frame_samples = frame_samples;
        let out_total = (frame_samples as usize) * (self.output_channels as usize);
        match (input_channels, self.output_channels) {
            (1, 2) => {
                mono_to_stereo_pcm16(
                    &decoded[..frame_samples as usize],
                    &mut slot.samples[..out_total],
                );
            }
            (2, 1) => {
                stereo_to_mono_pcm16(&decoded[..in_samples], &mut slot.samples[..out_total]);
            }
            _ => {
                slot.samples[..out_total].copy_from_slice(&decoded[..out_total]);
            }
        }

        if self
            .newest_sequence
            .is_none_or(|newest| sequence.is_newer_than(newest))
        {
            self.newest_sequence = Some(sequence);
        }
        if !self.primed && self.occupied_count >= self.target_prefill_frames {
            self.primed = true;
        }
        self.stats.received_frames = self.stats.received_frames.saturating_add(1);
        self.stats.queued_frames = self.occupied_count as u16;
    }

    fn advance_playhead_on_overrun(&mut self, steps: usize) {
        let Some(mut cursor) = self.playhead else {
            return;
        };
        let capped_steps = steps.min(JITTER_SLOTS);
        if steps > JITTER_SLOTS {
            for slot in &mut self.slots {
                if slot.occupied {
                    slot.occupied = false;
                    self.occupied_count = self.occupied_count.saturating_sub(1);
                    self.stats.overrun_drops = self.stats.overrun_drops.saturating_add(1);
                }
            }
            cursor = Sequence::new(cursor.get().wrapping_add(steps as u32));
        } else {
            for _ in 0..capped_steps {
                let idx = (cursor.get() as usize) % JITTER_SLOTS;
                if self.slots[idx].occupied && self.slots[idx].sequence == cursor {
                    self.slots[idx].occupied = false;
                    self.occupied_count = self.occupied_count.saturating_sub(1);
                    self.stats.overrun_drops = self.stats.overrun_drops.saturating_add(1);
                }
                cursor = cursor.next();
            }
        }
        self.playhead = Some(cursor);
        self.stats.queued_frames = self.occupied_count as u16;
    }

    /// Pops one frame into `out_samples` (normally `240 * output_channels` samples)
    /// and returns the exact number of `i16` samples written.
    ///
    /// With clock drift compensation active, the returned sample count may be
    /// `(frame_samples - 1) * output_channels` or `(frame_samples + 1) * output_channels`
    /// if `out_samples` has room for the extra frame; otherwise it writes `out_samples.len()`.
    pub fn pop_frame_i16(&mut self, out_samples: &mut [i16]) -> usize {
        let ch = usize::from(self.output_channels);
        let default_total = (DEFAULT_AUDIO_FRAME_SAMPLES as usize) * ch;
        let requested_total = out_samples.len().min(default_total);
        if requested_total == 0 {
            return 0;
        }

        if !self.primed {
            out_samples[..requested_total].fill(0);
            return requested_total;
        }

        let Some(playhead) = self.playhead else {
            out_samples[..requested_total].fill(0);
            return requested_total;
        };

        let slot_index = (playhead.get() as usize) % JITTER_SLOTS;
        if self.slots[slot_index].occupied && self.slots[slot_index].sequence == playhead {
            let frame_samples = self.slots[slot_index].frame_samples;
            let frame_total = ((frame_samples as usize) * ch).min(out_samples.len());
            out_samples[..frame_total]
                .copy_from_slice(&self.slots[slot_index].samples[..frame_total]);

            self.last_good_samples[..frame_total]
                .copy_from_slice(&self.slots[slot_index].samples[..frame_total]);
            self.last_good_frame_samples = frame_samples;
            self.slots[slot_index].occupied = false;
            self.occupied_count = self.occupied_count.saturating_sub(1);
            self.playhead = Some(playhead.next());
            self.consecutive_missing = 0;
            self.stats.played_frames = self.stats.played_frames.saturating_add(1);
            self.stats.queued_frames = self.occupied_count as u16;

            return self.apply_drift_compensation(out_samples, frame_total);
        }

        // Expected sequence is not in its slot.
        self.consecutive_missing = self.consecutive_missing.saturating_add(1);
        let total = ((self.last_good_frame_samples as usize) * ch).min(requested_total);

        if self.occupied_count > 0 {
            // Later packets already arrived: this sequence was lost or delayed.
            // Advance playhead and conceal with decayed tail from last good frame.
            self.playhead = Some(playhead.next());
            self.write_concealment(&mut out_samples[..total]);
            self.stats.plc_frames = self.stats.plc_frames.saturating_add(1);
            return total;
        }

        // Buffer is completely empty after pre-roll: underrun.
        self.stats.underrun_frames = self.stats.underrun_frames.saturating_add(1);
        if self.consecutive_missing <= MAX_PLC_FRAMES {
            self.write_concealment(&mut out_samples[..total]);
            self.stats.plc_frames = self.stats.plc_frames.saturating_add(1);
        } else {
            out_samples[..total].fill(0);
            self.last_good_samples.fill(0);
            // Re-enter pre-roll so the next burst starts cleanly at 15 ms depth.
            self.primed = false;
            self.playhead = None;
        }
        total
    }

    /// Pops one fixed-size frame into `out_samples` (exact length `out_samples.len()`),
    /// resampling any ±1 sample drift adjustment linearly across the frame so fixed-size
    /// audio sinks (like `pa_simple_write`) always receive an exact 5 ms frame size.
    pub fn pop_exact_frame_i16(&mut self, out_samples: &mut [i16]) {
        let ch = usize::from(self.output_channels);
        let mut scratch = [0_i16; MAX_SLOT_SAMPLES + 4];
        let target_len = out_samples.len().min(MAX_SLOT_SAMPLES);
        let popped = self.pop_frame_i16(&mut scratch[..target_len + ch]);
        if popped == out_samples.len() {
            out_samples.copy_from_slice(&scratch[..popped]);
        } else if popped > out_samples.len() {
            // 1 extra sample was inserted; blend the last two frames into the final sample.
            let n = out_samples.len();
            out_samples.copy_from_slice(&scratch[..n]);
            if n >= ch {
                for c in 0..ch {
                    let a = i32::from(scratch[n - ch + c]);
                    let b = i32::from(scratch[n + c]);
                    out_samples[n - ch + c] = ((a + b) / 2) as i16;
                }
            }
        } else {
            // 1 sample was dropped; pad the final sample by repeating the last sample.
            out_samples[..popped].copy_from_slice(&scratch[..popped]);
            for idx in popped..out_samples.len() {
                out_samples[idx] = if popped >= ch {
                    scratch[popped - ch + (idx % ch)]
                } else {
                    0
                };
            }
        }
    }

    /// Pops one variable-length frame as little-endian `S16LE` bytes into `out_bytes`,
    /// returning the exact byte count written (preserving ±1 sample drift compensation).
    pub fn pop_frame_le_bytes(&mut self, out_bytes: &mut [u8]) -> usize {
        let max_samples = (out_bytes.len() / 2).min(MAX_SLOT_SAMPLES + 4);
        let mut samples = [0_i16; MAX_SLOT_SAMPLES + 4];
        let popped = self.pop_frame_i16(&mut samples[..max_samples]);
        encode_pcm16_le(&samples[..popped], out_bytes)
    }

    /// Pops one fixed-size frame as little-endian `S16LE` bytes into `out_bytes`.
    pub fn pop_exact_frame_le_bytes(&mut self, out_bytes: &mut [u8]) {
        let sample_count = (out_bytes.len() / 2).min(MAX_SLOT_SAMPLES);
        let mut samples = [0_i16; MAX_SLOT_SAMPLES];
        self.pop_exact_frame_i16(&mut samples[..sample_count]);
        encode_pcm16_le(&samples[..sample_count], out_bytes);
    }

    fn write_concealment(&self, out: &mut [i16]) {
        if self.consecutive_missing > MAX_PLC_FRAMES || out.is_empty() {
            out.fill(0);
            return;
        }
        // Frame 1 lost: ramp from 75% down to 35% of last good frame.
        // Frame 2 lost: ramp from 35% down to 0%.
        // Blend the first 8 frames from the last good frame's tail sample to prevent clicks.
        let (start_q15, end_q15): (i64, i64) = if self.consecutive_missing == 1 {
            (24_576, 11_468)
        } else {
            (11_468, 0)
        };
        let ch = usize::from(self.output_channels).max(1);
        let blend_frames = 8usize;
        let len = out.len() as i64;
        let tail_base = out.len().saturating_sub(ch);
        for (i, slot) in out.iter_mut().enumerate() {
            let t = i as i64;
            let gain_q15 = start_q15 + ((end_q15 - start_q15) * t) / len.max(1);
            let src = i64::from(self.last_good_samples[i]);
            let mut val = (src * gain_q15) >> 15;
            let frame_idx = i / ch;
            if self.consecutive_missing == 1 && frame_idx < blend_frames {
                let c = i % ch;
                let tail_sample = i64::from(self.last_good_samples[tail_base + c]);
                let w = (frame_idx + 1) as i64;
                let n = (blend_frames + 1) as i64;
                val = (tail_sample * (n - w) + val * w) / n;
            }
            *slot = val as i16;
        }
    }

    fn apply_drift_compensation(&mut self, out_samples: &mut [i16], frame_total: usize) -> usize {
        let ch = usize::from(self.output_channels);
        if self.occupied_count > HIGH_WATERMARK_FRAMES {
            self.high_watermark_streak = self.high_watermark_streak.saturating_add(1);
            self.low_watermark_streak = 0;
            if self.high_watermark_streak >= DRIFT_HOLD_FRAMES && frame_total > ch * 2 {
                self.high_watermark_streak = 0;
                // Blend the last two samples per channel into one and return frame_total - ch.
                for c in 0..ch {
                    let a = i32::from(out_samples[frame_total - 2 * ch + c]);
                    let b = i32::from(out_samples[frame_total - ch + c]);
                    out_samples[frame_total - 2 * ch + c] = ((a + b) / 2) as i16;
                }
                self.stats.drift_samples_dropped =
                    self.stats.drift_samples_dropped.saturating_add(1);
                return frame_total - ch;
            }
        } else if self.occupied_count <= LOW_WATERMARK_FRAMES {
            self.low_watermark_streak = self.low_watermark_streak.saturating_add(1);
            self.high_watermark_streak = 0;
            if self.low_watermark_streak >= DRIFT_HOLD_FRAMES
                && frame_total >= ch
                && frame_total + ch <= out_samples.len()
            {
                self.low_watermark_streak = 0;
                for c in 0..ch {
                    out_samples[frame_total + c] = out_samples[frame_total - ch + c];
                }
                self.stats.drift_samples_inserted =
                    self.stats.drift_samples_inserted.saturating_add(1);
                return frame_total + ch;
            }
        } else {
            self.high_watermark_streak = 0;
            self.low_watermark_streak = 0;
        }
        frame_total
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::encode_pcm16_le;

    fn sid() -> StreamId {
        StreamId::new(1).unwrap()
    }

    fn make_mono_frame(value: i16) -> [u8; 480] {
        let samples = [value; 240];
        let mut bytes = [0_u8; 480];
        encode_pcm16_le(&samples, &mut bytes);
        bytes
    }

    #[test]
    fn jitter_buffer_waits_for_preroll_and_plays_in_sequence_order() {
        let mut jb = AudioJitterBuffer::new(1, 3);
        let mut out = [0_i16; 240];

        // Push 2 frames (< 3 pre-roll): pop outputs silence without counting an underrun.
        jb.push_raw(sid(), Sequence::new(10), 1, 240, &make_mono_frame(1_000));
        jb.push_raw(sid(), Sequence::new(11), 1, 240, &make_mono_frame(2_000));
        assert_eq!(jb.pop_frame_i16(&mut out), 240);
        assert_eq!(out[0], 0);
        assert_eq!(jb.stats().underrun_frames, 0);

        // Push 3rd frame: buffer primes and pops frames 10, 11, 12 in order.
        jb.push_raw(sid(), Sequence::new(12), 1, 240, &make_mono_frame(3_000));
        assert_eq!(jb.pop_frame_i16(&mut out), 240);
        assert_eq!(out[0], 1_000);
        assert_eq!(jb.pop_frame_i16(&mut out), 240);
        assert_eq!(out[0], 2_000);
        assert_eq!(jb.pop_frame_i16(&mut out), 240);
        assert_eq!(out[0], 3_000);
        assert_eq!(jb.stats().played_frames, 3);
    }

    #[test]
    fn jitter_buffer_conceals_single_packet_loss_and_rejects_late_arrival() {
        let mut jb = AudioJitterBuffer::new(1, 3);
        let mut out = [0_i16; 240];

        // Sequence 0, 1, 3 arrive (2 is lost).
        jb.push_raw(sid(), Sequence::new(0), 1, 240, &make_mono_frame(4_000));
        jb.push_raw(sid(), Sequence::new(1), 1, 240, &make_mono_frame(8_000));
        jb.push_raw(sid(), Sequence::new(3), 1, 240, &make_mono_frame(12_000));

        jb.pop_frame_i16(&mut out);
        assert_eq!(out[0], 4_000);
        jb.pop_frame_i16(&mut out);
        assert_eq!(out[0], 8_000);

        // Pop for missing sequence 2 runs PLC attenuated from frame 1 (8000).
        jb.pop_frame_i16(&mut out);
        assert!(out[0] > 0 && out[0] < 8_000);
        assert!(out[239] > 0 && out[239] < out[0]);
        assert_eq!(jb.stats().plc_frames, 1);

        // Next pop plays sequence 3 cleanly!
        jb.pop_frame_i16(&mut out);
        assert_eq!(out[0], 12_000);

        // Late arrival of sequence 2 is dropped and counted.
        jb.push_raw(sid(), Sequence::new(2), 1, 240, &make_mono_frame(6_000));
        assert_eq!(jb.stats().late_drops, 1);
    }

    #[test]
    fn jitter_buffer_bounds_overrun_to_16_slots_and_compensates_clock_drift() {
        let mut jb = AudioJitterBuffer::new(1, 3);
        for seq in 0..20 {
            jb.push_raw(
                sid(),
                Sequence::new(seq),
                1,
                240,
                &make_mono_frame((seq as i16 + 1) * 100),
            );
        }
        assert_eq!(jb.stats().overrun_drops, 4);
        assert_eq!(jb.stats().queued_frames, 16);

        // Pop 10 frames while keeping occupancy > HIGH_WATERMARK_FRAMES (6).
        let mut out = [0_i16; 242];
        let mut last_len = 240;
        for i in 0..10 {
            last_len = jb.pop_frame_i16(&mut out[..240]);
            // Push one new frame to keep occupancy high.
            jb.push_raw(
                sid(),
                Sequence::new(20 + i),
                1,
                240,
                &make_mono_frame(1_000),
            );
        }
        assert_eq!(last_len, 239);
        assert_eq!(jb.stats().drift_samples_dropped, 1);
    }
}
