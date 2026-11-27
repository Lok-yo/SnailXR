//! Allocation-free PCM16 (`S16LE`) gain scaling, soft-knee saturation, channel
//! conversion, level metering, and test tone generation.

#![forbid(unsafe_code)]

use std::f32::consts::TAU;

use snail_protocol::{DEFAULT_AUDIO_FRAME_SAMPLES, DEFAULT_AUDIO_SAMPLE_RATE_HZ};

/// Stereo channel count for PC → Quest downlink audio.
pub const DOWNLINK_CHANNELS: u8 = 2;

/// Total `i16` samples in one 5 ms stereo downlink frame (`240 * 2 = 480`).
pub const DOWNLINK_FRAME_SAMPLES_TOTAL: usize =
    (DEFAULT_AUDIO_FRAME_SAMPLES as usize) * (DOWNLINK_CHANNELS as usize);

/// Total bytes in one 5 ms stereo downlink frame (`240 * 2 * 2 = 960`).
pub const DOWNLINK_FRAME_BYTES: usize = DOWNLINK_FRAME_SAMPLES_TOTAL * 2;

/// Mono channel count for Quest → PC microphone uplink audio.
pub const UPLINK_MIC_CHANNELS: u8 = 1;

/// Total `i16` samples in one 5 ms mono uplink frame (`240 * 1 = 240`).
pub const UPLINK_MIC_FRAME_SAMPLES_TOTAL: usize =
    (DEFAULT_AUDIO_FRAME_SAMPLES as usize) * (UPLINK_MIC_CHANNELS as usize);

/// Total bytes in one 5 ms mono uplink frame (`240 * 1 * 2 = 480`).
pub const UPLINK_MIC_FRAME_BYTES: usize = UPLINK_MIC_FRAME_SAMPLES_TOTAL * 2;

const SOFT_KNEE_THRESHOLD: i32 = 28_672; // 87.5% of i16::MAX (32767)
const MAX_I16: i32 = 32_767;
const MIN_I16: i32 = -32_768;

/// Applies a percentage volume or microphone gain (`0..=200%`) to one `i16` sample
/// using Q15 fixed-point scaling. Applies soft-knee saturation only when boosting
/// (`percent > 100`) so attenuation (`1..=99%`) remains strictly linear without distortion.
#[inline]
pub const fn scale_sample_q15(sample: i16, percent: u32) -> i16 {
    if percent == 0 {
        return 0;
    }
    if percent == 100 {
        return sample;
    }
    let clamped_pct = if percent > 400 { 400 } else { percent };
    let gain_q15 = ((clamped_pct as i64) * 32_768) / 100;
    let scaled = ((sample as i64) * gain_q15) >> 15;
    if clamped_pct < 100 {
        if scaled > MAX_I16 as i64 {
            i16::MAX
        } else if scaled < MIN_I16 as i64 {
            i16::MIN
        } else {
            scaled as i16
        }
    } else {
        let clamped = if scaled > i32::MAX as i64 {
            i32::MAX
        } else if scaled < i32::MIN as i64 {
            i32::MIN
        } else {
            scaled as i32
        };
        soft_clip_i16(clamped)
    }
}

#[inline]
const fn soft_clip_i16(x: i32) -> i16 {
    if x > SOFT_KNEE_THRESHOLD {
        let excess = x - SOFT_KNEE_THRESHOLD;
        let headroom = MAX_I16 - SOFT_KNEE_THRESHOLD; // 4095
        let compressed = (excess * headroom) / (excess + headroom);
        (SOFT_KNEE_THRESHOLD + compressed) as i16
    } else if x < -SOFT_KNEE_THRESHOLD {
        let excess = -x - SOFT_KNEE_THRESHOLD;
        let headroom = -MIN_I16 - SOFT_KNEE_THRESHOLD; // 4096
        let compressed = (excess * headroom) / (excess + headroom);
        (-SOFT_KNEE_THRESHOLD - compressed) as i16
    } else {
        x as i16
    }
}

/// Applies percentage volume/gain (`0..=200%`) to a slice of `i16` samples in place.
pub fn apply_gain_pcm16_in_place(samples: &mut [i16], percent: u32) {
    if percent == 100 {
        return;
    }
    if percent == 0 {
        samples.fill(0);
        return;
    }
    for sample in samples {
        *sample = scale_sample_q15(*sample, percent);
    }
}

/// Applies percentage volume/gain (`0..=200%`) directly to a little-endian `S16LE` byte slice.
pub fn apply_gain_le_bytes_in_place(pcm_le_bytes: &mut [u8], percent: u32) {
    if percent == 100 {
        return;
    }
    if percent == 0 {
        pcm_le_bytes.fill(0);
        return;
    }
    for chunk in pcm_le_bytes.as_chunks_mut::<2>().0 {
        let sample = i16::from_le_bytes(*chunk);
        *chunk = scale_sample_q15(sample, percent).to_le_bytes();
    }
}

/// Decodes little-endian `S16LE` bytes into `out` and returns the number of decoded `i16` samples.
pub fn decode_pcm16_le(bytes: &[u8], out: &mut [i16]) -> usize {
    let count = (bytes.len() / 2).min(out.len());
    for (idx, slot) in out.iter_mut().take(count).enumerate() {
        let b0 = bytes[idx * 2];
        let b1 = bytes[idx * 2 + 1];
        *slot = i16::from_le_bytes([b0, b1]);
    }
    count
}

/// Encodes `i16` samples into little-endian `S16LE` bytes in `out` and returns the number of written bytes.
pub fn encode_pcm16_le(samples: &[i16], out: &mut [u8]) -> usize {
    let count = samples.len().min(out.len() / 2);
    for (idx, &sample) in samples.iter().take(count).enumerate() {
        let le = sample.to_le_bytes();
        out[idx * 2] = le[0];
        out[idx * 2 + 1] = le[1];
    }
    count * 2
}

/// Duplicates mono `i16` samples into interleaved stereo `(L, R)` samples.
/// Returns the total number of stereo `i16` samples written (`2 * mono_count`).
pub fn mono_to_stereo_pcm16(mono: &[i16], stereo_out: &mut [i16]) -> usize {
    let frames = mono.len().min(stereo_out.len() / 2);
    for (i, &sample) in mono.iter().take(frames).enumerate() {
        stereo_out[i * 2] = sample;
        stereo_out[i * 2 + 1] = sample;
    }
    frames * 2
}

/// Downmixes interleaved stereo `(L, R)` samples into mono `i16` samples.
/// Returns the number of mono `i16` samples written.
pub fn stereo_to_mono_pcm16(stereo: &[i16], mono_out: &mut [i16]) -> usize {
    let frames = (stereo.len() / 2).min(mono_out.len());
    for (i, slot) in mono_out.iter_mut().take(frames).enumerate() {
        let left = i32::from(stereo[i * 2]);
        let right = i32::from(stereo[i * 2 + 1]);
        *slot = ((left + right) / 2) as i16;
    }
    frames
}

/// Returns `(peak_dbfs, rms_dbfs)` for a slice of `i16` PCM samples.
/// Silence returns `(-96.0, -96.0)`.
pub fn peak_and_rms_dbfs(samples: &[i16]) -> (f32, f32) {
    if samples.is_empty() {
        return (-96.0, -96.0);
    }
    let mut peak: i32 = 0;
    let mut sum_sq: f64 = 0.0;
    for &sample in samples {
        let abs = i32::from(sample).abs();
        if abs > peak {
            peak = abs;
        }
        let s = f64::from(sample);
        sum_sq += s * s;
    }
    let peak_norm = f64::from(peak) / 32_768.0;
    let rms_norm = (sum_sq / (samples.len() as f64)).sqrt() / 32_768.0;
    let peak_db = if peak_norm <= 1e-5 {
        -96.0
    } else {
        (20.0 * peak_norm.log10()) as f32
    };
    let rms_db = if rms_norm <= 1e-5 {
        -96.0
    } else {
        (20.0 * rms_norm.log10()) as f32
    };
    (peak_db.max(-96.0), rms_db.max(-96.0))
}

/// Deterministic sine-wave PCM16 generator for `snail-server audio-check` and tests.
#[derive(Clone, Copy, Debug)]
pub struct SineGenerator {
    phase: f32,
    phase_inc: f32,
    amplitude: f32,
}

impl SineGenerator {
    /// Creates a sine-wave generator at `frequency_hz` and normalized `amplitude` (`0.0..=1.0`).
    pub fn new(frequency_hz: f32, amplitude: f32) -> Self {
        let rate = f32::from(DEFAULT_AUDIO_SAMPLE_RATE_HZ);
        Self {
            phase: 0.0,
            phase_inc: (TAU * frequency_hz) / rate,
            amplitude: amplitude.clamp(0.0, 1.0),
        }
    }

    /// Fills `out` with interleaved PCM16 samples for `channels` (`1` or `2`).
    pub fn fill_i16(&mut self, out: &mut [i16], channels: u8) {
        let ch = usize::from(channels.max(1));
        for frame in out.chunks_exact_mut(ch) {
            let value = (self.phase.sin() * self.amplitude * 32_767.0).round() as i16;
            for slot in frame {
                *slot = value;
            }
            self.phase += self.phase_inc;
            if self.phase >= TAU {
                self.phase -= TAU;
            }
        }
    }

    /// Fills `out` with little-endian `S16LE` bytes for `channels` (`1` or `2`).
    pub fn fill_le_bytes(&mut self, out: &mut [u8], channels: u8) {
        let ch = usize::from(channels.max(1));
        let frame_bytes = ch * 2;
        for frame in out.chunks_exact_mut(frame_bytes) {
            let value = (self.phase.sin() * self.amplitude * 32_767.0).round() as i16;
            let le = value.to_le_bytes();
            for slot in frame.as_chunks_mut::<2>().0 {
                *slot = le;
            }
            self.phase += self.phase_inc;
            if self.phase >= TAU {
                self.phase -= TAU;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_scaling_handles_mute_unity_and_soft_knee_boost() {
        let mut samples = [-30_000_i16, -10_000, 0, 10_000, 30_000];
        let original = samples;
        apply_gain_pcm16_in_place(&mut samples, 100);
        assert_eq!(samples, original);

        let mut boosted = original;
        apply_gain_pcm16_in_place(&mut boosted, 150);
        assert_eq!(boosted[3], 15_000);
        // 30_000 * 1.5 = 45_000 -> soft-clipped below i16::MAX without wrapping.
        assert!(boosted[4] > 30_000);
        assert!(boosted[0] < -30_000);

        apply_gain_pcm16_in_place(&mut boosted, 0);
        assert_eq!(boosted, [0; 5]);

        // Attenuation below 100% stays strictly linear (no soft-clip compression at 95%).
        let atten = scale_sample_q15(32_767, 95);
        assert!(atten > 31_000, "attenuation should stay linear, got {atten}");
        // Huge percent saturates safely without integer wraparound.
        assert!(scale_sample_q15(32_767, u32::MAX) > 30_000);
        assert!(scale_sample_q15(-32_768, u32::MAX) < -30_000);
    }

    #[test]
    fn byte_round_trip_and_channel_conversions_are_exact() {
        let mono = [100_i16, -200, 300, -400];
        let mut stereo = [0_i16; 8];
        assert_eq!(mono_to_stereo_pcm16(&mono, &mut stereo), 8);
        assert_eq!(stereo, [100, 100, -200, -200, 300, 300, -400, -400]);

        let mut bytes = [0_u8; 16];
        assert_eq!(encode_pcm16_le(&stereo, &mut bytes), 16);
        apply_gain_le_bytes_in_place(&mut bytes, 50);

        let mut decoded = [0_i16; 8];
        assert_eq!(decode_pcm16_le(&bytes, &mut decoded), 8);
        assert_eq!(decoded, [50, 50, -100, -100, 150, 150, -200, -200]);

        let mut back_to_mono = [0_i16; 4];
        assert_eq!(stereo_to_mono_pcm16(&decoded, &mut back_to_mono), 4);
        assert_eq!(back_to_mono, [50, -100, 150, -200]);
    }

    #[test]
    fn sine_generator_produces_expected_peak_and_rms() {
        let mut gen = SineGenerator::new(440.0, 0.5);
        let mut samples = [0_i16; 4_800];
        gen.fill_i16(&mut samples, 2);
        let (peak_db, rms_db) = peak_and_rms_dbfs(&samples);
        assert!(
            (peak_db - (-6.02)).abs() < 0.25,
            "unexpected peak_db: {peak_db}"
        );
        assert!(
            (rms_db - (-9.03)).abs() < 0.25,
            "unexpected rms_db: {rms_db}"
        );
    }
}
