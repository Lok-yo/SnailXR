use super::{
    decode_reply, decode_request, encode_reply, encode_request, CalibrationMailbox,
    CalibrationReply, CalibrationRequest, REQUEST_LEN, RESPONSE_LEN,
};
use crate::wire::{read_fixed, remaining, write_fixed};
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Separate owner-only listener. Binding never replaces an existing path.
pub struct CalibrationListener {
    listener: UnixListener,
    path: PathBuf,
    device: u64,
    inode: u64,
}
impl CalibrationListener {
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "explicit private directory required",
                )
            })?;
        let metadata = fs::symlink_metadata(parent)?;
        if !metadata.is_dir()
            || metadata.mode() & 0o077 != 0
            || metadata.uid() != crate::connect::effective_uid()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "same-user private directory required",
            ));
        }
        let listener = UnixListener::bind(path)?;
        let metadata = fs::symlink_metadata(path)?;
        let owned = Self {
            listener,
            path: path.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        owned.listener.set_nonblocking(true)?;
        Ok(owned)
    }
    pub fn accept(&self) -> io::Result<UnixStream> {
        let (stream, _) = self.listener.accept()?;
        crate::connect::verify_same_user(&stream)?;
        Ok(stream)
    }
}
impl Drop for CalibrationListener {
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

/// Worker-only synchronous client. One request/reply with a whole-exchange deadline.
pub struct CalibrationClient {
    stream: UnixStream,
}
impl CalibrationClient {
    pub fn connect_timeout(path: impl AsRef<Path>, timeout: Duration) -> io::Result<Self> {
        Ok(Self {
            stream: crate::connect::connect_timeout(path.as_ref(), timeout)?,
        })
    }
    pub fn from_stream(stream: UnixStream) -> io::Result<Self> {
        crate::connect::verify_same_user(&stream)?;
        Ok(Self { stream })
    }
    /// On any error discard this connection; never resume partial framing.
    pub fn poll(
        &mut self,
        request: CalibrationRequest,
        timeout: Duration,
    ) -> io::Result<CalibrationReply> {
        if timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "zero exchange timeout",
            ));
        }
        let started = Instant::now();
        write_fixed(
            &mut self.stream,
            &encode_request(request)?,
            started,
            Some(timeout),
        )?;
        let mut bytes = [0; RESPONSE_LEN];
        read_fixed(&mut self.stream, &mut bytes, started, Some(timeout), false)?;
        remaining(started, Some(timeout))?;
        let reply = decode_reply(&bytes)?;
        if reply.target != request.target {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "reply target changed",
            ));
        }
        Ok(reply)
    }
}

/// One same-user client at a time, fixed buffers and bounded cancellation.
pub fn serve_calibration_connection(
    mut stream: UnixStream,
    mailbox: &CalibrationMailbox,
    stop: &AtomicBool,
    timeout: Duration,
) -> io::Result<u64> {
    if timeout.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "zero server timeout",
        ));
    }
    crate::connect::verify_same_user(&stream)?;
    mailbox.invalidate();
    struct InvalidateOnExit<'a>(&'a CalibrationMailbox);
    impl Drop for InvalidateOnExit<'_> {
        fn drop(&mut self) {
            self.0.invalidate();
        }
    }
    let _invalidation = InvalidateOnExit(mailbox);
    let mut target = None;
    let mut requests = 0_u64;
    while !stop.load(Ordering::Acquire) {
        let mut bytes = [0; REQUEST_LEN];
        if !read_fixed(&mut stream, &mut bytes, Instant::now(), Some(timeout), true)? {
            break;
        }
        let request = decode_request(&bytes)?;
        if target.is_some_and(|target| target != request.target) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "target changes require a new connection",
            ));
        }
        target = Some(request.target);
        let reply = mailbox.try_reply(request).map_err(io::Error::other)?;
        write_fixed(
            &mut stream,
            &encode_reply(reply)?,
            Instant::now(),
            Some(timeout),
        )?;
        requests = requests.saturating_add(1);
    }
    Ok(requests)
}
