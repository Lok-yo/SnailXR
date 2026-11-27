//! OBS mirror socket (`spectator.sock`, RFC-0010 §3.5, ADR-0013).
//!
//! An ordered message socket (`SOCK_SEQPACKET`) in the server's private IPC
//! directory, so only the same user can connect. Every message is exactly
//! [`MIRROR_MSG_LEN`] bytes, little endian, and carries at most one file
//! descriptor. The OBS plugin (`integrations/obs-snailxr`, C) speaks the same
//! layout:
//!
//! | Offset | Size | Field |
//! | ---: | ---: | --- |
//! | 0 | 4 | magic `"SXMR"` |
//! | 4 | 1 | type (1 hello, 2 config, 3 buffer, 4 frame, 5 release, 6 bye) |
//! | 5 | 1 | version ([`MIRROR_IPC_VERSION`]) |
//! | 6 | 2 | reserved, zero |
//! | 8 | 56 | body of the type, zero padded |
//!
//! 1. The client sends `Hello` with what it can import.
//! 2. The server answers `Config`, then one `Buffer` per slot with its fd
//!    (a DMA-BUF of the canvas, or a `memfd` in SHM mode).
//! 3. For each finished picture the server sends `Frame{slot}`; the client
//!    sends `Release{slot}` when it no longer reads it. The server never
//!    writes a slot the client holds.
//! 4. A new `Config` (with a new generation) replaces the buffers; `Bye` ends.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::time::Duration;

use crate::connect::{
    accept_seqpacket, bind_seqpacket, connect_seqpacket_timeout, create_sealed_memfd,
    create_seqpacket_pair, listen_seqpacket, poll_fd_readable, recv_seqpacket_with_fd,
    send_seqpacket_with_fd, validate_private_parent, verify_same_user,
};

/// Socket file name inside the server's IPC directory.
pub const MIRROR_SOCKET_NAME: &str = "spectator.sock";
/// Wire version of this layout.
pub const MIRROR_IPC_VERSION: u8 = 1;
/// Every message is this long.
pub const MIRROR_MSG_LEN: usize = 64;
/// `"SXMR"` little endian.
pub const MIRROR_MAGIC: u32 = u32::from_le_bytes(*b"SXMR");
/// `DRM_FORMAT_ABGR8888` (`AB24`): bytes R, G, B, A in memory.
pub const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");

/// Client capability: imports DMA-BUFs.
pub const MIRROR_CAP_DMABUF: u32 = 1 << 0;
/// Client capability: reads shared memory.
pub const MIRROR_CAP_SHM: u32 = 1 << 1;

/// How the buffers are shared.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum MirrorMode {
    /// Each buffer is a DMA-BUF of the GPU canvas (zero copy).
    DmaBuf = 1,
    /// Each buffer is a `memfd` with tightly packed RGBA rows.
    Shm = 2,
}

/// Why the server ends the connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum MirrorByeReason {
    /// Another OBS is already connected.
    Busy = 1,
    /// The user turned the mirror off.
    MirrorOff = 2,
    /// The server is stopping.
    Shutdown = 3,
    /// No buffer kind the client can import.
    Unsupported = 4,
}

/// Buffer layout of a `Config`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MirrorConfig {
    pub generation: u32,
    pub width: u32,
    pub height: u32,
    pub drm_fourcc: u32,
    pub modifier: u64,
    pub stride: u32,
    pub offset: u32,
    pub size: u64,
    pub slots: u32,
    pub mode: MirrorMode,
    pub fps: u32,
}

/// One mirror message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MirrorMessage {
    Hello {
        caps: u32,
    },
    Config(MirrorConfig),
    Buffer {
        generation: u32,
        slot: u32,
    },
    Frame {
        generation: u32,
        slot: u32,
        sequence: u64,
        pts_ns: u64,
    },
    Release {
        generation: u32,
        slot: u32,
    },
    Bye {
        reason: MirrorByeReason,
    },
}

fn put_u32(out: &mut [u8; MIRROR_MSG_LEN], at: usize, value: u32) {
    out[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut [u8; MIRROR_MSG_LEN], at: usize, value: u64) {
    out[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn get_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("in bounds"))
}

fn get_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("in bounds"))
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

impl MirrorMessage {
    const fn kind(&self) -> u8 {
        match self {
            Self::Hello { .. } => 1,
            Self::Config(_) => 2,
            Self::Buffer { .. } => 3,
            Self::Frame { .. } => 4,
            Self::Release { .. } => 5,
            Self::Bye { .. } => 6,
        }
    }

    /// The 64 wire bytes.
    pub fn encode(&self) -> [u8; MIRROR_MSG_LEN] {
        let mut out = [0_u8; MIRROR_MSG_LEN];
        put_u32(&mut out, 0, MIRROR_MAGIC);
        out[4] = self.kind();
        out[5] = MIRROR_IPC_VERSION;
        match *self {
            Self::Hello { caps } => put_u32(&mut out, 8, caps),
            Self::Config(c) => {
                put_u32(&mut out, 8, c.generation);
                put_u32(&mut out, 12, c.width);
                put_u32(&mut out, 16, c.height);
                put_u32(&mut out, 20, c.drm_fourcc);
                put_u64(&mut out, 24, c.modifier);
                put_u32(&mut out, 32, c.stride);
                put_u32(&mut out, 36, c.offset);
                put_u64(&mut out, 40, c.size);
                put_u32(&mut out, 48, c.slots);
                put_u32(&mut out, 52, c.mode as u32);
                put_u32(&mut out, 56, c.fps);
            }
            Self::Buffer { generation, slot } | Self::Release { generation, slot } => {
                put_u32(&mut out, 8, generation);
                put_u32(&mut out, 12, slot);
            }
            Self::Frame {
                generation,
                slot,
                sequence,
                pts_ns,
            } => {
                put_u32(&mut out, 8, generation);
                put_u32(&mut out, 12, slot);
                put_u64(&mut out, 16, sequence);
                put_u64(&mut out, 24, pts_ns);
            }
            Self::Bye { reason } => put_u32(&mut out, 8, reason as u32),
        }
        out
    }

    /// Parses exactly one message.
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() != MIRROR_MSG_LEN {
            return Err(invalid("mirror message has the wrong length"));
        }
        if get_u32(bytes, 0) != MIRROR_MAGIC {
            return Err(invalid("mirror message has a bad magic"));
        }
        if bytes[5] != MIRROR_IPC_VERSION {
            return Err(invalid("unsupported mirror version"));
        }
        Ok(match bytes[4] {
            1 => Self::Hello {
                caps: get_u32(bytes, 8),
            },
            2 => Self::Config(MirrorConfig {
                generation: get_u32(bytes, 8),
                width: get_u32(bytes, 12),
                height: get_u32(bytes, 16),
                drm_fourcc: get_u32(bytes, 20),
                modifier: get_u64(bytes, 24),
                stride: get_u32(bytes, 32),
                offset: get_u32(bytes, 36),
                size: get_u64(bytes, 40),
                slots: get_u32(bytes, 48),
                mode: match get_u32(bytes, 52) {
                    1 => MirrorMode::DmaBuf,
                    2 => MirrorMode::Shm,
                    _ => return Err(invalid("unknown mirror mode")),
                },
                fps: get_u32(bytes, 56),
            }),
            3 => Self::Buffer {
                generation: get_u32(bytes, 8),
                slot: get_u32(bytes, 12),
            },
            4 => Self::Frame {
                generation: get_u32(bytes, 8),
                slot: get_u32(bytes, 12),
                sequence: get_u64(bytes, 16),
                pts_ns: get_u64(bytes, 24),
            },
            5 => Self::Release {
                generation: get_u32(bytes, 8),
                slot: get_u32(bytes, 12),
            },
            6 => Self::Bye {
                reason: match get_u32(bytes, 8) {
                    1 => MirrorByeReason::Busy,
                    2 => MirrorByeReason::MirrorOff,
                    3 => MirrorByeReason::Shutdown,
                    4 => MirrorByeReason::Unsupported,
                    _ => return Err(invalid("unknown bye reason")),
                },
            },
            _ => return Err(invalid("unknown mirror message type")),
        })
    }
}

/// The server's listening socket.
pub struct MirrorListener {
    fd: OwnedFd,
}

impl MirrorListener {
    /// Binds `path` (its directory must be private, mode 0700). Accepting
    /// never blocks.
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        validate_private_parent(path)?;
        clear_stale_seqpacket(path)?;
        let fd = bind_seqpacket(path)?;
        listen_seqpacket(&fd, 2)?;
        Ok(Self { fd })
    }

    /// A waiting client from the same user, if any.
    pub fn accept(&self) -> io::Result<Option<MirrorConnection>> {
        match accept_seqpacket(&self.fd) {
            Ok(fd) => {
                verify_same_user(&fd)?;
                Ok(Some(MirrorConnection { fd }))
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// One side of a mirror connection.
pub struct MirrorConnection {
    fd: OwnedFd,
}

impl MirrorConnection {
    /// Connects to a server (the plugin side; used by tests and tools).
    pub fn connect(path: impl AsRef<Path>, timeout: Duration) -> io::Result<Self> {
        let fd = connect_seqpacket_timeout(path.as_ref(), timeout)?;
        Ok(Self { fd })
    }

    /// A connected pair (tests).
    pub fn pair() -> io::Result<(Self, Self)> {
        let (a, b) = create_seqpacket_pair()?;
        Ok((Self { fd: a }, Self { fd: b }))
    }

    /// Sends `message` with an optional fd. `Ok(false)` when the socket is
    /// full and `nonblocking` (the message was not sent).
    pub fn send(
        &self,
        message: &MirrorMessage,
        fd: Option<&OwnedFd>,
        nonblocking: bool,
    ) -> io::Result<bool> {
        let bytes = message.encode();
        match send_seqpacket_with_fd(
            self.fd.as_raw_fd(),
            &bytes,
            fd.map(AsRawFd::as_raw_fd),
            nonblocking,
        ) {
            Ok(n) if n == MIRROR_MSG_LEN => Ok(true),
            Ok(n) => Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("short mirror send ({n} of {MIRROR_MSG_LEN} bytes)"),
            )),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Signals EOF to the peer without closing our fd immediately.
    pub fn shutdown_write(&self) {
        crate::connect::shutdown_write_fd(self.fd.as_raw_fd());
    }

    /// Waits up to `timeout` for one message. `Ok(None)` on timeout;
    /// `Err(UnexpectedEof)` when the peer closed.
    pub fn recv(&self, timeout: Duration) -> io::Result<Option<(MirrorMessage, Option<OwnedFd>)>> {
        let millis = if timeout.is_zero() {
            0
        } else {
            i32::try_from(timeout.as_millis().max(1)).unwrap_or(i32::MAX)
        };
        if !poll_fd_readable(self.fd.as_raw_fd(), millis) {
            return Ok(None);
        }
        let mut bytes = [0_u8; MIRROR_MSG_LEN];
        match recv_seqpacket_with_fd(self.fd.as_raw_fd(), &mut bytes, true) {
            Ok(None) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "mirror peer closed",
            )),
            Ok(Some((len, fd))) => Ok(Some((MirrorMessage::decode(&bytes[..len])?, fd))),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn clear_stale_seqpacket(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !meta.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "mirror socket path exists and is not a socket",
        ));
    }
    match connect_seqpacket_timeout(path, Duration::from_millis(50)) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another SnailXR OBS mirror is already listening",
        )),
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => std::fs::remove_file(path),
        Err(e) => Err(e),
    }
}

/// A shared-memory buffer for [`MirrorMode::Shm`].
pub fn create_shm_buffer(len: u64) -> io::Result<std::fs::File> {
    create_sealed_memfd(c"snailxr-mirror", len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};

    fn config() -> MirrorConfig {
        MirrorConfig {
            generation: 3,
            width: 1_920,
            height: 1_080,
            drm_fourcc: DRM_FORMAT_ABGR8888,
            modifier: 0,
            stride: 7_680,
            offset: 0,
            size: 8_294_400,
            slots: 4,
            mode: MirrorMode::DmaBuf,
            fps: 60,
        }
    }

    #[test]
    fn messages_have_fixed_bytes_and_round_trip() {
        let hello = MirrorMessage::Hello {
            caps: MIRROR_CAP_DMABUF | MIRROR_CAP_SHM,
        };
        let bytes = hello.encode();
        assert_eq!(&bytes[..8], &[b'S', b'X', b'M', b'R', 1, 1, 0, 0]);
        assert_eq!(&bytes[8..12], &[3, 0, 0, 0]);
        assert!(bytes[12..].iter().all(|&b| b == 0));
        for message in [
            hello,
            MirrorMessage::Config(config()),
            MirrorMessage::Buffer {
                generation: 3,
                slot: 2,
            },
            MirrorMessage::Frame {
                generation: 3,
                slot: 1,
                sequence: 99,
                pts_ns: 123_456_789,
            },
            MirrorMessage::Release {
                generation: 3,
                slot: 1,
            },
            MirrorMessage::Bye {
                reason: MirrorByeReason::Busy,
            },
        ] {
            assert_eq!(MirrorMessage::decode(&message.encode()).unwrap(), message);
        }
        assert_eq!(DRM_FORMAT_ABGR8888, 0x3432_4241);
        let mut bad = hello.encode();
        bad[5] = 9;
        assert!(MirrorMessage::decode(&bad).is_err());
        assert!(MirrorMessage::decode(&bytes[..60]).is_err());
    }

    #[test]
    fn buffers_travel_with_their_fd() {
        let (server, client) = MirrorConnection::pair().unwrap();
        client
            .send(
                &MirrorMessage::Hello {
                    caps: MIRROR_CAP_SHM,
                },
                None,
                false,
            )
            .unwrap();
        let (hello, fd) = server.recv(Duration::from_secs(1)).unwrap().unwrap();
        assert_eq!(
            hello,
            MirrorMessage::Hello {
                caps: MIRROR_CAP_SHM
            }
        );
        assert!(fd.is_none());

        let mut shm = create_shm_buffer(16).unwrap();
        shm.write_all(b"RGBARGBARGBARGBA").unwrap();
        let shared = OwnedFd::from(shm.try_clone().unwrap());
        assert!(server
            .send(
                &MirrorMessage::Buffer {
                    generation: 1,
                    slot: 0,
                },
                Some(&shared),
                false,
            )
            .unwrap());
        let (buffer, fd) = client.recv(Duration::from_secs(1)).unwrap().unwrap();
        assert_eq!(
            buffer,
            MirrorMessage::Buffer {
                generation: 1,
                slot: 0
            }
        );
        let mut received = std::fs::File::from(fd.unwrap());
        received.seek(SeekFrom::Start(0)).unwrap();
        let mut text = String::new();
        received.read_to_string(&mut text).unwrap();
        assert_eq!(text, "RGBARGBARGBARGBA");
        // Nothing more waiting.
        assert!(client.recv(Duration::from_millis(10)).unwrap().is_none());
        drop(server);
        assert!(client.recv(Duration::from_millis(100)).is_err());
    }
}
