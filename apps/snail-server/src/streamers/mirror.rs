//! OBS mirror on the server (RFC-0010 §3.5, ADR-0013, plan STR-5).
//!
//! - [`MirrorHub`]: shared by the frame host thread, which publishes each new
//!   spectator canvas, and the mirror thread. It knows the one connected OBS,
//!   which canvases it holds, and counts what it delivers.
//! - [`MirrorHost`]: the mirror thread. While the mirror setting is on it
//!   listens on `spectator.sock`, accepts a single OBS (a second one gets
//!   `Bye{Busy}`), reads its `Release`s and reports the state to the link.
//!
//! The frame thread never blocks on OBS: messages go out non-blocking and a
//! frame that does not fit is simply skipped.

use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use snail_gpu::{SpectatorRenderer, SPECTATOR_CANVAS_SLOTS};
use snail_local_ipc::mirror::{
    create_shm_buffer, MirrorByeReason, MirrorConfig, MirrorConnection, MirrorListener,
    MirrorMessage, MirrorMode, DRM_FORMAT_ABGR8888, MIRROR_CAP_DMABUF, MIRROR_CAP_SHM,
};

use super::pacer::SPECTATOR_FPS;

/// Users of each canvas: the clip encoder and OBS.
pub type CanvasRefs = Arc<[AtomicU32; SPECTATOR_CANVAS_SLOTS]>;

/// Image ids of the canvases exported to OBS (any value; OBS only sees fds).
const MIRROR_IMAGE_BASE: u64 = 0x4000_0000_4d49_0000;

struct Client {
    conn: Arc<MirrorConnection>,
    caps: u32,
    /// Generation whose buffers OBS has.
    generation: Option<u32>,
    mode: MirrorMode,
    /// SHM buffers (SHM mode only).
    shm: Vec<File>,
    held: [bool; SPECTATOR_CANVAS_SLOTS],
    sequence: u64,
    /// Frames sent in the current one-second window, and its start.
    window: (Instant, u32),
    fps_x10: u16,
    dead: bool,
}

#[derive(Default)]
struct HubState {
    client: Option<Client>,
}

/// State shared by the frame thread and the mirror thread.
#[derive(Clone)]
pub struct MirrorHub {
    state: Arc<Mutex<HubState>>,
    refs: CanvasRefs,
}

impl Default for MirrorHub {
    fn default() -> Self {
        Self {
            state: Arc::default(),
            refs: Arc::new(std::array::from_fn(|_| AtomicU32::new(0))),
        }
    }
}

impl MirrorHub {
    /// Users of each canvas (shared with the spectator and the clip encoder).
    pub fn refs(&self) -> CanvasRefs {
        Arc::clone(&self.refs)
    }

    /// OBS is connected.
    pub fn connected(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.client.as_ref().is_some_and(|c| !c.dead))
    }

    /// Frames per second delivered to OBS × 10.
    pub fn fps_x10(&self) -> u16 {
        self.state
            .lock()
            .ok()
            .and_then(|state| {
                let c = state.client.as_ref().filter(|c| !c.dead)?;
                (c.window.0.elapsed() < Duration::from_secs(2)).then_some(c.fps_x10)
            })
            .unwrap_or(0)
    }

    /// The connected OBS reads shared memory: the frame thread must read the
    /// pictures back ([`SpectatorRenderer::render_and_read`]).
    pub fn wants_pixels(&self) -> bool {
        self.state.lock().is_ok_and(|state| {
            state
                .client
                .as_ref()
                .is_some_and(|c| !c.dead && c.caps & MIRROR_CAP_DMABUF == 0)
        })
    }

    /// Frame thread: canvas `slot` of `renderer` (configuration
    /// `generation`) holds a new picture at `pts_ns`; `pixels` is its
    /// readback when [`Self::wants_pixels`].
    pub fn publish(
        &self,
        renderer: &SpectatorRenderer,
        generation: u64,
        slot: usize,
        pts_ns: u64,
        pixels: Option<&[u8]>,
    ) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let Some(client) = state.client.as_mut().filter(|c| !c.dead) else {
            return;
        };
        let generation = generation as u32;
        if client.generation != Some(generation) {
            self.release_all(client);
            if let Err(error) = configure(client, renderer, generation) {
                eprintln!("snail-server: OBS mirror: {error}");
                client.dead = true;
                return;
            }
        }
        if client.held[slot] {
            // OBS still reads this canvas; the spectator should not have
            // drawn it. Skip rather than tear.
            return;
        }
        if client.mode == MirrorMode::Shm {
            let Some(pixels) = pixels else {
                return;
            };
            let (w, h) = renderer.size();
            let expected = (u64::from(w) * u64::from(h) * 4) as usize;
            if pixels.len() != expected {
                return;
            }
            let copied = client.shm[slot]
                .write_all_at(pixels, 0)
                .map_err(|e| e.to_string());
            if let Err(error) = copied {
                eprintln!("snail-server: OBS mirror copy failed: {error}");
                client.dead = true;
                return;
            }
        }
        client.sequence += 1;
        let frame = MirrorMessage::Frame {
            generation,
            slot: slot as u32,
            sequence: client.sequence,
            pts_ns,
        };
        match client.conn.send(&frame, None, true) {
            Ok(true) => {
                client.held[slot] = true;
                self.refs[slot].fetch_add(1, Ordering::AcqRel);
                let (start, count) = &mut client.window;
                *count += 1;
                let elapsed = start.elapsed();
                if elapsed >= Duration::from_secs(1) {
                    client.fps_x10 =
                        (f64::from(*count) * 10.0 / elapsed.as_secs_f64()).round() as u16;
                    *start = Instant::now();
                    *count = 0;
                }
            }
            Ok(false) => {}
            Err(_) => client.dead = true,
        }
    }

    /// Whether OBS holds canvas `slot`.
    pub fn holds(&self, slot: usize) -> bool {
        self.state.lock().is_ok_and(|state| {
            state
                .client
                .as_ref()
                .is_some_and(|client| client.held.get(slot).copied().unwrap_or(false))
        })
    }

    fn release_all(&self, client: &mut Client) {
        for (slot, held) in client.held.iter_mut().enumerate() {
            if std::mem::take(held) {
                self.refs[slot].fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    fn release(&self, generation: u32, slot: u32) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if let Some(client) = state.client.as_mut() {
            let slot = slot as usize;
            if client.generation == Some(generation)
                && slot < SPECTATOR_CANVAS_SLOTS
                && std::mem::take(&mut client.held[slot])
            {
                self.refs[slot].fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    fn attach(&self, conn: MirrorConnection, caps: u32) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if let Some(mut old) = state.client.take() {
            self.release_all(&mut old);
        }
        state.client = Some(Client {
            conn: Arc::new(conn),
            caps,
            generation: None,
            mode: MirrorMode::DmaBuf,
            shm: Vec::new(),
            held: [false; SPECTATOR_CANVAS_SLOTS],
            sequence: 0,
            window: (Instant::now(), 0),
            fps_x10: 0,
            dead: false,
        });
    }

    /// Releases any held slots and forces the next `publish` to resend `Config`
    /// and `Buffer`s (called when canvases are resized or stopped).
    pub fn invalidate_generation(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if let Some(mut client) = state.client.take() {
            self.release_all(&mut client);
            client.generation = None;
            state.client = Some(client);
        }
    }

    /// Drops the client (and everything it held); `bye` is sent first.
    fn detach(&self, bye: Option<MirrorByeReason>) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if let Some(mut client) = state.client.take() {
            if let Some(reason) = bye {
                // Drain unread Release packets so Linux AF_UNIX does not reset
                // the socket with ECONNRESET and swallow our Bye message.
                while matches!(client.conn.recv(Duration::ZERO), Ok(Some(_))) {}
                let _ = client.conn.send(&MirrorMessage::Bye { reason }, None, true);
                client.conn.shutdown_write();
            }
            self.release_all(&mut client);
        }
    }

    fn client_conn(&self) -> Option<(Arc<MirrorConnection>, bool)> {
        let state = self.state.lock().ok()?;
        state
            .client
            .as_ref()
            .map(|client| (Arc::clone(&client.conn), client.dead))
    }
}

/// Sends `Config` and one `Buffer` per canvas for `generation`.
fn configure(
    client: &mut Client,
    renderer: &SpectatorRenderer,
    generation: u32,
) -> Result<(), String> {
    let (width, height) = renderer.size();
    let mode = if client.caps & MIRROR_CAP_DMABUF != 0 {
        MirrorMode::DmaBuf
    } else if client.caps & MIRROR_CAP_SHM != 0 {
        MirrorMode::Shm
    } else {
        let _ = client.conn.send(
            &MirrorMessage::Bye {
                reason: MirrorByeReason::Unsupported,
            },
            None,
            true,
        );
        return Err("OBS can import neither DMA-BUF nor this GPU's shared memory".into());
    };
    let mut fds: Vec<OwnedFd> = Vec::with_capacity(SPECTATOR_CANVAS_SLOTS);
    let (stride, offset, size, modifier) = match mode {
        MirrorMode::DmaBuf => {
            let mut layout: Option<(u32, u32, u64, u64)> = None;
            for slot in 0..SPECTATOR_CANVAS_SLOTS {
                let (msg, fd) = renderer
                    .export_canvas(slot, MIRROR_IMAGE_BASE + slot as u64)
                    .map_err(|e| format!("export canvas: {e:?}"))?;
                if msg.plane_count != 1 {
                    return Err(format!("unexpected canvas plane_count {}", msg.plane_count));
                }
                let next = (
                    msg.strides[0],
                    msg.offsets[0],
                    msg.mem_size,
                    msg.drm_modifier,
                );
                if let Some(prev) = layout {
                    if prev != next {
                        return Err("inconsistent canvas DMA-BUF layout across slots".into());
                    }
                } else {
                    layout = Some(next);
                }
                fds.push(fd);
            }
            client.shm.clear();
            layout.unwrap_or((0, 0, 0, 0))
        }
        MirrorMode::Shm => {
            let size = u64::from(width) * u64::from(height) * 4;
            client.shm.clear();
            for _ in 0..SPECTATOR_CANVAS_SLOTS {
                let file = create_shm_buffer(size).map_err(|e| format!("memfd: {e}"))?;
                fds.push(OwnedFd::from(file.try_clone().map_err(|e| e.to_string())?));
                client.shm.push(file);
            }
            (width * 4, 0, size, 0)
        }
    };
    let config = MirrorConfig {
        generation,
        width,
        height,
        drm_fourcc: DRM_FORMAT_ABGR8888,
        modifier,
        stride,
        offset,
        size,
        slots: SPECTATOR_CANVAS_SLOTS as u32,
        mode,
        fps: SPECTATOR_FPS,
    };
    // Never block the VR frame thread on OBS: nonblocking send, fail on WouldBlock.
    let send = |message: &MirrorMessage, fd: Option<&OwnedFd>| -> Result<(), String> {
        match client.conn.send(message, fd, true) {
            Ok(true) => Ok(()),
            Ok(false) => Err("OBS socket buffer full during configure".into()),
            Err(e) => Err(format!("send to OBS: {e}")),
        }
    };
    send(&MirrorMessage::Config(config), None)?;
    for (slot, fd) in fds.iter().enumerate() {
        send(
            &MirrorMessage::Buffer {
                generation,
                slot: slot as u32,
            },
            Some(fd),
        )?;
    }
    client.generation = Some(generation);
    client.mode = mode;
    Ok(())
}

/// The mirror thread.
pub struct MirrorHost {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MirrorHost {
    /// Serves `path` for `link` (listening only while the mirror is on).
    pub fn start(link: super::StreamersLink, path: PathBuf) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("snailxr-mirror".into())
            .spawn(move || run(&link, &path, &thread_stop))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for MirrorHost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn finish_busy(conn: &MirrorConnection) {
    let _ = conn.send(
        &MirrorMessage::Bye {
            reason: MirrorByeReason::Busy,
        },
        None,
        true,
    );
    conn.shutdown_write();
}

fn finish_primary(hub: &MirrorHub, link: &super::StreamersLink, conn: MirrorConnection, caps: u32) {
    if caps & (MIRROR_CAP_DMABUF | MIRROR_CAP_SHM) != 0 {
        println!("MIRROR OBS connected (caps {caps:#x})");
        hub.attach(conn, caps);
        link.set_mirror_state(true, true, 0);
    } else {
        let _ = conn.send(
            &MirrorMessage::Bye {
                reason: MirrorByeReason::Unsupported,
            },
            None,
            true,
        );
        conn.shutdown_write();
    }
}

fn run(link: &super::StreamersLink, path: &std::path::Path, stop: &AtomicBool) {
    let hub = link.mirror();
    let mut listener: Option<MirrorListener> = None;
    let mut bind_warned = false;
    let mut next_bind_retry = Instant::now();
    let mut pending_primary: Option<(MirrorConnection, Instant)> = None;
    let mut pending_busy: Vec<(MirrorConnection, Instant)> = Vec::new();
    while !stop.load(Ordering::Acquire) {
        let enabled = link.settings().mirror_enabled;
        if !enabled {
            pending_primary = None;
            for (conn, _) in pending_busy.drain(..) {
                let _ = conn.send(
                    &MirrorMessage::Bye {
                        reason: MirrorByeReason::MirrorOff,
                    },
                    None,
                    true,
                );
            }
            if listener.is_some() {
                let _ = std::fs::remove_file(path);
                listener = None;
            }
            hub.detach(Some(MirrorByeReason::MirrorOff));
            link.set_mirror_state(false, false, 0);
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        if listener.is_none() {
            if Instant::now() < next_bind_retry {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            match MirrorListener::bind(path) {
                Ok(bound) => {
                    println!("MIRROR OBS socket {}", path.display());
                    listener = Some(bound);
                    bind_warned = false;
                }
                Err(error) => {
                    if !bind_warned {
                        eprintln!("warning: OBS mirror socket {}: {error}", path.display());
                        bind_warned = true;
                    }
                    next_bind_retry = Instant::now() + Duration::from_secs(1);
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
            }
        }
        while let Some(conn) = listener.as_ref().and_then(|l| l.accept().ok().flatten()) {
            if hub.connected() || pending_primary.is_some() {
                match conn.recv(Duration::ZERO) {
                    Ok(Some(_)) | Err(_) => finish_busy(&conn),
                    Ok(None) if pending_busy.len() < 4 => {
                        pending_busy.push((conn, Instant::now() + Duration::from_millis(200)));
                    }
                    Ok(None) => finish_busy(&conn),
                }
            } else {
                hub.detach(None);
                match conn.recv(Duration::ZERO) {
                    Ok(Some((MirrorMessage::Hello { caps }, _))) => {
                        finish_primary(&hub, link, conn, caps);
                    }
                    Ok(Some(_)) => {
                        let _ = conn.send(
                            &MirrorMessage::Bye {
                                reason: MirrorByeReason::Unsupported,
                            },
                            None,
                            true,
                        );
                    }
                    Ok(None) => {
                        pending_primary = Some((conn, Instant::now() + Duration::from_millis(500)));
                    }
                    Err(_) => {}
                }
            }
        }
        // Poll pending handshakes non-blockingly so active OBS Release reads never stall.
        let mut idx = 0;
        while idx < pending_busy.len() {
            let (conn, deadline) = &pending_busy[idx];
            let done = match conn.recv(Duration::ZERO) {
                Ok(Some(_)) | Err(_) => true,
                Ok(None) => Instant::now() >= *deadline,
            };
            if done {
                let (conn, _) = pending_busy.swap_remove(idx);
                finish_busy(&conn);
            } else {
                idx += 1;
            }
        }
        if let Some((conn, deadline)) = pending_primary.take() {
            match conn.recv(Duration::ZERO) {
                Ok(Some((MirrorMessage::Hello { caps }, _))) => {
                    finish_primary(&hub, link, conn, caps);
                }
                Ok(Some(_)) => {
                    let _ = conn.send(
                        &MirrorMessage::Bye {
                            reason: MirrorByeReason::Unsupported,
                        },
                        None,
                        true,
                    );
                }
                Ok(None) if Instant::now() < deadline => {
                    pending_primary = Some((conn, deadline));
                }
                Ok(None) | Err(_) => {
                    let _ = conn.send(
                        &MirrorMessage::Bye {
                            reason: MirrorByeReason::Unsupported,
                        },
                        None,
                        true,
                    );
                }
            }
        }
        match hub.client_conn() {
            Some((_, true)) => {
                println!("MIRROR OBS disconnected");
                hub.detach(None);
            }
            Some((conn, false)) => {
                let wait = if pending_primary.is_some() || !pending_busy.is_empty() {
                    Duration::from_millis(2)
                } else {
                    Duration::from_millis(20)
                };
                match conn.recv(wait) {
                    Ok(Some((MirrorMessage::Release { generation, slot }, _))) => {
                        hub.release(generation, slot);
                        // Drain what else is waiting without sleeping.
                        loop {
                            match conn.recv(Duration::ZERO) {
                                Ok(Some((MirrorMessage::Release { generation, slot }, _))) => {
                                    hub.release(generation, slot);
                                }
                                Ok(Some(_)) | Err(_) => {
                                    println!("MIRROR OBS disconnected");
                                    hub.detach(None);
                                    break;
                                }
                                Ok(None) => break,
                            }
                        }
                    }
                    Ok(None) => {}
                    Ok(Some(_)) | Err(_) => {
                        println!("MIRROR OBS disconnected");
                        hub.detach(None);
                    }
                }
            }
            None => {
                let sleep_ms = if pending_primary.is_some() || !pending_busy.is_empty() {
                    5
                } else {
                    25
                };
                thread::sleep(Duration::from_millis(sleep_ms));
            }
        }
        link.set_mirror_state(true, hub.connected(), hub.fps_x10());
    }
    hub.detach(Some(MirrorByeReason::Shutdown));
    link.set_mirror_state(false, false, 0);
    if listener.is_some() {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streamers::spectator::SpectatorHost;
    use crate::streamers::{ClipService, StreamersLink, StreamersSettings};
    use snail_gpu::{ExportedDmaBufRgba, GpuDevice};
    use snail_local_ipc::SubmitEyeMsg;
    use std::os::unix::fs::PermissionsExt;

    fn private_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("snailxr-mirror-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn connect(path: &std::path::Path) -> MirrorConnection {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(conn) = MirrorConnection::connect(path, Duration::from_millis(200)) {
                return conn;
            }
            assert!(Instant::now() < deadline, "mirror socket never appeared");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// OBS side: reads the setup, then `frames` frames, releasing each
    /// previous slot like the plugin. Returns the config, the buffers and
    /// the slots seen.
    fn obs_session(
        conn: &MirrorConnection,
        frames: usize,
        mut drive: impl FnMut(),
    ) -> (MirrorConfig, Vec<OwnedFd>, Vec<u32>) {
        let mut config = None;
        let mut buffers = Vec::new();
        let mut slots = Vec::new();
        let mut held: Option<(u32, u32)> = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while slots.len() < frames {
            assert!(Instant::now() < deadline, "only {} frames", slots.len());
            drive();
            while let Some((message, fd)) = conn.recv(Duration::from_millis(1)).unwrap() {
                match message {
                    MirrorMessage::Config(c) => {
                        config = Some(c);
                        buffers.clear();
                    }
                    MirrorMessage::Buffer { .. } => buffers.push(fd.expect("buffer fd")),
                    MirrorMessage::Frame {
                        generation, slot, ..
                    } => {
                        if let Some((g, s)) = held.replace((generation, slot)) {
                            conn.send(
                                &MirrorMessage::Release {
                                    generation: g,
                                    slot: s,
                                },
                                None,
                                false,
                            )
                            .unwrap();
                        }
                        slots.push(slot);
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        (config.expect("config"), buffers, slots)
    }

    #[test]
    fn obs_gets_buffers_frames_and_a_second_obs_is_turned_away_on_hardware() {
        let Ok(gpu) = GpuDevice::create_external() else {
            return;
        };
        let dir = private_dir("hw");
        let path = dir.join(snail_local_ipc::mirror::MIRROR_SOCKET_NAME);
        let link = StreamersLink::new(ClipService::start(dir.join("clips")).unwrap(), 1);
        link.set_settings(StreamersSettings {
            mirror_enabled: true,
            resolution: 0, // 720p
            ..StreamersSettings::default()
        })
        .unwrap();
        let _host = MirrorHost::start(link.clone(), path.clone()).unwrap();

        // A 256×256 gradient eye.
        let pixels: Vec<u8> = (0..256_u32)
            .flat_map(|y| (0..256_u32).flat_map(move |x| [x as u8, y as u8, 77, 255]))
            .collect();
        let eye = ExportedDmaBufRgba::create_and_upload(&gpu, 256, 256, &pixels).unwrap();
        let (msg, fd) = eye.export_dmabuf(5).unwrap();
        let mut spectator =
            SpectatorHost::new(gpu.clone(), "/dev/dri/renderD128".into(), link.clone());
        spectator.on_register(&msg, fd);
        let left = SubmitEyeMsg {
            frame_id: 0,
            eye: 0,
            image_id: 5,
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
            pose_sequence: 0,
            submitted_at_pc_ns: 0,
            has_acquire_sync_fd: false,
            render_work_ns: 0,
            deadline_missed: false,
        };
        let mut pts = 1_000_000_000_u64;
        let mut drive = || {
            pts += 16_666_667;
            spectator.on_frame(&left, [0.0, 0.0, 0.0, 1.0], pts);
        };

        // SHM client: real pixels to check.
        let shm = connect(&path);
        shm.send(
            &MirrorMessage::Hello {
                caps: MIRROR_CAP_SHM,
            },
            None,
            false,
        )
        .unwrap();
        // A second OBS meanwhile is turned away.
        let deadline = Instant::now() + Duration::from_secs(3);
        while !link.obs_connected() {
            assert!(Instant::now() < deadline, "OBS never attached");
            drive();
            thread::sleep(Duration::from_millis(10));
        }
        let second = connect(&path);
        second
            .send(
                &MirrorMessage::Hello {
                    caps: MIRROR_CAP_DMABUF,
                },
                None,
                false,
            )
            .unwrap();
        match second.recv(Duration::from_secs(2)).unwrap() {
            Some((MirrorMessage::Bye { reason }, _)) => assert_eq!(reason, MirrorByeReason::Busy),
            other => panic!("{other:?}"),
        }

        let (config, buffers, slots) = obs_session(&shm, 20, &mut drive);
        assert_eq!(config.mode, MirrorMode::Shm);
        assert_eq!((config.width, config.height), (1_280, 720));
        assert_eq!(config.drm_fourcc, DRM_FORMAT_ABGR8888);
        assert_eq!(buffers.len(), SPECTATOR_CANVAS_SLOTS);
        // Releases come back: every slot is used, not just the first four.
        assert!(slots.len() == 20);
        // Centre pixel of the last frame = the eye's optical axis, which the
        // game's asymmetric field of view puts off the image centre.
        let [l, r, u, d] = snail_gpu::CompositorRenderParams::default().left_fov_tan;
        let axis = [-l / (r - l) * 256.0, u / (u - d) * 256.0];
        let last = *slots.last().unwrap() as usize;
        let file = File::from(buffers[last].try_clone().unwrap());
        let mut pixel = [0_u8; 4];
        let centre = (360 * 1_280 + 640) * 4;
        file.read_exact_at(&mut pixel, centre).unwrap();
        assert!(
            (f32::from(pixel[0]) - axis[0]).abs() <= 3.0,
            "{pixel:?} vs {axis:?}"
        );
        assert!(
            (f32::from(pixel[1]) - axis[1]).abs() <= 3.0,
            "{pixel:?} vs {axis:?}"
        );
        assert_eq!(pixel[3], 255);
        drop(shm);

        // A DMA-BUF client after it: zero-copy buffers of the canvases.
        let deadline = Instant::now() + Duration::from_secs(3);
        while link.obs_connected() {
            assert!(Instant::now() < deadline, "the SHM client never left");
            drive();
            thread::sleep(Duration::from_millis(10));
        }
        let dmabuf = connect(&path);
        dmabuf
            .send(
                &MirrorMessage::Hello {
                    caps: MIRROR_CAP_DMABUF,
                },
                None,
                false,
            )
            .unwrap();
        let (config, buffers, _) = obs_session(&dmabuf, 10, &mut drive);
        assert_eq!(config.mode, MirrorMode::DmaBuf);
        assert_eq!(config.modifier, 0, "linear canvases");
        assert!(config.stride >= 1_280 * 4);
        assert_eq!(buffers.len(), SPECTATOR_CANVAS_SLOTS);

        // Turning the mirror off says goodbye.
        link.set_settings(StreamersSettings::default()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let bye = loop {
            assert!(Instant::now() < deadline, "no goodbye");
            match dmabuf.recv(Duration::from_millis(50)) {
                Ok(Some((MirrorMessage::Bye { reason }, _))) => break reason,
                Ok(_) => {}
                Err(error) => panic!("{error}"),
            }
        };
        assert_eq!(bye, MirrorByeReason::MirrorOff);
        link.clips().shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The C client (`integrations/obs-snailxr`, the plugin's protocol code)
    /// against the real server, in both modes. Runs when
    /// `SNAILXR_MIRROR_PROBE` points at a built `snailxr-mirror-probe`.
    #[test]
    fn c_probe_reads_frames_on_hardware() {
        let Some(probe) = std::env::var_os("SNAILXR_MIRROR_PROBE") else {
            return;
        };
        let Ok(gpu) = GpuDevice::create_external() else {
            return;
        };
        for mode in ["--shm", "--dmabuf"] {
            let dir = private_dir(&format!("probe{mode}"));
            let path = dir.join(snail_local_ipc::mirror::MIRROR_SOCKET_NAME);
            let link = StreamersLink::new(ClipService::start(dir.join("clips")).unwrap(), 1);
            link.set_settings(StreamersSettings {
                mirror_enabled: true,
                resolution: 0,
                ..StreamersSettings::default()
            })
            .unwrap();
            let _host = MirrorHost::start(link.clone(), path.clone()).unwrap();
            let pixels: Vec<u8> = (0..256_u32)
                .flat_map(|y| (0..256_u32).flat_map(move |x| [x as u8, y as u8, 77, 255]))
                .collect();
            let eye = ExportedDmaBufRgba::create_and_upload(&gpu, 256, 256, &pixels).unwrap();
            let (msg, fd) = eye.export_dmabuf(5).unwrap();
            let mut spectator =
                SpectatorHost::new(gpu.clone(), "/dev/dri/renderD128".into(), link.clone());
            spectator.on_register(&msg, fd);
            let left = SubmitEyeMsg {
                frame_id: 0,
                eye: 0,
                image_id: 5,
                uv_bounds: [0.0, 0.0, 1.0, 1.0],
                pose_sequence: 0,
                submitted_at_pc_ns: 0,
                has_acquire_sync_fd: false,
                render_work_ns: 0,
                deadline_missed: false,
            };
            let sock_deadline = Instant::now() + Duration::from_secs(3);
            while !path.exists() {
                assert!(Instant::now() < sock_deadline, "mirror socket never appeared");
                thread::sleep(Duration::from_millis(10));
            }
            let mut child = std::process::Command::new(&probe)
                .args([mode, "--frames", "60"])
                .arg(&path)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut pts = 1_000_000_000_u64;
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                pts += 16_666_667;
                spectator.on_frame(&left, [0.0, 0.0, 0.0, 1.0], pts);
                thread::sleep(Duration::from_millis(16));
            };
            let mut out = String::new();
            std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut out).unwrap();
            eprintln!("{mode}:\n{out}");
            assert!(status.success(), "{mode}: {out}");
            assert!(out.contains("config 1280x720 fourcc=0x34324241"), "{out}");
            assert!(out.contains("frames 60"), "{out}");
            if mode == "--shm" {
                assert!(
                    out.contains("centre 137 123 77 255")
                        || out.contains("centre 137 124 77 255")
                        || out.contains("centre 136 123 77 255"),
                    "{out}"
                );
            }
            link.clips().shutdown();
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
