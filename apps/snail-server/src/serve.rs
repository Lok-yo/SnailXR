//! Host-side helpers of `snail-server serve` (UX-6): where the IPC sockets
//! live, how a socket left by a killed server is told apart from a running
//! one, and which LAN address to show the user.

use std::fs::{self, DirBuilder};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// TCP control port of `serve` (the Quest's default too).
pub const SERVE_CONTROL_PORT: u16 = 39_451;
/// UDP realtime port of `serve` (the Quest's default too).
pub const SERVE_REALTIME_PORT: u16 = 39_452;

/// The first directory `vrclient` searches for `pose.sock` and `frame.sock`:
/// `~/.local/share/snailxr/run`, else `$XDG_RUNTIME_DIR/snailxr`.
///
/// The home path comes first because Steam's `pressure-vessel` container
/// (Proton games) shares the home directory but not `$XDG_RUNTIME_DIR`.
pub fn default_ipc_dir() -> Option<PathBuf> {
    let absolute = |var: &str| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    absolute("HOME")
        .map(|home| home.join(".local/share/snailxr/run"))
        .or_else(|| absolute("XDG_RUNTIME_DIR").map(|runtime| runtime.join("snailxr")))
}

/// Creates `directory` if needed and makes it owner-only (`0700`), which the
/// IPC services require. Fails rather than touch a directory of another user.
pub fn prepare_private_dir(directory: &Path) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "exists and is not a directory",
        ));
    }
    if metadata.permissions().mode() & 0o777 != 0o700 {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Removes `path` when it is a socket nobody listens on (a server that was
/// killed). A live socket is an error: another server owns it.
pub fn clear_stale_socket(path: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exists and is not a socket",
        ));
    }
    match UnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another SnailXR server is running (stop it with 'quit')",
        )),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(path),
        Err(error) => Err(error),
    }
}

/// The IPv4 address the default route leaves from, for "set server=<IP>"
/// hints. A connected UDP socket only asks the routing table: nothing is sent.
pub fn lan_ipv4() -> Option<IpAddr> {
    let socket = UdpSocket::bind(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0)).ok()?;
    // TEST-NET-1 (RFC 5737): routed like the internet, never answered.
    socket
        .connect(SocketAddr::new(Ipv4Addr::new(192, 0, 2, 1).into(), 9))
        .ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn temp_dir(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("snailxr-serve-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        directory
    }

    #[test]
    fn private_dir_is_created_and_tightened() {
        let directory = temp_dir("private").join("snailxr");
        prepare_private_dir(&directory).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&directory), 0o700);
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        prepare_private_dir(&directory).unwrap();
        assert_eq!(mode(&directory), 0o700);

        let file = directory.join("file");
        fs::write(&file, b"").unwrap();
        assert!(prepare_private_dir(&file).is_err());
        fs::remove_dir_all(directory.parent().unwrap()).unwrap();
    }

    #[test]
    fn only_dead_sockets_are_removed() {
        let directory = temp_dir("stale");
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("pose.sock");
        assert!(clear_stale_socket(&path).is_ok(), "missing is fine");

        let live = UnixListener::bind(&path).unwrap();
        let error = clear_stale_socket(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        assert!(path.exists());

        drop(live); // the path stays, like after a killed server
        assert!(path.exists());
        clear_stale_socket(&path).unwrap();
        assert!(!path.exists());

        fs::write(&path, b"not a socket").unwrap();
        assert!(clear_stale_socket(&path).is_err());
        assert!(path.exists());
        fs::remove_dir_all(&directory).unwrap();
    }
}
