//! Canal B: GPU frame & DMA-BUF IPC (`SOCK_SEQPACKET` + `SCM_RIGHTS`) and dynamic resolution feedback.

use std::fs;
use std::io::{self, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::connect::{
    accept_seqpacket, bind_seqpacket, connect_seqpacket_timeout, create_memfd_result,
    create_seqpacket_pair, listen_seqpacket, poll_fd_readable, recv_seqpacket_with_fd,
    send_seqpacket_with_fd, set_nonblocking_fd, validate_private_parent, verify_same_user,
};
use crate::wire::{get_u16, get_u32, get_u64, invalid_data, put_u16, put_u32, put_u64};

/// Canal B wire protocol version.
pub const FRAME_IPC_VERSION: u16 = 1;
/// Hard cap on simultaneously registered DMA-BUF images per session (`Contract 2.2`).
pub const MAX_REGISTERED_IMAGES: usize = 32;
/// Maximum simultaneously composited SteamVR overlays sent to `dynamic_sbs_nv12.comp`.
pub const MAX_COMPOSITOR_OVERLAY_SLOTS: usize = 4;
/// Maximum dimension supported for `UploadRawImageMsg`.
pub const MAX_RAW_UPLOAD_DIM: u32 = 4096;
/// Hard byte cap (64 MiB) for CPU `UploadRawImageMsg` memfd transfers.
pub const MAX_RAW_UPLOAD_BYTES: u64 = 64 * 1024 * 1024;

pub const OVERLAY_TRANSFORM_ABSOLUTE_STANDING: u8 = 0;
pub const OVERLAY_TRANSFORM_ABSOLUTE_SEATED: u8 = 1;
pub const OVERLAY_TRANSFORM_HEAD_RELATIVE: u8 = 2;
pub const OVERLAY_TRANSFORM_LEFT_CONTROLLER: u8 = 3;
pub const OVERLAY_TRANSFORM_RIGHT_CONTROLLER: u8 = 4;

/// Fixed wire size for client-to-server Canal B packets (`RegisterImage`, `UnregisterImage`, `SubmitEye`).
pub const FRAME_CLIENT_MSG_LEN: usize = 96;
/// Fixed wire size for server-to-client Canal B feedback (`ServerFrameFeedbackMsg`).
pub const FRAME_SERVER_MSG_LEN: usize = 48;

const MAGIC: &[u8; 4] = b"SXFI";
const MSG_REGISTER_IMAGE: u8 = 1;
const MSG_UNREGISTER_IMAGE: u8 = 2;
const MSG_SUBMIT_EYE: u8 = 3;
const MSG_UPLOAD_RAW_IMAGE: u8 = 4;
const MSG_OVERLAY_LAYER: u8 = 5;
const MSG_COMPOSITOR_VISUALS: u8 = 6;
const MSG_SERVER_FEEDBACK: u8 = 10;

/// GPU backing registration sent once per `VkImage` creation or resize (`+ 1 dmabuf_fd` via `SCM_RIGHTS`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegisterImageMsg {
    pub image_id: u64,
    pub width: u32,
    pub height: u32,
    pub vk_format: u32,
    pub sample_count: u32,
    pub drm_modifier: u64,
    pub plane_count: u8,
    pub offsets: [u32; 4],
    pub strides: [u32; 4],
    pub mem_size: u64,
}

impl RegisterImageMsg {
    pub fn is_well_formed(&self) -> bool {
        self.image_id != 0
            && self.width > 0
            && self.height > 0
            && self.sample_count >= 1
            && (1..=4).contains(&self.plane_count)
            && self.mem_size > 0
            && (0..4).all(|i| {
                if i < usize::from(self.plane_count) {
                    self.strides[i] > 0 && u64::from(self.offsets[i]) < self.mem_size
                } else {
                    self.offsets[i] == 0 && self.strides[i] == 0
                }
            })
    }
}

/// Unregister notification emitted when a game recreates targets or LRU-evicts a slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnregisterImageMsg {
    pub image_id: u64,
}

/// Per-eye frame submission referencing a previously registered `image_id` (`+ 0/1 sync_fd`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SubmitEyeMsg {
    pub frame_id: u64,
    pub eye: u8, // 0 = Left, 1 = Right
    pub image_id: u64,
    pub uv_bounds: [f32; 4], // [u_min, v_min, u_max, v_max]
    pub pose_sequence: u32,
    pub submitted_at_pc_ns: i64,
    pub has_acquire_sync_fd: bool,
    /// Measured PC client render/submit duration in nanoseconds (`0` when unreported).
    pub render_work_ns: u64,
    /// True if frame pacing detected a missed vsync interval before submission.
    pub deadline_missed: bool,
}

impl SubmitEyeMsg {
    pub fn is_well_formed(&self) -> bool {
        self.eye <= 1 && self.image_id != 0 && self.uv_bounds.iter().all(|v| v.is_finite())
    }
}

/// Nonblocking feedback from `snail-server`/`snail-gpu` to `snail-vrclient` carrying live target size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServerFrameFeedbackMsg {
    pub config_revision: u32,
    pub recommended_eye_width: u32,
    pub recommended_eye_height: u32,
    pub active_refresh_millihz: u32,
    pub released_image_id: u64,
    pub dropped_late_frames: u64,
    /// Active compensating CAS sharpening strength in per-mille (`0..=1000`).
    pub sharpness_mille: u16,
    /// Recommended negative texture LoD bias in milli-LoD (`-650..=0`).
    pub mip_lod_bias_mille: i16,
    /// SSW game pacing (RFC-0007 §4): `WaitGetPoses` runs at
    /// `active_refresh / pace_divisor`; `2` is `locked_half`. `0` (older
    /// servers, header padding) and `1` mean full rate.
    pub pace_divisor: u8,
}

impl ServerFrameFeedbackMsg {
    pub fn is_well_formed(&self) -> bool {
        self.recommended_eye_width > 0
            && self.recommended_eye_height > 0
            && self.active_refresh_millihz > 0
            && self.sharpness_mille <= 1_000
            && self.pace_divisor <= 2
    }

    /// The divisor to pace with: at least 1.
    pub fn effective_pace_divisor(&self) -> u8 {
        self.pace_divisor.max(1)
    }
}

/// CPU RGBA8 upload request paired with an `OwnedFd` `memfd` transferred once on overlay/skybox change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UploadRawImageMsg {
    pub image_id: u64,
    pub width: u32,
    pub height: u32,
    pub mem_size: u64,
}

impl UploadRawImageMsg {
    pub fn is_well_formed(&self) -> bool {
        let expected = u64::from(self.width)
            .checked_mul(u64::from(self.height))
            .and_then(|px| px.checked_mul(4));
        self.image_id != 0
            && (1..=MAX_RAW_UPLOAD_DIM).contains(&self.width)
            && (1..=MAX_RAW_UPLOAD_DIM).contains(&self.height)
            && expected == Some(self.mem_size)
            && self.mem_size <= MAX_RAW_UPLOAD_BYTES
    }
}

/// Overlay quad configuration and texture binding pushed to GPU compositor slot `0..MAX_COMPOSITOR_OVERLAY_SLOTS`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlayLayerMsg {
    pub slot: u8,
    pub visible: bool,
    pub transform_mode: u8,
    pub image_id: u64,
    pub sort_order: u32,
    pub width_meters: f32,
    pub color_rgba: [f32; 4],
    pub uv_bounds: [f32; 4],
    pub position: [f32; 3],
    pub orientation: [f32; 4],
    pub texel_aspect: f32,
    pub flags: u32,
}

impl OverlayLayerMsg {
    pub fn is_well_formed(&self) -> bool {
        let qnorm_sq = self.orientation.iter().map(|v| v * v).sum::<f32>();
        usize::from(self.slot) < MAX_COMPOSITOR_OVERLAY_SLOTS
            && self.transform_mode <= OVERLAY_TRANSFORM_RIGHT_CONTROLLER
            && self.width_meters.is_finite()
            && self.width_meters > 0.0
            && self.texel_aspect.is_finite()
            && self.texel_aspect > 0.0
            && self.color_rgba.iter().all(|v| v.is_finite())
            && self.uv_bounds.iter().all(|v| v.is_finite())
            && self.position.iter().all(|v| v.is_finite())
            && self.orientation.iter().all(|v| v.is_finite())
            && qnorm_sq > 1e-6
    }
}

/// Compositor fade, grid, suspend, and skybox-override visual state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CompositorVisualsMsg {
    pub skybox_count: u8,
    pub rendering_suspended: bool,
    pub scene_fade_rgba: [f32; 4],
    pub bg_fade_rgba: [f32; 4],
    pub grid_alpha: f32,
    pub skybox_image_ids: [u64; 6],
}

impl CompositorVisualsMsg {
    pub fn is_well_formed(&self) -> bool {
        matches!(self.skybox_count, 0 | 1 | 2 | 6)
            && self.scene_fade_rgba.iter().all(|v| v.is_finite())
            && self.bg_fade_rgba.iter().all(|v| v.is_finite())
            && self.grid_alpha.is_finite()
            && self.grid_alpha >= 0.0
            && (0..6).all(|i| i >= usize::from(self.skybox_count) || self.skybox_image_ids[i] != 0)
    }

    pub fn has_active_layer(&self) -> bool {
        self.rendering_suspended
            || self.skybox_count > 0
            || self.scene_fade_rgba[3] > 0.001
            || self.bg_fade_rgba[3] > 0.001
            || self.grid_alpha > 0.001
    }
}

/// Packs raw RGBA pixels into a fresh sealed `MFD_CLOEXEC` memfd for `UploadRawImageMsg`.
pub fn create_raw_rgba_memfd(rgba: &[u8]) -> io::Result<OwnedFd> {
    if rgba.is_empty() || rgba.len() as u64 > MAX_RAW_UPLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "raw RGBA payload empty or exceeds cap",
        ));
    }
    let mut file = create_memfd_result(c"snail-raw-rgba")?;
    file.write_all(rgba)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file.into())
}

/// Client-to-server Canal B message paired with any kernel FD transferred via `SCM_RIGHTS`.
#[derive(Debug)]
pub enum FrameClientMessage {
    RegisterImage {
        msg: RegisterImageMsg,
        dmabuf_fd: OwnedFd,
    },
    UnregisterImage(UnregisterImageMsg),
    SubmitEye {
        msg: SubmitEyeMsg,
        acquire_sync_fd: Option<OwnedFd>,
    },
    UploadRawImage {
        msg: UploadRawImageMsg,
        rgba_fd: OwnedFd,
    },
    OverlayLayer(OverlayLayerMsg),
    CompositorVisuals(CompositorVisualsMsg),
}

/// Bounded LRU cache storing up to [`MAX_REGISTERED_IMAGES`] entries indexed by `image_id`.
#[derive(Debug)]
pub struct ImageTable<T> {
    slots: Vec<Option<TableEntry<T>>>,
    clock: u64,
}

#[derive(Debug)]
struct TableEntry<T> {
    image_id: u64,
    last_used: u64,
    value: T,
}

impl<T> Default for ImageTable<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> ImageTable<T> {
    pub fn new() -> Self {
        let mut slots = Vec::with_capacity(MAX_REGISTERED_IMAGES);
        for _ in 0..MAX_REGISTERED_IMAGES {
            slots.push(None);
        }
        Self { slots, clock: 0 }
    }

    pub fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn next_tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1).max(1);
        self.clock
    }

    /// Inserts or replaces `image_id`. If full, evicts the least-recently-used entry and returns it.
    pub fn insert_or_evict(&mut self, image_id: u64, value: T) -> Option<(u64, T)> {
        let tick = self.next_tick();
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|s| s.as_ref().is_some_and(|e| e.image_id == image_id))
        {
            let prev = slot.replace(TableEntry {
                image_id,
                last_used: tick,
                value,
            });
            return prev.map(|e| (e.image_id, e.value));
        }
        if let Some(empty) = self.slots.iter_mut().find(|s| s.is_none()) {
            *empty = Some(TableEntry {
                image_id,
                last_used: tick,
                value,
            });
            return None;
        }
        let lru_index = self
            .slots
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| entry.as_ref().map_or(u64::MAX, |e| e.last_used))
            .map(|(i, _)| i)
            .expect("fixed non-empty table");
        let evicted = self.slots[lru_index].replace(TableEntry {
            image_id,
            last_used: tick,
            value,
        });
        evicted.map(|e| (e.image_id, e.value))
    }

    /// Touches `image_id` as most-recently-used and returns an immutable reference.
    pub fn touch_and_get(&mut self, image_id: u64) -> Option<&T> {
        let tick = self.next_tick();
        let entry = self
            .slots
            .iter_mut()
            .flatten()
            .find(|e| e.image_id == image_id)?;
        entry.last_used = tick;
        Some(&entry.value)
    }

    /// Returns a reference without advancing LRU clock.
    pub fn get(&self, image_id: u64) -> Option<&T> {
        self.slots
            .iter()
            .flatten()
            .find(|e| e.image_id == image_id)
            .map(|e| &e.value)
    }

    pub fn remove(&mut self, image_id: u64) -> Option<T> {
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.as_ref().is_some_and(|e| e.image_id == image_id))?;
        slot.take().map(|e| e.value)
    }

    pub fn clear(&mut self) -> Vec<(u64, T)> {
        let mut removed = Vec::new();
        for slot in &mut self.slots {
            if let Some(entry) = slot.take() {
                removed.push((entry.image_id, entry.value));
            }
        }
        removed
    }
}

/// Owner-only `AF_UNIX` `SOCK_SEQPACKET` listener for Canal B GPU frames.
pub struct FrameIpcListener {
    fd: OwnedFd,
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl FrameIpcListener {
    /// Binds in an owner-only (`0700`) same-user directory and refuses to overwrite existing paths.
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        validate_private_parent(path)?;
        let fd = bind_seqpacket(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        listen_seqpacket(&fd, 8)?;
        let metadata = fs::symlink_metadata(path)?;
        Ok(Self {
            fd,
            path: path.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        set_nonblocking_fd(self.fd.as_raw_fd(), nonblocking)
    }

    /// Waits up to `timeout_ms` for a pending connection on the listener socket.
    pub fn poll_readable(&self, timeout_ms: i32) -> bool {
        poll_fd_readable(self.fd.as_raw_fd(), timeout_ms)
    }

    /// Accepts one same-user client connection.
    pub fn accept(&self) -> io::Result<FrameIpcServerConn> {
        let fd = accept_seqpacket(&self.fd)?;
        verify_same_user(&fd)?;
        Ok(FrameIpcServerConn { fd })
    }
}

impl Drop for FrameIpcListener {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
            metadata.file_type().is_socket()
                && metadata.dev() == self.device
                && metadata.ino() == self.inode
        }) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Server-side `SOCK_SEQPACKET` connection receiving frames and returning resolution feedback.
pub struct FrameIpcServerConn {
    fd: OwnedFd,
}

impl FrameIpcServerConn {
    pub fn from_owned_fd(fd: OwnedFd) -> io::Result<Self> {
        verify_same_user(&fd)?;
        Ok(Self { fd })
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        set_nonblocking_fd(self.fd.as_raw_fd(), nonblocking)
    }

    /// Waits up to `timeout_ms` for the connection fd to become readable or disconnected.
    pub fn poll_readable(&self, timeout_ms: i32) -> bool {
        poll_fd_readable(self.fd.as_raw_fd(), timeout_ms)
    }

    /// Receives one client message (`Ok(None)` on clean EOF).
    pub fn recv_message(&self, dontwait: bool) -> io::Result<Option<FrameClientMessage>> {
        let mut buf = [0_u8; FRAME_CLIENT_MSG_LEN];
        match recv_seqpacket_with_fd(self.fd.as_raw_fd(), &mut buf, dontwait)? {
            None => Ok(None),
            Some((len, fd)) => {
                if len != FRAME_CLIENT_MSG_LEN {
                    return Err(invalid_data("truncated FrameIpc client message"));
                }
                decode_client_message(&buf, fd).map(Some)
            }
        }
    }

    /// Sends nonblocking server feedback (`ServerFrameFeedbackMsg`) without stalling GPU threads.
    pub fn send_feedback(
        &self,
        feedback: ServerFrameFeedbackMsg,
        dontwait: bool,
    ) -> io::Result<()> {
        if !feedback.is_well_formed() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "malformed server frame feedback",
            ));
        }
        let payload = encode_feedback(feedback);
        let written = send_seqpacket_with_fd(self.fd.as_raw_fd(), &payload, None, dontwait)?;
        if written != payload.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short FrameIpc feedback write",
            ));
        }
        Ok(())
    }
}

/// Client-side `SOCK_SEQPACKET` connection owned by `snail-vrclient` background worker.
pub struct FrameIpcClient {
    fd: OwnedFd,
}

impl FrameIpcClient {
    pub fn connect_timeout(path: impl AsRef<Path>, timeout: Duration) -> io::Result<Self> {
        let fd = connect_seqpacket_timeout(path.as_ref(), timeout)?;
        Ok(Self { fd })
    }

    pub fn from_owned_fd(fd: OwnedFd) -> io::Result<Self> {
        verify_same_user(&fd)?;
        Ok(Self { fd })
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        set_nonblocking_fd(self.fd.as_raw_fd(), nonblocking)
    }

    fn send_client_payload(
        &self,
        payload: &[u8; FRAME_CLIENT_MSG_LEN],
        fd: Option<RawFd>,
        dontwait: bool,
        label: &'static str,
    ) -> io::Result<()> {
        let written = send_seqpacket_with_fd(self.fd.as_raw_fd(), payload, fd, dontwait)?;
        if written != payload.len() {
            return Err(io::Error::new(io::ErrorKind::WriteZero, label));
        }
        Ok(())
    }

    pub fn register_image(
        &self,
        msg: RegisterImageMsg,
        dmabuf_fd: &impl AsRawFd,
        dontwait: bool,
    ) -> io::Result<()> {
        if !msg.is_well_formed() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "malformed RegisterImageMsg",
            ));
        }
        let payload = encode_register_image(msg);
        self.send_client_payload(
            &payload,
            Some(dmabuf_fd.as_raw_fd()),
            dontwait,
            "short RegisterImageMsg write",
        )
    }

    pub fn unregister_image(&self, msg: UnregisterImageMsg, dontwait: bool) -> io::Result<()> {
        if msg.image_id == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "zero image_id in UnregisterImageMsg",
            ));
        }
        let payload = encode_unregister_image(msg);
        self.send_client_payload(&payload, None, dontwait, "short UnregisterImageMsg write")
    }

    pub fn submit_eye(
        &self,
        msg: SubmitEyeMsg,
        acquire_sync_fd: Option<RawFd>,
        dontwait: bool,
    ) -> io::Result<()> {
        if !msg.is_well_formed() || (msg.has_acquire_sync_fd != acquire_sync_fd.is_some()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "malformed SubmitEyeMsg or mismatched acquire sync fd",
            ));
        }
        let payload = encode_submit_eye(msg);
        self.send_client_payload(
            &payload,
            acquire_sync_fd,
            dontwait,
            "short SubmitEyeMsg write",
        )
    }

    pub fn upload_raw_image(
        &self,
        msg: UploadRawImageMsg,
        rgba_fd: &impl AsRawFd,
        dontwait: bool,
    ) -> io::Result<()> {
        if !msg.is_well_formed() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "malformed UploadRawImageMsg",
            ));
        }
        let payload = encode_upload_raw_image(msg);
        self.send_client_payload(
            &payload,
            Some(rgba_fd.as_raw_fd()),
            dontwait,
            "short UploadRawImageMsg write",
        )
    }

    pub fn update_overlay_layer(&self, msg: OverlayLayerMsg, dontwait: bool) -> io::Result<()> {
        if !msg.is_well_formed() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "malformed OverlayLayerMsg",
            ));
        }
        let payload = encode_overlay_layer(msg);
        self.send_client_payload(&payload, None, dontwait, "short OverlayLayerMsg write")
    }

    pub fn update_compositor_visuals(
        &self,
        msg: CompositorVisualsMsg,
        dontwait: bool,
    ) -> io::Result<()> {
        if !msg.is_well_formed() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "malformed CompositorVisualsMsg",
            ));
        }
        let payload = encode_compositor_visuals(msg);
        self.send_client_payload(&payload, None, dontwait, "short CompositorVisualsMsg write")
    }

    pub fn try_recv_feedback(&self) -> io::Result<Option<ServerFrameFeedbackMsg>> {
        let mut buf = [0_u8; FRAME_SERVER_MSG_LEN];
        match recv_seqpacket_with_fd(self.fd.as_raw_fd(), &mut buf, true) {
            Ok(None) => Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "FrameIpc server closed",
            )),
            Ok(Some((len, extra_fd))) => {
                if extra_fd.is_some() {
                    return Err(invalid_data("unexpected FD on ServerFrameFeedbackMsg"));
                }
                if len != FRAME_SERVER_MSG_LEN {
                    return Err(invalid_data("truncated ServerFrameFeedbackMsg"));
                }
                decode_feedback(&buf).map(Some)
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn recv_feedback(&self) -> io::Result<Option<ServerFrameFeedbackMsg>> {
        let mut buf = [0_u8; FRAME_SERVER_MSG_LEN];
        match recv_seqpacket_with_fd(self.fd.as_raw_fd(), &mut buf, false)? {
            None => Ok(None),
            Some((len, extra_fd)) => {
                if extra_fd.is_some() {
                    return Err(invalid_data("unexpected FD on ServerFrameFeedbackMsg"));
                }
                if len != FRAME_SERVER_MSG_LEN {
                    return Err(invalid_data("truncated ServerFrameFeedbackMsg"));
                }
                decode_feedback(&buf).map(Some)
            }
        }
    }
}

/// Creates a connected pair of anonymous `AF_UNIX` `SOCK_SEQPACKET` sockets for tests.
pub fn seqpacket_pair() -> io::Result<(FrameIpcClient, FrameIpcServerConn)> {
    let (client_fd, server_fd) = create_seqpacket_pair()?;
    Ok((
        FrameIpcClient { fd: client_fd },
        FrameIpcServerConn { fd: server_fd },
    ))
}

fn encode_register_image(msg: RegisterImageMsg) -> [u8; FRAME_CLIENT_MSG_LEN] {
    let mut out = [0_u8; FRAME_CLIENT_MSG_LEN];
    out[..4].copy_from_slice(MAGIC);
    put_u16(&mut out, 4, FRAME_IPC_VERSION);
    put_u16(&mut out, 6, FRAME_CLIENT_MSG_LEN as u16);
    out[8] = MSG_REGISTER_IMAGE;
    out[9] = msg.plane_count;
    put_u64(&mut out, 12, msg.image_id);
    put_u32(&mut out, 20, msg.width);
    put_u32(&mut out, 24, msg.height);
    put_u32(&mut out, 28, msg.vk_format);
    put_u32(&mut out, 32, msg.sample_count);
    put_u64(&mut out, 36, msg.drm_modifier);
    put_u64(&mut out, 44, msg.mem_size);
    for idx in 0..4 {
        put_u32(&mut out, 52 + idx * 4, msg.offsets[idx]);
        put_u32(&mut out, 68 + idx * 4, msg.strides[idx]);
    }
    out
}

fn encode_unregister_image(msg: UnregisterImageMsg) -> [u8; FRAME_CLIENT_MSG_LEN] {
    let mut out = [0_u8; FRAME_CLIENT_MSG_LEN];
    out[..4].copy_from_slice(MAGIC);
    put_u16(&mut out, 4, FRAME_IPC_VERSION);
    put_u16(&mut out, 6, FRAME_CLIENT_MSG_LEN as u16);
    out[8] = MSG_UNREGISTER_IMAGE;
    put_u64(&mut out, 12, msg.image_id);
    out
}

fn encode_submit_eye(msg: SubmitEyeMsg) -> [u8; FRAME_CLIENT_MSG_LEN] {
    let mut out = [0_u8; FRAME_CLIENT_MSG_LEN];
    out[..4].copy_from_slice(MAGIC);
    put_u16(&mut out, 4, FRAME_IPC_VERSION);
    put_u16(&mut out, 6, FRAME_CLIENT_MSG_LEN as u16);
    out[8] = MSG_SUBMIT_EYE;
    out[9] = msg.eye;
    out[10] = u8::from(msg.has_acquire_sync_fd);
    put_u64(&mut out, 12, msg.frame_id);
    put_u64(&mut out, 20, msg.image_id);
    for idx in 0..4 {
        put_u32(&mut out, 28 + idx * 4, msg.uv_bounds[idx].to_bits());
    }
    put_u32(&mut out, 44, msg.pose_sequence);
    put_u64(&mut out, 48, msg.submitted_at_pc_ns as u64);
    put_u64(&mut out, 56, msg.render_work_ns);
    out[64] = u8::from(msg.deadline_missed);
    out
}

fn encode_upload_raw_image(msg: UploadRawImageMsg) -> [u8; FRAME_CLIENT_MSG_LEN] {
    let mut out = [0_u8; FRAME_CLIENT_MSG_LEN];
    out[..4].copy_from_slice(MAGIC);
    put_u16(&mut out, 4, FRAME_IPC_VERSION);
    put_u16(&mut out, 6, FRAME_CLIENT_MSG_LEN as u16);
    out[8] = MSG_UPLOAD_RAW_IMAGE;
    put_u64(&mut out, 12, msg.image_id);
    put_u32(&mut out, 20, msg.width);
    put_u32(&mut out, 24, msg.height);
    put_u64(&mut out, 28, msg.mem_size);
    out
}

fn encode_overlay_layer(msg: OverlayLayerMsg) -> [u8; FRAME_CLIENT_MSG_LEN] {
    let mut out = [0_u8; FRAME_CLIENT_MSG_LEN];
    out[..4].copy_from_slice(MAGIC);
    put_u16(&mut out, 4, FRAME_IPC_VERSION);
    put_u16(&mut out, 6, FRAME_CLIENT_MSG_LEN as u16);
    out[8] = MSG_OVERLAY_LAYER;
    out[9] = msg.slot;
    out[10] = u8::from(msg.visible);
    out[11] = msg.transform_mode;
    put_u64(&mut out, 12, msg.image_id);
    put_u32(&mut out, 20, msg.sort_order);
    put_u32(&mut out, 24, msg.width_meters.to_bits());
    for i in 0..4 {
        put_u32(&mut out, 28 + i * 4, msg.color_rgba[i].to_bits());
        put_u32(&mut out, 44 + i * 4, msg.uv_bounds[i].to_bits());
        put_u32(&mut out, 72 + i * 4, msg.orientation[i].to_bits());
    }
    for i in 0..3 {
        put_u32(&mut out, 60 + i * 4, msg.position[i].to_bits());
    }
    put_u32(&mut out, 88, msg.texel_aspect.to_bits());
    put_u32(&mut out, 92, msg.flags);
    out
}

fn encode_compositor_visuals(msg: CompositorVisualsMsg) -> [u8; FRAME_CLIENT_MSG_LEN] {
    let mut out = [0_u8; FRAME_CLIENT_MSG_LEN];
    out[..4].copy_from_slice(MAGIC);
    put_u16(&mut out, 4, FRAME_IPC_VERSION);
    put_u16(&mut out, 6, FRAME_CLIENT_MSG_LEN as u16);
    out[8] = MSG_COMPOSITOR_VISUALS;
    out[9] = msg.skybox_count;
    out[10] = u8::from(msg.rendering_suspended);
    for i in 0..4 {
        put_u32(&mut out, 12 + i * 4, msg.scene_fade_rgba[i].to_bits());
        put_u32(&mut out, 28 + i * 4, msg.bg_fade_rgba[i].to_bits());
    }
    put_u32(&mut out, 44, msg.grid_alpha.to_bits());
    for i in 0..6 {
        put_u64(&mut out, 48 + i * 8, msg.skybox_image_ids[i]);
    }
    out
}

fn decode_client_message(
    bytes: &[u8; FRAME_CLIENT_MSG_LEN],
    fd: Option<OwnedFd>,
) -> io::Result<FrameClientMessage> {
    if &bytes[..4] != MAGIC
        || get_u16(bytes, 4) != FRAME_IPC_VERSION
        || usize::from(get_u16(bytes, 6)) != FRAME_CLIENT_MSG_LEN
    {
        return Err(invalid_data("invalid FrameIpc client message header"));
    }
    match bytes[8] {
        MSG_REGISTER_IMAGE => {
            let Some(dmabuf_fd) = fd else {
                return Err(invalid_data("RegisterImageMsg missing DMA-BUF fd"));
            };
            let mut offsets = [0_u32; 4];
            let mut strides = [0_u32; 4];
            for idx in 0..4 {
                offsets[idx] = get_u32(bytes, 52 + idx * 4);
                strides[idx] = get_u32(bytes, 68 + idx * 4);
            }
            let msg = RegisterImageMsg {
                image_id: get_u64(bytes, 12),
                width: get_u32(bytes, 20),
                height: get_u32(bytes, 24),
                vk_format: get_u32(bytes, 28),
                sample_count: get_u32(bytes, 32),
                drm_modifier: get_u64(bytes, 36),
                plane_count: bytes[9],
                offsets,
                strides,
                mem_size: get_u64(bytes, 44),
            };
            if !msg.is_well_formed() {
                return Err(invalid_data("malformed RegisterImageMsg"));
            }
            Ok(FrameClientMessage::RegisterImage { msg, dmabuf_fd })
        }
        MSG_UNREGISTER_IMAGE => {
            if fd.is_some() {
                return Err(invalid_data("unexpected FD on UnregisterImageMsg"));
            }
            let image_id = get_u64(bytes, 12);
            if image_id == 0 {
                return Err(invalid_data("zero image_id in UnregisterImageMsg"));
            }
            Ok(FrameClientMessage::UnregisterImage(UnregisterImageMsg {
                image_id,
            }))
        }
        MSG_SUBMIT_EYE => {
            let has_fd = match bytes[10] {
                0 => false,
                1 => true,
                _ => return Err(invalid_data("invalid sync fd flag in SubmitEyeMsg")),
            };
            if has_fd != fd.is_some() {
                return Err(invalid_data(
                    "mismatched sync fd attachment in SubmitEyeMsg",
                ));
            }
            let deadline_missed = match bytes[64] {
                0 => false,
                1 => true,
                _ => return Err(invalid_data("invalid deadline_missed flag in SubmitEyeMsg")),
            };
            let msg = SubmitEyeMsg {
                frame_id: get_u64(bytes, 12),
                eye: bytes[9],
                image_id: get_u64(bytes, 20),
                uv_bounds: [
                    f32::from_bits(get_u32(bytes, 28)),
                    f32::from_bits(get_u32(bytes, 32)),
                    f32::from_bits(get_u32(bytes, 36)),
                    f32::from_bits(get_u32(bytes, 40)),
                ],
                pose_sequence: get_u32(bytes, 44),
                submitted_at_pc_ns: get_u64(bytes, 48) as i64,
                has_acquire_sync_fd: has_fd,
                render_work_ns: get_u64(bytes, 56),
                deadline_missed,
            };
            if !msg.is_well_formed() {
                return Err(invalid_data("malformed SubmitEyeMsg"));
            }
            Ok(FrameClientMessage::SubmitEye {
                msg,
                acquire_sync_fd: fd,
            })
        }
        MSG_UPLOAD_RAW_IMAGE => {
            let Some(rgba_fd) = fd else {
                return Err(invalid_data("UploadRawImageMsg missing RGBA memfd"));
            };
            let msg = UploadRawImageMsg {
                image_id: get_u64(bytes, 12),
                width: get_u32(bytes, 20),
                height: get_u32(bytes, 24),
                mem_size: get_u64(bytes, 28),
            };
            if !msg.is_well_formed() {
                return Err(invalid_data("malformed UploadRawImageMsg"));
            }
            Ok(FrameClientMessage::UploadRawImage { msg, rgba_fd })
        }
        MSG_OVERLAY_LAYER => {
            if fd.is_some() {
                return Err(invalid_data("unexpected FD on OverlayLayerMsg"));
            }
            let visible = match bytes[10] {
                0 => false,
                1 => true,
                _ => return Err(invalid_data("invalid visible flag on OverlayLayerMsg")),
            };
            let msg = OverlayLayerMsg {
                slot: bytes[9],
                visible,
                transform_mode: bytes[11],
                image_id: get_u64(bytes, 12),
                sort_order: get_u32(bytes, 20),
                width_meters: f32::from_bits(get_u32(bytes, 24)),
                color_rgba: std::array::from_fn(|i| f32::from_bits(get_u32(bytes, 28 + i * 4))),
                uv_bounds: std::array::from_fn(|i| f32::from_bits(get_u32(bytes, 44 + i * 4))),
                position: std::array::from_fn(|i| f32::from_bits(get_u32(bytes, 60 + i * 4))),
                orientation: std::array::from_fn(|i| f32::from_bits(get_u32(bytes, 72 + i * 4))),
                texel_aspect: f32::from_bits(get_u32(bytes, 88)),
                flags: get_u32(bytes, 92),
            };
            if !msg.is_well_formed() {
                return Err(invalid_data("malformed OverlayLayerMsg"));
            }
            Ok(FrameClientMessage::OverlayLayer(msg))
        }
        MSG_COMPOSITOR_VISUALS => {
            if fd.is_some() {
                return Err(invalid_data("unexpected FD on CompositorVisualsMsg"));
            }
            let rendering_suspended = match bytes[10] {
                0 => false,
                1 => true,
                _ => return Err(invalid_data("invalid suspend flag on CompositorVisualsMsg")),
            };
            let msg = CompositorVisualsMsg {
                skybox_count: bytes[9],
                rendering_suspended,
                scene_fade_rgba: std::array::from_fn(|i| {
                    f32::from_bits(get_u32(bytes, 12 + i * 4))
                }),
                bg_fade_rgba: std::array::from_fn(|i| f32::from_bits(get_u32(bytes, 28 + i * 4))),
                grid_alpha: f32::from_bits(get_u32(bytes, 44)),
                skybox_image_ids: std::array::from_fn(|i| get_u64(bytes, 48 + i * 8)),
            };
            if !msg.is_well_formed() {
                return Err(invalid_data("malformed CompositorVisualsMsg"));
            }
            Ok(FrameClientMessage::CompositorVisuals(msg))
        }
        _ => Err(invalid_data("unknown FrameIpc client message kind")),
    }
}

fn encode_feedback(msg: ServerFrameFeedbackMsg) -> [u8; FRAME_SERVER_MSG_LEN] {
    let mut out = [0_u8; FRAME_SERVER_MSG_LEN];
    out[..4].copy_from_slice(MAGIC);
    put_u16(&mut out, 4, FRAME_IPC_VERSION);
    put_u16(&mut out, 6, FRAME_SERVER_MSG_LEN as u16);
    out[8] = MSG_SERVER_FEEDBACK;
    // Byte 9 was header padding: older readers ignore it.
    out[9] = msg.pace_divisor;
    put_u32(&mut out, 12, msg.config_revision);
    put_u32(&mut out, 16, msg.recommended_eye_width);
    put_u32(&mut out, 20, msg.recommended_eye_height);
    put_u32(&mut out, 24, msg.active_refresh_millihz);
    put_u64(&mut out, 28, msg.released_image_id);
    put_u64(&mut out, 36, msg.dropped_late_frames);
    put_u16(&mut out, 44, msg.sharpness_mille);
    put_u16(&mut out, 46, msg.mip_lod_bias_mille as u16);
    out
}

fn decode_feedback(bytes: &[u8; FRAME_SERVER_MSG_LEN]) -> io::Result<ServerFrameFeedbackMsg> {
    if &bytes[..4] != MAGIC
        || get_u16(bytes, 4) != FRAME_IPC_VERSION
        || usize::from(get_u16(bytes, 6)) != FRAME_SERVER_MSG_LEN
        || bytes[8] != MSG_SERVER_FEEDBACK
    {
        return Err(invalid_data("invalid ServerFrameFeedbackMsg header"));
    }
    let msg = ServerFrameFeedbackMsg {
        config_revision: get_u32(bytes, 12),
        recommended_eye_width: get_u32(bytes, 16),
        recommended_eye_height: get_u32(bytes, 20),
        active_refresh_millihz: get_u32(bytes, 24),
        released_image_id: get_u64(bytes, 28),
        dropped_late_frames: get_u64(bytes, 36),
        sharpness_mille: get_u16(bytes, 44),
        mip_lod_bias_mille: get_u16(bytes, 46) as i16,
        pace_divisor: bytes[9],
    };
    if !msg.is_well_formed() {
        return Err(invalid_data("malformed ServerFrameFeedbackMsg"));
    }
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::create_memfd_file;
    use std::ffi::CString;
    use std::io::{Read, Seek, SeekFrom, Write};

    fn make_memfd(payload: &[u8]) -> std::fs::File {
        let name = CString::new("snail-frame-test").unwrap();
        let mut file = create_memfd_file(&name);
        file.write_all(payload).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file
    }

    #[test]
    fn seqpacket_transfers_dmabuf_fd_submit_sync_fd_and_dynamic_feedback() {
        let (client, server) = seqpacket_pair().unwrap();

        let dmabuf_sim = make_memfd(b"fake-dmabuf-backing");
        let reg = RegisterImageMsg {
            image_id: 101,
            width: 1280,
            height: 720,
            vk_format: 44, // VK_FORMAT_B8G8R8A8_UNORM
            sample_count: 1,
            drm_modifier: 0,
            plane_count: 1,
            offsets: [0; 4],
            strides: [5120, 0, 0, 0],
            mem_size: 1280 * 720 * 4,
        };
        client.register_image(reg, &dmabuf_sim, false).unwrap();

        let sync_sim = make_memfd(b"sync");
        let submit = SubmitEyeMsg {
            frame_id: 9,
            eye: 0,
            image_id: 101,
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
            pose_sequence: 55,
            submitted_at_pc_ns: 123_456_789,
            has_acquire_sync_fd: true,
            render_work_ns: 8_500_000,
            deadline_missed: true,
        };
        client
            .submit_eye(submit, Some(sync_sim.as_raw_fd()), false)
            .unwrap();

        match server.recv_message(false).unwrap().unwrap() {
            FrameClientMessage::RegisterImage { msg, dmabuf_fd } => {
                assert_eq!(msg, reg);
                let mut f = std::fs::File::from(dmabuf_fd);
                let mut buf = String::new();
                f.seek(SeekFrom::Start(0)).unwrap();
                f.read_to_string(&mut buf).unwrap();
                assert_eq!(buf, "fake-dmabuf-backing");
            }
            other => panic!("unexpected message: {other:?}"),
        }

        match server.recv_message(false).unwrap().unwrap() {
            FrameClientMessage::SubmitEye {
                msg,
                acquire_sync_fd,
            } => {
                assert_eq!(msg, submit);
                assert!(acquire_sync_fd.is_some());
            }
            other => panic!("unexpected message: {other:?}"),
        }

        // Nonblocking feedback empty initially, then updates dynamically.
        assert_eq!(client.try_recv_feedback().unwrap(), None);
        let fb = ServerFrameFeedbackMsg {
            config_revision: 3,
            recommended_eye_width: 1920,
            recommended_eye_height: 1080,
            active_refresh_millihz: 90_000,
            released_image_id: 101,
            dropped_late_frames: 2,
            sharpness_mille: 450,
            mip_lod_bias_mille: -390,
            pace_divisor: 2,
        };
        server.send_feedback(fb, true).unwrap();
        assert_eq!(client.try_recv_feedback().unwrap(), Some(fb));
    }

    #[test]
    fn image_table_enforces_bounded_lru_cap() {
        let mut table: ImageTable<u32> = ImageTable::new();
        for i in 1..=(MAX_REGISTERED_IMAGES as u64) {
            assert!(table.insert_or_evict(i, i as u32).is_none());
        }
        assert_eq!(table.len(), MAX_REGISTERED_IMAGES);
        // Touch id 1 so id 2 becomes LRU.
        assert_eq!(table.touch_and_get(1), Some(&1));
        let evicted = table.insert_or_evict(999, 999);
        assert_eq!(evicted, Some((2, 2)));
        assert_eq!(table.len(), MAX_REGISTERED_IMAGES);
        assert_eq!(table.get(2), None);
        assert_eq!(table.get(1), Some(&1));
        assert_eq!(table.get(999), Some(&999));
    }

    #[test]
    fn roundtrips_raw_overlay_and_compositor_visual_messages() {
        let (client, server) = seqpacket_pair().unwrap();

        let rgba = [255_u8, 0, 128, 255, 0, 255, 64, 128];
        let raw_fd = create_raw_rgba_memfd(&rgba).unwrap();
        let raw_msg = UploadRawImageMsg {
            image_id: 0x8000_0000_0000_0001,
            width: 2,
            height: 1,
            mem_size: rgba.len() as u64,
        };
        client.upload_raw_image(raw_msg, &raw_fd, false).unwrap();

        let ov_msg = OverlayLayerMsg {
            slot: 2,
            visible: true,
            transform_mode: OVERLAY_TRANSFORM_ABSOLUTE_STANDING,
            image_id: raw_msg.image_id,
            sort_order: 10,
            width_meters: 1.8,
            color_rgba: [1.0, 0.9, 0.8, 0.95],
            uv_bounds: [0.0, 0.0, 1.0, 1.0],
            position: [0.0, 1.5, -2.0],
            orientation: [0.0, 0.0, 0.0, 1.0],
            texel_aspect: 1.0,
            flags: 3,
        };
        client.update_overlay_layer(ov_msg, false).unwrap();

        let vis_msg = CompositorVisualsMsg {
            skybox_count: 6,
            rendering_suspended: true,
            scene_fade_rgba: [0.0, 0.0, 0.0, 0.85],
            bg_fade_rgba: [0.1, 0.2, 0.3, 0.5],
            grid_alpha: 0.75,
            skybox_image_ids: [10, 11, 12, 13, 14, 15],
        };
        client.update_compositor_visuals(vis_msg, false).unwrap();

        match server.recv_message(false).unwrap().unwrap() {
            FrameClientMessage::UploadRawImage { msg, rgba_fd } => {
                assert_eq!(msg, raw_msg);
                let mut f = std::fs::File::from(rgba_fd);
                let mut out = Vec::new();
                f.seek(SeekFrom::Start(0)).unwrap();
                f.read_to_end(&mut out).unwrap();
                assert_eq!(out, rgba);
            }
            other => panic!("expected UploadRawImage, got {other:?}"),
        }
        assert_eq!(
            match server.recv_message(false).unwrap().unwrap() {
                FrameClientMessage::OverlayLayer(m) => m,
                other => panic!("unexpected {other:?}"),
            },
            ov_msg
        );
        assert_eq!(
            match server.recv_message(false).unwrap().unwrap() {
                FrameClientMessage::CompositorVisuals(m) => m,
                other => panic!("unexpected {other:?}"),
            },
            vis_msg
        );

        let bad_ov = OverlayLayerMsg {
            slot: MAX_COMPOSITOR_OVERLAY_SLOTS as u8,
            ..ov_msg
        };
        assert!(!bad_ov.is_well_formed());
        assert!(client.update_overlay_layer(bad_ov, false).is_err());

        let bad_vis = CompositorVisualsMsg {
            skybox_count: 3,
            ..vis_msg
        };
        assert!(!bad_vis.is_well_formed());
    }

    #[test]
    fn poll_readable_tracks_idle_timeout_incoming_message_and_disconnect() {
        let (client, server) = seqpacket_pair().unwrap();
        assert!(!server.poll_readable(0));
        assert!(!server.poll_readable(5));

        client
            .unregister_image(UnregisterImageMsg { image_id: 42 }, false)
            .unwrap();
        assert!(server.poll_readable(50));
        match server.recv_message(false).unwrap().unwrap() {
            FrameClientMessage::UnregisterImage(msg) => assert_eq!(msg.image_id, 42),
            other => panic!("unexpected {other:?}"),
        }

        drop(client);
        assert!(server.poll_readable(50));
        assert!(server.recv_message(false).unwrap().is_none());
    }

    #[test]
    fn create_raw_rgba_memfd_is_rewound_to_zero() {
        let payload = vec![0xA5_u8; 64];
        let fd = create_raw_rgba_memfd(&payload).unwrap();
        let mut file = std::fs::File::from(fd);
        let mut read_back = Vec::new();
        file.read_to_end(&mut read_back).unwrap();
        assert_eq!(read_back, payload);
    }

    #[test]
    fn pace_divisor_uses_old_header_padding() {
        let fb = ServerFrameFeedbackMsg {
            config_revision: 1,
            recommended_eye_width: 1600,
            recommended_eye_height: 1792,
            active_refresh_millihz: 90_000,
            released_image_id: 0,
            dropped_late_frames: 0,
            sharpness_mille: 0,
            mip_lod_bias_mille: 0,
            pace_divisor: 2,
        };
        let mut bytes = encode_feedback(fb);
        assert_eq!(decode_feedback(&bytes).unwrap(), fb);
        // An older server leaves the byte at 0: full rate.
        bytes[9] = 0;
        let old = decode_feedback(&bytes).unwrap();
        assert_eq!(old.effective_pace_divisor(), 1);
        bytes[9] = 3;
        assert!(decode_feedback(&bytes).is_err());
    }
}
