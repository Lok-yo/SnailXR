//! The spectator view on the frame host thread (RFC-0010 §3.1–3.2).
//!
//! [`SpectatorHost::on_frame`] runs right after a frame was published, while
//! the game's eye image is still untouched: it decimates to 60 fps, filters
//! the camera, draws the stable view into a free canvas and hands the canvas
//! to the clip encoder thread. The encode never runs on the frame thread, so
//! the headset stream does not wait for it.

use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use snail_codec::AccessUnitDependency;
use snail_core::{ClockDomain, FrameId, TimestampNs};
use snail_gpu::{
    camera_to_eye, spectator_fov, CompositorRenderParams, DesktopCompose, GpuDevice,
    SpectatorRenderer, SpectatorView, VaapiCodec, ZeroCopyVideoSession, SPECTATOR_CANVAS_SLOTS,
    SPECTATOR_FOV_ZOOM,
};
use snail_local_ipc::{RegisterImageMsg, SubmitEyeMsg};
use snail_timing::SamplingFilter;

use super::camera::SpectatorCamera;
use super::pacer::{SpectatorPacer, SPECTATOR_FPS};
use super::StreamersLink;

/// Eye registrations remembered while the view is off, so it can start at
/// any time (fds only; matches the frame IPC image table).
const MAX_REMEMBERED_EYES: usize = 64;

/// Image ids of the canvases inside the clip encoder session. The high bit
/// routes them to the session's desktop table, so they never evict eyes.
const CANVAS_IMAGE_BASE: u64 = 0x4000_0000_5354_0000;

use super::mirror::CanvasRefs;

struct CanvasSlotGuard {
    refs: CanvasRefs,
    slot: usize,
}

impl Drop for CanvasSlotGuard {
    fn drop(&mut self) {
        self.refs[self.slot].fetch_sub(1, Ordering::AcqRel);
    }
}

struct PendingEncoderConfig {
    canvas_generation: u64,
    canvases: Vec<(RegisterImageMsg, OwnedFd)>,
    width: u32,
    height: u32,
    codec: VaapiCodec,
    bitrate_kbps: u32,
}

enum EncodeJob {
    Configure,
    Frame {
        canvas_generation: u64,
        guard: CanvasSlotGuard,
        pts_ns: u64,
    },
}

struct EncoderThread {
    jobs: SyncSender<EncodeJob>,
    pending_config: Arc<Mutex<Option<PendingEncoderConfig>>>,
    failed: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for EncoderThread {
    fn drop(&mut self) {
        // Closing the channel ends the thread after its current job.
        let (closed, _) = mpsc::sync_channel(1);
        self.jobs = closed;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct EncoderConfig {
    canvas_generation: u64,
    width: u32,
    height: u32,
    codec: VaapiCodec,
    bitrate_kbps: u32,
}

/// Spectator state owned by the frame host thread.
pub struct SpectatorHost {
    gpu: GpuDevice,
    render_node: PathBuf,
    link: StreamersLink,
    eyes: VecDeque<(RegisterImageMsg, OwnedFd)>,
    renderer: Option<SpectatorRenderer>,
    encoder: Option<EncoderThread>,
    retiring_encoders: Vec<JoinHandle<()>>,
    refs: CanvasRefs,
    camera: SpectatorCamera,
    pacer: SpectatorPacer,
    canvas_size: Option<(u32, u32)>,
    canvas_generation: u64,
    active_canvas_generation: Arc<AtomicU64>,
    encoder_config: Option<EncoderConfig>,
    next_slot: usize,
    failed_canvas_size: Option<(u32, u32)>,
    failed_encoder_config: Option<EncoderConfig>,
    /// Readback of the last picture for a shared-memory OBS.
    pixels: Vec<u8>,
    /// Frames skipped because every canvas was busy.
    pub busy_drops: u64,
}

impl Drop for SpectatorHost {
    fn drop(&mut self) {
        self.stop_encoder_nonblocking();
        self.renderer = None;
        for handle in self.retiring_encoders.drain(..) {
            let _ = handle.join();
        }
    }
}

impl SpectatorHost {
    pub fn new(gpu: GpuDevice, render_node: PathBuf, link: StreamersLink) -> Self {
        let refs = link.mirror().refs();
        Self {
            gpu,
            render_node,
            link,
            eyes: VecDeque::new(),
            renderer: None,
            encoder: None,
            retiring_encoders: Vec::new(),
            refs,
            camera: SpectatorCamera::default(),
            pacer: SpectatorPacer::new(SPECTATOR_FPS),
            canvas_size: None,
            canvas_generation: 0,
            active_canvas_generation: Arc::new(AtomicU64::new(0)),
            encoder_config: None,
            next_slot: 0,
            failed_canvas_size: None,
            failed_encoder_config: None,
            pixels: Vec::new(),
            busy_drops: 0,
        }
    }

    fn reap_retiring(&mut self) {
        let mut i = 0;
        while i < self.retiring_encoders.len() {
            if self.retiring_encoders[i].is_finished() {
                let handle = self.retiring_encoders.swap_remove(i);
                let _ = handle.join();
            } else {
                i += 1;
            }
        }
    }

    fn stop_encoder_nonblocking(&mut self) {
        if let Some(mut encoder) = self.encoder.take() {
            let (closed, _) = mpsc::sync_channel(1);
            encoder.jobs = closed;
            if let Some(handle) = encoder.handle.take() {
                self.retiring_encoders.push(handle);
            }
        }
        self.encoder_config = None;
        self.failed_encoder_config = None;
    }

    /// A game image was registered; `fd` is a duplicate the host keeps.
    pub fn on_register(&mut self, msg: &RegisterImageMsg, fd: OwnedFd) {
        self.eyes
            .retain(|(known, _)| known.image_id != msg.image_id);
        if self.eyes.len() >= MAX_REMEMBERED_EYES {
            if let Some((evicted, _)) = self.eyes.pop_front() {
                if let Some(renderer) = self.renderer.as_mut() {
                    let _ = renderer.unregister_eye(evicted.image_id);
                }
            }
        }
        self.eyes.push_back((*msg, fd));
        if let Some(renderer) = self.renderer.as_mut() {
            let _ = renderer.unregister_eye(msg.image_id);
        }
    }

    /// A game image was unregistered.
    pub fn on_unregister(&mut self, image_id: u64) {
        self.eyes.retain(|(known, _)| known.image_id != image_id);
        if let Some(renderer) = self.renderer.as_mut() {
            let _ = renderer.unregister_eye(image_id);
        }
    }

    /// The game disconnected: drop remembered eye fds and imported textures.
    pub fn on_disconnect(&mut self) {
        let ids: Vec<u64> = self.eyes.drain(..).map(|(m, _)| m.image_id).collect();
        if let Some(renderer) = self.renderer.as_mut() {
            for id in ids {
                let _ = renderer.unregister_eye(id);
            }
        }
        self.camera.reset();
        self.pacer.reset();
    }

    /// Stops drawing and frees GPU resources when neither clips nor OBS wants them.
    pub fn poll_idle(&mut self) {
        self.reap_retiring();
        let settings = self.link.settings();
        if !settings.spectator_wanted(self.link.obs_connected()) {
            self.stop();
            self.failed_canvas_size = None;
            self.failed_encoder_config = None;
        }
    }

    /// Stops drawing and frees the GPU resources without blocking the frame thread.
    fn stop(&mut self) {
        if self.renderer.is_some() || self.encoder.is_some() {
            self.stop_encoder_nonblocking();
            self.active_canvas_generation.store(0, Ordering::Release);
            self.link.mirror().invalidate_generation();
            self.renderer = None;
            self.canvas_size = None;
            self.camera.reset();
            self.pacer.reset();
        }
    }

    /// After a published frame: draws the stable view of `left` (rendered
    /// with head orientation `head`) when a spectator frame is due.
    pub fn on_frame(&mut self, left: &SubmitEyeMsg, head: [f32; 4], pts_ns: u64) {
        self.reap_retiring();
        let settings = self.link.settings();
        if !settings.spectator_wanted(self.link.obs_connected()) {
            self.stop();
            self.failed_canvas_size = None;
            self.failed_encoder_config = None;
            return;
        }
        if !self.pacer.take(pts_ns) {
            return;
        }
        let (width, height) = settings.spectator_size();
        if self.failed_canvas_size == Some((width, height)) {
            return;
        }
        if self.canvas_size != Some((width, height)) {
            if let Err(error) = self.configure_canvases(width, height) {
                eprintln!("snail-server: spectator view disabled: {error}");
                self.stop();
                self.failed_canvas_size = Some((width, height));
                return;
            }
            self.failed_canvas_size = None;
        }
        if settings.clips_enabled {
            let enc_cfg = EncoderConfig {
                canvas_generation: self.canvas_generation,
                width,
                height,
                codec: match settings.clip_config().codec {
                    snail_clip::VideoCodec::Hevc => VaapiCodec::Hevc,
                    snail_clip::VideoCodec::H264 => VaapiCodec::H264,
                    snail_clip::VideoCodec::Av1 => VaapiCodec::Av1,
                },
                bitrate_kbps: settings.bitrate_kbps(),
            };
            if self
                .encoder
                .as_ref()
                .is_some_and(|e| e.failed.load(Ordering::Acquire))
            {
                self.failed_encoder_config = Some(enc_cfg);
                self.stop_encoder_nonblocking();
            } else if self.failed_encoder_config != Some(enc_cfg)
                && self.encoder_config != Some(enc_cfg)
            {
                if let Err(error) = self.configure_encoder(enc_cfg) {
                    eprintln!("snail-server: clip encoder disabled: {error}");
                    self.stop_encoder_nonblocking();
                    self.failed_encoder_config = Some(enc_cfg);
                } else {
                    self.failed_encoder_config = None;
                }
            }
        } else {
            self.stop_encoder_nonblocking();
        }
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        if !renderer.has_eye(left.image_id) {
            let Some((msg, fd)) = self.eyes.iter().find(|(m, _)| m.image_id == left.image_id)
            else {
                return;
            };
            let Ok(dup) = fd.try_clone() else {
                return;
            };
            if renderer.register_eye(msg, dup).is_err() {
                return;
            }
        }
        let Some(slot) = (0..SPECTATOR_CANVAS_SLOTS)
            .map(|i| (self.next_slot + i) % SPECTATOR_CANVAS_SLOTS)
            .find(|&slot| self.refs[slot].load(Ordering::Acquire) == 0)
        else {
            self.busy_drops = self.busy_drops.saturating_add(1);
            return;
        };
        // The FOV the game rendered with (vrclient defaults, like SSW).
        let src_fov = CompositorRenderParams::default().left_fov_tan;
        let camera = self.camera.update(head, pts_ns);
        let view = SpectatorView {
            src_fov_tan: src_fov,
            out_fov_tan: spectator_fov(src_fov, width, height, SPECTATOR_FOV_ZOOM),
            camera_to_eye: camera_to_eye(head, camera),
        };
        let mirror = self.link.mirror();
        let read_back = mirror.wants_pixels();
        let rendered = if read_back {
            renderer.render_and_read(left, &view, slot, &mut self.pixels)
        } else {
            renderer.render(left, &view, slot)
        };
        if let Err(error) = rendered {
            eprintln!("snail-server: spectator render failed: {error:?}");
            return;
        }
        self.next_slot = (slot + 1) % SPECTATOR_CANVAS_SLOTS;
        self.link.note_spectator_frame();
        if let Some(renderer) = self.renderer.as_ref() {
            mirror.publish(
                renderer,
                self.canvas_generation,
                slot,
                pts_ns,
                read_back.then_some(self.pixels.as_slice()),
            );
        }
        if !settings.clips_enabled {
            return;
        }
        let Some(encoder) = self.encoder.as_ref() else {
            return;
        };
        if encoder.failed.load(Ordering::Acquire) {
            return;
        }
        self.refs[slot].fetch_add(1, Ordering::AcqRel);
        let guard = CanvasSlotGuard {
            refs: Arc::clone(&self.refs),
            slot,
        };
        let job = EncodeJob::Frame {
            canvas_generation: self.canvas_generation,
            guard,
            pts_ns,
        };
        let _ = encoder.jobs.try_send(job);
    }

    fn configure_canvases(&mut self, width: u32, height: u32) -> Result<(), String> {
        let next_gen = self.canvas_generation.wrapping_add(1).max(1);
        // Signal encoder to ignore old-generation frames before resizing canvases,
        // and release any stale OBS holds from the canvas ring.
        self.active_canvas_generation
            .store(next_gen, Ordering::Release);
        self.link.mirror().invalidate_generation();
        if let Some(renderer) = self.renderer.as_mut() {
            renderer
                .resize(width, height)
                .map_err(|e| format!("{e:?}"))?;
        } else {
            self.renderer = Some(
                SpectatorRenderer::new(&self.gpu, width, height)
                    .map_err(|e| format!("{e:?}"))?,
            );
        }
        self.canvas_generation = next_gen;
        self.canvas_size = Some((width, height));
        self.camera.reset();
        Ok(())
    }

    fn configure_encoder(&mut self, config: EncoderConfig) -> Result<(), String> {
        let renderer = self
            .renderer
            .as_ref()
            .ok_or_else(|| "no spectator renderer".to_owned())?;
        let canvases = (0..SPECTATOR_CANVAS_SLOTS)
            .map(|slot| renderer.export_canvas(slot, CANVAS_IMAGE_BASE + slot as u64))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("{e:?}"))?;
        if self.encoder.is_none() {
            self.encoder = Some(spawn_encoder(
                self.gpu.clone(),
                self.render_node.clone(),
                self.link.clone(),
                Arc::clone(&self.active_canvas_generation),
            )?);
        }
        let encoder = self.encoder.as_ref().expect("encoder");
        if let Ok(mut pending) = encoder.pending_config.lock() {
            *pending = Some(PendingEncoderConfig {
                canvas_generation: config.canvas_generation,
                canvases,
                width: config.width,
                height: config.height,
                codec: config.codec,
                bitrate_kbps: config.bitrate_kbps,
            });
        }
        match encoder.jobs.try_send(EncodeJob::Configure) {
            Ok(()) | Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => {
                return Err("clip encoder thread stopped".to_owned());
            }
        }
        self.encoder_config = Some(config);
        Ok(())
    }
}

fn spawn_encoder(
    gpu: GpuDevice,
    render_node: PathBuf,
    link: StreamersLink,
    active_canvas_generation: Arc<AtomicU64>,
) -> Result<EncoderThread, String> {
    // One frame queued while one encodes; more would only add latency.
    let (jobs, receiver) = mpsc::sync_channel(2);
    let pending_config = Arc::new(Mutex::new(None));
    let failed = Arc::new(AtomicBool::new(false));
    let thread_pending = Arc::clone(&pending_config);
    let thread_failed = Arc::clone(&failed);
    let handle = thread::Builder::new()
        .name("snailxr-spectator-enc".into())
        .spawn(move || {
            encoder_loop(
                &gpu,
                &render_node,
                &link,
                &active_canvas_generation,
                &thread_pending,
                &thread_failed,
                &receiver,
            )
        })
        .map_err(|e| format!("spawn clip encoder: {e}"))?;
    Ok(EncoderThread {
        jobs,
        pending_config,
        failed,
        handle: Some(handle),
    })
}

fn apply_pending_config(
    gpu: &GpuDevice,
    render_node: &std::path::Path,
    pending_config: &Mutex<Option<PendingEncoderConfig>>,
    failed: &AtomicBool,
    session: &mut Option<ZeroCopyVideoSession>,
    generation: &mut u64,
    frames_since_idr: &mut u32,
) {
    let Ok(mut guard) = pending_config.lock() else {
        return;
    };
    let Some(cfg) = guard.take() else {
        return;
    };
    drop(guard);
    *generation = cfg.canvas_generation;
    *session = None;
    *frames_since_idr = u32::MAX;
    match ZeroCopyVideoSession::open_with_codec(
        gpu,
        render_node,
        cfg.codec,
        cfg.width,
        cfg.height,
        SPECTATOR_FPS,
        cfg.bitrate_kbps.saturating_mul(1_000),
    ) {
        Ok(mut opened) => {
            opened.set_sampling(
                SamplingFilter::Bypass,
                snail_gpu::ResampleQuality::Bilinear,
                0,
            );
            let registered = cfg
                .canvases
                .into_iter()
                .all(|(msg, fd)| opened.register_image(&msg, fd).is_ok());
            if registered {
                *session = Some(opened);
                failed.store(false, Ordering::Release);
            } else {
                eprintln!("snail-server: clip encoder could not import the canvases");
                failed.store(true, Ordering::Release);
            }
        }
        Err(error) => {
            eprintln!("snail-server: clip encoder open failed: {error}");
            failed.store(true, Ordering::Release);
        }
    }
}

fn encoder_loop(
    gpu: &GpuDevice,
    render_node: &std::path::Path,
    link: &StreamersLink,
    active_canvas_generation: &AtomicU64,
    pending_config: &Mutex<Option<PendingEncoderConfig>>,
    failed: &AtomicBool,
    jobs: &Receiver<EncodeJob>,
) {
    let mut session: Option<ZeroCopyVideoSession> = None;
    let mut generation = 0_u64;
    let mut frames_since_idr = u32::MAX;
    let mut frame_number = 1_u64;
    while let Ok(job) = jobs.recv() {
        apply_pending_config(
            gpu,
            render_node,
            pending_config,
            failed,
            &mut session,
            &mut generation,
            &mut frames_since_idr,
        );
        if let EncodeJob::Frame {
            canvas_generation,
            guard,
            pts_ns,
        } = job
        {
            if canvas_generation == generation
                && active_canvas_generation.load(Ordering::Acquire) == canvas_generation
            {
                if let Some(session) = session.as_mut() {
                    let idr = frames_since_idr >= SPECTATOR_FPS - 1;
                    let params = CompositorRenderParams {
                        desktop: Some(DesktopCompose::whole(
                            CANVAS_IMAGE_BASE + guard.slot as u64,
                        )),
                        ..CompositorRenderParams::default()
                    };
                    match session.compose_and_encode_composited_gop(
                        None,
                        None,
                        None,
                        None,
                        FrameId::new(frame_number),
                        TimestampNs::new(ClockDomain::Pc, pts_ns.max(1)),
                        &params,
                        true,
                        idr,
                    ) {
                        Ok((au, _)) => {
                            frame_number = frame_number.wrapping_add(1).max(1);
                            let keyframe =
                                matches!(au.dependency, AccessUnitDependency::Independent);
                            frames_since_idr = if keyframe {
                                0
                            } else {
                                frames_since_idr.saturating_add(1)
                            };
                            link.clips().push_video(pts_ns, keyframe, au.bytes);
                        }
                        Err(error) => {
                            eprintln!("snail-server: clip encode failed: {error}");
                            frames_since_idr = u32::MAX;
                        }
                    }
                }
            }
            drop(guard);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streamers::{ClipService, StreamersSettings};
    use snail_gpu::ExportedDmaBufRgba;
    use snail_protocol::{ClipCodec, ClipResult};
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// Whole PC path on real hardware, without a game: a synthetic eye goes
    /// through the stable camera, the canvas ring, the clip encoder thread and
    /// the ring, and comes out as a clip that ffprobe reads.
    #[test]
    fn synthetic_eye_becomes_an_h264_clip_on_hardware() {
        synthetic_eye_clip(ClipCodec::H264, VaapiCodec::H264, "h264");
    }

    #[test]
    fn synthetic_eye_becomes_an_av1_clip_on_hardware() {
        synthetic_eye_clip(ClipCodec::Av1, VaapiCodec::Av1, "av1");
    }

    fn synthetic_eye_clip(codec: ClipCodec, vaapi: VaapiCodec, codec_name: &str) {
        let render_node = std::path::Path::new("/dev/dri/renderD128");
        let ffprobe_ok = Command::new("ffprobe")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !render_node.exists() || !ffprobe_ok {
            return;
        }
        let Ok(gpu) = GpuDevice::create_external() else {
            return;
        };
        if !snail_gpu::supports_zero_copy_codec(render_node, vaapi) {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "snailxr-spectator-{codec_name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let link = StreamersLink::new(ClipService::start(dir.clone()).unwrap(), codec.bit());
        link.set_settings(StreamersSettings {
            clips_enabled: true,
            codec,
            clip_seconds: 0, // 10 s
            resolution: 0,   // 720p
            ..StreamersSettings::default()
        })
        .unwrap();

        let (w, h) = (1_024_u32, 1_024_u32);
        let eye_pixels: Vec<u8> = (0..h)
            .flat_map(|y| {
                (0..w)
                    .flat_map(move |x| [(x / 4) as u8, (y / 4) as u8, ((x ^ y) & 0xff) as u8, 255])
            })
            .collect();
        let eye = ExportedDmaBufRgba::create_and_upload(&gpu, w, h, &eye_pixels).unwrap();
        let (msg, fd) = eye.export_dmabuf(42).unwrap();
        let mut host = SpectatorHost::new(gpu.clone(), render_node.to_path_buf(), link.clone());
        host.on_register(&msg, fd);
        let left = SubmitEyeMsg {
            frame_id: 0,
            eye: 0,
            image_id: 42,
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
            pose_sequence: 0,
            submitted_at_pc_ns: 0,
            has_acquire_sync_fd: false,
            render_work_ns: 0,
            deadline_missed: false,
        };
        // 4 s at 90 Hz with a slow head sweep and a little tremor.
        let start = 10_000_000_000_u64;
        for i in 0..360_u64 {
            let yaw = (i as f32 * 0.002).sin() * 0.3 + (i as f32 * 0.9).sin() * 0.004;
            let head = [0.0, yaw.sin(), 0.0, yaw.cos()];
            host.on_frame(&left, head, start + i * 11_111_111);
            // Real time for the encoder thread (≈ 90 Hz).
            std::thread::sleep(Duration::from_millis(4));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while link.clips().status().buffered_ms < 3_000 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            link.clips().status().buffered_ms >= 3_000,
            "{:?}",
            link.clips().status()
        );
        assert_eq!(link.clips().request_save(7), ClipResult::Accepted);
        let deadline = Instant::now() + Duration::from_secs(60);
        let result = loop {
            if let Some(result) = link.clips().take_results().into_iter().next() {
                break result;
            }
            assert!(Instant::now() < deadline, "clip not written in time");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(result, (7, ClipResult::Saved));
        let file = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "mp4" || e == "mov"))
            .expect("clip file");
        let out = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-count_frames",
                "-select_streams",
                "v:0",
                "-show_entries",
            ])
            .arg("stream=codec_name,width,height,nb_read_frames")
            .args(["-of", "default=nw=1"])
            .arg(&file)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let dec = Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(&file)
            .args(["-f", "null", "-"])
            .output()
            .unwrap();
        let dec_err = String::from_utf8_lossy(&dec.stderr);
        assert!(
            dec.status.success() && dec_err.trim().is_empty(),
            "ffmpeg decode {codec_name}: {dec_err}"
        );
        assert!(text.contains(&format!("codec_name={codec_name}")), "{text}");
        assert!(
            text.contains("width=1280") && text.contains("height=720"),
            "{text}"
        );
        let frames: u32 = text
            .lines()
            .find_map(|l| l.strip_prefix("nb_read_frames="))
            .and_then(|v| v.parse().ok())
            .unwrap();
        // 4 s decimated to 60 fps, starting at a keyframe: about 3–4 s.
        assert!((170..=245).contains(&frames), "{frames} frames");
        assert_eq!(host.busy_drops, 0);
        drop(host);
        link.clips().shutdown();
        // SNAILXR_KEEP_TEST_CLIP=1 keeps the clip to look at it.
        if std::env::var_os("SNAILXR_KEEP_TEST_CLIP").is_some() {
            eprintln!("KEPT {}", file.display());
        } else {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
