//! Connects to a running `snail-capture serve` like `snail-server` will,
//! captures the first active output and prints what arrives.
//!
//! ```text
//! cargo run -p snail-local-ipc --example capture_check -- [frames] [max_fps] [socket]
//! ```

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use snail_local_ipc::{
    default_capture_socket, BufferInfo, CaptureClient, CaptureEvent, CaptureRequest,
    FRAME_FLAG_CONTENT_CHANGED, FRAME_FLAG_CURSOR_CHANGED,
};

fn fourcc(format: u32) -> String {
    format
        .to_le_bytes()
        .iter()
        .map(|b| char::from(*b))
        .collect()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args().skip(1);
    let frames: u64 = arguments.next().map_or(Ok(120), |text| text.parse())?;
    let max_fps: u16 = arguments.next().map_or(Ok(0), |text| text.parse())?;
    let socket = arguments
        .next()
        .map(PathBuf::from)
        .or_else(default_capture_socket)
        .ok_or("no socket path")?;
    let client =
        CaptureClient::connect_timeout(&socket, Duration::from_secs(2)).map_err(|error| {
            format!(
                "{}: {error} (is snail-capture serve running?)",
                socket.display()
            )
        })?;

    client.request(CaptureRequest::ListOutputs)?;
    let mut chosen = None;
    loop {
        match client.recv_event(false)? {
            Some(CaptureEvent::Output { info, .. }) => {
                println!(
                    "output {:<10} crtc {} {}x{} @ {:.3} Hz {}",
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
                if info.active && chosen.is_none() {
                    chosen = Some(info.crtc_id);
                }
            }
            Some(CaptureEvent::OutputsDone { .. }) => break,
            Some(other) => println!("unexpected {other:?}"),
            None => return Err("helper closed the connection".into()),
        }
    }
    let crtc_id = chosen.ok_or("no active output")?;
    client.request(CaptureRequest::Start { crtc_id, max_fps })?;

    let started = Instant::now();
    let mut buffers: HashMap<u64, BufferInfo> = HashMap::new();
    let (mut received, mut content, mut cursor, mut skipped, mut overlays) = (0, 0, 0, 0_u64, 0);
    let mut first_vblank = None;
    let mut last_vblank = 0;
    while received < frames {
        if !client.poll_readable(5_000) {
            println!("no event for 5 s (a still desktop sends nothing: move the mouse)");
            continue;
        }
        match client.recv_event(false)? {
            Some(CaptureEvent::Register { info, fd }) => {
                println!(
                    "register {:?} buffer {}: {}x{} {} modifier={:#x} planes={} pitches={:?} size={} fd={fd:?}",
                    info.kind,
                    info.buffer_id,
                    info.width,
                    info.height,
                    fourcc(info.drm_format),
                    info.modifier,
                    info.plane_count,
                    &info.pitches[..usize::from(info.plane_count)],
                    info.size
                );
                buffers.insert(info.buffer_id, info);
            }
            Some(CaptureEvent::Unregister { buffer_id }) => {
                println!("unregister buffer {buffer_id}");
                buffers.remove(&buffer_id);
            }
            Some(CaptureEvent::Frame(frame)) => {
                received += 1;
                first_vblank.get_or_insert(frame.vblank_ns);
                last_vblank = frame.vblank_ns;
                skipped += u64::from(frame.skipped_vblanks);
                overlays = overlays.max(frame.hidden_overlays);
                if frame.flags & FRAME_FLAG_CONTENT_CHANGED != 0 {
                    content += 1;
                }
                if frame.flags & FRAME_FLAG_CURSOR_CHANGED != 0 {
                    cursor += 1;
                }
                if !buffers.contains_key(&frame.buffer_id) {
                    println!(
                        "frame {} names unknown buffer {}",
                        frame.sequence, frame.buffer_id
                    );
                }
            }
            Some(CaptureEvent::Status(status)) => {
                println!("status {status:?}");
                if received == 0 {
                    return Err(format!("capture did not start: {status:?}").into());
                }
            }
            Some(other) => println!("unexpected {other:?}"),
            None => return Err("helper closed the connection".into()),
        }
    }
    client.request(CaptureRequest::Stop)?;
    let span = (last_vblank - first_vblank.unwrap_or(last_vblank)) as f64 / 1e9;
    println!(
        "{received} frames in {:.2} s ({:.1} fps by vblank time): {content} with new content, {cursor} with cursor changes, {skipped} vblanks skipped, {} buffers held, up to {overlays} overlay planes not captured",
        started.elapsed().as_secs_f64(),
        if span > 0.0 { (received - 1) as f64 / span } else { 0.0 },
        buffers.len()
    );
    Ok(())
}
