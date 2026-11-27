//! CLI entrypoint for `headset-sim` (`run` default, `discover`, and Linux `mock-vr`).

use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use headset_sim::discovery::{discover_servers, parse_server_id_hex, DiscoveryQuery};
use headset_sim::motion::{InputPattern, MotionPattern};
use headset_sim::session::{run_simulation, SimConfig, SimProfile};
use snail_protocol::{CodecId, ProtocolVersion, DISCOVERY_PORT};
use snail_ssw::SswMode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("{}", usage());
        return ExitCode::from(2);
    }

    let first = args[0].as_str();
    let res = match first {
        "-h" | "--help" | "help" => {
            println!("{}", usage());
            return ExitCode::SUCCESS;
        }
        "discover" => run_discover_cli(&args[1..]),
        #[cfg(target_os = "linux")]
        "mock-vr" => run_mock_vr_cli(&args[1..]),
        #[cfg(not(target_os = "linux"))]
        "mock-vr" => Err("mock-vr is only available on Linux".to_string()),
        "run" => run_sim_cli(&args[1..]),
        _ => run_sim_cli(&args),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("headset-sim error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_discover_cli(args: &[String]) -> Result<(), String> {
    let mut query = DiscoveryQuery::default();
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" => {
                query.port = next_arg(args, &mut i, "--port")?
                    .parse::<u16>()
                    .map_err(|e| format!("invalid --port: {e}"))?;
            }
            "--timeout-ms" => {
                let ms = next_arg(args, &mut i, "--timeout-ms")?
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --timeout-ms: {e}"))?;
                query.timeout = Duration::from_millis(ms);
            }
            "--name" => query.name_filter = Some(next_arg(args, &mut i, "--name")?),
            "--server-id" => {
                query.server_id_filter = Some(parse_server_id_hex(&next_arg(
                    args,
                    &mut i,
                    "--server-id",
                )?)?);
            }
            "--target" => {
                let addr = resolve_socket_addr(&next_arg(args, &mut i, "--target")?)?;
                query.unicast_targets.push(addr);
            }
            "--no-broadcast" => query.broadcast = false,
            "--no-busy" => query.include_busy = false,
            "--json" => json_out = true,
            other => return Err(format!("unknown discover option '{other}'")),
        }
        i += 1;
    }

    let found = discover_servers(&query).map_err(|e| format!("discovery failed: {e}"))?;
    if json_out {
        let items: Vec<String> = found
            .iter()
            .map(|s| {
                format!(
                    "{{\"name\":\"{}\",\"server_id\":\"{}\",\"control_addr\":\"{}\",\"realtime_addr\":\"{}\",\"busy\":{},\"negotiated_minor\":{}}}",
                    headset_sim::escape_json_str(&s.name),
                    s.server_id_hex,
                    s.control_addr,
                    s.realtime_addr,
                    s.busy,
                    s.negotiated_version.map(|v| v.minor as i32).unwrap_or(-1)
                )
            })
            .collect();
        println!("[{}]", items.join(","));
    } else if found.is_empty() {
        println!("No SnailXR servers discovered within {:?}.", query.timeout);
    } else {
        for s in found {
            let neg = s
                .negotiated_version
                .map(|v| format!("v{}.{}", v.major, v.minor))
                .unwrap_or_else(|| "incompatible".to_string());
            println!(
                "{} | id={} | ctrl={} rt={} | busy={} | {}",
                s.name, s.server_id_hex, s.control_addr, s.realtime_addr, s.busy, neg
            );
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn run_mock_vr_cli(args: &[String]) -> Result<(), String> {
    use headset_sim::mock_vr::{run_mock_vr, MockVrConfig};
    let mut cfg = MockVrConfig::default();
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--ipc-dir" => cfg.ipc_dir = Some(PathBuf::from(next_arg(args, &mut i, "--ipc-dir")?)),
            "--width" => {
                cfg.width = next_arg(args, &mut i, "--width")?
                    .parse()
                    .map_err(|e| format!("invalid --width: {e}"))?
            }
            "--height" => {
                cfg.height = next_arg(args, &mut i, "--height")?
                    .parse()
                    .map_err(|e| format!("invalid --height: {e}"))?
            }
            "--fps" => {
                cfg.fps = next_arg(args, &mut i, "--fps")?
                    .parse()
                    .map_err(|e| format!("invalid --fps: {e}"))?
            }
            "--duration-ms" => {
                let ms: u64 = next_arg(args, &mut i, "--duration-ms")?
                    .parse()
                    .map_err(|e| format!("invalid --duration-ms: {e}"))?;
                cfg.duration = Duration::from_millis(ms);
            }
            "--duration" => {
                let s: f64 = next_arg(args, &mut i, "--duration")?
                    .parse()
                    .map_err(|e| format!("invalid --duration: {e}"))?;
                if !s.is_finite() || s < 0.0 {
                    return Err(format!("invalid --duration '{s}': must be a finite non-negative number"));
                }
                cfg.duration = Duration::from_secs_f64(s.max(0.1));
            }
            "--overlay" => cfg.enable_overlay = true,
            "--haptics" => cfg.enable_haptics = true,
            "--quiet" => cfg.quiet = true,
            "--json" => json_out = true,
            other => return Err(format!("unknown mock-vr option '{other}'")),
        }
        i += 1;
    }
    let report = run_mock_vr(&cfg)?;
    if json_out {
        println!(
            "{{\"ipc_dir\":\"{}\",\"pose_polled\":{},\"pose_updates\":{},\"eyes_submitted\":{},\"frame_pairs\":{},\"feedback_rx\":{},\"haptics_sent\":{},\"overlays_sent\":{},\"last_drs_pct\":{}}}",
            headset_sim::escape_json_str(&report.ipc_dir.display().to_string()),
            report.pose_samples_polled,
            report.pose_updates_seen,
            report.eyes_submitted,
            report.frame_pairs_submitted,
            report.feedback_received,
            report.haptics_sent,
            report.overlays_sent,
            report.last_drs_scale_pct.map(|p| p as i32).unwrap_or(-1)
        );
    } else {
        println!(
            "mock-vr complete | ipc={} pairs={} eyes={} pose_updates={} feedback={} drs={:?}%",
            report.ipc_dir.display(),
            report.frame_pairs_submitted,
            report.eyes_submitted,
            report.pose_updates_seen,
            report.feedback_received,
            report.last_drs_scale_pct
        );
    }
    Ok(())
}

fn run_sim_cli(args: &[String]) -> Result<(), String> {
    let mut cfg = SimConfig::default();
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--profile" => cfg.profile = SimProfile::parse(&next_arg(args, &mut i, "--profile")?)?,
            "--connect" => {
                cfg.control_addr = resolve_socket_addr(&next_arg(args, &mut i, "--connect")?)?
            }
            "--udp" => {
                cfg.realtime_addr = Some(resolve_socket_addr(&next_arg(args, &mut i, "--udp")?)?)
            }
            "--discover" => cfg.discover = true,
            "--discovery-port" => {
                cfg.discovery_port = next_arg(args, &mut i, "--discovery-port")?
                    .parse()
                    .map_err(|e| format!("invalid --discovery-port: {e}"))?
            }
            "--server-name" => {
                cfg.discover = true;
                cfg.server_name_filter = Some(next_arg(args, &mut i, "--server-name")?);
            }
            "--server-id" => {
                cfg.discover = true;
                cfg.server_id_filter = Some(parse_server_id_hex(&next_arg(
                    args,
                    &mut i,
                    "--server-id",
                )?)?);
            }
            "--local-udp-port" => {
                cfg.local_udp_port = next_arg(args, &mut i, "--local-udp-port")?
                    .parse()
                    .map_err(|e| format!("invalid --local-udp-port: {e}"))?
            }
            "--device-name" => cfg.device_name = next_arg(args, &mut i, "--device-name")?,
            "--duration" => {
                let s: f64 = next_arg(args, &mut i, "--duration")?
                    .parse()
                    .map_err(|e| format!("invalid --duration: {e}"))?;
                if !s.is_finite() || s < 0.0 {
                    return Err(format!("invalid --duration '{s}': must be a finite non-negative number"));
                }
                cfg.duration = Duration::from_secs_f64(s.max(0.05));
            }
            "--duration-ms" => {
                let ms: u64 = next_arg(args, &mut i, "--duration-ms")?
                    .parse()
                    .map_err(|e| format!("invalid --duration-ms: {e}"))?;
                cfg.duration = Duration::from_millis(ms);
            }
            "--frames" => {
                cfg.max_frames = Some(
                    next_arg(args, &mut i, "--frames")?
                        .parse()
                        .map_err(|e| format!("invalid --frames: {e}"))?,
                )
            }
            "--hz" => {
                cfg.tracking_hz = next_arg(args, &mut i, "--hz")?
                    .parse()
                    .map_err(|e| format!("invalid --hz: {e}"))?
            }
            "--horizon-ms" => {
                cfg.horizon_ms = Some(
                    next_arg(args, &mut i, "--horizon-ms")?
                        .parse()
                        .map_err(|e| format!("invalid --horizon-ms: {e}"))?,
                )
            }
            "--motion" => cfg.motion = MotionPattern::parse(&next_arg(args, &mut i, "--motion")?)?,
            "--input" => cfg.input = InputPattern::parse(&next_arg(args, &mut i, "--input")?)?,
            "--controllers" => {
                cfg.controllers = next_arg(args, &mut i, "--controllers")?
                    .parse()
                    .map_err(|e| format!("invalid --controllers: {e}"))?
            }
            "--recenter-at-ms" => {
                cfg.recenter_at_ms = Some(
                    next_arg(args, &mut i, "--recenter-at-ms")?
                        .parse()
                        .map_err(|e| format!("invalid --recenter-at-ms: {e}"))?,
                )
            }
            "--protocol-minor" => {
                let minor: u16 = next_arg(args, &mut i, "--protocol-minor")?
                    .parse()
                    .map_err(|e| format!("invalid --protocol-minor: {e}"))?;
                cfg.max_protocol = Some(ProtocolVersion::new(0, minor));
            }
            "--codec" => {
                let raw = next_arg(args, &mut i, "--codec")?.to_ascii_lowercase();
                cfg.codec_override = Some(match raw.as_str() {
                    "avc" | "h264" => CodecId::AVC,
                    "hevc" | "h265" => CodecId::HEVC,
                    "synthetic" => CodecId::SYNTHETIC_LAB,
                    _ => return Err(format!("unknown --codec '{raw}'")),
                });
            }
            "--no-fec" => cfg.disable_fec = true,
            "--no-desktop" => cfg.disable_desktop = true,
            "--no-ssw" => cfg.disable_ssw = true,
            "--no-audio" => cfg.disable_audio = true,
            "--no-mic" => cfg.disable_mic = true,
            "--mic-tone" => {
                let hz: f32 = next_arg(args, &mut i, "--mic-tone")?
                    .parse()
                    .map_err(|e| format!("invalid --mic-tone: {e}"))?;
                if !hz.is_finite() || hz <= 0.0 || hz >= 20_000.0 {
                    return Err(format!(
                        "invalid --mic-tone '{hz}': expected finite frequency in (0, 20000) Hz"
                    ));
                }
                cfg.mic_tone_hz = Some(hz);
            }
            "--desktop-overlay" => cfg.desktop_overlay_test = true,
            "--ssw" => {
                cfg.ssw_mode = match next_arg(args, &mut i, "--ssw")?
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "off" => SswMode::Off,
                    "auto" => SswMode::Auto,
                    "locked-half" | "half" => SswMode::LockedHalf,
                    "adaptive" => SswMode::Adaptive,
                    other => return Err(format!("unknown --ssw mode '{other}'")),
                };
            }
            "--read-mbps" => {
                let m: f64 = next_arg(args, &mut i, "--read-mbps")?
                    .parse()
                    .map_err(|e| format!("invalid --read-mbps: {e}"))?;
                if !m.is_finite() || m < 0.0 {
                    return Err(format!("invalid --read-mbps '{m}': must be a finite non-negative number"));
                }
                cfg.impairment.read_mbps = (m > 0.0).then_some(m);
            }
            "--loss-pct" => {
                let pct: f64 = next_arg(args, &mut i, "--loss-pct")?
                    .parse()
                    .map_err(|e| format!("invalid --loss-pct: {e}"))?;
                if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
                    return Err(format!("invalid --loss-pct '{pct}': expected 0..=100"));
                }
                cfg.impairment.loss_pct = pct;
            }
            "--burst-loss" => {
                let spec = next_arg(args, &mut i, "--burst-loss")?;
                let (e_str, c_str) = spec.split_once(':').ok_or_else(|| {
                    format!("expected --burst-loss <every_n>:<count>, got '{spec}'")
                })?;
                cfg.impairment.burst_loss = Some((
                    e_str
                        .parse()
                        .map_err(|e| format!("invalid burst period: {e}"))?,
                    c_str
                        .parse()
                        .map_err(|e| format!("invalid burst count: {e}"))?,
                ));
            }
            "--delay-ms" => {
                cfg.impairment.delay_ms = next_arg(args, &mut i, "--delay-ms")?
                    .parse()
                    .map_err(|e| format!("invalid --delay-ms: {e}"))?
            }
            "--jitter-ms" => {
                cfg.impairment.jitter_ms = next_arg(args, &mut i, "--jitter-ms")?
                    .parse()
                    .map_err(|e| format!("invalid --jitter-ms: {e}"))?
            }
            "--seed" => {
                cfg.impairment.seed = next_arg(args, &mut i, "--seed")?
                    .parse()
                    .map_err(|e| format!("invalid --seed: {e}"))?
            }
            "--decode-ms" => {
                cfg.decode_ms = next_arg(args, &mut i, "--decode-ms")?
                    .parse()
                    .map_err(|e| format!("invalid --decode-ms: {e}"))?
            }
            "--record" => {
                cfg.record_path = Some(PathBuf::from(next_arg(args, &mut i, "--record")?))
            }
            "--record-before-keyframe" => cfg.record_before_keyframe = true,
            "--verify-ffprobe" => cfg.verify_ffprobe = true,
            "--csv" => cfg.csv_path = Some(PathBuf::from(next_arg(args, &mut i, "--csv")?)),
            "--preview" => cfg.preview = true,
            "--preview-cmd" => {
                cfg.preview = true;
                cfg.preview_cmd = Some(next_arg(args, &mut i, "--preview-cmd")?);
            }
            "--query-settings" => cfg.query_settings = true,
            "--set" => cfg.set_settings.push(next_arg(args, &mut i, "--set")?),
            "--source" => cfg.select_source = Some(next_arg(args, &mut i, "--source")?),
            "--no-bye" => cfg.send_bye = false,
            "--interactive" => cfg.interactive = true,
            "--quiet" => cfg.quiet = true,
            "--json" => json_out = true,
            "--expect-frames" => {
                cfg.expectations.min_frames = Some(
                    next_arg(args, &mut i, "--expect-frames")?
                        .parse()
                        .map_err(|e| format!("invalid --expect-frames: {e}"))?,
                )
            }
            "--expect-keyframes" => {
                cfg.expectations.min_keyframes = Some(
                    next_arg(args, &mut i, "--expect-keyframes")?
                        .parse()
                        .map_err(|e| format!("invalid --expect-keyframes: {e}"))?,
                )
            }
            "--expect-fec-shards" => {
                cfg.expectations.min_fec_recovered_shards = Some(
                    next_arg(args, &mut i, "--expect-fec-shards")?
                        .parse()
                        .map_err(|e| format!("invalid --expect-fec-shards: {e}"))?,
                )
            }
            "--expect-ssw-fields" => {
                cfg.expectations.expect_ssw_fields = Some(
                    next_arg(args, &mut i, "--expect-ssw-fields")?
                        .parse()
                        .map_err(|e| format!("invalid --expect-ssw-fields: {e}"))?,
                )
            }
            "--expect-haptics" => {
                cfg.expectations.expect_haptics = Some(
                    next_arg(args, &mut i, "--expect-haptics")?
                        .parse()
                        .map_err(|e| format!("invalid --expect-haptics: {e}"))?,
                )
            }
            "--expect-settings" => cfg.expectations.expect_settings = true,
            "--max-annexb-errors" => {
                cfg.expectations.max_annexb_errors = Some(
                    next_arg(args, &mut i, "--max-annexb-errors")?
                        .parse()
                        .map_err(|e| format!("invalid --max-annexb-errors: {e}"))?,
                )
            }
            "--expect-protocol-minor" => {
                cfg.expectations.expect_protocol_minor = Some(
                    next_arg(args, &mut i, "--expect-protocol-minor")?
                        .parse()
                        .map_err(|e| format!("invalid --expect-protocol-minor: {e}"))?,
                )
            }
            "--expect-audio-packets" => {
                cfg.expectations.min_audio_packets = Some(
                    next_arg(args, &mut i, "--expect-audio-packets")?
                        .parse()
                        .map_err(|e| format!("invalid --expect-audio-packets: {e}"))?,
                )
            }
            other => return Err(format!("unknown option '{other}' (run with --help)")),
        }
        i += 1;
    }

    let report = run_simulation(&cfg)?;
    if json_out {
        println!("{}", report.to_json_string());
    } else {
        print!("{}", report.format_human());
    }
    Ok(())
}

fn next_arg(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn resolve_socket_addr(raw: &str) -> Result<SocketAddr, String> {
    raw.to_socket_addrs()
        .map_err(|e| format!("resolve address '{raw}' failed: {e}"))?
        .next()
        .ok_or_else(|| format!("address '{raw}' did not resolve to any socket addr"))
}

fn usage() -> String {
    format!(
        "\
headset-sim - Headless simulated SnailXR headset client & Linux VR IPC mock

USAGE:
  headset-sim discover [--port {DISCOVERY_PORT}] [--timeout-ms 2000] [--name <substr>] [--json]
  headset-sim mock-vr  [--ipc-dir <dir>] [--fps 90] [--duration 15] [--overlay] [--haptics]
  headset-sim [run]    [OPTIONS]

CONNECTION & DISCOVERY:
  --connect <host:port>      Control address (default 127.0.0.1:39451)
  --udp <host:port>          Explicit realtime UDP address (defaults to ctrl_port + 1)
  --discover                 Discover server via SNXD beacons/probes
  --server-name <substr>     Filter discovered servers by name (implies --discover)
  --profile <auto|pcvr|synthetic|tracking>
  --protocol-minor <5..9>    Highest protocol minor to propose (tests downgrade fallback)

TRACKING, MOTION & INPUTS:
  --duration <sec>           Run duration in seconds (default 5)
  --frames <N>               Stop after N completed video frames
  --hz <N>                   Tracking rate in Hz (default 90)
  --motion <static|figure8|headbob|fast-yaw|orbit>
  --input <idle|trigger|scroll|grip|combo>
  --controllers <0|1|2>      Number of Touch Plus controllers (default 2)
  --recenter-at-ms <ms>      Bump ReferenceSpaceGeneration mid-session
  --interactive              Enable live stdin REPL commands

NETWORK IMPAIRMENT (slow Wi-Fi / packet loss simulation):
  --read-mbps <Mbps>         Throttle UDP ingest queue like slow Wi-Fi
  --loss-pct <0..100>        Random packet loss percentage
  --burst-loss <every:drop>  Deterministic burst drops (e.g. 12:1)
  --delay-ms <ms>            Extra one-way latency
  --jitter-ms <ms>           Random uniform jitter
  --decode-ms <ms>           Simulated headset frame decode delay

VIDEO, SSW & CONTROL:
  --record <path.h264|.h265> Record Annex B elementary stream starting at first IDR
  --verify-ffprobe           Run ffprobe on recorded file after completion
  --csv <path.csv>           Write per-frame queueing/assembly/E2E stats CSV
  --preview                  Live-pipe received frames to mpv
  --query-settings           Send v0.7 SettingsQuery
  --set <key>=<value>        Send v0.7 SettingsUpdate (repeatable)
  --source <id|name>         Send v0.7 SourceSelect
  --ssw <off|auto|locked-half|adaptive> SpaceWarp v0.8 mode
  --mic-tone <Hz>            Send synthetic v0.9 48kHz mono PCM16 uplink mic sine wave
  --desktop-overlay          Exercise v0.9 DesktopOverlay TCP open -> UDP move -> TCP close
  --no-audio / --no-mic      Omit AUDIO_V1 / MIC_V1 capabilities
  --expect-audio-packets <N> Require at least N downlink AudioPacket datagrams
  --json                     Print machine-readable JSON report

EXPECTATIONS (exit non-zero on failure):
  --expect-frames <N>        --expect-keyframes <N>    --max-annexb-errors <N>
  --expect-fec-shards <N>    --expect-ssw-fields <N>   --expect-settings"
    )
}
