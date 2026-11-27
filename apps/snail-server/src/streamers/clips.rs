//! Clip replay buffer service (RFC-0010 §3, plan STR-4): the ring, the audio
//! tap, the writer thread and the results the headset is told about.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use snail_clip::{
    find_ffmpeg, remux_to_mp4, write_clip, AudioChunk, AudioFormat, ClipFileConfig, ClipRing,
    ClipSnapshot, Container, RingLimits, VideoCodec, VideoSample,
};
use snail_protocol::ClipResult;

/// Track of the game audio in the ring.
const GAME_TRACK: usize = 0;
/// Track of the headset microphone in the ring.
const MIC_TRACK: usize = 1;
/// Saves that may be queued or running at once (a third answers `Busy`).
const MAX_SAVES_IN_FLIGHT: u32 = 2;
/// Longest an ffmpeg remux may take before the `.mov` is kept as is.
const REMUX_TIMEOUT: Duration = Duration::from_secs(120);

/// What the clip buffer records.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClipConfig {
    /// Recording at all (setting 29). Off drops the ring at once.
    pub enabled: bool,
    /// Clip window in seconds (setting 30).
    pub window_s: u32,
    /// Video codec of the spectator encoder.
    pub codec: VideoCodec,
    /// Spectator size.
    pub width: u16,
    pub height: u16,
    /// Spectator encoder bitrate (sizes the byte budget).
    pub bitrate_kbps: u32,
    /// Microphone as a second audio track (setting 32).
    pub mic: bool,
}

impl ClipConfig {
    /// Clips off (the default for new users).
    pub const OFF: Self = Self {
        enabled: false,
        window_s: 30,
        codec: VideoCodec::H264,
        width: 1_920,
        height: 1_080,
        bitrate_kbps: 20_000,
        mic: false,
    };

    fn audio_formats(self) -> Vec<AudioFormat> {
        let mut formats = vec![AudioFormat::STEREO_48K];
        if self.mic {
            formats.push(AudioFormat::MONO_48K);
        }
        formats
    }
}

/// State of the clip buffer for `StreamersStatus`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ClipStatus {
    pub recording: bool,
    pub saving: bool,
    pub buffered_ms: u32,
    pub ram_kib: u32,
    pub last_clip_ms: u32,
    pub saved_clips: u16,
}

/// Maximum finished results kept when no headset is connected to drain them.
const MAX_QUEUED_RESULTS: usize = 16;

struct SaveJob {
    sequence: u32,
    stem: String,
    snapshot: ClipSnapshot,
    file: ClipFileConfig,
}

struct RingState {
    ring: ClipRing,
    config: ClipConfig,
}

struct Inner {
    state: Mutex<RingState>,
    enabled: AtomicBool,
    mic_enabled: AtomicBool,
    in_flight: AtomicU32,
    results: Mutex<VecDeque<(u32, ClipResult)>>,
    last_clip_ms: AtomicU32,
    saved_clips: AtomicU32,
    /// Grows whenever something the headset shows changes.
    revision: AtomicU64,
}

/// Shared handle to the clip buffer.
#[derive(Clone)]
pub struct ClipService {
    inner: Arc<Inner>,
    /// Held only by `ClipService` handles (never by `writer_loop`), so
    /// dropping every handle closes the channel and ends the writer thread.
    jobs: Arc<Mutex<Option<SyncSender<SaveJob>>>>,
    writer: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl std::fmt::Debug for ClipService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipService")
            .field("status", &self.status())
            .finish()
    }
}

impl ClipService {
    /// Starts the writer thread; clips go to `output_dir` (created on the
    /// first save).
    pub fn start(output_dir: PathBuf) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<SaveJob>(MAX_SAVES_IN_FLIGHT as usize);
        let inner = Arc::new(Inner {
            state: Mutex::new(RingState {
                ring: ClipRing::new(RingLimits {
                    window_ns: 0,
                    max_bytes: 0,
                }),
                config: ClipConfig::OFF,
            }),
            enabled: AtomicBool::new(false),
            mic_enabled: AtomicBool::new(false),
            in_flight: AtomicU32::new(0),
            results: Mutex::new(VecDeque::new()),
            last_clip_ms: AtomicU32::new(0),
            saved_clips: AtomicU32::new(0),
            revision: AtomicU64::new(1),
        });
        let writer_inner = Arc::clone(&inner);
        let writer = thread::Builder::new()
            .name("snailxr-clips".into())
            .spawn(move || writer_loop(&writer_inner, &receiver, &output_dir))?;
        Ok(Self {
            inner,
            jobs: Arc::new(Mutex::new(Some(sender))),
            writer: Arc::new(Mutex::new(Some(writer))),
        })
    }

    /// Applies a configuration. Turning clips off, or changing the codec or
    /// size, drops what the ring holds.
    pub fn configure(&self, config: ClipConfig) {
        let mut dropped_ring: Option<ClipRing> = None;
        if let Ok(mut state) = self.inner.state.lock() {
            if state.config == config {
                return;
            }
            let restart = !config.enabled
                || config.codec != state.config.codec
                || (config.width, config.height) != (state.config.width, state.config.height);
            state.config = config;
            self.inner.enabled.store(config.enabled, Ordering::Release);
            self.inner
                .mic_enabled
                .store(config.enabled && config.mic, Ordering::Release);
            let window = if config.enabled { config.window_s } else { 0 };
            let limits = RingLimits::for_window(
                window,
                config.bitrate_kbps,
                &config.audio_formats(),
            );
            if restart {
                let mut fresh = ClipRing::new(limits);
                fresh.set_audio_format(GAME_TRACK, Some(AudioFormat::STEREO_48K));
                fresh.set_audio_format(MIC_TRACK, config.mic.then_some(AudioFormat::MONO_48K));
                dropped_ring = Some(std::mem::replace(&mut state.ring, fresh));
            } else {
                state.ring.set_limits(limits);
                state
                    .ring
                    .set_audio_format(GAME_TRACK, Some(AudioFormat::STEREO_48K));
                state
                    .ring
                    .set_audio_format(MIC_TRACK, config.mic.then_some(AudioFormat::MONO_48K));
            }
        }
        // Deallocate potentially hundreds of MB outside the lock.
        drop(dropped_ring);
        self.bump();
    }

    /// Current configuration.
    pub fn config(&self) -> ClipConfig {
        self.inner
            .state
            .lock()
            .map_or(ClipConfig::OFF, |state| state.config)
    }

    fn enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::Acquire)
    }

    fn bump(&self) {
        self.inner.revision.fetch_add(1, Ordering::Relaxed);
    }

    /// Changes whenever the status shown on the headset may have changed.
    pub fn revision(&self) -> u64 {
        self.inner.revision.load(Ordering::Relaxed)
    }

    /// Adds one encoded spectator frame (Annex-B).
    pub fn push_video(&self, pts_ns: u64, keyframe: bool, data: Vec<u8>) {
        if !self.enabled() {
            return;
        }
        let mut notify = false;
        if let Ok(mut state) = self.inner.state.lock() {
            if !state.config.enabled {
                return;
            }
            let was_empty = state.ring.buffered_ns() == 0;
            let kept = state.ring.push_video(VideoSample {
                pts_ns,
                keyframe,
                data: Arc::from(data),
            });
            if kept && (was_empty || keyframe) {
                notify = true;
            }
        }
        if notify {
            self.bump();
        }
    }

    fn push_audio(&self, track: usize, pts_ns: u64, pcm_le: &[u8]) {
        if !self.enabled() || pcm_le.len() < 2 {
            return;
        }
        let Ok(mut state) = self.inner.state.try_lock() else {
            return;
        };
        if !state.config.enabled {
            return;
        }
        let pcm: Arc<[i16]> = pcm_le
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        state.ring.push_audio(track, AudioChunk { pts_ns, pcm });
    }

    /// Asks for the buffer to be written. The immediate answer is `Accepted`
    /// (then `Saved` or `Failed` through [`Self::take_results`]), `Empty`,
    /// `Disabled` or `Busy`.
    pub fn request_save(&self, sequence: u32) -> ClipResult {
        if !self.enabled() {
            return ClipResult::Disabled;
        }
        if self
            .inner
            .in_flight
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_SAVES_IN_FLIGHT).then_some(n + 1)
            })
            .is_err()
        {
            return ClipResult::Busy;
        }
        let snap = self.inner.state.lock().ok().map(|state| {
            if !state.config.enabled {
                return Err(ClipResult::Disabled);
            }
            let window_ns = u64::from(state.config.window_s) * 1_000_000_000;
            match state.ring.snapshot(window_ns) {
                Some(snapshot) => Ok((snapshot, state.config)),
                None => Err(ClipResult::Empty),
            }
        });
        let (snapshot, config) = match snap {
            Some(Ok(pair)) => pair,
            Some(Err(result)) => {
                self.inner.in_flight.fetch_sub(1, Ordering::AcqRel);
                return result;
            }
            None => {
                self.inner.in_flight.fetch_sub(1, Ordering::AcqRel);
                return ClipResult::Failed;
            }
        };
        let job = SaveJob {
            sequence,
            stem: clip_stem(),
            snapshot,
            file: ClipFileConfig {
                container: Container::Mov,
                codec: config.codec,
                width: config.width,
                height: config.height,
            },
        };
        let Ok(jobs) = self.jobs.lock() else {
            self.inner.in_flight.fetch_sub(1, Ordering::AcqRel);
            return ClipResult::Failed;
        };
        let Some(sender) = jobs.as_ref() else {
            self.inner.in_flight.fetch_sub(1, Ordering::AcqRel);
            return ClipResult::Failed;
        };
        match sender.try_send(job) {
            Ok(()) => {
                self.bump();
                ClipResult::Accepted
            }
            Err(TrySendError::Full(_)) => {
                self.inner.in_flight.fetch_sub(1, Ordering::AcqRel);
                ClipResult::Busy
            }
            Err(TrySendError::Disconnected(_)) => {
                self.inner.in_flight.fetch_sub(1, Ordering::AcqRel);
                ClipResult::Failed
            }
        }
    }

    /// Finished saves since the last call: `(sequence, Saved | Failed)`.
    pub fn take_results(&self) -> Vec<(u32, ClipResult)> {
        self.inner
            .results
            .lock()
            .map(|mut results| results.drain(..).collect())
            .unwrap_or_default()
    }

    /// State for `StreamersStatus`.
    pub fn status(&self) -> ClipStatus {
        let (enabled, buffered_ns, bytes) =
            self.inner.state.lock().map_or((false, 0, 0), |state| {
                (
                    state.config.enabled,
                    state.ring.buffered_ns(),
                    state.ring.bytes(),
                )
            });
        ClipStatus {
            recording: enabled && buffered_ns > 0,
            saving: self.inner.in_flight.load(Ordering::Acquire) > 0,
            buffered_ms: u32::try_from(buffered_ns / 1_000_000).unwrap_or(u32::MAX),
            ram_kib: u32::try_from(bytes / 1_024).unwrap_or(u32::MAX),
            last_clip_ms: self.inner.last_clip_ms.load(Ordering::Relaxed),
            saved_clips: u16::try_from(self.inner.saved_clips.load(Ordering::Relaxed))
                .unwrap_or(u16::MAX),
        }
    }

    /// Stops the writer after the queued saves.
    pub fn shutdown(&self) {
        if let Ok(mut jobs) = self.jobs.lock() {
            jobs.take();
        }
        if let Some(writer) = self.writer.lock().ok().and_then(|mut w| w.take()) {
            let _ = writer.join();
        }
    }
}

impl snail_audio::AudioTap for ClipService {
    fn game_audio(&self, pts_ns: u64, pcm_le: &[u8]) {
        self.push_audio(GAME_TRACK, pts_ns, pcm_le);
    }

    fn mic_audio(&self, pts_ns: u64, pcm_le: &[u8]) {
        if self.inner.mic_enabled.load(Ordering::Acquire) {
            self.push_audio(MIC_TRACK, pts_ns, pcm_le);
        }
    }
}

fn writer_loop(inner: &Inner, jobs: &Receiver<SaveJob>, output_dir: &Path) {
    let ffmpeg = find_ffmpeg();
    while let Ok(job) = jobs.recv() {
        let result = save(&job, output_dir, ffmpeg.as_deref());
        let outcome = match result {
            Ok((path, ms)) => {
                eprintln!(
                    "snail-server: clip saved ({:.1} s): {}",
                    ms as f64 / 1_000.0,
                    path.display()
                );
                inner
                    .last_clip_ms
                    .store(u32::try_from(ms).unwrap_or(u32::MAX), Ordering::Relaxed);
                inner.saved_clips.fetch_add(1, Ordering::Relaxed);
                ClipResult::Saved
            }
            Err(error) => {
                eprintln!("snail-server: clip save failed: {error}");
                ClipResult::Failed
            }
        };
        if let Ok(mut results) = inner.results.lock() {
            if results.len() >= MAX_QUEUED_RESULTS {
                results.pop_front();
            }
            results.push_back((job.sequence, outcome));
        }
        inner.in_flight.fetch_sub(1, Ordering::AcqRel);
        inner.revision.fetch_add(1, Ordering::Relaxed);
    }
}

/// Writes one clip: `.mov`, then `.mp4` through ffmpeg when available.
fn save(job: &SaveJob, output_dir: &Path, ffmpeg: Option<&Path>) -> io::Result<(PathBuf, u64)> {
    fs::create_dir_all(output_dir)?;
    let stem = unique_stem(output_dir, &job.stem);
    let mov = output_dir.join(format!("{stem}.mov"));
    let info = write_clip(&mov, &job.snapshot, job.file)?;
    let Some(ffmpeg) = ffmpeg else {
        return Ok((info.path, info.duration_ms));
    };
    let mp4 = output_dir.join(format!("{stem}.mp4"));
    match remux_to_mp4(ffmpeg, &mov, &mp4, REMUX_TIMEOUT) {
        Ok(()) => {
            let _ = fs::remove_file(&mov);
            Ok((mp4, info.duration_ms))
        }
        Err(error) => {
            eprintln!("snail-server: ffmpeg remux failed, keeping the .mov: {error}");
            Ok((info.path, info.duration_ms))
        }
    }
}

/// `SnailXR_2026-11-26_21-04-33` in local time.
fn clip_stem() -> String {
    match snail_local_ipc::local_date_time() {
        Some(t) => format!(
            "SnailXR_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
            t.year, t.month, t.day, t.hour, t.minute, t.second
        ),
        None => format!(
            "SnailXR_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        ),
    }
}

/// `stem`, or `stem_2`… if either `<stem>.mov` or `<stem>.mp4` exists.
fn unique_stem(dir: &Path, stem: &str) -> String {
    let free = |candidate: &str| {
        !dir.join(format!("{candidate}.mov")).exists()
            && !dir.join(format!("{candidate}.mp4")).exists()
    };
    if free(stem) {
        return stem.to_owned();
    }
    (2..)
        .map(|n| format!("{stem}_{n}"))
        .find(|candidate| free(candidate))
        .expect("an unused stem exists")
}

/// `XDG_VIDEOS_DIR/SnailXR`: the environment variable, then
/// `~/.config/user-dirs.dirs`, then `~/Videos`.
pub fn default_clip_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    if let Some(videos) = std::env::var_os("XDG_VIDEOS_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Some(videos.join("SnailXR"));
    }
    let home = home?;
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let videos = fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|text| parse_user_dirs_videos(&text, &home))
        .unwrap_or_else(|| home.join("Videos"));
    Some(videos.join("SnailXR"))
}

/// The `XDG_VIDEOS_DIR` line of a `user-dirs.dirs` file (last entry wins).
fn parse_user_dirs_videos(text: &str, home: &Path) -> Option<PathBuf> {
    let line = text
        .lines()
        .map(str::trim)
        .rfind(|line| line.starts_with("XDG_VIDEOS_DIR="))?;
    let raw = line["XDG_VIDEOS_DIR=".len()..].trim_start();
    let value = if let Some(rest) = raw.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        let mut closed = false;
        while let Some(c) = chars.next() {
            if c == '"' {
                closed = true;
                break;
            }
            if c == '\\' {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                }
            } else {
                out.push(c);
            }
        }
        if !closed {
            return None;
        }
        out
    } else {
        raw.split('#').next().unwrap_or(raw).trim().to_owned()
    };
    let home_rest = value
        .strip_prefix("$HOME/")
        .or_else(|| value.strip_prefix("${HOME}/"))
        .or_else(|| matches!(value.as_str(), "$HOME" | "${HOME}").then_some(""));
    if let Some(rest) = home_rest {
        let rest = rest.trim_start_matches('/');
        return Some(if rest.is_empty() {
            home.to_path_buf()
        } else {
            home.join(rest)
        });
    }
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_dirs_videos_line_is_parsed() {
        let home = Path::new("/home/u");
        let text =
            "# comment\nXDG_DESKTOP_DIR=\"$HOME/Escritorio\"\nXDG_VIDEOS_DIR=\"$HOME/Vídeos\"\n";
        assert_eq!(
            parse_user_dirs_videos(text, home),
            Some(PathBuf::from("/home/u/Vídeos"))
        );
        assert_eq!(
            parse_user_dirs_videos("XDG_VIDEOS_DIR=\"/media/v\"", home),
            Some(PathBuf::from("/media/v"))
        );
        assert_eq!(parse_user_dirs_videos("XDG_VIDEOS_DIR=\"rel\"", home), None);
        assert_eq!(parse_user_dirs_videos("", home), None);
    }

    #[test]
    fn unique_path_skips_taken_names() {
        let dir = std::env::temp_dir().join(format!("snailxr-clip-names-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let stem = unique_stem(&dir, "clip");
        fs::write(dir.join(format!("{stem}.mp4")), b"x").unwrap();
        assert_eq!(unique_stem(&dir, "clip"), "clip_2");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn clips_are_off_until_enabled_and_answer_disabled_or_empty() {
        let dir = std::env::temp_dir().join(format!("snailxr-clips-{}", std::process::id()));
        let service = ClipService::start(dir.clone()).unwrap();
        assert_eq!(service.request_save(1), ClipResult::Disabled);
        service.push_video(1_000, true, vec![0, 0, 1, 0x65]);
        assert_eq!(service.status().ram_kib, 0);
        service.configure(ClipConfig {
            enabled: true,
            ..ClipConfig::OFF
        });
        assert_eq!(service.request_save(2), ClipResult::Empty);
        service.push_video(1_000, true, vec![0; 4_096]);
        assert!(service.status().recording);
        assert_eq!(service.status().ram_kib, 4);
        // Turning clips off frees the ring at once.
        service.configure(ClipConfig::OFF);
        assert_eq!(service.status().ram_kib, 0);
        service.shutdown();
        let _ = fs::remove_dir_all(dir);
    }
}
