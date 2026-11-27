//! Linux-only, deadline-bounded connection establishment outside XR callbacks.

use std::io;
use std::mem::{offset_of, size_of, zeroed, MaybeUninit};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) fn connect_timeout(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    let fd = connect_socket_timeout(path, libc::SOCK_STREAM, timeout)?;
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

pub(crate) fn connect_seqpacket_timeout(path: &Path, timeout: Duration) -> io::Result<OwnedFd> {
    let fd = connect_socket_timeout(path, libc::SOCK_SEQPACKET, timeout)?;
    set_nonblocking_fd(fd.as_raw_fd(), false)?;
    Ok(fd)
}

pub(crate) fn poll_fd_readable(fd: RawFd, timeout_ms: i32) -> bool {
    let timeout_ms = timeout_ms.max(0);
    let deadline = (timeout_ms > 0)
        .then(|| Instant::now() + Duration::from_millis(timeout_ms as u64));
    loop {
        let remaining_ms = match deadline {
            Some(end) => {
                let rem = end.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    0
                } else {
                    i32::try_from(rem.as_millis().max(1)).unwrap_or(i32::MAX)
                }
            }
            None => 0,
        };
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to one valid `pollfd` for the duration of this syscall.
        let rc = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
        if rc > 0 {
            return (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0;
        }
        if rc == 0 {
            return false;
        }
        if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
            && deadline.is_none_or(|end| Instant::now() < end)
        {
            continue;
        }
        return false;
    }
}

pub(crate) fn set_nonblocking_fd(raw_fd: libc::c_int, nonblocking: bool) -> io::Result<()> {
    // SAFETY: F_GETFL/F_SETFL operate on an open socket descriptor owned by the caller.
    let flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let updated = if nonblocking {
        flags | libc::O_NONBLOCK
    } else {
        flags & !libc::O_NONBLOCK
    };
    if updated != flags {
        // SAFETY: updated retains valid file status flags while toggling O_NONBLOCK.
        if unsafe { libc::fcntl(raw_fd, libc::F_SETFL, updated) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(crate) fn encode_unix_addr(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: all-zero is a valid initial sockaddr_un representation; every
    // field used by bind/connect is initialized below.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= address.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid local socket path",
        ));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (target, source) in address.sun_path.iter_mut().zip(bytes) {
        *target = *source as libc::c_char;
    }
    let address_len =
        (offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    Ok((address, address_len))
}

fn connect_socket_timeout(
    path: &Path,
    sock_type: libc::c_int,
    timeout: Duration,
) -> io::Result<OwnedFd> {
    if timeout.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "local socket timeout is zero",
        ));
    }
    let (address, address_len) = encode_unix_addr(path)?;
    // SAFETY: the arguments select a valid AF_UNIX socket. CLOEXEC avoids
    // leaking it to children; NONBLOCK bounds even a full listener backlog.
    let raw = unsafe {
        libc::socket(
            libc::AF_UNIX,
            sock_type | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socket returned one owned, live fd; OwnedFd closes every error path.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: address_len includes only initialized family/path bytes and the
    // trailing NUL, fits sockaddr_un, and fd belongs to this call.
    let result = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&address as *const libc::sockaddr_un).cast(),
            address_len,
        )
    };
    if result != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            // Linux AF_UNIX may return EAGAIN for a full backlog. Close and
            // let the worker retry later, rather than waiting without a bound.
            return Err(error);
        }
        wait_connected(&fd, timeout)?;
    }
    verify_same_user(&fd)?;
    Ok(fd)
}

fn wait_connected(fd: &OwnedFd, timeout: Duration) -> io::Result<()> {
    let started = Instant::now();
    loop {
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "local socket connect timed out",
            ));
        }
        let mut descriptor = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let millis = remaining
            .as_millis()
            .saturating_add(1)
            .min(i32::MAX as u128) as i32;
        // SAFETY: descriptor points to one initialized writable pollfd, whose
        // fd remains owned by the caller for the entire bounded poll.
        let result = unsafe { libc::poll(&mut descriptor, 1, millis) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if result == 0 {
            continue;
        }
        let mut socket_error: libc::c_int = 0;
        let mut length = size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: the output and length pointers reference correctly sized
        // writable storage; SO_ERROR is valid for this owned socket.
        let result = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&mut socket_error as *mut libc::c_int).cast(),
                &mut length,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        if socket_error != 0 {
            return Err(io::Error::from_raw_os_error(socket_error));
        }
        return Ok(());
    }
}

pub(crate) fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and only reads process credentials.
    unsafe { libc::geteuid() }
}

pub(crate) fn validate_private_parent(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "explicit private directory required",
            )
        })?;
    let metadata = std::fs::symlink_metadata(parent)?;
    if !metadata.is_dir() || metadata.mode() & 0o077 != 0 || metadata.uid() != effective_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "same-user private directory (mode 0700) required",
        ));
    }
    Ok(())
}

pub(crate) fn bind_seqpacket(path: &Path) -> io::Result<OwnedFd> {
    let (address, address_len) = encode_unix_addr(path)?;
    // SAFETY: AF_UNIX + SOCK_SEQPACKET + SOCK_CLOEXEC creates a valid ordered message socket.
    let raw = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: raw was returned by socket() and is owned here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: address holds valid sun_family and initialized path bytes up to address_len.
    if unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&address as *const libc::sockaddr_un).cast(),
            address_len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

pub(crate) fn listen_seqpacket(fd: &OwnedFd, backlog: i32) -> io::Result<()> {
    // SAFETY: fd is a bound AF_UNIX SOCK_SEQPACKET socket owned by caller.
    if unsafe { libc::listen(fd.as_raw_fd(), backlog) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn accept_seqpacket(listener: &OwnedFd) -> io::Result<OwnedFd> {
    loop {
        // SAFETY: accept4 writes nothing through null peer ptrs and sets CLOEXEC on new fd.
        let raw = unsafe {
            libc::accept4(
                listener.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC,
            )
        };
        if raw >= 0 {
            // SAFETY: raw is a fresh accepted fd from accept4.
            return Ok(unsafe { OwnedFd::from_raw_fd(raw) });
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

pub(crate) fn create_seqpacket_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1_i32; 2];
    // SAFETY: fds points to writable 2-int storage for socketpair.
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socketpair returned two distinct owned fds.
    let a = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: socketpair returned two distinct owned fds.
    let b = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((a, b))
}

pub(crate) fn send_seqpacket_with_fd(
    sock: RawFd,
    payload: &[u8],
    fd_to_send: Option<RawFd>,
    dontwait: bool,
) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut libc::c_void,
        iov_len: payload.len(),
    };
    #[repr(C)]
    union CmsgSpace {
        _align: libc::cmsghdr,
        buf: [u8; 64],
    }
    let mut cmsg_space = CmsgSpace { buf: [0; 64] };
    let control_len = if fd_to_send.is_some() {
        unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as u32) as usize }
    } else {
        0
    };
    assert!(control_len <= std::mem::size_of_val(&cmsg_space));
    // SAFETY: all-zero msghdr is a valid base before initializing non-null fields below.
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if let Some(raw_fd) = fd_to_send {
        // SAFETY: cmsg_space.buf is cmsghdr-aligned and large enough for one SCM_RIGHTS fd.
        unsafe {
            msg.msg_control = cmsg_space.buf.as_mut_ptr().cast();
            msg.msg_controllen = control_len as _;
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            assert!(!cmsg.is_null());
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
            std::ptr::copy_nonoverlapping(
                (&raw_fd as *const RawFd).cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                size_of::<RawFd>(),
            );
        }
    }
    let mut flags = libc::MSG_NOSIGNAL;
    if dontwait {
        flags |= libc::MSG_DONTWAIT;
    }
    loop {
        // SAFETY: msg, iov, and optional control buffer point to live stack storage.
        let sent = unsafe { libc::sendmsg(sock, &msg, flags) };
        if sent < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(sent as usize);
    }
}

pub(crate) fn recv_seqpacket_with_fd(
    sock: RawFd,
    payload: &mut [u8],
    dontwait: bool,
) -> io::Result<Option<(usize, Option<OwnedFd>)>> {
    let mut iov = libc::iovec {
        iov_base: payload.as_mut_ptr().cast(),
        iov_len: payload.len(),
    };
    #[repr(C)]
    union RecvCmsgSpace {
        _align: libc::cmsghdr,
        buf: [MaybeUninit<u8>; 128],
    }
    let mut cmsg_space = RecvCmsgSpace {
        buf: [MaybeUninit::new(0); 128],
    };
    // SAFETY: all-zero msghdr is a valid base before initializing pointers below.
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    // SAFETY: RecvCmsgSpace is cmsghdr-aligned with 128 bytes capacity.
    msg.msg_control = unsafe { cmsg_space.buf.as_mut_ptr().cast() };
    msg.msg_controllen = 128;

    let mut flags = libc::MSG_CMSG_CLOEXEC;
    if dontwait {
        flags |= libc::MSG_DONTWAIT;
    }
    let received = loop {
        msg.msg_controllen = 128;
        msg.msg_flags = 0;
        // SAFETY: msg references live aligned iov and control buffers on stack.
        let res = unsafe { libc::recvmsg(sock, &mut msg, flags) };
        if res < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break res as usize;
    };

    // Immediately claim every received FD into OwnedFd so no error path leaks descriptors.
    let mut received_fds: Vec<OwnedFd> = Vec::new();
    // SAFETY: kernel wrote initialized cmsg headers up to msg.msg_controllen.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let hdr_len = libc::CMSG_LEN(0) as usize;
                let data_bytes = ((*cmsg).cmsg_len as usize).saturating_sub(hdr_len);
                let fd_count = data_bytes / size_of::<RawFd>();
                let data_ptr = libc::CMSG_DATA(cmsg);
                for idx in 0..fd_count {
                    let mut raw_fd: RawFd = -1;
                    std::ptr::copy_nonoverlapping(
                        data_ptr.add(idx * size_of::<RawFd>()),
                        (&mut raw_fd as *mut RawFd).cast(),
                        size_of::<RawFd>(),
                    );
                    if raw_fd >= 0 {
                        received_fds.push(OwnedFd::from_raw_fd(raw_fd));
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }

    if (msg.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC)) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated FrameIpc packet or ancillary data",
        ));
    }
    if received_fds.len() > 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "FrameIpc packet attached more than one FD",
        ));
    }
    let single_fd = received_fds.pop();
    if received == 0 && single_fd.is_none() {
        return Ok(None);
    }
    Ok(Some((received, single_fd)))
}

pub(crate) fn create_memfd_result(name: &std::ffi::CStr) -> io::Result<std::fs::File> {
    // SAFETY: memfd_create takes valid CStr name and MFD_CLOEXEC flag.
    let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: memfd_create returned a fresh owned file descriptor.
    Ok(unsafe { std::fs::File::from_raw_fd(raw) })
}

pub(crate) fn create_sealed_memfd(name: &std::ffi::CStr, len: u64) -> io::Result<std::fs::File> {
    // SAFETY: memfd_create takes valid CStr name and valid flags.
    let raw = unsafe {
        libc::memfd_create(
            name.as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: memfd_create returned a fresh owned file descriptor.
    let file = unsafe { std::fs::File::from_raw_fd(raw) };
    file.set_len(len)?;
    // SAFETY: sealing a freshly sized memfd against shrink/grow prevents SIGBUS
    // in mmap readers while allowing writes by the server.
    if unsafe {
        libc::fcntl(
            file.as_raw_fd(),
            libc::F_ADD_SEALS,
            libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

pub(crate) fn shutdown_write_fd(fd: RawFd) {
    // SAFETY: fd is open for the duration of this call; shutdown errors on closed/peer-gone are benign.
    unsafe {
        libc::shutdown(fd, libc::SHUT_WR);
    }
}

#[cfg(test)]
pub(crate) fn create_memfd_file(name: &std::ffi::CStr) -> std::fs::File {
    create_memfd_result(name).expect("create memfd file")
}

pub(crate) fn verify_same_user(fd: &impl AsRawFd) -> io::Result<()> {
    // SAFETY: zero is valid initial ucred storage; getsockopt initializes it.
    let mut peer: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED writes at most the supplied ucred-sized buffer for
    // a connected Linux Unix socket; fd remains live and owned.
    let result = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut peer as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let own_uid = effective_uid();
    if length as usize != size_of::<libc::ucred>() || peer.uid != own_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "IPC socket peer must have the same effective uid",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    #[test]
    fn connects_to_same_user_and_a_full_backlog_never_blocks() {
        let epoch = crate::ServerEpoch::generate().unwrap();
        let suffix = u64::from_le_bytes(epoch.as_bytes()[..8].try_into().unwrap());
        let socket =
            std::env::temp_dir().join(format!("sx-connect-{}-{suffix:x}.sock", std::process::id()));
        let listener = UnixListener::bind(&socket).unwrap();
        // SAFETY: listener owns a live bound/listening socket. Linux permits
        // listen again to set a deterministic small backlog for this test.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 1) }, 0);
        let mut clients = Vec::new();
        let started = Instant::now();
        let mut saturated = false;
        for _ in 0..512 {
            match super::connect_timeout(&socket, Duration::from_millis(10)) {
                Ok(client) => clients.push(client),
                Err(error) => {
                    assert!(matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ));
                    saturated = true;
                    break;
                }
            }
        }
        assert!(saturated, "listener backlog was never saturated");
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(clients);
        drop(listener);
        std::fs::remove_file(socket).unwrap();
    }
}
