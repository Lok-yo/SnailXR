//! Controlled host prototype runner. No global runtime switch or Quest launch.

mod host_runtime;
mod live_encoder_check;
mod live_loopback;
mod provider;
mod zero_copy_check;

use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("pcvr-lab: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut arguments = std::env::args().skip(1);
    match arguments.next().as_deref() {
        Some("host-check") if arguments.next().is_none() => host_runtime::run(),
        Some("provider-check") if arguments.next().is_none() => provider::run_headless(),
        Some("calibration-check") if arguments.next().is_none() => provider::run_calibration(),
        Some("calibration-ipc-check") if arguments.next().is_none() => provider::run_calibration_ipc(),
        Some("scene-check") if arguments.next().is_none() => provider::scene_check(),
        Some("live-loopback-check") => {
            let node=arguments.next().unwrap_or_else(|| "/dev/dri/renderD128".into());
            if arguments.next().is_some() {return Err("live-loopback-check takes one render node".into());}
            live_loopback::run(node.into())
        }
        Some("zero-copy-check") => {
            let node = arguments.next().unwrap_or_else(|| "/dev/dri/renderD128".into());
            if arguments.next().is_some() {
                return Err("zero-copy-check accepts at most one render node path".into());
            }
            zero_copy_check::run(node.into())
        }
        Some("live-pcvr") => {
            let control = arguments.next().ok_or("live-pcvr needs TCP bind address")?.parse().map_err(|e| format!("TCP address: {e}"))?;
            let realtime = arguments.next().ok_or("live-pcvr needs UDP bind address")?.parse().map_err(|e| format!("UDP address: {e}"))?;
            let socket = arguments.next().ok_or("live-pcvr needs private calibration socket path")?;
            let seconds = arguments.next().ok_or("live-pcvr needs finite seconds")?.parse::<u64>().map_err(|e| e.to_string())?;
            let render_node = arguments.next().unwrap_or_else(|| "/dev/dri/renderD128".into());
            if arguments.next().is_some() { return Err("unexpected live-pcvr arguments".into()); }
            provider::run_live(control, realtime, &socket, Duration::from_secs(seconds), snail_gpu::HardwareAvcBackend::Vaapi { render_node: render_node.into() })
        }
        Some("live-encoder-check") => {
            let render_node = arguments.next().unwrap_or_else(|| "/dev/dri/renderD128".into());
            if arguments.next().is_some() { return Err("live-encoder-check takes at most one render node".into()); }
            live_encoder_check::run(snail_gpu::HardwareAvcBackend::Vaapi { render_node: render_node.into() })
        }
        Some("live-encoder-stereo-check") => {
            let render_node = arguments.next().unwrap_or_else(|| "/dev/dri/renderD128".into());
            if arguments.next().is_some() { return Err("live-encoder-stereo-check takes at most one render node".into()); }
            live_encoder_check::run_stereo(snail_gpu::HardwareAvcBackend::Vaapi { render_node: render_node.into() })
        }
        Some("calibration-ipc-fixture") => {
            let socket = arguments.next().ok_or("calibration fixture needs a private socket path")?;
            if arguments.next().is_some() { return Err("unexpected calibration fixture arguments".into()); }
            provider::run_calibration_fixture(&socket)
        },
        Some("loader-check") if arguments.next().is_none() => provider::run_loader(),
        Some("loader-child") if arguments.next().is_none() => provider::run_loader_child(),
        Some("gpu-check") => {
            let render_node = arguments.next().unwrap_or_else(|| "/dev/dri/renderD128".into());
            if arguments.next().is_some() { return Err("gpu-check accepts only an explicit VAAPI render-node path".into()); }
            provider::run_gpu(snail_gpu::HardwareAvcBackend::Vaapi { render_node: render_node.into() })
        }
        Some("pose-fixture") => {
            let socket = arguments.next().ok_or("pose-fixture needs a socket path")?;
            let millis = arguments
                .next()
                .ok_or("pose-fixture needs a duration in ms")?
                .parse::<u64>()
                .map_err(|error| error.to_string())?;
            if arguments.next().is_some() {
                return Err("unexpected fixture arguments".into());
            }
            let service =
                snail_server::PoseIpcService::bind(&socket).map_err(|error| error.to_string())?;
            println!("READY synthetic-pose socket={socket}");
            std::io::stdout()
                .flush()
                .map_err(|error| error.to_string())?;
            let report = snail_server::publish_pose_fixture(
                &service,
                Duration::from_millis(millis),
                Duration::from_millis(5),
                1,
            )
            .map_err(|error| error.to_string())?;
            let ipc = service.shutdown().map_err(|error| error.to_string())?;
            println!(
                "FIXTURE published={} ipc_requests={}",
                report.published, ipc.requests
            );
            Ok(())
        }
        _ => Err(
            "usage: pcvr-lab host-check | provider-check | calibration-check | calibration-ipc-check | calibration-ipc-fixture <private-dir/socket> | loader-check | gpu-check [VAAPI-render-node] | live-encoder-check [VAAPI-render-node] | live-encoder-stereo-check [VAAPI-render-node] | scene-check | live-loopback-check [VAAPI-render-node] | zero-copy-check [VAAPI-render-node] | live-pcvr <TCP-bind> <UDP-bind> <private-dir/socket> <seconds> [VAAPI-render-node] | pose-fixture <private-dir/socket> <duration-ms>".into(),
        ),
    }
}
