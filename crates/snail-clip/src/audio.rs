//! Lays timestamped PCM chunks on the clip's timeline: silence fills gaps,
//! overlaps are trimmed and small clock jitter is absorbed without clicks.

use crate::ring::{AudioChunk, AudioFormat};

/// Chunks closer than this to where the timeline already is are appended
/// back to back (capture timestamps jitter by a few milliseconds).
const JITTER_NS: u64 = 20_000_000;

/// Interleaved PCM covering exactly `start_ns..end_ns`.
pub fn assemble(
    chunks: &[AudioChunk],
    format: AudioFormat,
    start_ns: u64,
    end_ns: u64,
) -> Vec<i16> {
    let channels = usize::from(format.channels.max(1));
    let rate = u128::from(format.sample_rate.max(1));
    let total_frames_u128 = u128::from(end_ns.saturating_sub(start_ns)) * rate / 1_000_000_000;
    let max_frames = usize::MAX / channels;
    let total_frames = usize::try_from(total_frames_u128).unwrap_or(max_frames).min(max_frames);
    let total_samples = total_frames.saturating_mul(channels);
    let mut out: Vec<i16> = Vec::with_capacity(total_samples);
    let jitter_frames = u128::from(JITTER_NS) * rate / 1_000_000_000;
    let mut prev_pts_ns: Option<u64> = None;
    for chunk in chunks {
        let frames = chunk.pcm.len() / channels;
        if frames == 0 {
            continue;
        }
        let remaining = total_frames.saturating_sub(out.len() / channels);
        if remaining == 0 {
            break;
        }
        // Where the chunk belongs on the timeline, in frames (may be negative).
        let offset =
            (i128::from(chunk.pts_ns) - i128::from(start_ns)) * (rate as i128) / 1_000_000_000;
        let cursor = (out.len() / channels) as i128;
        let mut skip = 0_usize;
        let non_advancing = prev_pts_ns.is_some_and(|prev| chunk.pts_ns <= prev);
        // The first chunk is placed exactly; later ones only when off by more
        // than the jitter (or if the packet timestamp did not advance).
        if cursor == 0 || non_advancing || (offset - cursor).unsigned_abs() > jitter_frames {
            if offset > cursor {
                // Gap: fill with silence (clamped to remaining clip frames).
                let gap = usize::try_from(offset - cursor)
                    .unwrap_or(remaining)
                    .min(remaining);
                out.resize(out.len() + gap * channels, 0);
            } else {
                // Overlap (or before the clip start): drop what is already there.
                skip = usize::try_from((cursor - offset).min(frames as i128)).unwrap_or(frames);
            }
        }
        prev_pts_ns = Some(chunk.pts_ns);
        let remaining = total_frames.saturating_sub(out.len() / channels);
        if remaining == 0 {
            break;
        }
        let take = frames.saturating_sub(skip).min(remaining);
        if take > 0 {
            out.extend_from_slice(&chunk.pcm[skip * channels..(skip + take) * channels]);
        }
        if out.len() >= total_samples {
            break;
        }
    }
    out.resize(total_samples, 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const MS: u64 = 1_000_000;

    fn chunk(pts_ms: u64, frames: usize, value: i16) -> AudioChunk {
        AudioChunk {
            pts_ns: pts_ms * MS,
            pcm: Arc::from(vec![value; frames * 2]),
        }
    }

    #[test]
    fn contiguous_chunks_with_jitter_are_back_to_back() {
        // 10 ms chunks (480 frames) whose stamps wobble by ±3 ms.
        let chunks: Vec<_> = (0..10)
            .map(|i| {
                chunk(
                    1_000 + i * 10 + if i % 2 == 0 { 3 } else { 0 },
                    480,
                    i as i16 + 1,
                )
            })
            .collect();
        let pcm = assemble(&chunks, AudioFormat::STEREO_48K, 1_000 * MS, 1_100 * MS);
        assert_eq!(pcm.len(), 4_800 * 2);
        // The first chunk (stamped 1003 ms) is placed exactly; the rest follow
        // back to back despite the wobble.
        assert_eq!(pcm[0], 0);
        for i in 0..9 {
            assert_eq!(pcm[(144 + i * 480) * 2], i as i16 + 1);
        }
    }

    #[test]
    fn gaps_become_silence_and_early_audio_is_trimmed() {
        let chunks = [chunk(990, 960, 5), chunk(1_100, 480, 7)];
        let pcm = assemble(&chunks, AudioFormat::STEREO_48K, 1_000 * MS, 1_200 * MS);
        assert_eq!(pcm.len(), 9_600 * 2);
        // 990..1010 ms: the first 10 ms are before the clip and dropped.
        assert_eq!(pcm[0], 5);
        assert_eq!(pcm[479 * 2], 5);
        assert_eq!(pcm[480 * 2], 0); // silence from 1010 ms
        assert_eq!(pcm[4_800 * 2], 7); // 1100 ms
        assert_eq!(pcm[5_280 * 2], 0); // after the last chunk
    }

    #[test]
    fn mono_track() {
        let chunks = [AudioChunk {
            pts_ns: 0,
            pcm: Arc::from(vec![3_i16; 48]),
        }];
        let pcm = assemble(&chunks, AudioFormat::MONO_48K, 0, 2 * MS);
        let mut expected = vec![3_i16; 48];
        expected.extend_from_slice(&[0; 48]);
        assert_eq!(pcm, expected);
    }
}
