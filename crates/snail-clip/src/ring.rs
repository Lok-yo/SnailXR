//! The replay buffer: whole keyframe intervals of video plus the audio of
//! the same time span, bounded by a time window and a byte budget.

use std::collections::VecDeque;
use std::sync::Arc;

/// One encoded video access unit (Annex-B, as the encoder produced it).
#[derive(Clone, Debug, PartialEq)]
pub struct VideoSample {
    /// Presentation time on the PC monotonic clock, in nanoseconds.
    pub pts_ns: u64,
    /// Random access point: a new keyframe interval starts here.
    pub keyframe: bool,
    /// Annex-B bytes.
    pub data: Arc<[u8]>,
}

/// Format of one audio track.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioFormat {
    /// Samples per second (per channel).
    pub sample_rate: u32,
    /// Interleaved channels (1 or 2).
    pub channels: u16,
}

impl AudioFormat {
    /// 48 kHz stereo, the game audio of `snailXR (Audio)`.
    pub const STEREO_48K: Self = Self {
        sample_rate: 48_000,
        channels: 2,
    };
    /// 48 kHz mono, the headset microphone.
    pub const MONO_48K: Self = Self {
        sample_rate: 48_000,
        channels: 1,
    };

    /// Duration of `samples` interleaved values, in nanoseconds.
    pub fn duration_ns(self, samples: usize) -> u64 {
        let frames = u128::from(samples as u64 / u64::from(self.channels.max(1)));
        let ns = frames * 1_000_000_000 / u128::from(self.sample_rate.max(1));
        u64::try_from(ns).unwrap_or(u64::MAX)
    }
}

/// A block of interleaved PCM16 audio.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioChunk {
    /// Capture time of the first frame on the PC monotonic clock, in ns.
    pub pts_ns: u64,
    /// Interleaved samples.
    pub pcm: Arc<[i16]>,
}

/// Audio tracks a ring can hold: the game and the microphone.
pub const AUDIO_TRACKS: usize = 2;

/// Limits of a [`ClipRing`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RingLimits {
    /// Longest clip the ring must be able to give, in nanoseconds.
    pub window_ns: u64,
    /// Most bytes the ring may hold (video and audio). The newest keyframe
    /// interval is always kept, even above this budget.
    pub max_bytes: usize,
}

impl RingLimits {
    /// Budget for `window_s` seconds at `video_kbps` plus `audio` tracks, with
    /// 25 % headroom for bitrate overshoot and one extra second for the
    /// keyframe interval that straddles the window start.
    pub fn for_window(window_s: u32, video_kbps: u32, audio: &[AudioFormat]) -> Self {
        let seconds = u128::from(window_s) + 1;
        let video = seconds * u128::from(video_kbps) * 1_000 / 8 * 5 / 4;
        let audio: u128 = audio
            .iter()
            .map(|f| seconds * u128::from(f.sample_rate) * u128::from(f.channels) * 2)
            .sum();
        Self {
            window_ns: u64::from(window_s).saturating_mul(1_000_000_000),
            max_bytes: usize::try_from(video.saturating_add(audio)).unwrap_or(usize::MAX),
        }
    }
}

#[derive(Debug)]
struct Gop {
    start_ns: u64,
    samples: Vec<VideoSample>,
    bytes: usize,
}

/// What a [`ClipRing::snapshot`] copies out: cheap `Arc` clones.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClipSnapshot {
    /// Video, starting with a keyframe.
    pub video: Vec<VideoSample>,
    /// Audio chunks per track overlapping the video span.
    pub audio: [Vec<AudioChunk>; AUDIO_TRACKS],
    /// Formats of the audio tracks (`None` = no track).
    pub audio_formats: [Option<AudioFormat>; AUDIO_TRACKS],
    /// Start of the clip (first video sample), in ns.
    pub start_ns: u64,
    /// End of the clip (after the last video sample), in ns.
    pub end_ns: u64,
}

impl ClipSnapshot {
    /// Clip length in milliseconds.
    pub fn duration_ms(&self) -> u64 {
        self.end_ns.saturating_sub(self.start_ns) / 1_000_000
    }
}

/// Replay buffer of whole keyframe intervals.
#[derive(Debug)]
pub struct ClipRing {
    limits: RingLimits,
    gops: VecDeque<Gop>,
    audio: [VecDeque<AudioChunk>; AUDIO_TRACKS],
    audio_formats: [Option<AudioFormat>; AUDIO_TRACKS],
    video_bytes: usize,
    audio_bytes: usize,
    last_pts_ns: Option<u64>,
    frame_ns: u64,
}

/// Default frame length assumed before two samples are known (60 fps).
const DEFAULT_FRAME_NS: u64 = 16_666_667;

/// A time jump this large (or any step back) restarts the ring.
const MAX_GAP_NS: u64 = 5_000_000_000;

impl ClipRing {
    /// An empty ring.
    pub fn new(limits: RingLimits) -> Self {
        Self {
            limits,
            gops: VecDeque::new(),
            audio: Default::default(),
            audio_formats: [None; AUDIO_TRACKS],
            video_bytes: 0,
            audio_bytes: 0,
            last_pts_ns: None,
            frame_ns: DEFAULT_FRAME_NS,
        }
    }

    /// Current limits.
    pub fn limits(&self) -> RingLimits {
        self.limits
    }

    /// Changes the limits; a smaller window or budget evicts right away.
    pub fn set_limits(&mut self, limits: RingLimits) {
        self.limits = limits;
        self.evict();
    }

    /// Declares (or removes) audio track `track`. Removing drops its audio.
    pub fn set_audio_format(&mut self, track: usize, format: Option<AudioFormat>) {
        if track >= AUDIO_TRACKS || self.audio_formats[track] == format {
            return;
        }
        self.audio_formats[track] = format;
        let removed: usize = self.audio[track].drain(..).map(|c| c.pcm.len() * 2).sum();
        self.audio_bytes -= removed;
    }

    /// Drops everything (clips turned off, codec or size change).
    pub fn clear(&mut self) {
        self.gops.clear();
        for track in &mut self.audio {
            track.clear();
        }
        self.video_bytes = 0;
        self.audio_bytes = 0;
        self.last_pts_ns = None;
        self.frame_ns = DEFAULT_FRAME_NS;
    }

    /// Bytes held (video and audio).
    pub fn bytes(&self) -> usize {
        self.video_bytes + self.audio_bytes
    }

    /// Video time held, in nanoseconds.
    pub fn buffered_ns(&self) -> u64 {
        match (self.gops.front(), self.last_pts_ns) {
            (Some(first), Some(last)) => last
                .saturating_sub(first.start_ns)
                .saturating_add(self.frame_ns),
            _ => 0,
        }
    }

    /// Adds one encoded access unit. Samples before the first keyframe are
    /// dropped; a step back in time or a gap over 5 s restarts the ring.
    /// Duplicate timestamps (`pts_ns == last`) are ignored.
    /// Returns whether the sample was kept.
    pub fn push_video(&mut self, sample: VideoSample) -> bool {
        if let Some(last) = self.last_pts_ns {
            if sample.pts_ns == last {
                return false;
            }
            if sample.pts_ns < last || sample.pts_ns - last > MAX_GAP_NS {
                self.clear();
            } else {
                // Smoothed frame length, used for the clip's last frame.
                let step = (sample.pts_ns - last).min(250_000_000);
                self.frame_ns = (self.frame_ns * 7 + step) / 8;
            }
        }
        if sample.keyframe {
            self.gops.push_back(Gop {
                start_ns: sample.pts_ns,
                samples: Vec::new(),
                bytes: 0,
            });
        }
        let Some(gop) = self.gops.back_mut() else {
            return false;
        };
        let len = sample.data.len();
        self.last_pts_ns = Some(sample.pts_ns);
        gop.samples.push(sample);
        gop.bytes += len;
        self.video_bytes += len;
        self.evict();
        true
    }

    /// Adds audio to `track` (ignored without a declared format or empty PCM;
    /// up to one window of audio is buffered if video has not started yet).
    pub fn push_audio(&mut self, track: usize, chunk: AudioChunk) {
        if track >= AUDIO_TRACKS || self.audio_formats[track].is_none() || chunk.pcm.is_empty() {
            return;
        }
        self.audio_bytes += chunk.pcm.len() * 2;
        self.audio[track].push_back(chunk);
        self.evict();
    }

    fn evict_audio(&mut self) {
        let first_gop = self.gops.front().map(|g| g.start_ns);
        for (track, chunks) in self.audio.iter_mut().enumerate() {
            let format = self.audio_formats[track].unwrap_or(AudioFormat::STEREO_48K);
            let newest_audio = chunks
                .back()
                .map_or(0, |b| b.pts_ns.saturating_sub(self.limits.window_ns));
            // Never let stalled video pin audio beyond one window of the
            // audio track itself.
            let keep_from = first_gop.map_or(newest_audio, |g| g.max(newest_audio));
            while let Some(front) = chunks.front() {
                let end = front
                    .pts_ns
                    .saturating_add(format.duration_ns(front.pcm.len()));
                if end >= keep_from {
                    break;
                }
                self.audio_bytes -= front.pcm.len() * 2;
                chunks.pop_front();
            }
        }
    }

    fn evict(&mut self) {
        if let Some(newest) = self.last_pts_ns {
            let window_start = self.window_start(newest, self.limits.window_ns);
            // Keep the interval that contains the window start.
            while self.gops.len() > 1 && self.gops[1].start_ns <= window_start {
                self.pop_gop();
            }
        }
        self.evict_audio();
        while self.gops.len() > 1 && self.bytes() > self.limits.max_bytes {
            self.pop_gop();
            self.evict_audio();
        }
        // If only <= 1 GOP remains and audio still pushes total bytes over budget,
        // drop the oldest audio chunks until back within max_bytes.
        while self.bytes() > self.limits.max_bytes {
            let oldest_track = self
                .audio
                .iter()
                .enumerate()
                .filter_map(|(t, q)| q.front().map(|c| (t, c.pts_ns)))
                .min_by_key(|&(_, pts)| pts)
                .map(|(t, _)| t);
            let Some(t) = oldest_track else {
                break;
            };
            if let Some(front) = self.audio[t].pop_front() {
                self.audio_bytes -= front.pcm.len() * 2;
            }
        }
    }

    /// Start of a window of `window_ns` ending where the newest frame ends,
    /// with half a frame of slack for timestamp rounding.
    fn window_start(&self, newest: u64, window_ns: u64) -> u64 {
        newest
            .saturating_add(self.frame_ns)
            .saturating_add(self.frame_ns / 2)
            .saturating_sub(window_ns)
    }

    fn pop_gop(&mut self) {
        if let Some(gop) = self.gops.pop_front() {
            self.video_bytes -= gop.bytes;
        }
    }

    /// Copies out the last `window_ns` (rounded back to the keyframe at or
    /// before the window start). `None` while no keyframe is held.
    pub fn snapshot(&self, window_ns: u64) -> Option<ClipSnapshot> {
        let newest = self.last_pts_ns?;
        let window_start = self.window_start(newest, window_ns);
        let first = self
            .gops
            .iter()
            .rposition(|g| g.start_ns <= window_start)
            .unwrap_or(0);
        let video: Vec<VideoSample> = self
            .gops
            .iter()
            .skip(first)
            .flat_map(|g| g.samples.iter().cloned())
            .collect();
        let start_ns = video.first()?.pts_ns;
        let end_ns = newest.saturating_add(self.frame_ns);
        let mut audio: [Vec<AudioChunk>; AUDIO_TRACKS] = Default::default();
        for (track, chunks) in self.audio.iter().enumerate() {
            let Some(format) = self.audio_formats[track] else {
                continue;
            };
            audio[track] = chunks
                .iter()
                .filter(|c| {
                    c.pts_ns < end_ns
                        && c.pts_ns
                            .saturating_add(format.duration_ns(c.pcm.len()))
                            > start_ns
                })
                .cloned()
                .collect();
        }
        Some(ClipSnapshot {
            video,
            audio,
            audio_formats: self.audio_formats,
            start_ns,
            end_ns,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: u64 = 16_666_667;
    const SECOND: u64 = 1_000_000_000;

    fn sample(i: u64, fps: u64) -> VideoSample {
        VideoSample {
            pts_ns: SECOND + i * FRAME,
            keyframe: i.is_multiple_of(fps),
            data: Arc::from(vec![0_u8; 1_000]),
        }
    }

    fn ring(window_s: u32) -> ClipRing {
        ClipRing::new(RingLimits {
            window_ns: u64::from(window_s) * SECOND,
            max_bytes: usize::MAX,
        })
    }

    #[test]
    fn samples_before_the_first_keyframe_are_dropped() {
        let mut ring = ring(30);
        assert!(!ring.push_video(VideoSample {
            keyframe: false,
            ..sample(0, 60)
        }));
        assert_eq!(ring.bytes(), 0);
        assert!(ring.snapshot(30 * SECOND).is_none());
        assert!(ring.push_video(sample(60, 60)));
        assert!(ring.push_video(sample(61, 60)));
        assert_eq!(ring.bytes(), 2_000);
    }

    #[test]
    fn keeps_the_window_plus_the_interval_straddling_its_start() {
        let mut ring = ring(10);
        for i in 0..60 * 20 {
            ring.push_video(sample(i, 60));
        }
        // 20 s pushed, 10 s window, 1 s intervals: 10 or 11 intervals kept.
        let held = ring.buffered_ns();
        assert!(
            (10 * SECOND..=11 * SECOND + FRAME).contains(&held),
            "{held}"
        );
        let clip = ring.snapshot(10 * SECOND).unwrap();
        assert!(clip.video[0].keyframe);
        let ms = clip.duration_ms();
        assert!((10_000..=11_000).contains(&ms), "{ms}");
        // A shorter clip starts at a later keyframe.
        let short = ring.snapshot(3 * SECOND).unwrap();
        assert!((3_000..=4_000).contains(&short.duration_ms()));
    }

    #[test]
    fn byte_budget_keeps_at_least_the_newest_interval() {
        let mut ring = ClipRing::new(RingLimits {
            window_ns: 300 * SECOND,
            max_bytes: 100_000,
        });
        for i in 0..60 * 10 {
            ring.push_video(sample(i, 60));
        }
        assert!(ring.bytes() <= 100_000);
        assert!(ring.snapshot(300 * SECOND).unwrap().video[0].keyframe);
        let mut tiny = ClipRing::new(RingLimits {
            window_ns: SECOND,
            max_bytes: 1,
        });
        for i in 0..90 {
            tiny.push_video(sample(i, 60));
        }
        assert_eq!(tiny.bytes(), 30_000);
    }

    #[test]
    fn time_going_back_restarts_the_ring() {
        let mut ring = ring(30);
        for i in 0..120 {
            ring.push_video(sample(i, 60));
        }
        assert!(!ring.push_video(VideoSample {
            pts_ns: 0,
            keyframe: false,
            data: Arc::from(vec![1_u8; 10]),
        }));
        assert_eq!(ring.bytes(), 0);
    }

    #[test]
    fn audio_follows_the_video_span() {
        let mut ring = ring(2);
        ring.set_audio_format(0, Some(AudioFormat::STEREO_48K));
        for i in 0..60 * 5 {
            ring.push_video(sample(i, 60));
            // 16.67 ms of stereo audio per frame.
            ring.push_audio(
                0,
                AudioChunk {
                    pts_ns: SECOND + i * FRAME,
                    pcm: Arc::from(vec![0_i16; 1_600]),
                },
            );
        }
        let clip = ring.snapshot(2 * SECOND).unwrap();
        let first_audio = clip.audio[0].first().unwrap().pts_ns;
        assert!(first_audio + FRAME >= clip.start_ns);
        assert!(first_audio <= clip.start_ns + FRAME);
        // Audio older than the oldest interval is gone.
        assert!(ring.audio[0].front().unwrap().pts_ns + FRAME >= ring.gops[0].start_ns);
        ring.set_audio_format(0, None);
        assert_eq!(ring.audio_bytes, 0);
    }

    #[test]
    fn limits_for_thirty_seconds_at_twenty_megabits() {
        let limits = RingLimits::for_window(30, 20_000, &[AudioFormat::STEREO_48K]);
        assert_eq!(limits.window_ns, 30 * SECOND);
        // 31 s × 2.5 MB/s × 1.25 + 31 s × 192 kB/s ≈ 102.8 MB.
        assert_eq!(limits.max_bytes, 96_875_000 + 5_952_000);
    }
}
