//! Canal C: desktop capture from the `snail-capture` helper (UX-10, ADR-0010).
//!
//! The helper owns the privilege to read the screen (`cap_sys_admin` for
//! `DRM_IOCTL_MODE_GETFB2`) and listens on a private `SOCK_SEQPACKET`
//! socket. `snail-server` connects as a client; both ends check that the peer
//! runs as the same user.
//!
//! Every message is [`CAPTURE_MSG_LEN`] bytes. DMA-BUFs travel like on Canal
//! B: a buffer is registered once with its file descriptor (`SCM_RIGHTS`) and
//! later frames only name it. The helper registers a buffer the first time
//! the compositor scans it out and unregisters it when it evicts it from its
//! table, so a desktop flipping between three buffers costs three fds in
//! total, not one per frame.
//!
//! The compositor reuses a buffer after its next flip: whoever receives a
//! frame copies it (GPU) before the next vblank or accepts tearing.

use std::fs;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::connect::{
    accept_seqpacket, bind_seqpacket, connect_seqpacket_timeout, create_seqpacket_pair,
    listen_seqpacket, poll_fd_readable, recv_seqpacket_with_fd, send_seqpacket_with_fd,
    set_nonblocking_fd, validate_private_parent, verify_same_user,
};
use crate::wire::{get_u16, get_u32, get_u64, invalid_data, put_u16, put_u32, put_u64};

/// Canal C wire version.
pub const CAPTURE_IPC_VERSION: u16 = 1;
/// Fixed size of every Canal C message.
pub const CAPTURE_MSG_LEN: usize = 128;
/// Socket file name inside the SnailXR IPC directory.
pub const CAPTURE_SOCKET_NAME: &str = "capture.sock";
/// Longest output name carried (`DP-1`, `HDMI-A-2`…).
pub const MAX_OUTPUT_NAME_BYTES: usize = 32;
/// Most outputs one listing reports.
pub const MAX_CAPTURE_OUTPUTS: usize = 16;

const MAGIC: &[u8; 4] = b"SXCP";

const REQ_LIST_OUTPUTS: u8 = 1;
const REQ_START: u8 = 2;
const REQ_STOP: u8 = 3;

const EV_OUTPUT: u8 = 16;
const EV_OUTPUTS_DONE: u8 = 17;
const EV_REGISTER: u8 = 18;
const EV_UNREGISTER: u8 = 19;
const EV_FRAME: u8 = 20;
const EV_STATUS: u8 = 21;

/// What the server asks of the helper.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureRequest {
    /// Answered with one [`CaptureEvent::Output`] per CRTC, then
    /// [`CaptureEvent::OutputsDone`].
    ListOutputs,
    /// Capture this CRTC at most `max_fps` times per second (0 = every
    /// vblank where something changed). Buffers registered before are void:
    /// the helper registers what it needs again.
    Start { crtc_id: u32, max_fps: u16 },
    /// Stop capturing; answered with [`CaptureStatus::Stopped`]. Registered
    /// buffers are void.
    Stop,
}

/// One display output (a CRTC and the connector it drives).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutputInfo {
    pub crtc_id: u32,
    /// Connector name as compositors print it (`DP-1`); empty if unknown.
    pub name: String,
    /// A mode is set (the monitor is on).
    pub active: bool,
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
}

/// What a registered buffer holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BufferKind {
    /// The CRTC's primary plane (the desktop).
    Frame,
    /// The cursor plane.
    Cursor,
}

/// A scanout buffer exported as one DMA-BUF (sent with its fd).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BufferInfo {
    /// Nonzero, unique for the connection.
    pub buffer_id: u64,
    pub kind: BufferKind,
    pub width: u32,
    pub height: u32,
    /// DRM fourcc (`XR24`, `AR24`, `XR30`…).
    pub drm_format: u32,
    pub modifier: u64,
    pub plane_count: u8,
    pub offsets: [u32; 4],
    pub pitches: [u32; 4],
    /// DMA-BUF size in bytes (0 when the kernel does not report it).
    pub size: u64,
}

impl BufferInfo {
    pub fn is_well_formed(&self) -> bool {
        self.buffer_id != 0
            && self.width > 0
            && self.height > 0
            && self.drm_format != 0
            && (1..=4).contains(&self.plane_count)
            && (0..4).all(|index| {
                if index < usize::from(self.plane_count) {
                    self.pitches[index] > 0
                } else {
                    self.offsets[index] == 0 && self.pitches[index] == 0
                }
            })
    }
}

/// `CaptureFrame::flags`: the desktop buffer changed since the last frame.
pub const FRAME_FLAG_CONTENT_CHANGED: u8 = 1 << 0;
/// `CaptureFrame::flags`: the cursor moved, changed or was hidden/shown.
pub const FRAME_FLAG_CURSOR_CHANGED: u8 = 1 << 1;

/// One captured vblank.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureFrame {
    /// Increments by one per frame sent.
    pub sequence: u64,
    pub crtc_id: u32,
    /// Registered [`BufferKind::Frame`] buffer on screen.
    pub buffer_id: u64,
    /// Vblank time, `CLOCK_MONOTONIC` nanoseconds.
    pub vblank_ns: u64,
    /// Vblanks passed over since the previous frame (nothing changed or the
    /// rate limit).
    pub skipped_vblanks: u32,
    /// Part of the buffer shown on the CRTC, in pixels.
    pub source: [u32; 4],
    /// Registered [`BufferKind::Cursor`] buffer; 0 when no cursor plane is on.
    pub cursor_buffer_id: u64,
    /// Cursor image top-left on the CRTC, in pixels.
    pub cursor_position: [i32; 2],
    /// Active overlay planes on the CRTC that this frame does not include
    /// (direct scanout of a video or a fullscreen window).
    pub hidden_overlays: u8,
    pub flags: u8,
}

/// Why the helper is not sending frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureStatus {
    /// The kernel withheld buffer handles: the helper lacks `cap_sys_admin`
    /// (run `tools/install_capture_helper.sh`).
    NotPrivileged,
    /// `Start` named a CRTC that does not exist.
    UnknownCrtc,
    /// The CRTC has no mode or no framebuffer (monitor off).
    CrtcInactive,
    /// The framebuffer spans several buffer objects, which one fd cannot carry.
    UnsupportedFramebuffer,
    /// A DRM call failed with this errno.
    DeviceError(i32),
    /// Capture stopped (answer to `Stop`).
    Stopped,
}

impl CaptureStatus {
    fn to_wire(self) -> (u16, u32) {
        match self {
            Self::NotPrivileged => (1, 0),
            Self::UnknownCrtc => (2, 0),
            Self::CrtcInactive => (3, 0),
            Self::UnsupportedFramebuffer => (4, 0),
            Self::DeviceError(errno) => (5, errno as u32),
            Self::Stopped => (6, 0),
        }
    }

    fn from_wire(code: u16, detail: u32) -> Option<Self> {
        Some(match code {
            1 => Self::NotPrivileged,
            2 => Self::UnknownCrtc,
            3 => Self::CrtcInactive,
            4 => Self::UnsupportedFramebuffer,
            5 => Self::DeviceError(detail as i32),
            6 => Self::Stopped,
            _ => return None,
        })
    }
}

/// What the helper sends.
#[derive(Debug)]
pub enum CaptureEvent {
    Output {
        index: u8,
        count: u8,
        info: OutputInfo,
    },
    OutputsDone {
        count: u8,
    },
    Register {
        info: BufferInfo,
        fd: OwnedFd,
    },
    Unregister {
        buffer_id: u64,
    },
    Frame(CaptureFrame),
    Status(CaptureStatus),
}

fn header(kind: u8) -> [u8; CAPTURE_MSG_LEN] {
    let mut bytes = [0_u8; CAPTURE_MSG_LEN];
    bytes[..4].copy_from_slice(MAGIC);
    put_u16(&mut bytes, 4, CAPTURE_IPC_VERSION);
    bytes[6] = kind;
    bytes
}

fn check_header(bytes: &[u8]) -> io::Result<u8> {
    if bytes.len() != CAPTURE_MSG_LEN || &bytes[..4] != MAGIC {
        return Err(invalid_data("not a Canal C message"));
    }
    if get_u16(bytes, 4) != CAPTURE_IPC_VERSION {
        return Err(invalid_data("unsupported Canal C version"));
    }
    Ok(bytes[6])
}

pub fn encode_request(request: CaptureRequest) -> [u8; CAPTURE_MSG_LEN] {
    match request {
        CaptureRequest::ListOutputs => header(REQ_LIST_OUTPUTS),
        CaptureRequest::Start { crtc_id, max_fps } => {
            let mut bytes = header(REQ_START);
            put_u32(&mut bytes, 8, crtc_id);
            put_u16(&mut bytes, 12, max_fps);
            bytes
        }
        CaptureRequest::Stop => header(REQ_STOP),
    }
}

pub fn decode_request(bytes: &[u8]) -> io::Result<CaptureRequest> {
    match check_header(bytes)? {
        REQ_LIST_OUTPUTS => Ok(CaptureRequest::ListOutputs),
        REQ_START => {
            let crtc_id = get_u32(bytes, 8);
            if crtc_id == 0 {
                return Err(invalid_data("Start needs a CRTC"));
            }
            Ok(CaptureRequest::Start {
                crtc_id,
                max_fps: get_u16(bytes, 12),
            })
        }
        REQ_STOP => Ok(CaptureRequest::Stop),
        _ => Err(invalid_data("unknown Canal C request")),
    }
}

fn encode_output(index: u8, count: u8, info: &OutputInfo) -> [u8; CAPTURE_MSG_LEN] {
    let mut bytes = header(EV_OUTPUT);
    bytes[8] = index;
    bytes[9] = count;
    bytes[10] = u8::from(info.active);
    put_u32(&mut bytes, 12, info.crtc_id);
    put_u32(&mut bytes, 16, info.width);
    put_u32(&mut bytes, 20, info.height);
    put_u32(&mut bytes, 24, info.refresh_millihz);
    let name = truncate_name(&info.name);
    bytes[28..28 + name.len()].copy_from_slice(name.as_bytes());
    bytes
}

/// Longest prefix of `name` that fits, cut at a character boundary.
fn truncate_name(name: &str) -> &str {
    let mut end = name.len().min(MAX_OUTPUT_NAME_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

fn encode_register(info: &BufferInfo) -> [u8; CAPTURE_MSG_LEN] {
    let mut bytes = header(EV_REGISTER);
    put_u64(&mut bytes, 8, info.buffer_id);
    bytes[16] = match info.kind {
        BufferKind::Frame => 0,
        BufferKind::Cursor => 1,
    };
    bytes[17] = info.plane_count;
    put_u32(&mut bytes, 20, info.width);
    put_u32(&mut bytes, 24, info.height);
    put_u32(&mut bytes, 28, info.drm_format);
    put_u64(&mut bytes, 32, info.modifier);
    for plane in 0..4 {
        put_u32(&mut bytes, 40 + plane * 4, info.offsets[plane]);
        put_u32(&mut bytes, 56 + plane * 4, info.pitches[plane]);
    }
    put_u64(&mut bytes, 72, info.size);
    bytes
}

fn encode_frame(frame: &CaptureFrame) -> [u8; CAPTURE_MSG_LEN] {
    let mut bytes = header(EV_FRAME);
    put_u64(&mut bytes, 8, frame.sequence);
    put_u64(&mut bytes, 16, frame.buffer_id);
    put_u64(&mut bytes, 24, frame.vblank_ns);
    put_u32(&mut bytes, 32, frame.crtc_id);
    put_u32(&mut bytes, 36, frame.skipped_vblanks);
    put_u64(&mut bytes, 40, frame.cursor_buffer_id);
    put_u32(&mut bytes, 48, frame.cursor_position[0] as u32);
    put_u32(&mut bytes, 52, frame.cursor_position[1] as u32);
    for (index, value) in frame.source.iter().enumerate() {
        put_u32(&mut bytes, 56 + index * 4, *value);
    }
    bytes[72] = frame.hidden_overlays;
    bytes[73] = frame.flags;
    bytes
}

/// Encodes an event; `Register` events are encoded without their fd.
pub fn encode_event(event: &CaptureEvent) -> [u8; CAPTURE_MSG_LEN] {
    match event {
        CaptureEvent::Output { index, count, info } => encode_output(*index, *count, info),
        CaptureEvent::OutputsDone { count } => {
            let mut bytes = header(EV_OUTPUTS_DONE);
            bytes[8] = *count;
            bytes
        }
        CaptureEvent::Register { info, .. } => encode_register(info),
        CaptureEvent::Unregister { buffer_id } => {
            let mut bytes = header(EV_UNREGISTER);
            put_u64(&mut bytes, 8, *buffer_id);
            bytes
        }
        CaptureEvent::Frame(frame) => encode_frame(frame),
        CaptureEvent::Status(status) => {
            let mut bytes = header(EV_STATUS);
            let (code, detail) = status.to_wire();
            put_u16(&mut bytes, 8, code);
            put_u32(&mut bytes, 12, detail);
            bytes
        }
    }
}

/// Decodes an event; `fd` is the descriptor that came with the message.
/// Exactly `Register` carries one.
pub fn decode_event(bytes: &[u8], fd: Option<OwnedFd>) -> io::Result<CaptureEvent> {
    let kind = check_header(bytes)?;
    if (kind == EV_REGISTER) != fd.is_some() {
        return Err(invalid_data("Canal C fd attached to the wrong message"));
    }
    let event = match kind {
        EV_OUTPUT => {
            let name_bytes = &bytes[28..28 + MAX_OUTPUT_NAME_BYTES];
            let end = name_bytes
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(name_bytes.len());
            let name = std::str::from_utf8(&name_bytes[..end])
                .map_err(|_| invalid_data("output name is not UTF-8"))?
                .to_owned();
            let info = OutputInfo {
                crtc_id: get_u32(bytes, 12),
                name,
                active: bytes[10] != 0,
                width: get_u32(bytes, 16),
                height: get_u32(bytes, 20),
                refresh_millihz: get_u32(bytes, 24),
            };
            let (index, count) = (bytes[8], bytes[9]);
            if info.crtc_id == 0 || index >= count || usize::from(count) > MAX_CAPTURE_OUTPUTS {
                return Err(invalid_data("malformed Canal C output"));
            }
            CaptureEvent::Output { index, count, info }
        }
        EV_OUTPUTS_DONE => CaptureEvent::OutputsDone { count: bytes[8] },
        EV_REGISTER => {
            let kind = match bytes[16] {
                0 => BufferKind::Frame,
                1 => BufferKind::Cursor,
                _ => return Err(invalid_data("unknown Canal C buffer kind")),
            };
            let mut offsets = [0; 4];
            let mut pitches = [0; 4];
            for plane in 0..4 {
                offsets[plane] = get_u32(bytes, 40 + plane * 4);
                pitches[plane] = get_u32(bytes, 56 + plane * 4);
            }
            let info = BufferInfo {
                buffer_id: get_u64(bytes, 8),
                kind,
                width: get_u32(bytes, 20),
                height: get_u32(bytes, 24),
                drm_format: get_u32(bytes, 28),
                modifier: get_u64(bytes, 32),
                plane_count: bytes[17],
                offsets,
                pitches,
                size: get_u64(bytes, 72),
            };
            if !info.is_well_formed() {
                return Err(invalid_data("malformed Canal C buffer"));
            }
            CaptureEvent::Register {
                info,
                fd: fd.ok_or_else(|| invalid_data("Register without fd"))?,
            }
        }
        EV_UNREGISTER => CaptureEvent::Unregister {
            buffer_id: get_u64(bytes, 8),
        },
        EV_FRAME => {
            let mut source = [0; 4];
            for (index, value) in source.iter_mut().enumerate() {
                *value = get_u32(bytes, 56 + index * 4);
            }
            let frame = CaptureFrame {
                sequence: get_u64(bytes, 8),
                buffer_id: get_u64(bytes, 16),
                vblank_ns: get_u64(bytes, 24),
                crtc_id: get_u32(bytes, 32),
                skipped_vblanks: get_u32(bytes, 36),
                cursor_buffer_id: get_u64(bytes, 40),
                cursor_position: [get_u32(bytes, 48) as i32, get_u32(bytes, 52) as i32],
                source,
                hidden_overlays: bytes[72],
                flags: bytes[73],
            };
            if frame.buffer_id == 0 || frame.crtc_id == 0 {
                return Err(invalid_data("malformed Canal C frame"));
            }
            CaptureEvent::Frame(frame)
        }
        EV_STATUS => CaptureEvent::Status(
            CaptureStatus::from_wire(get_u16(bytes, 8), get_u32(bytes, 12))
                .ok_or_else(|| invalid_data("unknown Canal C status"))?,
        ),
        _ => return Err(invalid_data("unknown Canal C event")),
    };
    Ok(event)
}

/// `capture.sock` in the SnailXR IPC directory: `$XDG_RUNTIME_DIR/snailxr`,
/// else `~/.local/share/snailxr/run`.
pub fn default_capture_socket() -> Option<PathBuf> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    absolute("XDG_RUNTIME_DIR")
        .map(|runtime| runtime.join("snailxr"))
        .or_else(|| absolute("HOME").map(|home| home.join(".local/share/snailxr/run")))
        .map(|directory| directory.join(CAPTURE_SOCKET_NAME))
}

/// Helper side: the listening socket.
pub struct CaptureListener {
    fd: OwnedFd,
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl CaptureListener {
    /// Binds in an owner-only (`0700`) same-user directory. A socket left by
    /// a dead helper is replaced; a live one is an `AddrInUse` error.
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        validate_private_parent(path)?;
        if let Ok(metadata) = fs::symlink_metadata(path) {
            if !metadata.file_type().is_socket() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "capture socket path exists and is not a socket",
                ));
            }
            match connect_seqpacket_timeout(path, Duration::from_millis(200)) {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "another snail-capture is running",
                    ))
                }
                Err(_) => fs::remove_file(path)?,
            }
        }
        let fd = bind_seqpacket(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        listen_seqpacket(&fd, 2)?;
        let metadata = fs::symlink_metadata(path)?;
        Ok(Self {
            fd,
            path: path.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn poll_readable(&self, timeout_ms: i32) -> bool {
        poll_fd_readable(self.fd.as_raw_fd(), timeout_ms)
    }

    /// Accepts one connection from the same user.
    pub fn accept(&self) -> io::Result<CaptureConn> {
        let fd = accept_seqpacket(&self.fd)?;
        verify_same_user(&fd)?;
        Ok(CaptureConn { fd })
    }
}

impl Drop for CaptureListener {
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

/// Helper side of one connection.
pub struct CaptureConn {
    fd: OwnedFd,
}

impl CaptureConn {
    pub fn poll_readable(&self, timeout_ms: i32) -> bool {
        poll_fd_readable(self.fd.as_raw_fd(), timeout_ms)
    }

    /// Next request; `Ok(None)` when the server disconnected. With
    /// `dontwait`, `WouldBlock` means nothing is queued.
    pub fn recv_request(&self, dontwait: bool) -> io::Result<Option<CaptureRequest>> {
        let mut bytes = [0_u8; CAPTURE_MSG_LEN];
        match recv_seqpacket_with_fd(self.fd.as_raw_fd(), &mut bytes, dontwait)? {
            None => Ok(None),
            Some((_, Some(_))) => Err(invalid_data("Canal C request with an fd")),
            Some((length, None)) => decode_request(&bytes[..length]).map(Some),
        }
    }

    /// Sends an event (with the fd of a `Register`). Blocks while the
    /// server's queue is full, so a stalled server slows capture down
    /// instead of losing registrations.
    pub fn send(&self, event: &CaptureEvent) -> io::Result<()> {
        let fd = match event {
            CaptureEvent::Register { fd, .. } => Some(fd.as_raw_fd()),
            _ => None,
        };
        send_all(&self.fd, &encode_event(event), fd)
    }
}

fn send_all(
    socket: &OwnedFd,
    bytes: &[u8; CAPTURE_MSG_LEN],
    fd: Option<std::os::fd::RawFd>,
) -> io::Result<()> {
    let written = send_seqpacket_with_fd(socket.as_raw_fd(), bytes, fd, false)?;
    if written != bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "short Canal C write",
        ));
    }
    Ok(())
}

/// Server side: the connection to the helper.
pub struct CaptureClient {
    fd: OwnedFd,
}

impl CaptureClient {
    /// Connects to the helper and checks that it runs as this user.
    pub fn connect_timeout(path: impl AsRef<Path>, timeout: Duration) -> io::Result<Self> {
        let fd = connect_seqpacket_timeout(path.as_ref(), timeout)?;
        set_nonblocking_fd(fd.as_raw_fd(), false)?;
        verify_same_user(&fd)?;
        Ok(Self { fd })
    }

    pub fn request(&self, request: CaptureRequest) -> io::Result<()> {
        send_all(&self.fd, &encode_request(request), None)
    }

    pub fn poll_readable(&self, timeout_ms: i32) -> bool {
        poll_fd_readable(self.fd.as_raw_fd(), timeout_ms)
    }

    /// Next event; `Ok(None)` when the helper went away.
    pub fn recv_event(&self, dontwait: bool) -> io::Result<Option<CaptureEvent>> {
        let mut bytes = [0_u8; CAPTURE_MSG_LEN];
        match recv_seqpacket_with_fd(self.fd.as_raw_fd(), &mut bytes, dontwait)? {
            None => Ok(None),
            Some((length, fd)) => decode_event(&bytes[..length], fd).map(Some),
        }
    }
}

/// A connected helper/server pair, for tests.
pub fn capture_pair() -> io::Result<(CaptureConn, CaptureClient)> {
    let (helper, server) = create_seqpacket_pair()?;
    Ok((CaptureConn { fd: helper }, CaptureClient { fd: server }))
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, SeekFrom, Write};
    use std::os::unix::net::UnixListener;

    use super::*;
    use crate::connect::create_memfd_file;

    fn frame() -> CaptureFrame {
        CaptureFrame {
            sequence: 41,
            crtc_id: 77,
            buffer_id: 3,
            vblank_ns: 123_456_789_000,
            skipped_vblanks: 2,
            source: [0, 0, 2_560, 1_440],
            cursor_buffer_id: 9,
            cursor_position: [-12, 700],
            hidden_overlays: 1,
            flags: FRAME_FLAG_CONTENT_CHANGED | FRAME_FLAG_CURSOR_CHANGED,
        }
    }

    fn buffer(kind: BufferKind) -> BufferInfo {
        BufferInfo {
            buffer_id: 3,
            kind,
            width: 2_560,
            height: 1_440,
            drm_format: u32::from_le_bytes(*b"XR24"),
            modifier: 0x0100_0000_0000_000b,
            plane_count: 2,
            offsets: [0, 14_745_600, 0, 0],
            pitches: [10_240, 512, 0, 0],
            size: 15_000_000,
        }
    }

    #[test]
    fn requests_round_trip_and_bad_ones_are_refused() {
        for request in [
            CaptureRequest::ListOutputs,
            CaptureRequest::Start {
                crtc_id: 77,
                max_fps: 60,
            },
            CaptureRequest::Stop,
        ] {
            assert_eq!(decode_request(&encode_request(request)).unwrap(), request);
        }
        let mut zero_crtc = encode_request(CaptureRequest::Start {
            crtc_id: 1,
            max_fps: 0,
        });
        put_u32(&mut zero_crtc, 8, 0);
        assert!(decode_request(&zero_crtc).is_err());
        let mut wrong_version = encode_request(CaptureRequest::Stop);
        put_u16(&mut wrong_version, 4, 2);
        assert!(decode_request(&wrong_version).is_err());
        assert!(decode_request(&[0; 12]).is_err());
    }

    #[test]
    fn events_round_trip() {
        let output = OutputInfo {
            crtc_id: 77,
            name: "DP-1".to_owned(),
            active: true,
            width: 2_560,
            height: 1_440,
            refresh_millihz: 165_000,
        };
        match decode_event(
            &encode_event(&CaptureEvent::Output {
                index: 0,
                count: 2,
                info: output.clone(),
            }),
            None,
        )
        .unwrap()
        {
            CaptureEvent::Output { index, count, info } => {
                assert_eq!((index, count, info), (0, 2, output.clone()));
            }
            other => panic!("{other:?}"),
        }
        match decode_event(&encode_event(&CaptureEvent::Frame(frame())), None).unwrap() {
            CaptureEvent::Frame(decoded) => assert_eq!(decoded, frame()),
            other => panic!("{other:?}"),
        }
        for status in [
            CaptureStatus::NotPrivileged,
            CaptureStatus::UnknownCrtc,
            CaptureStatus::CrtcInactive,
            CaptureStatus::UnsupportedFramebuffer,
            CaptureStatus::DeviceError(13),
            CaptureStatus::Stopped,
        ] {
            match decode_event(&encode_event(&CaptureEvent::Status(status)), None).unwrap() {
                CaptureEvent::Status(decoded) => assert_eq!(decoded, status),
                other => panic!("{other:?}"),
            }
        }
        // Long names are cut at a character boundary.
        let long = OutputInfo {
            name: "é".repeat(20),
            ..output
        };
        let bytes = encode_event(&CaptureEvent::Output {
            index: 0,
            count: 1,
            info: long,
        });
        match decode_event(&bytes, None).unwrap() {
            CaptureEvent::Output { info, .. } => assert_eq!(info.name, "é".repeat(16)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn fds_come_only_with_registrations() {
        let register = encode_register(&buffer(BufferKind::Frame));
        assert!(
            decode_event(&register, None).is_err(),
            "Register needs an fd"
        );
        let memfd = || OwnedFd::from(create_memfd_file(c"snailxr-capture-test"));
        assert!(decode_event(&encode_event(&CaptureEvent::Frame(frame())), Some(memfd())).is_err());
        let mut bad = buffer(BufferKind::Cursor);
        bad.plane_count = 1; // pitch of plane 1 is set but unused
        assert!(decode_event(&encode_register(&bad), Some(memfd())).is_err());
    }

    #[test]
    fn buffers_and_frames_cross_a_socket_with_their_fd() {
        let (helper, server) = capture_pair().unwrap();
        server
            .request(CaptureRequest::Start {
                crtc_id: 77,
                max_fps: 0,
            })
            .unwrap();
        assert_eq!(
            helper.recv_request(false).unwrap(),
            Some(CaptureRequest::Start {
                crtc_id: 77,
                max_fps: 0
            })
        );

        let mut file = create_memfd_file(c"snailxr-capture-buffer");
        file.write_all(b"pixels").unwrap();
        helper
            .send(&CaptureEvent::Register {
                info: buffer(BufferKind::Frame),
                fd: OwnedFd::from(file),
            })
            .unwrap();
        helper.send(&CaptureEvent::Frame(frame())).unwrap();
        helper
            .send(&CaptureEvent::Unregister { buffer_id: 3 })
            .unwrap();

        match server.recv_event(false).unwrap().unwrap() {
            CaptureEvent::Register { info, fd } => {
                assert_eq!(info, buffer(BufferKind::Frame));
                let mut received = fs::File::from(fd);
                assert_eq!(received.seek(SeekFrom::End(0)).unwrap(), 6);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            server.recv_event(false).unwrap(),
            Some(CaptureEvent::Frame(_))
        ));
        assert!(matches!(
            server.recv_event(false).unwrap(),
            Some(CaptureEvent::Unregister { buffer_id: 3 })
        ));
        drop(helper);
        assert!(server.recv_event(false).unwrap().is_none(), "helper gone");
    }

    #[test]
    fn listener_replaces_a_dead_socket_and_refuses_a_live_one() {
        let directory =
            std::env::temp_dir().join(format!("snailxr-capture-ipc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.join(CAPTURE_SOCKET_NAME);

        let first = CaptureListener::bind(&path).unwrap();
        let error = CaptureListener::bind(&path).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        // The liveness probe of that second bind is queued first and is
        // already closed.
        let probe = first.accept().unwrap();
        assert!(probe.recv_request(false).unwrap().is_none());
        let client = CaptureClient::connect_timeout(&path, Duration::from_secs(1)).unwrap();
        let conn = first.accept().unwrap();
        client.request(CaptureRequest::ListOutputs).unwrap();
        assert_eq!(
            conn.recv_request(false).unwrap(),
            Some(CaptureRequest::ListOutputs)
        );
        drop((client, conn, first));
        assert!(!path.exists(), "a clean exit removes the socket");

        // A killed helper leaves its socket file behind.
        drop(UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        let second = CaptureListener::bind(&path).unwrap();
        drop(second);
        assert!(!path.exists());
        fs::remove_dir_all(&directory).unwrap();
    }
}
