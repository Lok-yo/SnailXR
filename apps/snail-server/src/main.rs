//! SnailXR PC composition root.

use std::io::{BufRead, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use snail_core::{ReferenceSpaceGeneration, SessionId};
use snail_local_ipc::default_capture_socket;
use snail_protocol::{valid_server_name, CodecId, CodecSet, DISCOVERY_PORT, MAX_SERVER_NAME_BYTES};
use snail_runtime::{CalibrationPolicy, MockRuntime};
use snail_server::control::{
    default_server_conf_path, load_server_conf, parse_command, parse_resample, parse_value,
    resolve_startup_settings, save_server_conf, settings_link, CodecPreference, ControlApplier,
    ControlCommand, SettingChange, SettingKey, SettingValue, SswEstimator, StreamControl,
    COMMAND_HELP,
};
use snail_server::{
    clear_stale_socket, default_ipc_dir, default_server_id_path, default_server_name,
    format_bind_io_error, format_operator_error, format_server_id, lan_ipv4,
    load_or_create_server_id, luma_edge_contrast_score, prepare_private_dir, publish_pose_fixture,
    supports_zero_copy_codec, AbrController, AbrDecision, BeaconConfig, BeaconService,
    CalibrationIpcService, CalibrationObserver, CalibrationTrackingSink, DesktopHostConfig,
    DynamicStreamController, FrameHostConfig, FrameIpcHostService, I420Frame, I420Geometry,
    I420Resampler, IpcTrackingSink, LiveVideoMailbox, M6Server, M7SyntheticServer,
    PoseInputIpcService, PoseInputTrackingSink, PoseIpcService, PoseSourceBinding, ReceiverConfig,
    ResampleQuality, ServerConfig, SswMode, SswRecordAction, SswRecordRequest, SswSendStats,
    SyntheticImpairment, SyntheticServerConfig, VaapiCodec, VideoSourceProfile,
    DEFAULT_SSW_RECORD_SECONDS, SERVE_CONTROL_PORT, SERVE_REALTIME_PORT,
};
use snail_timing::{
    AutoDrsConfig, AutoDrsController, DrsBudgetSample, RenderScaleMille, SamplingRecommendation,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("snail-server error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut arguments = std::env::args();
    let executable = arguments
        .next()
        .unwrap_or_else(|| "snail-server".to_owned());
    let command = arguments.next().ok_or_else(|| usage(&executable))?;
    if matches!(command.as_str(), "help" | "-h" | "--help") {
        print!("{}", usage(&executable));
        return Ok(());
    }
    if command == "sampling-tool" {
        return run_sampling_tool(&mut arguments, &executable);
    }
    if command == "audio-check" {
        return run_audio_check(&mut arguments, &executable);
    }
    if command == "serve" {
        return run_serve(&mut arguments, &executable);
    }
    if command == "ctl" {
        return run_ctl(&mut arguments, &executable);
    }
    if command == "pcvr-pose-fixture" {
        let socket = arguments.next().ok_or_else(|| usage(&executable))?;
        let seconds = arguments
            .next()
            .map_or(Ok(10), |value| value.parse::<u64>())
            .map_err(|error| format!("invalid fixture duration: {error}"))?;
        let interval_ms = arguments
            .next()
            .map_or(Ok(5), |value| value.parse::<u64>())
            .map_err(|error| format!("invalid fixture interval: {error}"))?;
        let space_id = arguments
            .next()
            .map_or(Ok(1), |value| value.parse::<u64>())
            .map_err(|error| format!("invalid source space id: {error}"))?;
        if arguments.next().is_some() {
            return Err(usage(&executable));
        }
        let service = PoseIpcService::bind(&socket).map_err(|error| error.to_string())?;
        println!(
            "READY synthetic-pose socket={socket} epoch={:?}",
            service.epoch()
        );
        std::io::stdout()
            .flush()
            .map_err(|error| error.to_string())?;
        let fixture = publish_pose_fixture(
            &service,
            Duration::from_secs(seconds),
            Duration::from_millis(interval_ms),
            space_id,
        )
        .map_err(|error| error.to_string())?;
        let ipc = service.shutdown().map_err(|error| error.to_string())?;
        println!("SnailXR synthetic PCVR pose fixture: {fixture:?} IPC={ipc:?}");
        return Ok(());
    }
    let control: SocketAddr = arguments
        .next()
        .ok_or_else(|| usage(&executable))?
        .parse()
        .map_err(|error| {
            format!(
                "invalid control bind address: {error}\n{}",
                bind_address_hint()
            )
        })?;
    let realtime: SocketAddr = arguments
        .next()
        .ok_or_else(|| usage(&executable))?
        .parse()
        .map_err(|error| {
            format!(
                "invalid realtime bind address: {error}\n{}",
                bind_address_hint()
            )
        })?;
    match command.as_str() {
        "pcvr-zero-copy" => run_pcvr_zero_copy(control, realtime, &mut arguments, &executable),
        "m9-calibration-ipc" => {
            let socket = arguments.next().ok_or_else(|| usage(&executable))?;
            let source_space_id = arguments
                .next()
                .ok_or_else(|| usage(&executable))?
                .parse::<u64>()
                .map_err(|e| e.to_string())?;
            let seconds = arguments
                .next()
                .map_or(Ok(60), |v| v.parse::<u64>())
                .map_err(|e| e.to_string())?;
            if seconds == 0 || arguments.next().is_some() {
                return Err(usage(&executable));
            }
            let service = CalibrationIpcService::bind(&socket).map_err(|e| e.to_string())?;
            let mut sink = CalibrationTrackingSink::new(service.mailbox(), source_space_id)
                .map_err(|e| e.to_string())?;
            let server = M6Server::bind(ServerConfig::m6(
                control,
                realtime,
                Duration::from_secs(seconds),
            ))
            .map_err(|e| e.to_string())?;
            println!(
                "READY calibration IPC: {:?} socket={socket}; no automatic correspondence/control",
                server.endpoints()
            );
            std::io::stdout().flush().map_err(|e| e.to_string())?;
            let report = server
                .run_with_runtime(&mut sink)
                .map_err(|e| e.to_string())?;
            let ipc = service.shutdown().map_err(|e| e.to_string())?;
            println!("CALIBRATION IPC receiver={report:#?} sink={:?} service={ipc:?}; physical alignment NOT approved", sink.report());
            Ok(())
        }
        "m9-ipc-tracking" => {
            let socket = arguments.next().ok_or_else(|| usage(&executable))?;
            let space_id = arguments
                .next()
                .ok_or_else(|| usage(&executable))?
                .parse::<u64>()
                .map_err(|error| format!("invalid source space id: {error}"))?;
            let generation = arguments
                .next()
                .ok_or_else(|| usage(&executable))?
                .parse::<u32>()
                .map_err(|error| format!("invalid source generation: {error}"))?;
            let spatial_revision = arguments
                .next()
                .ok_or_else(|| usage(&executable))?
                .parse::<u64>()
                .map_err(|error| format!("invalid spatial revision: {error}"))?;
            let seconds = arguments
                .next()
                .map_or(Ok(60), |value| value.parse::<u64>())
                .map_err(|error| format!("invalid duration: {error}"))?;
            if arguments.next().is_some() || seconds == 0 {
                return Err(usage(&executable));
            }
            let binding = PoseSourceBinding {
                source_space_id: space_id,
                generation: ReferenceSpaceGeneration::new(generation)
                    .ok_or("source generation must be nonzero")?,
                spatial_transform_revision: spatial_revision,
            };
            let service = PoseIpcService::bind(&socket).map_err(|error| error.to_string())?;
            let mut sink =
                IpcTrackingSink::new(service.slot(), binding).map_err(|error| error.to_string())?;
            let server = M6Server::bind(ServerConfig::m6(
                control,
                realtime,
                Duration::from_secs(seconds),
            ))
            .map_err(|error| error.to_string())?;
            println!("SnailXR M9 IPC source listening: {:?} socket={socket}; QuestM6 poses retain Quest LOCAL coordinates", server.endpoints());
            let report = server
                .run_with_runtime(&mut sink)
                .map_err(|error| error.to_string())?;
            let ipc = service.shutdown().map_err(|error| error.to_string())?;
            println!(
                "SnailXR M9 IPC receiver: {report:#?} sink={:?} IPC={ipc:?}",
                sink.report()
            );
            Ok(())
        }
        "m6-tracking" | "m9-mock-tracking" | "m9-calibration-observe" => {
            let duration_seconds = arguments
                .next()
                .map_or(Ok(60_u64), |value| value.parse::<u64>())
                .map_err(|error| format!("invalid run duration: {error}"))?;
            if duration_seconds == 0 || arguments.next().is_some() {
                return Err(usage(&executable));
            }
            let server = M6Server::bind(ServerConfig::m6(
                control,
                realtime,
                Duration::from_secs(duration_seconds),
            ))
            .map_err(|error| format_operator_error(&error))?;
            let endpoints = server.endpoints();
            if command == "m9-calibration-observe" {
                let mut observer = CalibrationObserver::new(CalibrationPolicy::default());
                println!("SnailXR calibration observation READY: control={} realtime={} duration_s={duration_seconds}; raw Quest-space candidates only, no transform installed", endpoints.control, endpoints.realtime);
                std::io::stdout()
                    .flush()
                    .map_err(|error| error.to_string())?;
                let report = server
                    .run_with_runtime(&mut observer)
                    .map_err(|error| format_operator_error(&error))?;
                println!("SnailXR calibration receiver report: {report:#?}");
                println!(
                    "SnailXR calibration observation (NOT physical alignment approval): {:#?}",
                    observer.report()
                );
            } else if command == "m9-mock-tracking" {
                println!(
                    "SnailXR M9 mock runtime listening: control={} realtime={} duration_s={duration_seconds}",
                    endpoints.control, endpoints.realtime
                );
                let mut runtime = MockRuntime::default();
                let report = server
                    .run_with_runtime(&mut runtime)
                    .map_err(|error| format_operator_error(&error))?;
                println!("SnailXR M9 mock server report: {report:#?}");
                println!("SnailXR M9 mock runtime report: {:#?}", runtime.report());
            } else {
                println!(
                    "SnailXR M6 receiver listening: control={} realtime={} duration_s={duration_seconds}",
                    endpoints.control, endpoints.realtime
                );
                warn_if_unspecified_bind(endpoints.control, endpoints.realtime);
                let report = server
                    .run()
                    .map_err(|error| format_operator_error(&error))?;
                println!("SnailXR M6 receiver report: {report:#?}");
            }
            Ok(())
        }
        "m7-synthetic" | "m8-avc-fixture" | "m8-avc-dependent" => {
            let frame_count = arguments
                .next()
                .map_or(
                    Ok(if command != "m7-synthetic" {
                        8_u32
                    } else {
                        300_u32
                    }),
                    |value| value.parse::<u32>(),
                )
                .map_err(|error| format!("invalid frame count: {error}"))?;
            let duration_seconds = arguments
                .next()
                .map_or(Ok(60_u64), |value| value.parse::<u64>())
                .map_err(|error| format!("invalid run duration: {error}"))?;
            let impairment = match arguments.next().as_deref() {
                None | Some("none") => SyntheticImpairment::None,
                Some("qualification") => SyntheticImpairment::Qualification,
                Some("recovery-retry") => SyntheticImpairment::RecoveryRetry,
                Some("avc-qualification") => SyntheticImpairment::AvcQualification,
                Some("avc-deferred-recovery") => SyntheticImpairment::AvcDeferredRecovery,
                Some("avc-whole-frame-loss") => SyntheticImpairment::AvcWholeFrameLoss,
                Some("avc-recovery-churn") => SyntheticImpairment::AvcRecoveryChurn,
                Some("avc-recovery-retry") => SyntheticImpairment::AvcRecoveryRetry,
                Some("avc-late-frame") => SyntheticImpairment::AvcLateFrame,
                Some(_) => return Err(usage(&executable)),
            };
            let min_avc_send_lead_ms = if command == "m7-synthetic" {
                None
            } else {
                arguments
                    .next()
                    .map(|value| value.parse::<u64>())
                    .transpose()
                    .map_err(|error| format!("invalid AVC minimum lead: {error}"))?
            };
            if frame_count == 0 || duration_seconds == 0 || arguments.next().is_some() {
                return Err(usage(&executable));
            }
            let mut config = SyntheticServerConfig::m7(
                control,
                realtime,
                Duration::from_secs(duration_seconds),
                frame_count,
            );
            config.impairment = impairment;
            if let Some(min_avc_send_lead_ms) = min_avc_send_lead_ms {
                config.min_avc_send_lead_ms = min_avc_send_lead_ms;
            }
            config.source = match command.as_str() {
                "m8-avc-fixture" => VideoSourceProfile::AvcFixture,
                "m8-avc-dependent" => VideoSourceProfile::AvcDependent,
                _ => VideoSourceProfile::Synthetic,
            };
            let server =
                M7SyntheticServer::bind(config).map_err(|error| format_operator_error(&error))?;
            let endpoints = server.endpoints();
            println!(
                "SnailXR finite video sender listening: control={} realtime={} profile={:?} frame_count={frame_count} duration_s={duration_seconds} impairment={impairment:?} min_avc_send_lead_ms={}",
                endpoints.control, endpoints.realtime, config.source, config.min_avc_send_lead_ms,
            );
            warn_if_unspecified_bind(endpoints.control, endpoints.realtime);
            let report = server
                .run()
                .map_err(|error| format_operator_error(&error))?;
            println!("SnailXR finite video sender report: {report:#?}");
            Ok(())
        }
        _ => Err(usage(&executable)),
    }
}

fn codec_label(codec: CodecId) -> &'static str {
    if codec == CodecId::HEVC {
        "hevc"
    } else if codec == CodecId::AVC {
        "avc"
    } else {
        "other"
    }
}

fn parse_resample_quality(arg: &str, executable: &str) -> Result<ResampleQuality, String> {
    parse_resample(arg).ok_or_else(|| usage(executable))
}

/// `pcvr-zero-copy` stream pipeline driven by the [`ControlApplier`]: the
/// frame host plus the ABR controller owned by the main loop.
struct ZeroCopyStream<'a> {
    frame_host: &'a FrameIpcHostService,
    abr: &'a mut AbrController,
    mailbox: &'a LiveVideoMailbox,
    desktop: Option<&'a snail_server::DesktopLink>,
    #[cfg(target_os = "linux")]
    audio: Option<&'a snail_audio::LinuxAudioRuntime>,
    streamers: Option<&'a snail_server::streamers::StreamersLink>,
    /// Shared with the pose sink (MB-4): setting 37.
    controller_safeguards: &'a AtomicBool,
}

impl ZeroCopyStream<'_> {
    fn print_drs(&self, label: &str, feedback: &snail_local_ipc::ServerFrameFeedbackMsg) {
        println!(
            "DRS {label} eye={}x{} sharp={}‰",
            feedback.recommended_eye_width,
            feedback.recommended_eye_height,
            feedback.sharpness_mille
        );
    }
}

impl StreamControl for ZeroCopyStream<'_> {
    fn set_desktop_video(&mut self, resolution: u8, bitrate_kbps: u32) -> Result<(), String> {
        if let Some(desktop) = self.desktop {
            desktop.set_video_settings(snail_server::DesktopVideoSettings {
                target_height: snail_server::control::desktop_resolution_height(resolution),
                bitrate_kbps,
            });
        }
        Ok(())
    }

    fn set_streamers(
        &mut self,
        settings: snail_server::streamers::StreamersSettings,
    ) -> Result<(), String> {
        match self.streamers {
            Some(link) => link.set_settings(settings),
            None => Err("clips and the OBS mirror are not available in this server".into()),
        }
    }

    fn set_controller_safeguards(&mut self, enabled: bool) -> Result<(), String> {
        self.controller_safeguards.store(enabled, Ordering::Relaxed);
        Ok(())
    }

    fn set_ssw(&mut self, mode: SswMode, budget_kbps: u32) -> Result<(), String> {
        self.mailbox.set_ssw_mode(mode);
        self.mailbox.set_ssw_budget_kbps(budget_kbps);
        Ok(())
    }

    fn set_audio(
        &mut self,
        audio_enabled: bool,
        audio_volume_percent: u16,
        mic_enabled: bool,
        mic_gain_percent: u16,
    ) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        if let Some(audio) = self.audio {
            audio.set_audio_config(
                audio_enabled,
                u32::from(audio_volume_percent),
                mic_enabled,
                u32::from(mic_gain_percent),
            );
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (
            audio_enabled,
            audio_volume_percent,
            mic_enabled,
            mic_gain_percent,
        );
        Ok(())
    }

    fn restart_stream(
        &mut self,
        eye_width: u32,
        eye_height: u32,
        refresh_millihz: u32,
        bitrate_bps: u32,
    ) -> Result<(), String> {
        let start =
            self.frame_host
                .reconfigure(eye_width, eye_height, refresh_millihz, bitrate_bps)?;
        self.abr.rebase(bitrate_bps);
        println!(
            "RECONFIGURED stream={} rev={} codec={} eye={}x{}@{}mHz bitrate={}Mbps",
            start.stream_id.get(),
            start.config_revision,
            codec_label(start.configuration.codec),
            eye_width,
            eye_height,
            refresh_millihz,
            bitrate_bps / 1_000_000,
        );
        Ok(())
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<u32, String> {
        let applied = self.frame_host.set_bitrate_bps(bitrate_bps)?;
        // The new bitrate is the ceiling ABR steps down from and back up to.
        self.abr.rebase(applied);
        Ok(applied)
    }

    fn set_abr(&mut self, enabled: bool) -> Result<(), String> {
        self.abr.set_enabled(enabled);
        println!(
            "ABR enabled={enabled} bitrate={:.1}Mbps (bounds={:.1}..{:.1}Mbps)",
            f64::from(self.abr.current_bitrate_bps()) / 1_000_000.0,
            f64::from(self.abr.config().min_bitrate_bps) / 1_000_000.0,
            f64::from(self.abr.config().max_bitrate_bps) / 1_000_000.0,
        );
        Ok(())
    }

    fn set_resample(&mut self, quality: ResampleQuality) -> Result<(), String> {
        self.frame_host.set_resample_quality(quality).map(|_| ())
    }

    fn set_drs_bounds(&mut self, min_mille: u16, max_mille: u16) -> Result<(), String> {
        let feedback = self.frame_host.set_drs_bounds(min_mille, max_mille)?;
        self.print_drs(&format!("bounds={min_mille}..{max_mille}‰"), &feedback);
        Ok(())
    }

    fn set_manual_scale(&mut self, scale_mille: u16) -> Result<(), String> {
        let feedback = self.frame_host.set_drs_control(None, Some(scale_mille))?;
        self.print_drs(&format!("manual scale={scale_mille}‰"), &feedback);
        Ok(())
    }

    fn set_auto_drs(&mut self, enabled: bool) -> Result<(), String> {
        let feedback = self.frame_host.set_drs_control(Some(enabled), None)?;
        self.print_drs(&format!("auto={enabled}"), &feedback);
        Ok(())
    }
}

/// Everything `pcvr-zero-copy` and `serve` share once arguments are parsed.
struct ZeroCopyOptions {
    control: SocketAddr,
    realtime: SocketAddr,
    pose_socket: String,
    frame_socket: String,
    /// `serve` only: `control.sock` for `snail-server ctl`.
    control_socket: Option<PathBuf>,
    /// `serve` only: `spectator.sock` for the OBS mirror (RFC-0010).
    mirror_socket: Option<PathBuf>,
    render_node: String,
    /// `None` runs until `quit` (`serve`).
    duration: Option<Duration>,
    min_send_lead_ms: u64,
    /// Read at startup when set; `save` writes here or to the default path.
    config_path: Option<PathBuf>,
    /// Applied before server.conf: the starting point of `serve`.
    base: Vec<SettingChange>,
    /// Flags and positional stream values, applied over server.conf.
    cli: Vec<SettingChange>,
    /// LAN beacon (`serve`).
    beacon: Option<BeaconOptions>,
    /// Desktop capture helper socket (`serve`, UX-11).
    capture_socket: Option<PathBuf>,
    /// `--ssw-record DIR` with its length and delay (SSW plan PR-4).
    ssw_record_dir: Option<PathBuf>,
    ssw_record_seconds: u32,
    ssw_record_delay: u32,
}

struct BeaconOptions {
    name: String,
    server_id: [u8; 16],
    port: u16,
}

impl ZeroCopyOptions {
    fn new(control: SocketAddr, realtime: SocketAddr) -> Self {
        Self {
            control,
            realtime,
            pose_socket: String::new(),
            frame_socket: String::new(),
            control_socket: None,
            mirror_socket: None,
            render_node: "/dev/dri/renderD128".to_owned(),
            duration: Some(Duration::from_secs(300)),
            min_send_lead_ms: 4,
            config_path: None,
            base: Vec::new(),
            cli: Vec::new(),
            beacon: None,
            capture_socket: None,
            ssw_record_dir: None,
            ssw_record_seconds: DEFAULT_SSW_RECORD_SECONDS,
            ssw_record_delay: 0,
        }
    }

    /// Takes `arg` (and its value) when it is a flag both commands accept.
    fn parse_stream_flag(
        &mut self,
        arg: &str,
        arguments: &mut impl Iterator<Item = String>,
        executable: &str,
    ) -> Result<bool, String> {
        let toggle = |key, on| SettingChange::new(key, SettingValue::Bool(on));
        match arg {
            "--auto-drs" => self.cli.push(toggle(SettingKey::AutoDrs, true)),
            "--no-auto-drs" => self.cli.push(toggle(SettingKey::AutoDrs, false)),
            "--abr" => self.cli.push(toggle(SettingKey::Abr, true)),
            "--no-abr" => self.cli.push(toggle(SettingKey::Abr, false)),
            "--audio" => self.cli.push(toggle(SettingKey::AudioEnabled, true)),
            "--no-audio" => self.cli.push(toggle(SettingKey::AudioEnabled, false)),
            "--mic" => self.cli.push(toggle(SettingKey::MicEnabled, true)),
            "--no-mic" => self.cli.push(toggle(SettingKey::MicEnabled, false)),
            "--codec" | "--resample" | "--bitrate-mbps" | "--min-scale" | "--max-scale"
            | "--ssw" | "--ssw-budget-kbps" | "--audio-volume" | "--mic-gain" => {
                let key = match arg {
                    "--codec" => SettingKey::Codec,
                    "--resample" => SettingKey::Resample,
                    "--bitrate-mbps" => SettingKey::BitrateKbps,
                    "--min-scale" => SettingKey::DrsMinPercent,
                    "--ssw" => SettingKey::SswMode,
                    "--ssw-budget-kbps" => SettingKey::SswMotionBudgetKbps,
                    "--audio-volume" => SettingKey::AudioVolumePercent,
                    "--mic-gain" => SettingKey::MicGainPercent,
                    _ => SettingKey::DrsMaxPercent,
                };
                let text = arguments.next().ok_or_else(|| usage(executable))?;
                let value = parse_value(key, &text)
                    .ok_or_else(|| format!("invalid {arg} '{text}'\n{}", usage(executable)))?;
                self.cli.push(SettingChange::new(key, value));
            }
            "--min-send-lead-ms" => {
                let lead: u64 = arguments
                    .next()
                    .ok_or_else(|| usage(executable))?
                    .parse()
                    .map_err(|e| format!("invalid min-send-lead-ms: {e}"))?;
                if !(2..=16).contains(&lead) {
                    return Err("min-send-lead-ms must be in 2..=16".into());
                }
                self.min_send_lead_ms = lead;
            }
            "--config" => {
                self.config_path = Some(PathBuf::from(
                    arguments.next().ok_or_else(|| usage(executable))?,
                ));
            }
            "--ssw-record" => {
                self.ssw_record_dir = Some(PathBuf::from(
                    arguments.next().ok_or_else(|| usage(executable))?,
                ));
            }
            "--ssw-record-seconds" | "--ssw-record-delay" => {
                let value: u32 = arguments
                    .next()
                    .ok_or_else(|| usage(executable))?
                    .parse()
                    .map_err(|e| format!("invalid {arg}: {e}"))?;
                if arg == "--ssw-record-seconds" {
                    self.ssw_record_seconds = value;
                } else {
                    self.ssw_record_delay = value;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

fn run_pcvr_zero_copy(
    control: SocketAddr,
    realtime: SocketAddr,
    arguments: &mut impl Iterator<Item = String>,
    executable: &str,
) -> Result<(), String> {
    let mut options = ZeroCopyOptions::new(control, realtime);
    options.pose_socket = arguments.next().ok_or_else(|| usage(executable))?;
    options.frame_socket = arguments.next().ok_or_else(|| usage(executable))?;
    let mut pos_idx = 0_usize;
    while let Some(arg) = arguments.next() {
        if options.parse_stream_flag(&arg, arguments, executable)? {
            continue;
        }
        let number = |what: &str| {
            arg.parse::<u32>()
                .map_err(|e| format!("invalid {what}: {e}"))
        };
        match pos_idx {
            0 => options.render_node = arg.clone(),
            1 => options
                .cli
                .push(u32_setting(SettingKey::EyeWidth, number("eye width")?)),
            2 => options
                .cli
                .push(u32_setting(SettingKey::EyeHeight, number("eye height")?)),
            3 => options
                .cli
                .push(u32_setting(SettingKey::RefreshHz, number("refresh Hz")?)),
            4 => {
                let seconds: u64 = arg
                    .parse()
                    .map_err(|e| format!("invalid run duration: {e}"))?;
                if seconds == 0 {
                    return Err(usage(executable));
                }
                options.duration = Some(Duration::from_secs(seconds));
            }
            _ => return Err(usage(executable)),
        }
        pos_idx += 1;
    }
    run_zero_copy(options, executable)
}

/// `serve`: the long-running product server. With a v0.7 headset and the
/// `snail-capture` helper running it shows the desktop while no VR
/// application is connected, and switches to the application when one
/// connects (UX-11; `--no-desktop` keeps it immersive only).
///
/// Fixed defaults instead of positional arguments: listens on `0.0.0.0`
/// 39451/39452, keeps the IPC sockets in the private directory `vrclient`
/// finds by itself, loads and saves `~/.config/snailxr/server.conf`, runs
/// until `quit`, and announces itself on the LAN.
fn run_serve(arguments: &mut impl Iterator<Item = String>, executable: &str) -> Result<(), String> {
    let mut bind_ip = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    let mut control_port = SERVE_CONTROL_PORT;
    let mut realtime_port = SERVE_REALTIME_PORT;
    let mut discovery_port = Some(DISCOVERY_PORT);
    let mut name = None;
    let mut ipc_dir = None;
    let mut desktop = true;
    let mut capture_socket = None;
    let mut options = ZeroCopyOptions::new(
        SocketAddr::new(bind_ip, control_port),
        SocketAddr::new(bind_ip, realtime_port),
    );
    options.duration = None;
    options.base = serve_defaults();
    while let Some(arg) = arguments.next() {
        if options.parse_stream_flag(&arg, arguments, executable)? {
            continue;
        }
        let mut value = |what: &str| {
            arguments
                .next()
                .ok_or_else(|| format!("{arg}: missing {what}\n{}", usage(executable)))
        };
        let port = |text: String| {
            text.parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(|| format!("{arg}: invalid port '{text}'"))
        };
        match arg.as_str() {
            "--name" => {
                let text = value("name")?;
                if !valid_server_name(&text) {
                    return Err(format!(
                        "--name: 1-{MAX_SERVER_NAME_BYTES} UTF-8 bytes without control characters"
                    ));
                }
                name = Some(text);
            }
            "--bind" => {
                let text = value("IP address")?;
                bind_ip = text
                    .parse()
                    .map_err(|_| format!("--bind: invalid IP address '{text}'"))?;
            }
            "--control-port" => control_port = port(value("port")?)?,
            "--realtime-port" => realtime_port = port(value("port")?)?,
            "--discovery-port" => discovery_port = Some(port(value("port")?)?),
            "--no-discovery" => discovery_port = None,
            "--render-node" => options.render_node = value("path")?,
            "--ipc-dir" => ipc_dir = Some(PathBuf::from(value("directory")?)),
            "--capture-socket" => capture_socket = Some(PathBuf::from(value("path")?)),
            "--no-desktop" => desktop = false,
            _ => return Err(usage(executable)),
        }
    }
    options.control = SocketAddr::new(bind_ip, control_port);
    options.realtime = SocketAddr::new(bind_ip, realtime_port);
    if options.config_path.is_none() {
        options.config_path = default_server_conf_path();
    }

    let ipc_dir = match ipc_dir {
        Some(directory) => directory,
        None => default_ipc_dir()
            .ok_or("cannot find a private IPC directory: set HOME or XDG_RUNTIME_DIR")?,
    };
    prepare_private_dir(&ipc_dir)
        .map_err(|e| format!("IPC directory {}: {e}", ipc_dir.display()))?;
    for (field, file) in [
        (&mut options.pose_socket, "pose.sock"),
        (&mut options.frame_socket, "frame.sock"),
    ] {
        let path = ipc_dir.join(file);
        clear_stale_socket(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        *field = path.to_string_lossy().into_owned();
    }
    let control_socket = ipc_dir.join(snail_server::control::CONTROL_SOCKET_NAME);
    clear_stale_socket(&control_socket)
        .map_err(|e| format!("{}: {e}", control_socket.display()))?;
    options.control_socket = Some(control_socket);
    options.mirror_socket = Some(ipc_dir.join(snail_local_ipc::mirror::MIRROR_SOCKET_NAME));

    if desktop {
        options.capture_socket = Some(
            capture_socket
                .or_else(default_capture_socket)
                .ok_or("cannot find the capture helper socket: set XDG_RUNTIME_DIR or HOME, or pass --capture-socket")?,
        );
    }

    if let Some(port) = discovery_port {
        let id_path = default_server_id_path()
            .ok_or("cannot locate ~/.config for server_id: set HOME or XDG_CONFIG_HOME")?;
        let server_id = load_or_create_server_id(&id_path)
            .map_err(|e| format!("server identity {}: {e}", id_path.display()))?;
        options.beacon = Some(BeaconOptions {
            name: name.unwrap_or_else(default_server_name),
            server_id,
            port,
        });
    }
    run_zero_copy(options, executable)
}

/// `serve` starts from the values of `tools/run_pcvr_server.sh` (Quest 3S
/// panel, 70 Mbps, Auto-DRS off) instead of the lab's 640x360.
/// `server.conf` and flags still override them.
/// One line of SSW state: settings, the frame thread's counters and the
/// headset's latest `SswTelemetry`.
fn ssw_status_line(mailbox: &LiveVideoMailbox, stats: &SswSendStats) -> String {
    let (published, replaced) = mailbox.ssw_mailbox_counts();
    let ms = |ns: u64| ns as f64 / 1e6;
    let mean_bytes = stats
        .payload_bytes_total
        .checked_div(stats.fields)
        .unwrap_or(0);
    let headset = mailbox.ssw_telemetry().map_or_else(
        || "headset=none".to_owned(),
        |t| {
            format!(
                "headset=(synth={} real={} skip no_field={} cut={} rev={} ratio={} prev={} late={} rejected={} warp_p50={}us lead_p50={}us)",
                t.synth_frames,
                t.real_frames,
                t.skip_no_field,
                t.skip_scene_cut,
                t.skip_revision,
                t.skip_ratio,
                t.skip_prev_mismatch,
                t.late_field,
                t.chunks_rejected,
                t.warp_gpu_us_p50,
                t.field_lead_us_p50
            )
        },
    );
    format!(
        "SSW mode={} budget={}kbps active={} est={} fields={} (published={published} replaced={replaced}) coarse={} over_budget={} skip_interval={} skip_key={} cuts={} resets={} errors={} bytes last={} mean={mean_bytes} max={} me_gpu={:.2}ms (max {:.2}) me_wall={:.2}ms {headset}",
        mailbox.ssw_mode().name(),
        mailbox.ssw_budget_kbps(),
        mailbox.ssw_active(),
        stats.estimates,
        stats.fields,
        stats.coarsened,
        stats.over_budget,
        stats.skipped_interval,
        stats.skipped_keyframe,
        stats.scene_cuts,
        stats.resets,
        stats.errors,
        stats.last_payload_bytes,
        stats.max_payload_bytes,
        ms(stats.me_gpu_ns_last),
        ms(stats.me_gpu_ns_max),
        ms(stats.me_wall_ns_last),
    )
}

fn serve_defaults() -> Vec<SettingChange> {
    vec![
        u32_setting(SettingKey::EyeWidth, 1_600),
        u32_setting(SettingKey::EyeHeight, 1_792),
        u32_setting(SettingKey::RefreshHz, 90),
        u32_setting(SettingKey::BitrateKbps, 70_000),
        SettingChange::new(SettingKey::AutoDrs, SettingValue::Bool(false)),
    ]
}

/// `snail-server ctl [--ipc-dir DIR] <command…>`: one stdin command to a running `serve`.
fn run_ctl(arguments: &mut impl Iterator<Item = String>, executable: &str) -> Result<(), String> {
    let mut ipc_dir: Option<PathBuf> = None;
    let mut rest = Vec::new();
    while let Some(arg) = arguments.next() {
        if rest.is_empty() && arg == "--ipc-dir" {
            let dir = arguments
                .next()
                .ok_or_else(|| format!("usage: {executable} ctl [--ipc-dir DIR] <command>"))?;
            ipc_dir = Some(PathBuf::from(dir));
        } else if rest.is_empty() {
            if let Some(dir) = arg.strip_prefix("--ipc-dir=") {
                ipc_dir = Some(PathBuf::from(dir));
            } else {
                rest.push(arg);
            }
        } else {
            rest.push(arg);
        }
    }
    let line = rest.join(" ");
    if line.trim().is_empty() {
        return Err(format!(
            "usage: {executable} ctl [--ipc-dir DIR] <command>   (e.g. '{executable} ctl clip save')"
        ));
    }
    let dir = match ipc_dir {
        Some(dir) => dir,
        None => {
            default_ipc_dir().ok_or("cannot find the IPC directory: set HOME or XDG_RUNTIME_DIR")?
        }
    };
    let path = dir.join(snail_server::control::CONTROL_SOCKET_NAME);
    let reply = snail_server::control::send_control_line(&path, &line)
        .map_err(|e| format!("{}: {e} (is 'snail-server serve' running?)", path.display()))?;
    if let Some(error) = reply.strip_prefix("ERROR ") {
        return Err(error.to_owned());
    }
    println!("{reply}");
    Ok(())
}

fn run_zero_copy(options: ZeroCopyOptions, executable: &str) -> Result<(), String> {
    let options_control_socket = options.control_socket.clone();
    let options_mirror_socket = options.mirror_socket.clone();
    let ZeroCopyOptions {
        control,
        realtime,
        pose_socket,
        frame_socket,
        render_node,
        duration,
        min_send_lead_ms,
        config_path,
        base,
        cli,
        beacon: beacon_options,
        capture_socket,
        ssw_record_dir,
        ssw_record_seconds,
        ssw_record_delay,
        control_socket: _,
        mirror_socket: _,
    } = options;
    let desktop_link = capture_socket
        .as_ref()
        .map(|_| Arc::new(snail_server::DesktopLink::default()));
    let ssw_record = ssw_record_dir.map(|dir| SswRecordRequest {
        dir,
        seconds: ssw_record_seconds,
        delay_seconds: ssw_record_delay,
    });
    if let Some(request) = &ssw_record {
        request.validate()?;
    }

    let file_changes = match &config_path {
        Some(path) => {
            match load_server_conf(path).map_err(|e| format!("{}: {e}", path.display()))? {
                Some(conf) => {
                    for warning in &conf.warnings {
                        eprintln!("warning: {warning}");
                    }
                    if !conf.unknown_keys.is_empty() {
                        eprintln!(
                            "note: {} has keys this server does not know (ignored): {}",
                            path.display(),
                            conf.unknown_keys.join(", ")
                        );
                    }
                    conf.changes
                }
                None => {
                    eprintln!(
                        "note: {} does not exist yet; 'save' creates it",
                        path.display()
                    );
                    Vec::new()
                }
            }
        }
        None => Vec::new(),
    };
    let startup: Vec<SettingChange> = base.into_iter().chain(file_changes).collect();
    let (settings, warnings) = resolve_startup_settings(&startup, &cli)
        .map_err(|e| format!("{e}\n{}", usage(executable)))?;
    let mut settings = settings;
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
    let eye_width = settings.eye_width;
    let eye_height = settings.eye_height;
    let refresh_hz = settings.refresh_hz;
    let refresh_millihz = settings.refresh_millihz();
    let bitrate_bps = settings.bitrate_bps();
    let auto_drs = settings.auto_drs;
    let hevc_hw = supports_zero_copy_codec(&render_node, VaapiCodec::Hevc);
    let (preferred_codec, supported_codecs) = match settings.codec {
        CodecPreference::Auto => {
            if hevc_hw {
                (
                    CodecId::HEVC,
                    CodecSet::EMPTY.with(CodecId::HEVC).with(CodecId::AVC),
                )
            } else {
                (CodecId::AVC, CodecSet::EMPTY.with(CodecId::AVC))
            }
        }
        CodecPreference::Hevc => {
            if !hevc_hw {
                return Err(format!(
                    "Hardware HEVC Main (VA-API on {render_node} or NVENC) is not supported (use --codec auto or --codec avc)"
                ));
            }
            (CodecId::HEVC, CodecSet::EMPTY.with(CodecId::HEVC))
        }
        CodecPreference::Avc => (CodecId::AVC, CodecSet::EMPTY.with(CodecId::AVC)),
    };
    let pose_service = PoseInputIpcService::bind(&pose_socket)
        .map_err(|e| format!("pose v2 bind ({pose_socket}): {}", format_bind_io_error(&e)))?;
    let pose_slot = pose_service.slot();
    let mailbox = LiveVideoMailbox::default();
    mailbox.set_ssw_mode(settings.ssw_mode);
    mailbox.set_ssw_budget_kbps(settings.ssw_budget_kbps);
    if settings.ssw_estimator == SswEstimator::Headset {
        eprintln!(
            "warning: ssw_estimator=headset is not available yet (SSW plan PR-12); the PC estimates"
        );
    }
    if !mailbox.activate_spatial_revision(1) {
        return Err("failed to activate spatial revision 1".into());
    }
    let controller = DynamicStreamController::new_with_codec(
        SessionId::new(1),
        eye_width,
        eye_height,
        refresh_millihz,
        bitrate_bps,
        preferred_codec,
        supported_codecs,
    )?;
    let controller_safeguards = Arc::new(AtomicBool::new(settings.controller_safeguards));
    let mut sink = PoseInputTrackingSink::new(
        Arc::clone(&pose_slot),
        PoseSourceBinding {
            source_space_id: 1,
            generation: ReferenceSpaceGeneration::INITIAL,
            spatial_transform_revision: 1,
        },
    )
    .with_udp_haptics()
    .with_dynamic_generation()
    .with_controller_safeguards(Arc::clone(&controller_safeguards));
    // Streamers (RFC-0010): clips and the OBS mirror, off until the user
    // turns them on. The link costs one idle writer thread.
    let streamers_link = match snail_server::streamers::default_clip_dir()
        .ok_or_else(|| std::io::Error::other("HOME is not set"))
        .and_then(snail_server::streamers::ClipService::start)
    {
        Ok(clips) => {
            let codecs =
                snail_server::streamers::supported_clip_codecs(std::path::Path::new(&render_node));
            let link = snail_server::streamers::StreamersLink::new(clips, codecs);
            if codecs != 0 && codecs & settings.streamers.codec.bit() == 0 {
                if let Some(fallback) = snail_protocol::ClipCodec::ALL
                    .into_iter()
                    .find(|c| codecs & c.bit() != 0)
                {
                    eprintln!(
                        "warning: clip_codec {:?} unsupported on this PC; falling back to {:?}",
                        settings.streamers.codec, fallback
                    );
                    settings.streamers.codec = fallback;
                }
            }
            if let Err(error) = link.set_settings(settings.streamers) {
                eprintln!("warning: streamers settings: {error}");
            }
            Some(link)
        }
        Err(error) => {
            eprintln!("warning: clips unavailable ({error})");
            None
        }
    };
    let frame_host = FrameIpcHostService::start(
        FrameHostConfig {
            frame_socket: PathBuf::from(&frame_socket),
            render_node: PathBuf::from(&render_node),
            initial_eye_width: eye_width,
            initial_eye_height: eye_height,
            refresh_millihz,
            bitrate_bps,
            codec: preferred_codec,
            min_send_lead_ms,
            standalone_preconfirmed: false,
            auto_drs,
            resample_quality: settings.resample,
            auto_drs_min_scale_mille: settings.drs_min_mille(),
            auto_drs_max_scale_mille: settings.drs_max_mille(),
            desktop: capture_socket
                .as_ref()
                .zip(desktop_link.as_ref())
                .map(|(socket, link)| DesktopHostConfig {
                    capture_socket: socket.clone(),
                    link: Arc::clone(link),
                }),
            streamers: streamers_link.clone(),
        },
        Arc::clone(&pose_slot),
        mailbox.clone(),
        Arc::clone(&controller),
    )
    .map_err(|e| {
        format!(
            "frame IPC start ({frame_socket}, render_node={render_node}): {}",
            format_bind_io_error(&e)
        )
    })?;

    if let Some(request) = ssw_record {
        let armed = frame_host
            .ssw_record(SswRecordAction::Start(request))
            .map_err(|e| format!("--ssw-record: {e}"))?;
        println!("{armed}");
        if auto_drs {
            eprintln!(
                "warning: Auto-DRS is on; a stream resize ends the SSW recording (--no-auto-drs avoids it)"
            );
        }
    }

    // Auto-DRS starts at 100 % (clamped); a saved manual scale is restored.
    let start_scale = 100.clamp(settings.drs_min_percent, settings.drs_max_percent);
    if !auto_drs && settings.render_scale_percent != start_scale {
        frame_host
            .set_drs_control(None, Some(settings.render_scale_mille()))
            .map_err(|e| format!("initial render scale: {e}"))?;
    }

    // `serve` has no deadline; ~136 years keeps every deadline sum finite.
    let run_duration = duration.unwrap_or(Duration::from_secs(u64::from(u32::MAX)));
    let frame_cap = duration.map_or(u32::MAX, |duration| {
        u32::try_from(duration.as_secs().saturating_mul(u64::from(refresh_hz)))
            .unwrap_or(u32::MAX)
            .max(1)
    });
    let mut srv_cfg = SyntheticServerConfig::m7(control, realtime, run_duration, frame_cap);
    srv_cfg.source = VideoSourceProfile::PcvrAvcSbs;
    srv_cfg.min_avc_send_lead_ms = min_send_lead_ms;
    srv_cfg.receiver = ReceiverConfig::pcvr();
    // The headset menu changes settings through the same applier as stdin.
    let (mut settings_host, session_settings) = settings_link();
    #[cfg(target_os = "linux")]
    let audio_runtime = if settings.audio_enabled || settings.mic_enabled {
        match snail_audio::LinuxAudioRuntime::start(true) {
            Ok(rt) => {
                rt.set_audio_config(
                    settings.audio_enabled,
                    u32::from(settings.audio_volume_percent),
                    settings.mic_enabled,
                    u32::from(settings.mic_gain_percent),
                );
                println!(
                    "AUDIO virtual drivers ready: sink=\"{}\" ({}) source=\"{}\" ({}) auto_switch=true pcm16=48kHz/5ms",
                    snail_audio::SNAILXR_AUDIO_DESCRIPTION,
                    snail_audio::SNAILXR_AUDIO_SINK_NAME,
                    snail_audio::SNAILXR_MIC_DESCRIPTION,
                    snail_audio::SNAILXR_MIC_SOURCE_NAME,
                );
                Some(Arc::new(rt))
            }
            Err(err) => {
                eprintln!(
                    "warning: virtual audio drivers unavailable ({err}); continuing without audio"
                );
                None
            }
        }
    } else {
        println!("AUDIO virtual drivers disabled (--no-audio --no-mic)");
        None
    };
    let mut server = M7SyntheticServer::bind(srv_cfg)
        .map_err(|e| format_operator_error(&e))?
        .with_settings(session_settings);
    if let Some(link) = &desktop_link {
        server = server.with_desktop(Arc::clone(link));
    }
    #[cfg(target_os = "linux")]
    if let Some(ref audio) = audio_runtime {
        server = server.with_audio(Arc::clone(audio));
        if let Some(link) = &streamers_link {
            audio.set_tap(Some(Arc::new(link.clips().clone())));
        }
    }
    if let Some(link) = &streamers_link {
        server = server.with_streamers(link.clone());
    }
    // The OBS mirror thread listens only while the mirror setting is on.
    let _mirror_host =
        streamers_link
            .as_ref()
            .zip(options_mirror_socket)
            .and_then(|(link, path)| {
                snail_server::streamers::MirrorHost::start(link.clone(), path)
                    .map_err(|e| eprintln!("warning: OBS mirror unavailable: {e}"))
                    .ok()
            });
    let endpoints = server.endpoints();
    let beacon = match &beacon_options {
        Some(options) => {
            let mut config = BeaconConfig::lan(
                options.name.clone(),
                options.server_id,
                endpoints.control.port(),
                endpoints.realtime.port(),
            );
            config.bind.set_port(options.port);
            for target in &mut config.broadcast {
                target.set_port(options.port);
            }
            let service = BeaconService::start(config).map_err(|e| {
                format!(
                    "LAN beacon on UDP {}: {} (is another 'serve' running? see --discovery-port and --no-discovery)",
                    options.port,
                    format_bind_io_error(&e)
                )
            })?;
            server = server.with_session_indicator(service.busy_flag());
            Some(service)
        }
        None => None,
    };
    println!(
        "READY zero-copy PCVR server: control={} realtime={} pose_socket={} frame_socket={} render_node={} codec={} eye={}x{}@{}Hz bitrate_mbps={} abr={} min_send_lead_ms={} auto_drs={auto_drs} ({}..{}‰) resample={} (stdin: 'help' lists the commands)",
        endpoints.control,
        endpoints.realtime,
        pose_socket,
        frame_socket,
        render_node,
        codec_label(preferred_codec),
        eye_width,
        eye_height,
        refresh_hz,
        bitrate_bps / 1_000_000,
        settings.abr,
        min_send_lead_ms,
        settings.drs_min_mille(),
        settings.drs_max_mille(),
        settings.resample.as_str(),
    );
    if let Some(tuning) = server.socket_tuning() {
        let requested = snail_transport::SocketTuning::pcvr_server();
        println!(
            "PCVR UDP tuning: so_sndbuf={:?} so_rcvbuf={:?} tos_af41={}",
            tuning.send_buffer_bytes, tuning.receive_buffer_bytes, tuning.tos_applied
        );
        // Linux reports twice the granted size; less than requested means
        // net.core.wmem_max clamped it and keyframe bursts may still block.
        if tuning
            .send_buffer_bytes
            .zip(requested.send_buffer_bytes)
            .is_some_and(|(effective, wanted)| effective < wanted)
        {
            eprintln!(
                "warning: SO_SNDBUF clamped by the kernel; for loss-free keyframe bursts run: sudo sysctl -w net.core.wmem_max=8388608"
            );
        }
    }
    match (&beacon_options, &beacon) {
        (Some(options), Some(service)) => {
            println!(
                "ANNOUNCING name=\"{}\" id={} discovery=udp/{} (the headset finds this PC by itself)",
                options.name,
                format_server_id(&options.server_id),
                service.local_addr().port()
            );
            if let Some(ip) = lan_ipv4() {
                println!("The headset menu lists this PC (Manual IP: {ip})");
            }
        }
        _ => warn_if_unspecified_bind(endpoints.control, endpoints.realtime),
    }
    if let Some(socket) = &capture_socket {
        println!(
            "DESKTOP shown while no VR app runs (v0.7 headsets), captured by snail-capture on {}",
            socket.display()
        );
    }
    std::io::stdout().flush().map_err(|e| e.to_string())?;

    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<snail_server::control::ControlRequest>(8);
    let _control_guard = options_control_socket
        .as_ref()
        .and_then(|path| {
            match snail_server::control::spawn_control_socket(path.clone(), cmd_tx.clone()) {
                Ok(guard) => {
                    println!(
                        "CONTROL socket {} ('snail-server ctl <command>')",
                        path.display()
                    );
                    Some(guard)
                }
                Err(error) => {
                    eprintln!("warning: control socket {}: {error}", path.display());
                    None
                }
            }
        });
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines().map_while(Result::ok) {
            match parse_command(&line) {
                Ok(Some(command)) => {
                    // Blocks while the main loop catches up; ends with it.
                    if cmd_tx
                        .send(snail_server::control::ControlRequest::local(command))
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(None) => {}
                Err(error) => eprintln!("{error}"),
            }
        }
    });

    let srv_mailbox = mailbox.clone();
    let srv_controller = Arc::clone(&controller);
    let srv_latency = Some(frame_host.shared_latency());
    let srv_link_fb = Some(frame_host.shared_link_feedback());
    let server_handle = std::thread::spawn(move || {
        server
            .run_with_dynamic_pcvr_observed(
                &mut sink,
                srv_mailbox,
                srv_controller,
                srv_latency,
                srv_link_fb,
            )
            .map_err(|e| format_operator_error(&e))
    });

    let mut abr = AbrController::for_initial_bitrate(bitrate_bps, settings.abr);
    let save_path = config_path.clone().or_else(default_server_conf_path);
    if let Some(desktop) = &desktop_link {
        desktop.set_video_settings(snail_server::DesktopVideoSettings {
            target_height: snail_server::control::desktop_resolution_height(
                settings.desktop_resolution,
            ),
            bitrate_kbps: settings.desktop_bitrate_kbps,
        });
    }
    let mut applier = ControlApplier::new(settings);
    let abr_link_fb = frame_host.shared_link_feedback();
    let mut next_telemetry_log = Instant::now() + Duration::from_secs(2);
    #[cfg(target_os = "linux")]
    snail_audio::install_shutdown_signal_handlers();
    let mut signal_stop_issued = false;
    while !server_handle.is_finished() {
        #[cfg(target_os = "linux")]
        if !signal_stop_issued && snail_audio::shutdown_signaled() {
            signal_stop_issued = true;
            println!("SIGNAL received (SIGINT/SIGTERM); stopping server and restoring audio...");
            mailbox.stop();
        }
        while let Ok(request) = cmd_rx.try_recv() {
            let command = request.command.clone();
            let outcome: Result<String, String> = match command {
                ControlCommand::Set(changes) => {
                    let mut stream = ZeroCopyStream {
                        frame_host: &frame_host,
                        abr: &mut abr,
                        mailbox: &mailbox,
                        desktop: desktop_link.as_deref(),
                        #[cfg(target_os = "linux")]
                        audio: audio_runtime.as_deref(),
                        streamers: streamers_link.as_ref(),
                        controller_safeguards: &controller_safeguards,
                    };
                    let report = applier.apply(&changes, &mut stream);
                    let mut first_err: Option<String> = None;
                    for message in &report.messages {
                        if message.starts_with("SET") {
                            println!("{message}");
                        } else {
                            eprintln!("{message}");
                            if first_err.is_none() {
                                first_err = Some(message.clone());
                            }
                        }
                    }
                    match first_err {
                        Some(err) => Err(err),
                        None => Ok(String::new()),
                    }
                }
                ControlCommand::Settings => {
                    let table = applier.settings_table();
                    print!("{table}");
                    Ok(String::new())
                }
                ControlCommand::Save => match &save_path {
                    Some(path) => match save_server_conf(path, applier.settings()) {
                        Ok(()) if config_path.is_some() => {
                            println!("SAVED {}", path.display());
                            Ok(path.display().to_string())
                        }
                        Ok(()) => {
                            println!(
                                "SAVED {} (start with --config {} to use it)",
                                path.display(),
                                path.display()
                            );
                            Ok(path.display().to_string())
                        }
                        Err(error) => {
                            let msg = format!("save failed ({}): {error}", path.display());
                            eprintln!("{msg}");
                            Err(msg)
                        }
                    },
                    None => {
                        let msg = "HOME is not set; start with --config <path>".to_owned();
                        eprintln!("save: {msg}");
                        Err(msg)
                    }
                },
                ControlCommand::Help => {
                    println!("{COMMAND_HELP}");
                    Ok(String::new())
                }
                ControlCommand::ClipSave => match &streamers_link {
                    Some(link) => match link.clips().request_save(0) {
                        snail_protocol::ClipResult::Accepted => {
                            println!(
                                "CLIP saving the last {} s…",
                                link.settings().clip_window_s()
                            );
                            Ok(String::new())
                        }
                        snail_protocol::ClipResult::Disabled => {
                            let msg = "clips are off ('clips on' to start recording)".to_owned();
                            eprintln!("clip: {msg}");
                            Err(msg)
                        }
                        snail_protocol::ClipResult::Empty => {
                            let msg = "nothing recorded yet (no game frames)".to_owned();
                            eprintln!("clip: {msg}");
                            Err(msg)
                        }
                        snail_protocol::ClipResult::Busy => {
                            let msg = "two clips are already being written".to_owned();
                            eprintln!("clip: {msg}");
                            Err(msg)
                        }
                        other => {
                            let msg = format!("{other:?}");
                            eprintln!("clip: {msg}");
                            Err(msg)
                        }
                    },
                    None => {
                        let msg = "clips are unavailable in this server".to_owned();
                        eprintln!("clip: {msg}");
                        Err(msg)
                    }
                },
                ControlCommand::SswRecord(action) => match frame_host.ssw_record(action) {
                    Ok(line) => {
                        println!("{line}");
                        Ok(line)
                    }
                    Err(error) => {
                        eprintln!("ssw-record: {error}");
                        Err(error)
                    }
                },
                ControlCommand::Quit => {
                    println!("QUIT ending the session and stopping the server");
                    mailbox.stop();
                    Ok(String::new())
                }
                ControlCommand::Status => {
                    let rep = frame_host.report();
                    let active = controller.active_config();
                    println!(
                        "STREAM codec={} eye={}x{}@{}Hz bitrate={:.1}Mbps abr={} settings_rev={}",
                        codec_label(active.codec),
                        active.eye_width,
                        active.eye_height,
                        active.fps_num(),
                        f64::from(active.bitrate_bps) / 1_000_000.0,
                        abr.is_enabled(),
                        applier.revision(),
                    );
                    println!("STAGES {}", rep.e2e_latency.format_stage_summary());
                    println!("STATUS {rep:#?}");
                    println!("{}", ssw_status_line(&mailbox, &rep.ssw));
                    Ok(String::new())
                }
            };
            request.respond(outcome);
        }
        // Headset requests, and a fresh snapshot after any change above.
        let mut stream = ZeroCopyStream {
            frame_host: &frame_host,
            abr: &mut abr,
            mailbox: &mailbox,
            desktop: desktop_link.as_deref(),
            #[cfg(target_os = "linux")]
            audio: audio_runtime.as_deref(),
            streamers: streamers_link.as_ref(),
            controller_safeguards: &controller_safeguards,
        };
        for message in settings_host.serve(&mut applier, &mut stream) {
            if message.contains("REJECTED") || message.contains("failed") {
                eprintln!("{message}");
            } else {
                println!("{message}");
            }
        }
        let latest_fb = abr_link_fb.try_lock().ok().and_then(|g| *g);
        if let Some(fb) = latest_fb {
            match abr.observe(fb, Instant::now()) {
                AbrDecision::Hold => {}
                AbrDecision::StepDown {
                    from_bps,
                    to_bps,
                    window_loss_ppm,
                    dropped_delta,
                } => match frame_host.set_bitrate_bps(to_bps) {
                    Ok(applied) => println!(
                        "ABR step-down: {:.1}Mbps -> {:.1}Mbps (window_loss={}ppm drop_delta={})",
                        f64::from(from_bps) / 1_000_000.0,
                        f64::from(applied) / 1_000_000.0,
                        window_loss_ppm,
                        dropped_delta,
                    ),
                    Err(err) => eprintln!("ABR step-down failed: {err}"),
                },
                AbrDecision::StepUp {
                    from_bps,
                    to_bps,
                    window_loss_ppm,
                } => match frame_host.set_bitrate_bps(to_bps) {
                    Ok(applied) => println!(
                        "ABR step-up: {:.1}Mbps -> {:.1}Mbps (window_loss={}ppm)",
                        f64::from(from_bps) / 1_000_000.0,
                        f64::from(applied) / 1_000_000.0,
                        window_loss_ppm,
                    ),
                    Err(err) => eprintln!("ABR step-up failed: {err}"),
                },
            }
        }
        if Instant::now() >= next_telemetry_log {
            next_telemetry_log = Instant::now() + Duration::from_secs(2);
            let rep = frame_host.report();
            let active = controller.active_config();
            if rep.encoded_frames > 0 || rep.link_feedback.is_some() {
                let fb_str = rep.link_feedback.map_or_else(
                    || "link=None".to_owned(),
                    |fb| {
                        format!(
                            "link=(rx={}/{} loss={}ppm drop={} gap={})",
                            fb.received_packets,
                            fb.expected_packets,
                            fb.packet_shortfall_ppm(),
                            fb.dropped_frames,
                            fb.maximum_sequence_gap
                        )
                    },
                );
                println!(
                    "TELEM codec={} bps={:.1}M enc={} pub={} late_drop={} stale={} pose_fb={} {} {}",
                    codec_label(active.codec),
                    f64::from(active.bitrate_bps) / 1_000_000.0,
                    rep.encoded_frames,
                    rep.published_frames,
                    rep.dropped_admission_late,
                    rep.stale_eye_pairs_dropped,
                    rep.pose_history_fallbacks,
                    fb_str,
                    rep.e2e_latency.format_stage_summary()
                );
                if mailbox.ssw_active() {
                    println!("{}", ssw_status_line(&mailbox, &rep.ssw));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let server_report = server_handle
        .join()
        .map_err(|_| "server thread panicked".to_string())??;
    #[cfg(target_os = "linux")]
    if let Some(audio) = &audio_runtime {
        audio.set_tap(None);
    }
    if let Some(link) = &streamers_link {
        // Let clips being written finish.
        link.clips().shutdown();
    }
    let host_report = frame_host.shutdown().map_err(|e| e.to_string())?;
    let pose_report = pose_service.shutdown().map_err(|e| e.to_string())?;
    if let Some(beacon) = beacon {
        println!("SnailXR LAN beacon report: {:?}", beacon.shutdown());
    }
    println!("SnailXR zero-copy PCVR report: server={server_report:#?} frame_host={host_report:#?} pose_ipc={pose_report:?}");
    println!(
        "SnailXR PCVR stages (p50/p95/max): {}",
        host_report.e2e_latency.format_stage_summary()
    );
    println!(
        "SnailXR PCVR capture_encode latency: {:?} drs={:?} sampling={:?}",
        host_report.e2e_latency.capture_encode, host_report.drs, host_report.sampling
    );
    Ok(())
}

fn run_audio_check(
    arguments: &mut impl Iterator<Item = String>,
    executable: &str,
) -> Result<(), String> {
    if arguments.next().is_some() {
        return Err(usage(executable));
    }
    #[cfg(target_os = "linux")]
    {
        let report = snail_audio::LinuxAudioRuntime::run_self_check()?;
        println!(
            "SnailXR audio-check OK:\n  sink:   {} ({})\n  source: {} ({})\n  audio loopback (440 Hz): peak={:.2} dBFS rms={:.2} dBFS\n  mic   loopback (440 Hz): peak={:.2} dBFS rms={:.2} dBFS\n  restored default sink:   {:?}\n  restored default source: {:?}",
            snail_audio::SNAILXR_AUDIO_DESCRIPTION,
            report.audio_sink,
            snail_audio::SNAILXR_MIC_DESCRIPTION,
            report.mic_source,
            report.audio_loopback_peak_dbfs,
            report.audio_loopback_rms_dbfs,
            report.mic_loopback_peak_dbfs,
            report.mic_loopback_rms_dbfs,
            report.restored_default_sink,
            report.restored_default_source,
        );
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("audio-check is only supported on Linux".to_string())
    }
}

fn run_sampling_tool(
    arguments: &mut impl Iterator<Item = String>,
    executable: &str,
) -> Result<(), String> {
    let base_width = arguments
        .next()
        .map_or(Ok(1_280_u32), |v| v.parse::<u32>())
        .map_err(|e| format!("invalid width: {e}"))?;
    let base_height = arguments
        .next()
        .map_or(Ok(720_u32), |v| v.parse::<u32>())
        .map_err(|e| format!("invalid height: {e}"))?;
    let scale_mille = arguments
        .next()
        .map_or(Ok(700_u16), |v| v.parse::<u16>())
        .map_err(|e| format!("invalid scale-mille: {e}"))?;
    let quality = arguments
        .next()
        .map_or(Ok(ResampleQuality::Lanczos2Cas), |q| {
            parse_resample_quality(&q, executable)
        })?;
    let frames = arguments
        .next()
        .map_or(Ok(10_u32), |v| v.parse::<u32>())
        .map_err(|e| format!("invalid frame count: {e}"))?;
    if frames == 0 || arguments.next().is_some() {
        return Err(usage(executable));
    }

    let scale = RenderScaleMille::new(scale_mille).map_err(|e| e.to_string())?;
    let rec = SamplingRecommendation::from_scale(scale);
    let (src_w, src_h) = scale.apply_to_dimensions(base_width, base_height, 8);

    let src_cfg = I420Geometry::new(src_w, src_h)
        .map_err(|e| format!("invalid source sampling geometry: {e}"))?;
    let dst_cfg = I420Geometry::new(base_width, base_height)
        .map_err(|e| format!("invalid destination sampling geometry: {e}"))?;

    let mut yuv = vec![128_u8; src_cfg.i420_bytes()];
    for row in 0..src_h as usize {
        for col in 0..src_w as usize {
            let checker = ((row / 12) ^ (col / 12)) & 1;
            yuv[row * src_w as usize + col] = if checker == 0 { 42 } else { 210 };
        }
    }
    let src_frame =
        I420Frame::new(src_w, src_h, yuv, None).map_err(|e| format!("invalid test frame: {e}"))?;

    let mut baseline_resampler = I420Resampler::new();
    let baseline = baseline_resampler
        .resample_and_sharpen(&src_frame, dst_cfg, ResampleQuality::Bilinear, 0)
        .map_err(|e| format!("baseline resample failed: {e}"))?;

    let mut resampler = I420Resampler::new();
    let started = Instant::now();
    let mut last_out = None;
    for _ in 0..frames {
        last_out = Some(
            resampler
                .resample_and_sharpen(&src_frame, dst_cfg, quality, rec.sharpness_mille)
                .map_err(|e| format!("sampling failed: {e}"))?,
        );
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let per_frame_ms = elapsed_ms / f64::from(frames);
    let out_frame = last_out.expect("frames > 0 produces output");

    println!(
        "SnailXR sampling-tool: base={}x{} scale={}‰ src={}x{} filter={} quality={} sharpness={}‰ mip_lod_bias={}mLoD",
        base_width,
        base_height,
        scale.get(),
        src_w,
        src_h,
        rec.filter.as_str(),
        quality.as_str(),
        rec.sharpness_mille,
        rec.mip_lod_bias_mille,
    );
    println!(
        "  edge_contrast: bilinear={}  {}+CAS={}  avg_cpu_ms={:.2} ms/frame ({} frames)",
        luma_edge_contrast_score(&baseline),
        quality.as_str(),
        luma_edge_contrast_score(&out_frame),
        per_frame_ms,
        frames,
    );

    let drs_cfg = AutoDrsConfig::for_refresh_rate_millihz(90_000).map_err(|e| e.to_string())?;
    let mut ctrl = AutoDrsController::new(drs_cfg).map_err(|e| e.to_string())?;
    let win = ctrl.config().window_frames;
    println!("  auto-drs-90hz preview (window={win} frames):");
    for (label, work_ns, windows) in [
        ("overload", 10_200_000_u64, 2_usize),
        ("cooldown", 10_200_000_u64, 3_usize),
        ("recovery", 5_000_000_u64, 4_usize),
    ] {
        for _ in 0..windows {
            let mut ev = None;
            for _ in 0..win {
                ev = ctrl.observe(DrsBudgetSample::new(work_ns, false));
            }
            if let Some(e) = ev {
                println!("    [{label:<8}] {e}");
            }
        }
    }
    Ok(())
}

fn u32_setting(key: SettingKey, value: u32) -> SettingChange {
    SettingChange::new(key, SettingValue::U32(value))
}

fn warn_if_unspecified_bind(control: SocketAddr, realtime: SocketAddr) {
    if control.ip().is_unspecified() || realtime.ip().is_unspecified() {
        eprintln!(
            "note: bound on 0.0.0.0 (or ::). Put the PC's reachable Wi-Fi IPv4:ports in \
Quest snailxr_m6_endpoints.conf — do not copy 0.0.0.0 as the Quest destination."
        );
    }
}

fn bind_address_hint() -> &'static str {
    "hint: use host:port such as 0.0.0.0:39451 (listen) or 192.168.1.10:39451; \
Quest conf must use the PC's Wi-Fi IP, not 0.0.0.0"
}

fn usage(executable: &str) -> String {
    format!(
        "usage:\n  {executable} help\n  {executable} serve [--name NAME] [--bind IP] [--control-port N] [--realtime-port N] [--discovery-port N] [--no-discovery] [--render-node PATH] [--ipc-dir DIR] [--capture-socket PATH] [--no-desktop] [--config server.conf] [--codec auto|hevc|avc] [--abr|--no-abr] [--auto-drs|--no-auto-drs] [--audio|--no-audio] [--audio-volume PCT] [--mic|--no-mic] [--mic-gain PCT] [--resample lanczos|bilinear-cas|bilinear|sgsr] [--bitrate-mbps N] [--min-send-lead-ms MS] [--min-scale PCT] [--max-scale PCT] [--ssw off|auto|locked-half|adaptive] [--ssw-budget-kbps N] [--ssw-record DIR [--ssw-record-seconds N] [--ssw-record-delay S]]\n  {executable} ctl <command>   (a stdin command to a running serve, e.g. ctl clip save)\n  {executable} audio-check\n  {executable} pcvr-zero-copy <control-bind> <realtime-bind> <private-dir/pose.sock> <private-dir/frame.sock> [VAAPI-render-node] [eye-width] [eye-height] [refresh-hz] [duration-seconds] [--codec auto|hevc|avc] [--abr|--no-abr] [--auto-drs|--no-auto-drs] [--audio|--no-audio] [--audio-volume PCT] [--mic|--no-mic] [--mic-gain PCT] [--resample lanczos|bilinear-cas|bilinear|sgsr] [--bitrate-mbps N] [--min-send-lead-ms MS] [--min-scale PCT] [--max-scale PCT] [--config server.conf] [--ssw off|auto|locked-half|adaptive] [--ssw-budget-kbps N] [--ssw-record DIR [--ssw-record-seconds N] [--ssw-record-delay S]]\n  {executable} sampling-tool [width] [height] [scale-mille] [lanczos|bilinear-cas|bilinear] [frames]\n  {executable} m9-calibration-ipc <control-bind> <realtime-bind> <private-dir/socket> <source-space-id> [duration-seconds]\n  {executable} pcvr-pose-fixture <private-dir/socket> [duration-seconds:1..600] [interval-ms:1..1000] [source-space-id]\n  {executable} m9-ipc-tracking <control-bind> <realtime-bind> <private-dir/socket> <source-space-id> <generation> <spatial-revision> [duration-seconds]\n  {executable} m6-tracking <control-bind> <realtime-bind> [duration-seconds]\n  {executable} m9-mock-tracking <control-bind> <realtime-bind> [duration-seconds]\n  {executable} m9-calibration-observe <control-bind> <realtime-bind> [duration-seconds]\n  {executable} m7-synthetic <control-bind> <realtime-bind> [frame-count] [duration-seconds] [none|qualification|recovery-retry]\n  {executable} m8-avc-fixture <control-bind> <realtime-bind> [frame-count:1..18000] [duration-seconds] [none|avc-qualification|avc-late-frame] [min-lead-ms:8..16]\n  {executable} m8-avc-dependent <control-bind> <realtime-bind> [frame-count:1..18000] [duration-seconds] [none|avc-qualification|avc-deferred-recovery|avc-whole-frame-loss|avc-recovery-churn|avc-recovery-retry|avc-late-frame] [min-lead-ms:8..16]"
    )
}
