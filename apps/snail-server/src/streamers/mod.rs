//! «Streamers» on the server (RFC-0010, plan STR-4): the stable spectator
//! view, the clip replay buffer and (STR-5) the OBS mirror.
//!
//! - [`StreamersLink`]: the shared state between the settings applier, the
//!   frame host, the audio tap and the network thread.
//! - [`spectator::SpectatorHost`]: on the frame host thread, renders the
//!   stable view after each published frame and hands it to the clip encoder.
//! - [`clips::ClipService`]: the replay buffer and the clip writer.
//!
//! Everything is off until the user turns clips (or the mirror) on.

pub mod camera;
pub mod clips;
pub mod mirror;
pub mod pacer;
pub mod spectator;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use snail_protocol::{
    ClipCodec, ClipQuality, ClipResult, Sequence, SpectatorView, StreamersFlags, StreamersStatus,
    CLIP_SECONDS_DEFAULT_INDEX, CLIP_SECONDS_OPTIONS, SPECTATOR_HEIGHTS,
    SPECTATOR_RESOLUTION_DEFAULT_INDEX,
};

pub use clips::{default_clip_dir, ClipConfig, ClipService, ClipStatus};
pub use mirror::{MirrorHost, MirrorHub};
pub use pacer::SPECTATOR_FPS;

/// Streamers settings (29–36). Off by default.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamersSettings {
    pub clips_enabled: bool,
    /// Index into [`CLIP_SECONDS_OPTIONS`].
    pub clip_seconds: u8,
    pub clip_quality: ClipQuality,
    pub clip_mic: bool,
    pub mirror_enabled: bool,
    /// Index into [`SPECTATOR_HEIGHTS`].
    pub resolution: u8,
    pub view: SpectatorView,
    pub codec: ClipCodec,
}

impl Default for StreamersSettings {
    fn default() -> Self {
        Self {
            clips_enabled: false,
            clip_seconds: CLIP_SECONDS_DEFAULT_INDEX,
            clip_quality: ClipQuality::High,
            clip_mic: false,
            mirror_enabled: false,
            resolution: SPECTATOR_RESOLUTION_DEFAULT_INDEX,
            view: SpectatorView::Wide,
            codec: ClipCodec::H264,
        }
    }
}

impl StreamersSettings {
    /// Clip window in seconds.
    pub fn clip_window_s(&self) -> u32 {
        CLIP_SECONDS_OPTIONS
            .get(usize::from(self.clip_seconds))
            .copied()
            .unwrap_or(30)
    }

    /// Spectator size in pixels.
    pub fn spectator_size(&self) -> (u32, u32) {
        let height = SPECTATOR_HEIGHTS
            .get(usize::from(self.resolution))
            .copied()
            .unwrap_or(1_080);
        self.view.size(height)
    }

    /// Spectator encoder bitrate in kbps.
    pub fn bitrate_kbps(&self) -> u32 {
        let (w, h) = self.spectator_size();
        self.clip_quality.bitrate_kbps(w, h, SPECTATOR_FPS)
    }

    /// Whether the spectator view has anyone to draw for.
    pub fn spectator_wanted(&self, obs_connected: bool) -> bool {
        self.clips_enabled || (self.mirror_enabled && obs_connected)
    }

    /// Clip buffer configuration.
    pub fn clip_config(&self) -> ClipConfig {
        let (width, height) = self.spectator_size();
        ClipConfig {
            enabled: self.clips_enabled,
            window_s: self.clip_window_s(),
            codec: match self.codec {
                ClipCodec::H264 => snail_clip::VideoCodec::H264,
                ClipCodec::Hevc => snail_clip::VideoCodec::Hevc,
                ClipCodec::Av1 => snail_clip::VideoCodec::Av1,
            },
            width: u16::try_from(width).unwrap_or(u16::MAX),
            height: u16::try_from(height).unwrap_or(u16::MAX),
            bitrate_kbps: self.bitrate_kbps(),
            mic: self.clip_mic,
        }
    }
}

/// A spectator frame older than this means the view is paused (desktop mode,
/// loading screen, no game).
const PAUSED_AFTER: Duration = Duration::from_millis(500);

#[derive(Debug, Default)]
struct SpectatorState {
    last_frame: Option<Instant>,
    /// Frames delivered to OBS per second × 10 (STR-5).
    mirror_fps_x10: u16,
    obs_connected: bool,
    mirror_listening: bool,
}

struct LinkInner {
    settings: Mutex<StreamersSettings>,
    clips: ClipService,
    /// Clip codecs the PC can encode ([`ClipCodec::bit`]).
    codecs: u8,
    spectator: Mutex<SpectatorState>,
    mirror: MirrorHub,
    revision: AtomicU64,
}

/// Shared Streamers state. Cheap to clone.
#[derive(Clone)]
pub struct StreamersLink {
    inner: Arc<LinkInner>,
}

impl std::fmt::Debug for StreamersLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamersLink")
            .field("settings", &self.settings())
            .field("codecs", &self.inner.codecs)
            .finish()
    }
}

impl StreamersLink {
    /// A link with `clips` and the clip codecs the PC supports.
    pub fn new(clips: ClipService, codecs: u8) -> Self {
        Self {
            inner: Arc::new(LinkInner {
                settings: Mutex::new(StreamersSettings::default()),
                clips,
                codecs: codecs & snail_protocol::KNOWN_CLIP_CODEC_BITS,
                spectator: Mutex::new(SpectatorState::default()),
                mirror: MirrorHub::default(),
                revision: AtomicU64::new(1),
            }),
        }
    }

    /// Current settings.
    pub fn settings(&self) -> StreamersSettings {
        self.inner
            .settings
            .lock()
            .map_or_else(|_| StreamersSettings::default(), |s| *s)
    }

    /// Applies new settings (from the applier). Fails when enabling clips (or
    /// choosing a clip codec) if the PC cannot encode the requested codec.
    pub fn set_settings(&self, settings: StreamersSettings) -> Result<(), String> {
        let prev = self.settings();
        if (settings.clips_enabled || settings.codec != prev.codec)
            && self.inner.codecs & settings.codec.bit() == 0
        {
            return Err(format!(
                "clip codec {:?} is not available on this PC",
                settings.codec
            ));
        }
        if let Ok(mut current) = self.inner.settings.lock() {
            *current = settings;
        }
        self.inner.clips.configure(settings.clip_config());
        self.bump();
        Ok(())
    }

    /// The clip buffer.
    pub fn clips(&self) -> &ClipService {
        &self.inner.clips
    }

    /// The OBS mirror state shared with the frame host.
    pub fn mirror(&self) -> MirrorHub {
        self.inner.mirror.clone()
    }

    /// Clip codecs the PC can encode.
    pub fn codecs(&self) -> u8 {
        self.inner.codecs
    }

    fn bump(&self) {
        self.inner.revision.fetch_add(1, Ordering::Relaxed);
    }

    /// Changes whenever the headset's view of the state may have changed.
    pub fn revision(&self) -> u64 {
        let base = self
            .inner
            .revision
            .load(Ordering::Relaxed)
            .wrapping_add(self.inner.clips.revision());
        (base << 1) | u64::from(self.paused())
    }

    /// The frame host drew a spectator frame.
    pub fn note_spectator_frame(&self) {
        if let Ok(mut state) = self.inner.spectator.lock() {
            let was_paused = state.last_frame.is_none_or(|t| t.elapsed() > PAUSED_AFTER);
            state.last_frame = Some(Instant::now());
            if was_paused {
                self.bump();
            }
        }
    }

    /// No spectator frame for a while (desktop mode, no game).
    pub fn paused(&self) -> bool {
        self.inner.spectator.lock().map_or(true, |state| {
            state.last_frame.is_none_or(|t| t.elapsed() > PAUSED_AFTER)
        })
    }

    /// Whether OBS is connected to the mirror (STR-5).
    pub fn obs_connected(&self) -> bool {
        self.inner
            .spectator
            .lock()
            .is_ok_and(|state| state.obs_connected)
    }

    /// Mirror state reported by the mirror host (STR-5).
    pub fn set_mirror_state(&self, listening: bool, obs_connected: bool, fps_x10: u16) {
        if let Ok(mut state) = self.inner.spectator.lock() {
            let changed = state.mirror_listening != listening
                || state.obs_connected != obs_connected
                || state.mirror_fps_x10.abs_diff(fps_x10) >= 20;
            state.mirror_listening = listening;
            state.obs_connected = obs_connected;
            state.mirror_fps_x10 = fps_x10;
            if changed {
                self.bump();
            }
        }
    }

    /// The `StreamersStatus` to send.
    pub fn status(&self, sequence: u32, result: ClipResult) -> StreamersStatus {
        let clips = self.inner.clips.status();
        let settings = self.settings();
        let (listening, obs, fps) = self.inner.spectator.lock().map_or((false, false, 0), |s| {
            (s.mirror_listening, s.obs_connected, s.mirror_fps_x10)
        });
        let mut flags = StreamersFlags::NONE;
        if clips.recording {
            flags = flags.union(StreamersFlags::RECORDING);
        }
        if listening {
            flags = flags.union(StreamersFlags::MIRROR_LISTENING);
        }
        if obs {
            flags = flags.union(StreamersFlags::OBS_CONNECTED);
        }
        if settings.spectator_wanted(obs) && self.paused() {
            flags = flags.union(StreamersFlags::PAUSED);
        }
        if clips.saving {
            flags = flags.union(StreamersFlags::SAVING);
        }
        StreamersStatus {
            sequence: Sequence::new(sequence),
            result,
            flags,
            codecs: self.inner.codecs,
            buffered_ms: clips.buffered_ms,
            ram_kib: clips.ram_kib,
            last_clip_ms: clips.last_clip_ms,
            mirror_fps_x10: if obs { fps } else { 0 },
            saved_clips: clips.saved_clips,
        }
    }
}

/// Clip codecs the zero-copy encoder supports on `render_node`.
pub fn supported_clip_codecs(render_node: &std::path::Path) -> u8 {
    let mut codecs = 0;
    if snail_gpu::supports_zero_copy_codec(render_node, snail_gpu::VaapiCodec::H264) {
        codecs |= ClipCodec::H264.bit();
    }
    if snail_gpu::supports_zero_copy_codec(render_node, snail_gpu::VaapiCodec::Hevc) {
        codecs |= ClipCodec::Hevc.bit();
    }
    if snail_gpu::supports_zero_copy_codec(render_node, snail_gpu::VaapiCodec::Av1) {
        codecs |= ClipCodec::Av1.bit();
    }
    codecs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link() -> StreamersLink {
        let dir = std::env::temp_dir().join(format!("snailxr-link-{}", std::process::id()));
        StreamersLink::new(ClipService::start(dir).unwrap(), ClipCodec::H264.bit())
    }

    #[test]
    fn defaults_are_off_with_a_thirty_second_window() {
        let settings = StreamersSettings::default();
        assert!(!settings.clips_enabled && !settings.mirror_enabled && !settings.clip_mic);
        assert_eq!(settings.clip_window_s(), 30);
        assert_eq!(settings.spectator_size(), (1_920, 1_080));
        assert_eq!(settings.bitrate_kbps(), 20_000);
        assert!(!settings.spectator_wanted(true));
    }

    #[test]
    fn unsupported_codecs_are_refused() {
        let link = link();
        let hevc = StreamersSettings {
            codec: ClipCodec::Hevc,
            ..StreamersSettings::default()
        };
        assert!(link.set_settings(hevc).is_err());
        assert_eq!(link.settings().codec, ClipCodec::H264);
        let on = StreamersSettings {
            clips_enabled: true,
            ..StreamersSettings::default()
        };
        let before = link.revision();
        link.set_settings(on).unwrap();
        assert_ne!(link.revision(), before);
        assert!(link.clips().config().enabled);
        link.clips().shutdown();
    }

    #[test]
    fn status_reports_codecs_and_pause() {
        let link = link();
        link.set_settings(StreamersSettings {
            clips_enabled: true,
            ..StreamersSettings::default()
        })
        .unwrap();
        let status = link.status(0, ClipResult::Report);
        assert_eq!(status.codecs, 1);
        assert!(status.flags.contains(StreamersFlags::PAUSED));
        link.note_spectator_frame();
        assert!(!link
            .status(0, ClipResult::Report)
            .flags
            .contains(StreamersFlags::PAUSED));
        link.clips().shutdown();
    }
}
