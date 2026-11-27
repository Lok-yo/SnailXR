//! Typed operator commands and the stdin text grammar.
//!
//! Every way of changing the stream (stdin today, the Quest menu over the
//! control channel in v0.7) becomes a [`ControlCommand`] and goes through the
//! same applier, so the rules and messages are identical.

use std::path::PathBuf;

use crate::frame_host::SswRecordAction;
use crate::ssw_record::{SswRecordRequest, DEFAULT_SSW_RECORD_SECONDS};

use super::settings::{
    parse_mbps, parse_resample, resample_name, CodecPreference, ServerSettings, SettingChange,
    SettingKey, SettingValue, SswEstimator, RESAMPLE_OPTIONS,
};
use crate::ssw_send::SswMode;

/// One operator request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlCommand {
    /// Apply these changes together: at most one stream restart, and the
    /// Auto-DRS bounds are checked after the whole batch.
    Set(Vec<SettingChange>),
    /// Print the stream state and telemetry.
    Status,
    /// Print every setting with its range.
    Settings,
    /// Write the current settings to `server.conf`.
    Save,
    /// Print the command list.
    Help,
    /// End the session cleanly and stop the server.
    Quit,
    /// Start, stop or report the SSW frame recorder.
    SswRecord(SswRecordAction),
    /// Write the clip replay buffer to a file (RFC-0010).
    ClipSave,
}

/// Stdin command reference, printed by `help`.
pub const COMMAND_HELP: &str = "\
commands:
  r <w> <h> [hz] [bps]      resize the stream per eye (new StreamStart + IDR)
  bitrate <mbps>            target bitrate, 1..100 (ABR steps down from it)
  abr on|off                adaptive bitrate
  scale <pct>               manual render scale inside the DRS bounds (turns Auto-DRS off)
  drs on|off                automatic render scale
  drs <min%> <max%>         Auto-DRS bounds, 50..150
  resample lanczos|bilinear-cas|bilinear|sgsr
  codec auto|avc|hevc       used the next time the server starts
  set <name> <value>        any setting by its server.conf name
  settings                  list settings, ranges and how they apply
  save                      write the settings to server.conf
  status                    stream state and telemetry
  ssw off|auto|locked-half|adaptive   synchronous spacewarp mode (fields need an SSW_V1 headset)
  audio on|off|<0..150>     PC -> headset audio streaming or volume percent (snailXR (Audio))
  mic on|off|<0..200>       headset -> PC microphone uplink or gain percent (snailXR (Microphone))
  ssw-record <dir> [s] [delay]  record s seconds (default 10) of the stream for ssw-lab,
                            starting delay seconds after the next game frame
  ssw-record [stop]         recording progress, or end it early
  clips on|off              clip replay buffer (off by default; RAM only)
  clip save                 write the last clip to ~/Videos/SnailXR
  clip <seconds>            clip length: 10 15 20 30 45 60 90 120 180 240 300 (30 recommended)
  mirror on|off             OBS mirror socket (off by default)
  help                      this list
  quit                      end the session cleanly and stop the server";

/// stdin is not a shell: `~/x` would otherwise create a directory named `~`.
fn expand_home(path: &str, home: Option<std::ffi::OsString>) -> PathBuf {
    match (path.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

/// Parses one stdin line. `Ok(None)` for a blank line.
pub fn parse_command(line: &str) -> Result<Option<ControlCommand>, String> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let Some((&verb, args)) = words.split_first() else {
        return Ok(None);
    };
    let set = |changes: Vec<SettingChange>| Ok(Some(ControlCommand::Set(changes)));
    let one = |key: SettingKey, text: Option<&&str>| -> Result<Option<ControlCommand>, String> {
        let text = text.ok_or_else(|| format!("{verb}: missing value"))?;
        let value = parse_value(key, text).ok_or_else(|| invalid(key, text))?;
        set(vec![SettingChange::new(key, value)])
    };
    match (verb, args) {
        ("r", [width, height, rest @ ..]) if rest.len() <= 2 => {
            let mut changes = vec![
                u32_change(SettingKey::EyeWidth, width)?,
                u32_change(SettingKey::EyeHeight, height)?,
            ];
            if let Some(hz) = rest.first() {
                changes.push(u32_change(SettingKey::RefreshHz, hz)?);
            }
            if let Some(bps) = rest.get(1) {
                let bps: u32 = bps
                    .parse()
                    .map_err(|_| format!("r: invalid bitrate '{bps}' (bits per second)"))?;
                changes.push(SettingChange::new(
                    SettingKey::BitrateKbps,
                    SettingValue::U32(bps / 1_000),
                ));
            }
            set(changes)
        }
        ("r", _) => Err("usage: r <w> <h> [hz] [bps]".to_owned()),
        ("bitrate", [_]) => one(SettingKey::BitrateKbps, args.first()),
        ("abr", [_]) => one(SettingKey::Abr, args.first()),
        ("scale", [_]) => one(SettingKey::RenderScalePercent, args.first()),
        ("drs", [_]) => one(SettingKey::AutoDrs, args.first()),
        ("drs", [min, max]) => set(vec![
            u32_change(SettingKey::DrsMinPercent, min)?,
            u32_change(SettingKey::DrsMaxPercent, max)?,
        ]),
        ("resample", [_]) => one(SettingKey::Resample, args.first()),
        ("codec", [_]) => one(SettingKey::Codec, args.first()),
        ("ssw", [_]) => one(SettingKey::SswMode, args.first()),
        ("audio", [arg]) => match arg.to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" => set(vec![SettingChange::new(
                SettingKey::AudioEnabled,
                SettingValue::Bool(true),
            )]),
            "off" | "false" | "no" => set(vec![SettingChange::new(
                SettingKey::AudioEnabled,
                SettingValue::Bool(false),
            )]),
            _ => one(SettingKey::AudioVolumePercent, Some(arg)),
        },
        ("mic", [arg]) => match arg.to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" => set(vec![SettingChange::new(
                SettingKey::MicEnabled,
                SettingValue::Bool(true),
            )]),
            "off" | "false" | "no" => set(vec![SettingChange::new(
                SettingKey::MicEnabled,
                SettingValue::Bool(false),
            )]),
            _ => one(SettingKey::MicGainPercent, Some(arg)),
        },
        ("set", [name, value]) => {
            let key = SettingKey::from_name(name)
                .ok_or_else(|| format!("set: unknown setting '{name}' (see 'settings')"))?;
            one(key, Some(value))
        }
        ("clips", [_]) => one(SettingKey::ClipsEnabled, args.first()),
        ("clip", ["save"]) => Ok(Some(ControlCommand::ClipSave)),
        ("clip", [_]) => one(SettingKey::ClipSeconds, args.first()),
        ("mirror", [_]) => one(SettingKey::MirrorEnabled, args.first()),
        ("settings", []) => Ok(Some(ControlCommand::Settings)),
        ("status", []) => Ok(Some(ControlCommand::Status)),
        ("save", []) => Ok(Some(ControlCommand::Save)),
        ("help" | "?", []) => Ok(Some(ControlCommand::Help)),
        ("quit" | "exit", []) => Ok(Some(ControlCommand::Quit)),
        ("ssw-record", []) => Ok(Some(ControlCommand::SswRecord(SswRecordAction::Status))),
        ("ssw-record", ["stop"]) => Ok(Some(ControlCommand::SswRecord(SswRecordAction::Stop))),
        ("ssw-record", [dir, rest @ ..]) if rest.len() <= 2 => {
            let number = |text: Option<&&str>, default: u32, what: &str| {
                text.map_or(Ok(default), |t| {
                    t.parse::<u32>()
                        .map_err(|_| format!("ssw-record: invalid {what} '{t}'"))
                })
            };
            let request = SswRecordRequest {
                dir: expand_home(dir, std::env::var_os("HOME")),
                seconds: number(rest.first(), DEFAULT_SSW_RECORD_SECONDS, "seconds")?,
                delay_seconds: number(rest.get(1), 0, "delay")?,
            };
            request.validate()?;
            Ok(Some(ControlCommand::SswRecord(SswRecordAction::Start(
                request,
            ))))
        }
        (
            "bitrate" | "abr" | "scale" | "drs" | "resample" | "codec" | "ssw" | "audio" | "mic"
            | "set" | "settings" | "status" | "save" | "help" | "quit" | "exit" | "ssw-record"
            | "clips" | "clip" | "mirror",
            _,
        ) => Err(format!("{verb}: wrong number of arguments (see 'help')")),
        _ => Err(format!("unknown command '{verb}' (see 'help')")),
    }
}

fn u32_change(key: SettingKey, text: &str) -> Result<SettingChange, String> {
    parse_value(key, text)
        .map(|value| SettingChange::new(key, value))
        .ok_or_else(|| invalid(key, text))
}

fn invalid(key: SettingKey, text: &str) -> String {
    let expected = match key {
        SettingKey::BitrateKbps => "Mbps, e.g. 50 or 37.5".to_owned(),
        SettingKey::Abr
        | SettingKey::AutoDrs
        | SettingKey::AudioEnabled
        | SettingKey::MicEnabled
        | SettingKey::ClipsEnabled
        | SettingKey::ClipMic
        | SettingKey::MirrorEnabled
        | SettingKey::ControllerSafeguards => "on or off".to_owned(),
        SettingKey::ClipSeconds => super::settings::CLIP_SECONDS_NAMES.join(", "),
        SettingKey::ClipQuality => super::settings::CLIP_QUALITY_OPTIONS.join(", "),
        SettingKey::SpectatorResolution => super::settings::SPECTATOR_RESOLUTION_OPTIONS.join(", "),
        SettingKey::SpectatorView => super::settings::SPECTATOR_VIEW_OPTIONS.join(", "),
        SettingKey::ClipCodec => super::settings::CLIP_CODEC_OPTIONS.join(", "),
        SettingKey::Codec => CodecPreference::OPTIONS.join(", "),
        SettingKey::Resample => RESAMPLE_OPTIONS.join(", "),
        _ => "a whole number".to_owned(),
    };
    format!(
        "{}: invalid value '{text}' (expected {expected})",
        key.name()
    )
}

/// Parses the text form of a value of `key`, as written in `server.conf` and
/// on stdin. Range checks happen later, in the applier.
pub fn parse_value(key: SettingKey, text: &str) -> Option<SettingValue> {
    match key {
        SettingKey::BitrateKbps | SettingKey::DesktopBitrateKbps => {
            parse_mbps(text).map(SettingValue::U32)
        }
        SettingKey::DesktopResolution => super::settings::DESKTOP_RESOLUTION_OPTIONS
            .iter()
            .position(|name| *name == text)
            .and_then(|index| u8::try_from(index).ok())
            .map(SettingValue::Choice),
        SettingKey::RenderScalePercent
        | SettingKey::DrsMinPercent
        | SettingKey::DrsMaxPercent
        | SettingKey::AudioVolumePercent
        | SettingKey::MicGainPercent => {
            let digits = text.strip_suffix('%').unwrap_or(text);
            digits.parse().ok().map(SettingValue::U32)
        }
        SettingKey::EyeWidth | SettingKey::EyeHeight | SettingKey::RefreshHz => {
            text.parse().ok().map(SettingValue::U32)
        }
        SettingKey::ClipSeconds => choice(
            super::settings::CLIP_SECONDS_NAMES,
            text.strip_suffix('s').unwrap_or(text).trim(),
        ),
        SettingKey::ClipQuality => choice(super::settings::CLIP_QUALITY_OPTIONS, text),
        SettingKey::SpectatorResolution => {
            choice(super::settings::SPECTATOR_RESOLUTION_OPTIONS, text)
        }
        SettingKey::SpectatorView => choice(super::settings::SPECTATOR_VIEW_OPTIONS, text),
        SettingKey::ClipCodec => match text {
            "avc" => choice(super::settings::CLIP_CODEC_OPTIONS, "h264"),
            "h265" => choice(super::settings::CLIP_CODEC_OPTIONS, "hevc"),
            _ => choice(super::settings::CLIP_CODEC_OPTIONS, text),
        },
        SettingKey::Abr
        | SettingKey::AutoDrs
        | SettingKey::AudioEnabled
        | SettingKey::MicEnabled
        | SettingKey::ClipsEnabled
        | SettingKey::ClipMic
        | SettingKey::MirrorEnabled
        | SettingKey::ControllerSafeguards => match text {
            "on" | "true" | "yes" | "1" => Some(SettingValue::Bool(true)),
            "off" | "false" | "no" | "0" => Some(SettingValue::Bool(false)),
            _ => None,
        },
        SettingKey::Codec => {
            let codec = CodecPreference::parse(text)?;
            let index = CodecPreference::OPTIONS
                .iter()
                .position(|name| *name == codec.name())?;
            u8::try_from(index).ok().map(SettingValue::Choice)
        }
        SettingKey::Resample => {
            let name = resample_name(parse_resample(text)?);
            let index = RESAMPLE_OPTIONS.iter().position(|option| *option == name)?;
            u8::try_from(index).ok().map(SettingValue::Choice)
        }
        SettingKey::SswMode => SswMode::parse(text).map(|mode| SettingValue::Choice(mode.index())),
        SettingKey::SswMotionBudgetKbps => text
            .strip_suffix("kbps")
            .unwrap_or(text)
            .trim()
            .parse()
            .ok()
            .map(SettingValue::U32),
        SettingKey::SswEstimator => SswEstimator::OPTIONS
            .iter()
            .position(|name| *name == text)
            .and_then(|index| u8::try_from(index).ok())
            .map(SettingValue::Choice),
    }
}

fn choice(options: &[&str], text: &str) -> Option<SettingValue> {
    options
        .iter()
        .position(|name| *name == text)
        .and_then(|index| u8::try_from(index).ok())
        .map(SettingValue::Choice)
}

/// Text form of the current value of `key`, readable by [`parse_value`].
pub fn format_value(settings: &ServerSettings, key: SettingKey) -> String {
    match key {
        SettingKey::BitrateKbps => super::settings::format_mbps(settings.bitrate_kbps),
        SettingKey::RenderScalePercent => settings.render_scale_percent.to_string(),
        SettingKey::EyeWidth => settings.eye_width.to_string(),
        SettingKey::EyeHeight => settings.eye_height.to_string(),
        SettingKey::RefreshHz => settings.refresh_hz.to_string(),
        SettingKey::Codec => settings.codec.name().to_owned(),
        SettingKey::Abr => super::settings::on_off(settings.abr).to_owned(),
        SettingKey::AutoDrs => super::settings::on_off(settings.auto_drs).to_owned(),
        SettingKey::DrsMinPercent => settings.drs_min_percent.to_string(),
        SettingKey::DrsMaxPercent => settings.drs_max_percent.to_string(),
        SettingKey::Resample => resample_name(settings.resample).to_owned(),
        SettingKey::SswMode => settings.ssw_mode.name().to_owned(),
        SettingKey::SswMotionBudgetKbps => settings.ssw_budget_kbps.to_string(),
        SettingKey::SswEstimator => settings.ssw_estimator.name().to_owned(),
        SettingKey::AudioEnabled => super::settings::on_off(settings.audio_enabled).to_owned(),
        SettingKey::AudioVolumePercent => settings.audio_volume_percent.to_string(),
        SettingKey::MicEnabled => super::settings::on_off(settings.mic_enabled).to_owned(),
        SettingKey::MicGainPercent => settings.mic_gain_percent.to_string(),
        SettingKey::DesktopResolution => settings.display(SettingKey::DesktopResolution),
        SettingKey::DesktopBitrateKbps => {
            super::settings::format_mbps(settings.desktop_bitrate_kbps)
        }
        SettingKey::ClipSeconds => settings.streamers.clip_window_s().to_string(),
        SettingKey::ClipsEnabled
        | SettingKey::ClipQuality
        | SettingKey::ClipMic
        | SettingKey::MirrorEnabled
        | SettingKey::SpectatorResolution
        | SettingKey::SpectatorView
        | SettingKey::ClipCodec
        | SettingKey::ControllerSafeguards => settings.display(key),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssw_mode_command_and_values() {
        assert_eq!(
            parse_command("ssw auto"),
            Ok(set(&[(SettingKey::SswMode, SettingValue::Choice(1))]))
        );
        assert_eq!(
            parse_command("set ssw_budget_kbps 3000"),
            Ok(set(&[(
                SettingKey::SswMotionBudgetKbps,
                SettingValue::U32(3_000)
            )]))
        );
        assert!(parse_command("ssw sometimes").is_err());
        let settings = ServerSettings::default();
        for key in [
            SettingKey::SswMode,
            SettingKey::SswMotionBudgetKbps,
            SettingKey::SswEstimator,
        ] {
            let text = format_value(&settings, key);
            assert_eq!(parse_value(key, &text), Some(settings.value(key)), "{text}");
        }
    }

    #[test]
    fn ssw_record_commands() {
        let start = |dir: &str, seconds, delay_seconds| {
            Ok(Some(ControlCommand::SswRecord(SswRecordAction::Start(
                SswRecordRequest {
                    dir: PathBuf::from(dir),
                    seconds,
                    delay_seconds,
                },
            ))))
        };
        assert_eq!(
            parse_command("ssw-record /tmp/vrc"),
            start("/tmp/vrc", 10, 0)
        );
        assert_eq!(parse_command("ssw-record rec 20 30"), start("rec", 20, 30));
        assert_eq!(
            parse_command("ssw-record"),
            Ok(Some(ControlCommand::SswRecord(SswRecordAction::Status)))
        );
        assert_eq!(
            parse_command("ssw-record stop"),
            Ok(Some(ControlCommand::SswRecord(SswRecordAction::Stop)))
        );
        assert!(parse_command("ssw-record rec 0").is_err());
        assert!(parse_command("ssw-record rec 61").is_err());
        assert!(parse_command("ssw-record rec ten").is_err());
        assert!(parse_command("ssw-record a 1 2 3").is_err());
        assert_eq!(
            expand_home("~/ssw/a", Some("/home/u".into())),
            PathBuf::from("/home/u/ssw/a")
        );
        assert_eq!(expand_home("~/a", None), PathBuf::from("~/a"));
        assert_eq!(
            expand_home("rel/a", Some("/h".into())),
            PathBuf::from("rel/a")
        );
    }

    fn set(changes: &[(SettingKey, SettingValue)]) -> Option<ControlCommand> {
        Some(ControlCommand::Set(
            changes
                .iter()
                .map(|&(key, value)| SettingChange::new(key, value))
                .collect(),
        ))
    }

    #[test]
    fn legacy_commands_keep_their_meaning() {
        use SettingKey::*;
        use SettingValue::*;
        assert_eq!(
            parse_command("r 1600 1792"),
            Ok(set(&[(EyeWidth, U32(1_600)), (EyeHeight, U32(1_792))]))
        );
        assert_eq!(
            parse_command("r 1600 1792 72 60000000"),
            Ok(set(&[
                (EyeWidth, U32(1_600)),
                (EyeHeight, U32(1_792)),
                (RefreshHz, U32(72)),
                (BitrateKbps, U32(60_000)),
            ]))
        );
        assert_eq!(
            parse_command("scale 85"),
            Ok(set(&[(RenderScalePercent, U32(85))]))
        );
        assert_eq!(parse_command("drs off"), Ok(set(&[(AutoDrs, Bool(false))])));
        assert_eq!(parse_command("abr on"), Ok(set(&[(Abr, Bool(true))])));
        assert_eq!(
            parse_command("bitrate 45"),
            Ok(set(&[(BitrateKbps, U32(45_000))]))
        );
        assert_eq!(parse_command("status"), Ok(Some(ControlCommand::Status)));
    }

    #[test]
    fn new_commands() {
        use SettingKey::*;
        use SettingValue::*;
        assert_eq!(
            parse_command("drs 60 110"),
            Ok(set(&[(DrsMinPercent, U32(60)), (DrsMaxPercent, U32(110))]))
        );
        assert_eq!(
            parse_command("resample bilinear-cas"),
            Ok(set(&[(Resample, Choice(1))]))
        );
        assert_eq!(
            parse_command("resample sgsr"),
            Ok(set(&[(Resample, Choice(3))]))
        );
        assert_eq!(parse_command("codec h265"), Ok(set(&[(Codec, Choice(2))])));
        assert_eq!(
            parse_command("set bitrate_mbps 37.5"),
            Ok(set(&[(BitrateKbps, U32(37_500))]))
        );
        assert_eq!(parse_command("  "), Ok(None));
        assert_eq!(parse_command("save"), Ok(Some(ControlCommand::Save)));
        assert_eq!(
            parse_command("settings"),
            Ok(Some(ControlCommand::Settings))
        );
        assert_eq!(parse_command("quit"), Ok(Some(ControlCommand::Quit)));
        assert_eq!(parse_command("exit"), Ok(Some(ControlCommand::Quit)));
    }

    #[test]
    fn mistakes_are_explained_instead_of_ignored() {
        let error = |line: &str| parse_command(line).unwrap_err();
        assert!(error("bitrate fast").contains("expected Mbps"));
        assert!(error("drs maybe").contains("on or off"));
        assert!(error("r 1600").starts_with("usage: r"));
        assert!(error("scale").contains("wrong number"));
        assert!(error("set fec off").contains("unknown setting"));
        assert!(error("explode").contains("unknown command"));
        assert!(error("quit now").contains("wrong number"));
    }

    #[test]
    fn every_value_round_trips_through_text() {
        for resample in [
            snail_gpu::ResampleQuality::BilinearCas,
            snail_gpu::ResampleQuality::Sgsr,
        ] {
            let settings = ServerSettings {
                bitrate_kbps: 37_500,
                auto_drs: false,
                codec: CodecPreference::Hevc,
                resample,
                ..ServerSettings::default()
            };
            for key in SettingKey::ALL {
                let text = format_value(&settings, key);
                assert_eq!(
                    parse_value(key, &text),
                    Some(settings.value(key)),
                    "{key:?}"
                );
            }
        }
    }
}
