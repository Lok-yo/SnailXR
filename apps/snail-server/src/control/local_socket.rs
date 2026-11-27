//! `control.sock`: the stdin command grammar over a Unix socket in the
//! private IPC directory, so a desktop shortcut can run
//! `snail-server ctl clip save` (RFC-0010 §5.3). One line in, one line out.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::socket_guard::{validate_private_socket_parent, OwnedSocketPath};

use super::command::{parse_command, ControlCommand};

/// Socket file name inside the IPC directory.
pub const CONTROL_SOCKET_NAME: &str = "control.sock";

/// Longest accepted command line.
const MAX_LINE: u64 = 512;
const IO_TIMEOUT: Duration = Duration::from_secs(2);

/// A parsed command together with an optional reply channel (for `control.sock`).
#[derive(Debug)]
pub struct ControlRequest {
    pub command: ControlCommand,
    pub reply: Option<SyncSender<Result<String, String>>>,
}

impl ControlRequest {
    /// A request with no reply channel (e.g. stdin).
    pub fn local(command: ControlCommand) -> Self {
        Self {
            command,
            reply: None,
        }
    }

    /// Sends the outcome back to the control socket client, if any.
    pub fn respond(self, outcome: Result<String, String>) {
        if let Some(reply) = self.reply {
            let _ = reply.send(outcome);
        }
    }
}

/// Running `control.sock` listener; unlinks the socket and joins on drop.
pub struct ControlSocketGuard {
    stop: Arc<AtomicBool>,
    _socket: OwnedSocketPath,
    thread: Option<JoinHandle<()>>,
}

impl Drop for ControlSocketGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Listens on `path` (in a `0700` directory) and forwards each parsed
/// command to `commands`, answering `OK` or `ERROR <reason>`.
pub fn spawn_control_socket(
    path: PathBuf,
    commands: SyncSender<ControlRequest>,
) -> io::Result<ControlSocketGuard> {
    validate_private_socket_parent(&path, "control socket")?;
    let listener = UnixListener::bind(&path)?;
    listener.set_nonblocking(true)?;
    let owned_socket = OwnedSocketPath::from_bound(&path)?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread = thread::Builder::new()
        .name("snailxr-control-sock".into())
        .spawn(move || {
            while !thread_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if !serve_one(stream, &commands) {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })?;
    Ok(ControlSocketGuard {
        stop,
        _socket: owned_socket,
        thread: Some(thread),
    })
}

/// Handles one connection; `false` once the server stopped listening.
fn serve_one(mut stream: UnixStream, commands: &SyncSender<ControlRequest>) -> bool {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let mut line = String::new();
    let read = BufReader::new((&stream).take(MAX_LINE + 1)).read_line(&mut line);
    let (reply, alive) = match read {
        Ok(0) => ("ERROR empty command".to_owned(), true),
        Ok(_) if line.len() > MAX_LINE as usize || (line.len() == MAX_LINE as usize && !line.ends_with('\n')) => {
            ("ERROR command too long".to_owned(), true)
        }
        Ok(_) => match parse_command(line.trim()) {
            Ok(Some(command)) => {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                match commands.try_send(ControlRequest {
                    command,
                    reply: Some(reply_tx),
                }) {
                    Ok(()) => match reply_rx.recv_timeout(IO_TIMEOUT) {
                        Ok(Ok(detail)) if detail.is_empty() => ("OK".to_owned(), true),
                        Ok(Ok(detail)) => (format!("OK {detail}"), true),
                        Ok(Err(error)) => (format!("ERROR {error}"), true),
                        Err(_) => ("ERROR server did not answer in time".to_owned(), true),
                    },
                    Err(TrySendError::Full(_)) => ("ERROR server is busy".to_owned(), true),
                    Err(TrySendError::Disconnected(_)) => {
                        ("ERROR the server is stopping".to_owned(), false)
                    }
                }
            }
            Ok(None) => ("ERROR empty command".to_owned(), true),
            Err(error) => (format!("ERROR {error}"), true),
        },
        Err(error) => (format!("ERROR {error}"), true),
    };
    let _ = writeln!(stream, "{reply}");
    alive
}

/// `snail-server ctl`: sends `line` to the server listening on `path` and
/// returns its answer.
pub fn send_control_line(path: &Path, line: &str) -> io::Result<String> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    writeln!(stream, "{}", line.trim())?;
    let mut reply = String::new();
    let n = BufReader::new(stream.take(MAX_LINE)).read_line(&mut reply)?;
    let trimmed = reply.trim();
    if n == 0 || trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "control socket closed without a reply",
        ));
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn commands_arrive_and_errors_are_reported() {
        let dir = std::env::temp_dir().join(format!("snailxr-ctl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join(CONTROL_SOCKET_NAME);
        let _ = std::fs::remove_file(&path);
        let (tx, rx) = mpsc::sync_channel(4);
        let _server = spawn_control_socket(path.clone(), tx).unwrap();
        let responder = thread::spawn(move || {
            let req = rx.recv().unwrap();
            assert_eq!(req.command, ControlCommand::ClipSave);
            req.respond(Ok(String::new()));
            rx
        });
        assert_eq!(send_control_line(&path, "clip save").unwrap(), "OK");
        let rx = responder.join().unwrap();
        let reply = send_control_line(&path, "nonsense").unwrap();
        assert!(reply.starts_with("ERROR unknown command"), "{reply}");
        let overlong = "a ".repeat(300);
        let too_long = send_control_line(&path, &overlong).unwrap();
        assert_eq!(too_long, "ERROR command too long");
        assert!(rx.try_recv().is_err());
        drop(_server);
        assert!(!path.exists(), "control socket cleaned up on drop");
        let _ = std::fs::remove_dir_all(dir);
    }
}
