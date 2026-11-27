#![doc = include_str!("../README.md")]

mod capture;
mod drm;
mod table;

use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use snail_local_ipc::{default_capture_socket, CaptureListener};

use crate::drm::Card;

const USAGE: &str = "\
snail-capture: SnailXR desktop capture helper (KMS scanout buffers as DMA-BUFs)

usage:
  snail-capture probe [--card /dev/dri/cardN]
      List outputs and planes, and whether this binary may read framebuffers.
  snail-capture serve [--card /dev/dri/cardN] [--socket PATH]
      Wait for snail-server on PATH (default $XDG_RUNTIME_DIR/snailxr/capture.sock,
      else ~/.local/share/snailxr/run/capture.sock) and capture what it asks for.

Reading framebuffers needs cap_sys_admin: install with tools/install_capture_helper.sh.
Only processes of the same user can connect; the helper opens no network sockets.";

struct Options {
    command: String,
    card: Option<PathBuf>,
    socket: Option<PathBuf>,
}

fn parse(arguments: &[String]) -> Result<Options, String> {
    let Some(command) = arguments.first() else {
        return Err("missing command".to_owned());
    };
    let mut options = Options {
        command: command.clone(),
        card: None,
        socket: None,
    };
    let mut rest = arguments[1..].iter();
    while let Some(flag) = rest.next() {
        let mut value = || {
            rest.next()
                .map(PathBuf::from)
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag.as_str() {
            "--card" => options.card = Some(value()?),
            "--socket" if options.command == "serve" => options.socket = Some(value()?),
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(options)
}

fn main() -> ExitCode {
    harden();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let options = match parse(&arguments) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("snail-capture: {error}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = match options.command.as_str() {
        "probe" => probe(options.card.as_deref()),
        "serve" => serve(options.card.as_deref(), options.socket),
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            Ok(())
        }
        other => Err(format!("unknown command {other}\n\n{USAGE}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("snail-capture: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Never gains more privileges (no setuid exec) and cannot be ptraced or
/// core-dumped by the same user while it holds `cap_sys_admin`.
fn harden() {
    // SAFETY: prctl with these constant options takes integer arguments only.
    unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
}

/// The given card, else the first `/dev/dri/cardN` with a lit output.
fn open_card(card: Option<&Path>) -> Result<Card, String> {
    if let Some(path) = card {
        return Card::open(path).map_err(|error| format!("{}: {error}", path.display()));
    }
    let mut first_error = None;
    for index in 0..16 {
        let path = PathBuf::from(format!("/dev/dri/card{index}"));
        if !path.exists() {
            continue;
        }
        match Card::open(&path) {
            Ok(mut card) => {
                let lit = capture::outputs(&mut card)
                    .is_ok_and(|outputs| outputs.iter().any(|output| output.info.active));
                if lit {
                    return Ok(card);
                }
            }
            Err(error) => {
                first_error.get_or_insert(format!("{}: {error}", path.display()));
            }
        }
    }
    Err(first_error.unwrap_or_else(|| "no /dev/dri/card* drives a monitor".to_owned()))
}

fn probe(card: Option<&Path>) -> Result<(), String> {
    let mut card = open_card(card)?;
    println!("card {}", card.path().display());
    let outputs = capture::outputs(&mut card).map_err(|error| error.to_string())?;
    let mut privileged = None;
    for output in &outputs {
        let info = &output.info;
        println!(
            "output {:<10} crtc {:<4} {}x{} @ {:.3} Hz {}",
            if info.name.is_empty() {
                "-"
            } else {
                &info.name
            },
            info.crtc_id,
            info.width,
            info.height,
            f64::from(info.refresh_millihz) / 1_000.0,
            if info.active { "active" } else { "off" }
        );
        for (label, plane) in [("primary", output.primary), ("cursor", output.cursor)] {
            let Some(plane_id) = plane else {
                println!("  {label:<8} none");
                continue;
            };
            let plane = card.plane(plane_id).map_err(|error| error.to_string())?;
            if plane.fb_id == 0 {
                println!("  {label:<8} plane {plane_id}: off");
                continue;
            }
            match card.framebuffer(plane.fb_id) {
                Ok(fb) => {
                    privileged = Some(fb.has_handles());
                    println!(
                        "  {label:<8} plane {plane_id}: fb {} {}x{} {} modifier={:#x} planes={} pitch={}",
                        plane.fb_id,
                        fb.width,
                        fb.height,
                        drm::fourcc(fb.format),
                        fb.modifier,
                        fb.plane_count(),
                        fb.pitches[0]
                    );
                    for handle in fb.distinct_handles() {
                        card.close_handle(handle);
                    }
                }
                Err(error) => {
                    println!("  {label:<8} plane {plane_id}: fb {}: {error}", plane.fb_id)
                }
            }
        }
        let active_overlays = output
            .overlays
            .iter()
            .filter(|&&id| {
                card.plane(id)
                    .is_ok_and(|plane| plane.crtc_id == info.crtc_id && plane.fb_id != 0)
            })
            .count();
        println!(
            "  overlays {} possible, {active_overlays} active (not captured)",
            output.overlays.len()
        );
    }
    match privileged {
        Some(true) => println!("framebuffer access: yes"),
        Some(false) => println!(
            "framebuffer access: no (the kernel withholds buffer handles; run tools/install_capture_helper.sh)"
        ),
        None => println!("framebuffer access: unknown (no output shows a framebuffer)"),
    }
    Ok(())
}

fn serve(card: Option<&Path>, socket: Option<PathBuf>) -> Result<(), String> {
    let mut card = open_card(card)?;
    let socket = socket
        .or_else(default_capture_socket)
        .ok_or("no socket path: set XDG_RUNTIME_DIR or HOME, or pass --socket")?;
    if let Some(directory) = socket.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)
            .map_err(|error| format!("{}: {error}", directory.display()))?;
    }
    let listener =
        CaptureListener::bind(&socket).map_err(|error| format!("{}: {error}", socket.display()))?;
    eprintln!(
        "snail-capture: {} ready on {}",
        card.path().display(),
        listener.path().display()
    );
    loop {
        if !listener.poll_readable(1_000) {
            continue;
        }
        let conn = match listener.accept() {
            Ok(conn) => conn,
            Err(error) => {
                eprintln!("snail-capture: connection refused: {error}");
                continue;
            }
        };
        eprintln!("snail-capture: server connected");
        match capture::serve(&mut card, &conn) {
            Ok(report) => eprintln!("snail-capture: server disconnected: {report:?}"),
            Err(error) => eprintln!("snail-capture: connection ended: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn options_parse() {
        let options = parse(&args("serve --card /dev/dri/card1 --socket /tmp/x.sock")).unwrap();
        assert_eq!(options.command, "serve");
        assert_eq!(options.card.as_deref(), Some(Path::new("/dev/dri/card1")));
        assert_eq!(options.socket.as_deref(), Some(Path::new("/tmp/x.sock")));
        assert!(
            parse(&args("probe --socket /tmp/x")).is_err(),
            "probe has no socket"
        );
        assert!(parse(&args("serve --card")).is_err());
        assert!(parse(&[]).is_err());
    }
}
