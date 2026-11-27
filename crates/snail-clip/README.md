# snail-clip

Streamers clips (RFC-0010, plan STR-3). The server keeps the replay buffer in RAM and writes clip
files with its own muxer. No dependencies; safe Rust only.

- **`ClipRing`:** whole keyframe intervals of encoded video (Annex-B, PTS on the PC clock) plus up
  to two PCM16 audio tracks (game stereo, microphone mono).
  - Bounded by a time window (10 s – 5 min) and a byte budget (`RingLimits::for_window`: window
    plus 1 s, bitrate × 1.25, plus audio). The newest interval always stays.
  - A step back in time or a gap of more than 5 s restarts the ring.
  - `snapshot(window)` clones `Arc`s only. It starts at the keyframe at or before the window
    start, measured from the end of the newest frame.
- **`write_clip`:** ISO-BMFF / QuickTime writer.
  - Writes `avc1`/`avcC` or `hvc1`/`hvcC`, built from the first keyframe's parameter sets.
  - Samples are length-prefixed, with AUD/SPS/PPS/VPS removed. Audio is `sowt` PCM in `.mov`.
  - Media data is interleaved per second, `moov` goes last and offsets are 64-bit.
  - The file is written to `<path>.part` and renamed when complete.
- **`assemble_audio`:** places timestamped chunks on the clip timeline. Gaps become silence,
  audio before the clip is trimmed and stamp jitter under 20 ms is absorbed without clicks.
- **`remux_to_mp4`:** optional `ffmpeg` run (as a program, never linked): video copied, audio to
  AAC 192 kb/s, `+faststart`, with a timeout.

`tests/ffmpeg_roundtrip.rs` encodes real libx264/libx265 streams with ffmpeg and checks the
written `.mov` (both audio tracks), the remuxed `.mp4` and a video-only `.mp4` with ffprobe, plus
a full decode with no errors. It is skipped when the tools are missing.
