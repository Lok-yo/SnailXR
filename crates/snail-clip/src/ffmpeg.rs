//! Optional `ffmpeg` remux of a `.mov` clip to a shareable `.mp4` (video
//! copied, PCM audio to AAC). `ffmpeg` is run as a separate program, never
//! linked; without it the `.mov` stays.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static REMIX_SEQ: AtomicU64 = AtomicU64::new(0);

/// Path of the `ffmpeg` executable on `PATH`, if any.
pub fn find_ffmpeg() -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| dir.join("ffmpeg"))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn file_url_arg(path: &Path) -> OsString {
    let mut arg = OsString::from("file:");
    arg.push(path.as_os_str());
    arg
}

fn unique_part_path(output: &Path) -> PathBuf {
    let seq = REMIX_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = output.as_os_str().to_owned();
    name.push(format!(".{}.{}.part", std::process::id(), seq));
    PathBuf::from(name)
}

struct ChildGuard<'a> {
    child: Option<Child>,
    part: &'a Path,
    keep_part: bool,
}

impl Drop for ChildGuard<'_> {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if !self.keep_part {
            let _ = fs::remove_file(self.part);
        }
    }
}

/// Remuxes `input` (a `.mov` from [`crate::write_clip`]) to `output` through
/// a temporary `.part` file: video copied, audio to AAC 192 kb/s, `moov` first.
/// Gives up (and kills ffmpeg) after `timeout`.
pub fn remux_to_mp4(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    timeout: Duration,
) -> io::Result<()> {
    let part = unique_part_path(output);
    let mut child = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-y",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(file_url_arg(input))
        .args([
            "-map",
            "0",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
        ])
        .arg(file_url_arg(&part))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr_handle = child.stderr.take().map(|mut stderr| {
        thread::spawn(move || {
            let mut captured = Vec::new();
            let mut buf = [0_u8; 4096];
            const MAX_CAPTURE: usize = 16 * 1024;
            while let Ok(n) = stderr.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if captured.len() < MAX_CAPTURE {
                    let take = (MAX_CAPTURE - captured.len()).min(n);
                    captured.extend_from_slice(&buf[..take]);
                }
            }
            String::from_utf8_lossy(&captured).into_owned()
        })
    });
    let mut guard = ChildGuard {
        child: Some(child),
        part: &part,
        keep_part: false,
    };
    let started = Instant::now();
    let status = loop {
        let Some(child) = guard.child.as_mut() else {
            return Err(io::Error::other("missing ffmpeg child"));
        };
        if let Some(status) = child.try_wait()? {
            guard.child = None;
            break status;
        }
        if started.elapsed() > timeout {
            drop(guard);
            if let Some(handle) = stderr_handle {
                let _ = handle.join();
            }
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ffmpeg remux timed out",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    };
    let message = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    if !status.success() {
        return Err(io::Error::other(format!(
            "ffmpeg failed ({status}): {}",
            message.lines().next().unwrap_or("no message")
        )));
    }
    fs::rename(&part, output)?;
    guard.keep_part = true;
    Ok(())
}
