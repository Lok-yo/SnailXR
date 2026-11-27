//! Desktop mode (UX-11): the monitor captured by `snail-capture` (Canal C,
//! UX-10) becomes a mono stream whenever no VR application is connected.
//!
//! - [`DesktopLink`] is shared by the frame host and the control loop: the
//!   sources the headset may pick, which one it asked for, and whether the
//!   current session understands desktop content (`DESKTOP_V1`).
//! - [`DesktopCapture`] lives on the frame-host thread. It talks to the
//!   helper, imports the scanout buffers into the encoder's Vulkan device and
//!   hands out the newest captured frame.
//!
//! The helper only exports buffers; reading them happens here, in one
//! measured GPU pass that samples the buffer straight into the encoder's
//! NV12 surface right after the vblank (ADR-0010).

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use snail_gpu::{DesktopCompose, DesktopCursor, GpuDevice, ZeroCopyVideoSession};
use snail_local_ipc::{
    BufferInfo, CaptureClient, CaptureEvent, CaptureFrame, CaptureRequest, CaptureStatus,
    OutputInfo, RegisterImageMsg,
};
use snail_protocol::{
    DesktopLayerConfig, Sequence, Source, SourceKind, MAX_SOURCES, MAX_SOURCE_NAME_BYTES,
};

use crate::desktop_layer::LayerMailbox;

/// Image IDs of captured buffers in the encoder's image table. VR
/// applications and overlay uploads use other ranges.
const DESKTOP_IMAGE_BASE: u64 = 0x4000_0000_0000_0000;
/// Widest and tallest desktop stream (the server's advertised limits).
pub const MAX_DESKTOP_STREAM: (u32, u32) = (4_096, 2_160);
/// Wait between attempts to reach the helper.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(2);
/// Canal C events handled per frame-host turn.
const MAX_EVENTS_PER_POLL: usize = 32;

/// One monitor the headset may show.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopSource {
    /// The CRTC ID: nonzero and stable while the monitor stays connected.
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
    pub name: String,
}

impl DesktopSource {
    fn from_output(output: &OutputInfo) -> Self {
        let mut name = if output.name.is_empty() {
            format!("Monitor {}", output.crtc_id)
        } else {
            output.name.clone()
        };
        while name.len() > MAX_SOURCE_NAME_BYTES {
            name.pop();
        }
        Self {
            id: output.crtc_id,
            width: output.width,
            height: output.height,
            refresh_millihz: output.refresh_millihz,
            name,
        }
    }

    /// Wire form for a `SourceList`.
    pub fn wire(&self) -> Source<'_> {
        Source {
            id: self.id,
            kind: SourceKind::Monitor,
            width: self.width,
            height: self.height,
            refresh_millihz: self.refresh_millihz,
            name: &self.name,
        }
    }
}

/// What the control loop sends in a `SourceList`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SourceListing {
    /// Changes whenever `sources` or `active` change.
    pub revision: u64,
    pub sources: Vec<DesktopSource>,
    /// Source being streamed or about to be.
    pub active: Option<u32>,
}

/// In-VR desktop overlay pose and visibility reported by the headset
/// (`DESKTOP_OVERLAY_V1`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DesktopOverlayState {
    pub visible: bool,
    pub source_id: u32,
    pub position: [f32; 3],
    pub orientation: [f32; 4],
    pub size: [f32; 2],
}

impl Default for DesktopOverlayState {
    fn default() -> Self {
        Self {
            visible: false,
            source_id: 0,
            position: [0.0; 3],
            orientation: [0.0, 0.0, 0.0, 1.0],
            size: [1.4, 0.7875],
        }
    }
}

/// Size and bitrate of the desktop video (settings 22 and 23).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopVideoSettings {
    /// Output height, or `None` for the monitor's own size.
    pub target_height: Option<u32>,
    pub bitrate_kbps: u32,
}

impl Default for DesktopVideoSettings {
    fn default() -> Self {
        Self {
            target_height: None,
            bitrate_kbps: snail_protocol::DESKTOP_BITRATE_DEFAULT_KBPS,
        }
    }
}

#[derive(Debug, Default)]
struct LinkState {
    listing: SourceListing,
    requested: Option<u32>,
    session_desktop: bool,
    in_desktop: bool,
    overlay: DesktopOverlayState,
    last_overlay_sequence: Option<Sequence>,
    /// The session negotiated `DESKTOP_LAYER_V1`.
    session_layer: bool,
    /// Monotonic counter bumped on every `set_session_layer` call so the frame
    /// host always notices a new session even if it reconnects before the host
    /// closed the previous session's `LayerEncoder`.
    layer_session_generation: u64,
    /// Layer stream the frame host runs (`None` = composite into the eyes).
    layer: Option<DesktopLayerConfig>,
    /// `DesktopLayerStream` the control loop still has to send.
    unsent_layer: Option<Option<DesktopLayerConfig>>,
    video: DesktopVideoSettings,
}

/// State shared by the frame host and the control loop.
#[derive(Debug, Default)]
pub struct DesktopLink {
    state: Mutex<LinkState>,
    layer_frames: LayerMailbox,
}

impl DesktopLink {
    fn lock(&self) -> std::sync::MutexGuard<'_, LinkState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// The current session negotiated `DESKTOP_V1` (false between sessions).
    pub fn set_session_desktop(&self, desktop: bool) {
        let mut state = self.lock();
        state.session_desktop = desktop;
        if !desktop {
            state.requested = None;
            state.overlay = DesktopOverlayState::default();
            state.last_overlay_sequence = None;
            state.session_layer = false;
        }
    }

    /// The current session negotiated `DESKTOP_LAYER_V1` (false between
    /// sessions). A new session starts without a layer stream.
    pub fn set_session_layer(&self, layer: bool) {
        let mut state = self.lock();
        state.session_layer = layer;
        state.layer_session_generation = state.layer_session_generation.wrapping_add(1);
        state.unsent_layer = None;
        state.layer = None;
        drop(state);
        self.layer_frames.clear();
    }

    /// Generation incremented whenever the layer-capable session changes.
    pub fn layer_session_generation(&self) -> u64 {
        self.lock().layer_session_generation
    }

    /// The in-VR desktop should travel as its own layer stream: the session
    /// negotiated `DESKTOP_LAYER_V1` and the headset shows the desktop.
    pub fn layer_wanted(&self) -> bool {
        let state = self.lock();
        state.session_desktop && state.session_layer && state.overlay.visible
    }

    /// The frame host started (`Some`) or stopped (`None`) the layer stream;
    /// queues the `DesktopLayerStream` for the control loop.
    pub fn set_layer(&self, layer: Option<DesktopLayerConfig>) {
        let mut state = self.lock();
        if state.layer == layer {
            return;
        }
        state.layer = layer;
        state.unsent_layer = Some(layer);
        drop(state);
        self.layer_frames.clear();
    }

    /// The layer stream running now.
    pub fn layer(&self) -> Option<DesktopLayerConfig> {
        self.lock().layer
    }

    /// The `DesktopLayerStream` to send, if one is pending.
    pub fn take_unsent_layer(&self) -> Option<Option<DesktopLayerConfig>> {
        self.lock().unsent_layer.take()
    }

    /// Frames of the layer stream, from the frame host to the network thread.
    pub fn layer_frames(&self) -> &LayerMailbox {
        &self.layer_frames
    }

    /// Size and bitrate of the desktop video (settings 22 and 23).
    pub fn video_settings(&self) -> DesktopVideoSettings {
        self.lock().video
    }

    pub fn set_video_settings(&self, video: DesktopVideoSettings) {
        self.lock().video = video;
    }

    pub fn session_desktop(&self) -> bool {
        self.lock().session_desktop
    }

    /// The frame host streams desktop content right now.
    pub fn in_desktop(&self) -> bool {
        self.lock().in_desktop
    }

    /// Updates the in-VR desktop overlay pose and visibility (`DESKTOP_OVERLAY_V1`).
    pub fn set_overlay(&self, overlay: DesktopOverlayState) {
        let mut state = self.lock();
        state.overlay = overlay;
    }

    /// Sequence-checked overlay update shared by TCP and UDP handlers so stale
    /// in-flight UDP drag packets can never overwrite a newer TCP close or grab release.
    /// Returns `true` when applied.
    pub fn set_overlay_sequenced(
        &self,
        sequence: Sequence,
        overlay: DesktopOverlayState,
    ) -> bool {
        let mut state = self.lock();
        let newer = state
            .last_overlay_sequence
            .is_none_or(|last| sequence.is_newer_than(last));
        if !newer {
            return false;
        }
        state.last_overlay_sequence = Some(sequence);
        state.overlay = overlay;
        true
    }

    /// Latest in-VR desktop overlay state reported by the headset.
    pub fn overlay(&self) -> DesktopOverlayState {
        self.lock().overlay
    }

    /// True when the headset wants the desktop overlay composited inside VR.
    pub fn overlay_visible(&self) -> bool {
        let state = self.lock();
        state.session_desktop && state.overlay.visible
    }

    /// True when desktop pointer input (`POINTER_V1`) should be injected into `uinput`:
    /// either in standalone desktop mode or while the in-VR desktop overlay is open.
    pub fn pointer_active(&self) -> bool {
        let state = self.lock();
        state.in_desktop || (state.session_desktop && state.overlay.visible)
    }

    fn set_in_desktop(&self, in_desktop: bool) {
        self.lock().in_desktop = in_desktop;
    }

    /// Listing newer than `revision`, if any.
    pub fn listing_since(&self, revision: u64) -> Option<SourceListing> {
        let state = self.lock();
        (state.listing.revision != revision).then(|| state.listing.clone())
    }

    /// The headset asked for `source_id`. False when it is not listed.
    pub fn request(&self, source_id: u32) -> bool {
        let mut state = self.lock();
        let known = state
            .listing
            .sources
            .iter()
            .any(|source| source.id == source_id);
        if known {
            state.requested = Some(source_id);
        }
        known
    }

    pub fn take_request(&self) -> Option<u32> {
        self.lock().requested.take()
    }

    pub fn publish(&self, sources: Vec<DesktopSource>, active: Option<u32>) {
        let mut state = self.lock();
        if state.listing.sources != sources || state.listing.active != active {
            state.listing = SourceListing {
                revision: state.listing.revision.wrapping_add(1).max(1),
                sources,
                active,
            };
        }
    }
}

/// Encoded size for a `width x height` desktop: the same size when it fits
/// (one output pixel per desktop pixel), else scaled down to the limits.
/// Width is a multiple of 4 and height of 2, as the encoder needs.
pub fn desktop_stream_size(width: u32, height: u32) -> (u32, u32) {
    let (max_w, max_h) = MAX_DESKTOP_STREAM;
    let scale = (f64::from(max_w) / f64::from(width.max(1)))
        .min(f64::from(max_h) / f64::from(height.max(1)))
        .min(1.0);
    let w = (f64::from(width) * scale) as u32 / 4 * 4;
    let h = (f64::from(height) * scale) as u32 / 2 * 2;
    (w.max(64), h.max(64))
}

/// Buffer the helper registered and this side imported.
#[derive(Clone, Copy, Debug)]
struct Imported {
    image_id: u64,
    width: u32,
    height: u32,
}

/// Why the desktop cannot be shown; logged once per change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DesktopIssue {
    /// No helper listens on the socket.
    HelperMissing,
    Helper(CaptureStatus),
    /// A buffer format or modifier this GPU cannot sample.
    Unsupported(String),
    /// The helper stopped talking.
    Disconnected(String),
}

/// The newest frame ready to encode.
#[derive(Clone, Copy, Debug)]
pub struct DesktopFrame {
    pub compose: DesktopCompose,
}

/// Encoder sessions the captured buffers are imported into: the main stream
/// and, while it runs, the native desktop layer.
pub struct CaptureTargets<'a> {
    pub main: &'a mut ZeroCopyVideoSession,
    pub layer: Option<&'a mut ZeroCopyVideoSession>,
}

impl CaptureTargets<'_> {
    fn register(&mut self, msg: &RegisterImageMsg, fd: std::os::fd::OwnedFd) -> Result<(), String> {
        let layer_fd = match self.layer {
            Some(_) => Some(fd.try_clone().map_err(|error| error.to_string())?),
            None => None,
        };
        self.main
            .register_image(msg, fd)
            .map_err(|error| error.to_string())?;
        if let (Some(layer), Some(fd)) = (self.layer.as_deref_mut(), layer_fd) {
            if let Err(error) = layer.register_image(msg, fd) {
                let _ = self.main.unregister_image(msg.image_id);
                return Err(format!("desktop layer: {error}"));
            }
        }
        Ok(())
    }

    fn unregister(&mut self, image_id: u64) {
        let _ = self.main.unregister_image(image_id);
        if let Some(layer) = self.layer.as_deref_mut() {
            let _ = layer.unregister_image(image_id);
        }
    }

    fn unregister_batch(&mut self, image_ids: &[u64]) {
        let _ = self.main.unregister_images_batch(image_ids);
        if let Some(layer) = self.layer.as_deref_mut() {
            let _ = layer.unregister_images_batch(image_ids);
        }
    }
}

/// Frame-host side of Canal C.
pub struct DesktopCapture {
    socket: PathBuf,
    link: std::sync::Arc<DesktopLink>,
    client: Option<CaptureClient>,
    next_attempt: Instant,
    outputs: Vec<OutputInfo>,
    listing: Vec<OutputInfo>,
    /// Source chosen by the headset or the first lit monitor.
    selected: Option<u32>,
    /// CRTC the helper captures now, and at what rate.
    capturing: Option<(u32, u16)>,
    /// Earliest instant to retry `Start` after a helper error status.
    start_retry_after: Instant,
    imported: HashMap<u64, Imported>,
    latest: Option<DesktopFrame>,
    issue: Option<DesktopIssue>,
    warned_overlays: bool,
}

impl DesktopCapture {
    pub fn new(socket: PathBuf, link: std::sync::Arc<DesktopLink>) -> Self {
        let now = Instant::now();
        Self {
            socket,
            link,
            client: None,
            next_attempt: now,
            outputs: Vec::new(),
            listing: Vec::new(),
            selected: None,
            capturing: None,
            start_retry_after: now,
            imported: HashMap::new(),
            latest: None,
            issue: None,
            warned_overlays: false,
        }
    }

    /// The monitor that desktop mode would stream, once the helper listed it.
    pub fn selected_output(&self) -> Option<&OutputInfo> {
        let id = self.selected?;
        self.listing
            .iter()
            .find(|output| output.crtc_id == id && output.active)
    }

    /// Newest frame since the last call.
    pub fn take_frame(&mut self) -> Option<DesktopFrame> {
        self.latest.take()
    }

    /// Talks to the helper. With `capture = Some(max_fps)` the selected
    /// monitor is captured at most that often; with `None` capture stops and
    /// every imported buffer is released.
    pub fn poll(
        &mut self,
        gpu: &GpuDevice,
        session: &mut CaptureTargets<'_>,
        capture: Option<u16>,
    ) {
        if self.client.is_none() {
            if Instant::now() < self.next_attempt {
                return;
            }
            self.next_attempt = Instant::now() + RECONNECT_INTERVAL;
            match CaptureClient::connect_timeout(&self.socket, Duration::from_millis(200))
                .and_then(|client| client.request(CaptureRequest::ListOutputs).map(|()| client))
            {
                Ok(client) => {
                    eprintln!(
                        "snail-server: desktop capture helper connected ({})",
                        self.socket.display()
                    );
                    self.client = Some(client);
                    self.capturing = None;
                    self.start_retry_after = Instant::now();
                    self.set_issue(None);
                }
                Err(_) => {
                    self.set_issue(Some(DesktopIssue::HelperMissing));
                    return;
                }
            }
        }
        if let Some(requested) = self.link.take_request() {
            if self.selected != Some(requested) {
                self.selected = Some(requested);
                self.start_retry_after = Instant::now();
                self.publish();
            }
        }
        let wanted = capture.map(|max_fps| {
            self.selected_output()
                .map(|output| (output.crtc_id, max_fps))
        });
        let result = match wanted {
            Some(Some((crtc_id, max_fps)))
                if self.capturing != Some((crtc_id, max_fps))
                    && Instant::now() >= self.start_retry_after =>
            {
                self.release_all(session);
                self.latest = None;
                self.capturing = Some((crtc_id, max_fps));
                self.request(CaptureRequest::Start { crtc_id, max_fps })
            }
            Some(_) => Ok(()),
            None if self.capturing.is_some() => {
                self.capturing = None;
                self.start_retry_after = Instant::now();
                self.latest = None;
                let result = self.request(CaptureRequest::Stop);
                self.release_all(session);
                result
            }
            None => {
                self.start_retry_after = Instant::now();
                Ok(())
            }
        };
        let result = result.and_then(|()| self.drain(gpu, session));
        if let Err(error) = result {
            self.disconnect(session, &error.to_string());
        }
    }

    fn request(&self, request: CaptureRequest) -> io::Result<()> {
        match &self.client {
            Some(client) => client.request(request),
            None => Ok(()),
        }
    }

    /// Restarts the capture so the helper registers every buffer again:
    /// needed after another encoder session joined `CaptureTargets`.
    pub fn restart(&mut self, session: &mut CaptureTargets<'_>) {
        if self.capturing.take().is_some() {
            let _ = self.request(CaptureRequest::Stop);
        }
        self.latest = None;
        self.start_retry_after = Instant::now();
        self.release_all(session);
    }

    fn drain(&mut self, gpu: &GpuDevice, session: &mut CaptureTargets<'_>) -> io::Result<()> {
        for _ in 0..MAX_EVENTS_PER_POLL {
            let Some(client) = &self.client else {
                return Ok(());
            };
            let event = match client.recv_event(true) {
                Ok(Some(event)) => event,
                Ok(None) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the helper closed the connection",
                    ))
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            match event {
                CaptureEvent::Output { index, info, .. } => {
                    if index == 0 {
                        self.outputs.clear();
                    }
                    self.outputs.push(info);
                }
                CaptureEvent::OutputsDone { .. } => {
                    self.listing = std::mem::take(&mut self.outputs);
                    let still_lit = self.selected_output().is_some();
                    if !still_lit {
                        self.selected = self
                            .listing
                            .iter()
                            .find(|output| output.active)
                            .map(|output| output.crtc_id);
                    }
                    self.publish();
                }
                CaptureEvent::Register { info, fd } => self.register(gpu, session, info, fd),
                CaptureEvent::Unregister { buffer_id } => {
                    if let Some(imported) = self.imported.remove(&buffer_id) {
                        session.unregister(imported.image_id);
                    }
                }
                CaptureEvent::Frame(frame) => self.accept_frame(frame),
                CaptureEvent::Status(CaptureStatus::Stopped) => {}
                CaptureEvent::Status(status) => {
                    // The monitor may have gone dark or changed: list again,
                    // and back off before retrying Start so a persistent error
                    // (e.g. NotPrivileged or DPMS off) does not busy-loop.
                    self.capturing = None;
                    self.start_retry_after = Instant::now() + RECONNECT_INTERVAL;
                    self.latest = None;
                    self.release_all(session);
                    self.set_issue(Some(DesktopIssue::Helper(status)));
                    self.request(CaptureRequest::ListOutputs)?;
                }
            }
        }
        Ok(())
    }

    fn register(
        &mut self,
        gpu: &GpuDevice,
        session: &mut CaptureTargets<'_>,
        info: BufferInfo,
        fd: std::os::fd::OwnedFd,
    ) {
        let image_id = DESKTOP_IMAGE_BASE | info.buffer_id;
        let fourcc = String::from_utf8_lossy(&info.drm_format.to_le_bytes()).into_owned();
        let Some(format) =
            gpu.scanout_import_format(info.drm_format, info.modifier, info.plane_count)
        else {
            self.set_issue(Some(DesktopIssue::Unsupported(format!(
                "{fourcc} modifier {:#x} with {} planes (the GPU cannot sample it)",
                info.modifier, info.plane_count
            ))));
            return;
        };
        let msg = register_message(&info, image_id, format);
        match session.register(&msg, fd) {
            Ok(()) => {
                self.imported.insert(
                    info.buffer_id,
                    Imported {
                        image_id,
                        width: info.width,
                        height: info.height,
                    },
                );
            }
            Err(error) => self.set_issue(Some(DesktopIssue::Unsupported(format!(
                "import of {fourcc} modifier {:#x}: {error}",
                info.modifier
            )))),
        }
    }

    fn accept_frame(&mut self, frame: CaptureFrame) {
        if self.capturing.map(|(crtc_id, _)| crtc_id) != Some(frame.crtc_id) {
            return;
        }
        let Some(desktop) = self.imported.get(&frame.buffer_id).copied() else {
            return;
        };
        let w = desktop.width.max(1) as f32;
        let h = desktop.height.max(1) as f32;
        let [x, y, sw, sh] = frame.source.map(|value| value as f32);
        let source_uv = if sw > 0.0 && sh > 0.0 {
            [x / w, y / h, (x + sw) / w, (y + sh) / h]
        } else {
            [0.0, 0.0, 1.0, 1.0]
        };
        let cursor = (frame.cursor_buffer_id != 0)
            .then(|| self.imported.get(&frame.cursor_buffer_id).copied())
            .flatten()
            .map(|cursor| {
                // The helper reports the cursor on the CRTC; the shader
                // works in buffer space.
                DesktopCursor::at(
                    cursor.image_id,
                    [
                        frame.cursor_position[0].saturating_add(frame.source[0] as i32),
                        frame.cursor_position[1].saturating_add(frame.source[1] as i32),
                    ],
                    [cursor.width, cursor.height],
                    [desktop.width, desktop.height],
                )
            });
        if self.issue.is_some() {
            self.set_issue(None);
        }
        if frame.hidden_overlays > 0 && !self.warned_overlays {
            self.warned_overlays = true;
            eprintln!(
                "snail-server: {} overlay plane(s) are on screen and not captured (a fullscreen app or video scanned out directly); the headset shows what is under them",
                frame.hidden_overlays
            );
        }
        self.latest = Some(DesktopFrame {
            compose: DesktopCompose {
                image_id: desktop.image_id,
                source_uv,
                cursor,
            },
        });
    }

    fn release_all(&mut self, session: &mut CaptureTargets<'_>) {
        let ids: Vec<u64> = self
            .imported
            .drain()
            .map(|(_, imported)| imported.image_id)
            .collect();
        if !ids.is_empty() {
            session.unregister_batch(&ids);
        }
    }

    fn disconnect(&mut self, session: &mut CaptureTargets<'_>, why: &str) {
        self.client = None;
        self.capturing = None;
        self.latest = None;
        self.release_all(session);
        self.listing.clear();
        self.publish();
        self.set_issue(Some(DesktopIssue::Disconnected(why.to_owned())));
    }

    fn publish(&self) {
        let sources = self
            .listing
            .iter()
            .filter(|output| output.active)
            .take(MAX_SOURCES)
            .map(DesktopSource::from_output)
            .collect();
        self.link.publish(sources, self.selected);
    }

    pub fn note_mode(&self, in_desktop: bool) {
        self.link.set_in_desktop(in_desktop);
    }

    fn set_issue(&mut self, issue: Option<DesktopIssue>) {
        if self.issue == issue {
            return;
        }
        match &issue {
            Some(DesktopIssue::HelperMissing) => eprintln!(
                "snail-server: desktop mode waits for snail-capture on {} (tools/install_capture_helper.sh, then snail-capture serve)",
                self.socket.display()
            ),
            Some(DesktopIssue::Helper(CaptureStatus::NotPrivileged)) => eprintln!(
                "snail-server: snail-capture may not read the screen: install it with tools/install_capture_helper.sh"
            ),
            Some(DesktopIssue::Helper(status)) => {
                eprintln!("snail-server: desktop capture paused: {status:?}")
            }
            Some(DesktopIssue::Unsupported(what)) => {
                eprintln!("snail-server: desktop capture cannot use {what}")
            }
            Some(DesktopIssue::Disconnected(why)) => {
                eprintln!("snail-server: desktop capture helper disconnected: {why}")
            }
            None => eprintln!("snail-server: desktop capture running"),
        }
        self.issue = issue;
    }
}

fn register_message(info: &BufferInfo, image_id: u64, vk_format: u32) -> RegisterImageMsg {
    let planes = usize::from(info.plane_count);
    // Some kernels do not report the DMA-BUF size: the last plane's end is
    // a lower bound, enough for Vulkan to validate the import.
    let size = if info.size > 0 {
        info.size
    } else {
        (0..planes)
            .map(|plane| {
                u64::from(info.offsets[plane])
                    + u64::from(info.pitches[plane]) * u64::from(info.height)
            })
            .max()
            .unwrap_or(0)
    };
    RegisterImageMsg {
        image_id,
        width: info.width,
        height: info.height,
        vk_format,
        sample_count: 1,
        drm_modifier: info.modifier,
        plane_count: info.plane_count,
        offsets: info.offsets,
        strides: info.pitches,
        mem_size: size,
    }
}

impl std::fmt::Debug for DesktopCapture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DesktopCapture")
            .field("socket", &self.socket)
            .field("connected", &self.client.is_some())
            .field("selected", &self.selected)
            .field("capturing", &self.capturing)
            .field("imported", &self.imported.len())
            .field("issue", &self.issue)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_local_ipc::BufferKind;

    fn fourcc(code: &[u8; 4]) -> u32 {
        u32::from_le_bytes(*code)
    }

    #[test]
    fn desktop_streams_keep_pixels_one_to_one_when_they_fit() {
        assert_eq!(desktop_stream_size(1_920, 1_080), (1_920, 1_080));
        assert_eq!(desktop_stream_size(2_560, 1_440), (2_560, 1_440));
        // 1366 is not a multiple of 4.
        assert_eq!(desktop_stream_size(1_366, 768), (1_364, 768));
        // 5K is scaled to the 4096x2160 limit, keeping the aspect ratio.
        let (w, h) = desktop_stream_size(5_120, 2_880);
        assert!(w <= 4_096 && h <= 2_160 && w % 4 == 0 && h % 2 == 0);
        assert!((f64::from(w) / f64::from(h) - 16.0 / 9.0).abs() < 0.01);
    }

    #[test]
    fn register_message_falls_back_to_the_plane_extent() {
        let info = BufferInfo {
            buffer_id: 7,
            kind: BufferKind::Frame,
            width: 1_920,
            height: 1_080,
            drm_format: fourcc(b"XR24"),
            modifier: 0x0100_0000_0000_000c,
            plane_count: 2,
            offsets: [0, 8_388_608, 0, 0],
            pitches: [7_680, 64, 0, 0],
            size: 0,
        };
        let msg = register_message(&info, DESKTOP_IMAGE_BASE | 7, 44);
        assert!(msg.is_well_formed());
        assert_eq!(msg.mem_size, 8_388_608 + 64 * 1_080);
        assert_eq!(msg.plane_count, 2);
        let sized = register_message(
            &BufferInfo {
                size: 9_000_000,
                ..info
            },
            1,
            44,
        );
        assert_eq!(sized.mem_size, 9_000_000);
    }

    #[test]
    fn the_link_lists_lit_monitors_and_only_accepts_listed_ones() {
        let link = DesktopLink::default();
        assert_eq!(link.listing_since(0), None);
        let source = DesktopSource {
            id: 80,
            width: 1_920,
            height: 1_080,
            refresh_millihz: 144_000,
            name: "DP-1".into(),
        };
        link.publish(vec![source.clone()], Some(80));
        let listing = link.listing_since(0).unwrap();
        assert_eq!(listing.sources, vec![source.clone()]);
        assert_eq!(listing.active, Some(80));
        // Same content: same revision.
        link.publish(vec![source], Some(80));
        assert_eq!(link.listing_since(listing.revision), None);
        assert!(!link.request(81));
        assert!(link.request(80));
        assert_eq!(link.take_request(), Some(80));
        assert_eq!(link.take_request(), None);
        // A session without DESKTOP_V1 drops a pending request.
        link.set_session_desktop(true);
        assert!(link.request(80));
        link.set_session_desktop(false);
        assert_eq!(link.take_request(), None);
    }

    #[test]
    fn long_output_names_are_cut_to_the_wire_limit() {
        let source = DesktopSource::from_output(&OutputInfo {
            crtc_id: 3,
            name: String::new(),
            active: true,
            width: 800,
            height: 600,
            refresh_millihz: 60_000,
        });
        assert_eq!(source.name, "Monitor 3");
        let long = DesktopSource::from_output(&OutputInfo {
            name: "x".repeat(80),
            ..OutputInfo {
                crtc_id: 3,
                name: String::new(),
                active: true,
                width: 800,
                height: 600,
                refresh_millihz: 60_000,
            }
        });
        assert_eq!(long.name.len(), MAX_SOURCE_NAME_BYTES);
    }

    #[test]
    fn sequenced_overlay_rejects_stale_udp_after_tcp_close() {
        let link = DesktopLink::default();
        link.set_session_desktop(true);
        let open = DesktopOverlayState {
            visible: true,
            source_id: 0,
            position: [0.0, 1.5, -1.4],
            orientation: [0.0, 0.0, 0.0, 1.0],
            size: [1.4, 0.7875],
        };
        assert!(link.set_overlay_sequenced(Sequence::new(10), open));
        assert!(link.overlay_visible());
        assert!(link.pointer_active());

        // Newer TCP close arrives (seq 12).
        let closed = DesktopOverlayState {
            visible: false,
            ..open
        };
        assert!(link.set_overlay_sequenced(Sequence::new(12), closed));
        assert!(!link.overlay_visible());
        assert!(!link.pointer_active());

        // Stale in-flight UDP drag datagram (seq 11) arrives late and MUST be ignored.
        let stale_drag = DesktopOverlayState {
            visible: true,
            position: [0.4, 1.5, -1.4],
            ..open
        };
        assert!(!link.set_overlay_sequenced(Sequence::new(11), stale_drag));
        assert!(!link.overlay_visible());

        // Session reset clears sequence watermark so a fresh session starting at seq 1 succeeds.
        link.set_session_desktop(false);
        link.set_session_desktop(true);
        assert!(link.set_overlay_sequenced(Sequence::new(1), open));
        assert!(link.overlay_visible());
    }

    #[test]
    fn layer_session_generation_tracks_session_restarts_and_clears_layer() {
        let link = DesktopLink::default();
        let g0 = link.layer_session_generation();
        link.set_session_desktop(true);
        link.set_session_layer(true);
        let g1 = link.layer_session_generation();
        assert_ne!(g0, g1);
        let cfg = DesktopLayerConfig {
            stream_id: snail_protocol::StreamId::new(9).unwrap(),
            config_revision: 1,
            initial_frame_id: snail_core::FrameId::new(1),
            codec: snail_protocol::CodecId::HEVC,
            width: 1920,
            height: 1080,
            source_id: 1,
        };
        link.set_layer(Some(cfg));
        assert_eq!(link.layer(), Some(cfg));
        assert_eq!(link.take_unsent_layer(), Some(Some(cfg)));
        // Reconnect bumps generation and clears the old layer state.
        link.set_session_layer(false);
        link.set_session_layer(true);
        assert_ne!(link.layer_session_generation(), g1);
        assert_eq!(link.layer(), None);
        assert_eq!(link.take_unsent_layer(), None);
    }
}
