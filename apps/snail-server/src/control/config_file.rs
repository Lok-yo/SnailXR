//! `server.conf`: the server settings as `key=value` lines.
//!
//! - `version=` says which format wrote the file. A newer version is read
//!   anyway: keys this server does not know are ignored, and kept verbatim
//!   when saving, so an older and a newer server can share one file.
//! - A bad value is reported and skipped; it never stops the server.
//! - `#` starts a comment line.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::command::{format_value, parse_value};
use super::settings::{
    default_bitrate_kbps_for_eye, ServerSettings, SettingChange, SettingKey, SettingRange,
    SCALE_PERCENT_MAX, SCALE_PERCENT_MIN,
};

/// Format version written by this server.
pub const SERVER_CONF_VERSION: u32 = 1;

const HEADER: &str = "\
# SnailXR server settings. Written by snail-server ('save'); safe to edit.
# Unknown keys are ignored and kept, so older and newer servers can share it.";

/// `$XDG_CONFIG_HOME/snailxr/server.conf`, else `~/.config/snailxr/server.conf`.
pub fn default_server_conf_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("snailxr").join("server.conf"))
}

/// A parsed `server.conf`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServerConf {
    /// `version=` from the file, if present and valid.
    pub version: Option<u32>,
    /// Known settings, in file order (a repeated key: the last one wins).
    pub changes: Vec<SettingChange>,
    /// Keys this server does not know.
    pub unknown_keys: Vec<String>,
    /// Problems found, one line each, ready to print.
    pub warnings: Vec<String>,
}

fn strip_comment(line: &str) -> &str {
    line.split('#').next().unwrap_or("")
}

/// Parses `server.conf` text. Never fails: problems become warnings.
pub fn parse_server_conf(text: &str) -> ServerConf {
    let mut conf = ServerConf::default();
    for (index, raw) in text.lines().enumerate() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let number = index + 1;
        let Some((name, value)) = line.split_once('=') else {
            conf.warnings
                .push(format!("server.conf:{number}: ignored, expected key=value"));
            continue;
        };
        let (name, value) = (name.trim(), value.trim());
        if name == "version" {
            match value.parse::<u32>() {
                Ok(version) => {
                    if version > SERVER_CONF_VERSION {
                        conf.warnings.push(format!(
                            "server.conf: written by a newer server (version {version}); unknown keys are ignored"
                        ));
                    }
                    conf.version = Some(version);
                }
                Err(_) => conf
                    .warnings
                    .push(format!("server.conf:{number}: invalid version '{value}'")),
            }
            continue;
        }
        let Some(key) = SettingKey::from_name(name) else {
            if !conf.unknown_keys.iter().any(|existing| existing == name) {
                conf.unknown_keys.push(name.to_owned());
            }
            continue;
        };
        match parse_value(key, value) {
            Some(value) => conf.changes.push(SettingChange::new(key, value)),
            None => conf.warnings.push(format!(
                "server.conf:{number}: ignored {name}='{value}' (invalid value)"
            )),
        }
    }
    conf
}

/// Reads `path`. `Ok(None)` when the file does not exist yet.
pub fn load_server_conf(path: &Path) -> io::Result<Option<ServerConf>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(parse_server_conf(&text))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// `server.conf` text for `settings`. Lines of `previous` with keys this
/// server does not know are carried over unchanged (keeping the last value
/// when an unknown key appears more than once).
pub fn render_server_conf(settings: &ServerSettings, previous: Option<&str>) -> String {
    let mut text = format!("{HEADER}\nversion={SERVER_CONF_VERSION}\n");
    for key in SettingKey::ALL {
        text.push_str(&format!("{}={}\n", key.name(), format_value(settings, key)));
    }
    let mut kept: Vec<(&str, &str)> = Vec::new();
    for raw in previous.unwrap_or_default().lines() {
        let stripped = strip_comment(raw).trim();
        let Some((name, _)) = stripped.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || name == "version" || SettingKey::from_name(name).is_some() {
            continue;
        }
        let line = raw.trim();
        match kept.iter_mut().find(|(existing, _)| *existing == name) {
            Some((_, saved_line)) => *saved_line = line,
            None => kept.push((name, line)),
        }
    }
    if !kept.is_empty() {
        text.push_str("# Kept from a newer server:\n");
        for (_, line) in kept {
            text.push_str(line);
            text.push('\n');
        }
    }
    text
}

/// Writes `settings` to `path` atomically (temporary file + rename),
/// creating the parent directory if needed.
pub fn save_server_conf(path: &Path, settings: &ServerSettings) -> io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let previous = match fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    fs::write(
        &temporary,
        render_server_conf(settings, previous.as_deref()),
    )?;
    fs::rename(&temporary, path).inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

/// Startup settings: defaults, then `server.conf` (lenient: a bad entry is
/// a warning), then command-line flags (strict: a bad flag is an error).
/// Without an explicit bitrate it follows the eye size, as before.
pub fn resolve_startup_settings(
    file: &[SettingChange],
    cli: &[SettingChange],
) -> Result<(ServerSettings, Vec<String>), String> {
    let mut settings = ServerSettings::default();
    let mut warnings = Vec::new();
    let mut explicit_bitrate = false;
    // The manual scale is checked against the final DRS bounds, below.
    let static_check = |settings: &ServerSettings, change: SettingChange| {
        if change.key == SettingKey::RenderScalePercent {
            SettingRange::U32 {
                min: u32::from(SCALE_PERCENT_MIN),
                max: u32::from(SCALE_PERCENT_MAX),
                step: 5,
            }
            .check(change.value)
        } else {
            settings.check(change)
        }
    };
    for &change in file {
        match static_check(&settings, change) {
            Ok(()) => {
                explicit_bitrate |= change.key == SettingKey::BitrateKbps;
                settings.store(change);
            }
            Err(reason) => warnings.push(format!(
                "server.conf: ignored {} ({})",
                change.key.name(),
                reason.as_str()
            )),
        }
    }
    let mut cli_bounds = false;
    for &change in cli {
        static_check(&settings, change)
            .map_err(|reason| format!("{}: {}", change.key.name(), reason.as_str()))?;
        explicit_bitrate |= change.key == SettingKey::BitrateKbps;
        cli_bounds |= matches!(
            change.key,
            SettingKey::DrsMinPercent | SettingKey::DrsMaxPercent
        );
        settings.store(change);
    }
    if settings.drs_min_percent > settings.drs_max_percent {
        if cli_bounds {
            return Err(format!(
                "--min-scale {} is above --max-scale {}",
                settings.drs_min_percent, settings.drs_max_percent
            ));
        }
        let defaults = ServerSettings::default();
        warnings.push(format!(
            "server.conf: drs_min_scale {} is above drs_max_scale {}; using {}..{}",
            settings.drs_min_percent,
            settings.drs_max_percent,
            defaults.drs_min_percent,
            defaults.drs_max_percent
        ));
        settings.drs_min_percent = defaults.drs_min_percent;
        settings.drs_max_percent = defaults.drs_max_percent;
    }
    // Auto-DRS starts at 100 % (clamped); a manual scale is kept, clamped.
    let start_scale = if settings.auto_drs {
        100
    } else {
        settings.render_scale_percent
    };
    settings.render_scale_percent =
        start_scale.clamp(settings.drs_min_percent, settings.drs_max_percent);
    if !explicit_bitrate {
        settings.bitrate_kbps =
            default_bitrate_kbps_for_eye(settings.eye_width, settings.eye_height);
    }
    Ok((settings, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::settings::{CodecPreference, SettingValue};

    fn u32_setting(key: SettingKey, value: u32) -> SettingChange {
        SettingChange::new(key, SettingValue::U32(value))
    }

    #[test]
    fn parses_known_keys_and_reports_the_rest() {
        let conf = parse_server_conf(
            "# comment\nversion=1\nbitrate_mbps = 45\ncodec=hevc\nfuture_key=7\nabr=maybe\nnonsense\n",
        );
        assert_eq!(conf.version, Some(1));
        assert_eq!(
            conf.changes,
            [
                u32_setting(SettingKey::BitrateKbps, 45_000),
                SettingChange::new(SettingKey::Codec, SettingValue::Choice(2)),
            ]
        );
        assert_eq!(conf.unknown_keys, ["future_key"]);
        assert_eq!(conf.warnings.len(), 2, "{:?}", conf.warnings);
        assert!(conf.warnings[0].contains("abr='maybe'"));
        assert!(conf.warnings[1].contains(":7: ignored, expected key=value"));
    }

    #[test]
    fn newer_versions_are_read_with_a_warning() {
        let conf = parse_server_conf("version=9\nrefresh_hz=72\n");
        assert_eq!(conf.version, Some(9));
        assert_eq!(conf.changes, [u32_setting(SettingKey::RefreshHz, 72)]);
        assert!(conf.warnings[0].contains("newer server"));
    }

    #[test]
    fn render_round_trips_and_keeps_unknown_lines() {
        let settings = ServerSettings {
            eye_width: 1_600,
            eye_height: 1_792,
            bitrate_kbps: 37_500,
            auto_drs: false,
            render_scale_percent: 85,
            codec: CodecPreference::Avc,
            ..ServerSettings::default()
        };
        let text = render_server_conf(&settings, Some("version=2\nfec_mode=off\nabr=off\n"));
        assert!(text.contains("\nversion=1\n"));
        assert!(text.ends_with("# Kept from a newer server:\nfec_mode=off\n"));
        let conf = parse_server_conf(&text);
        assert_eq!(conf.unknown_keys, ["fec_mode"]);
        let (resolved, warnings) = resolve_startup_settings(&conf.changes, &[]).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(resolved, settings);
    }

    #[test]
    fn controller_safeguards_persist_and_default_to_off() {
        assert!(!ServerSettings::default().controller_safeguards);
        let settings = ServerSettings {
            controller_safeguards: true,
            ..ServerSettings::default()
        };
        let text = render_server_conf(&settings, None);
        assert!(text.contains("\ncontroller_safeguards=on\n"), "{text}");
        let conf = parse_server_conf(&text);
        assert!(conf.warnings.is_empty(), "{:?}", conf.warnings);
        let (resolved, _) = resolve_startup_settings(&conf.changes, &[]).unwrap();
        assert!(resolved.controller_safeguards);
        let off = parse_server_conf("controller_safeguards=off\n");
        let (resolved, _) = resolve_startup_settings(&off.changes, &[]).unwrap();
        assert!(!resolved.controller_safeguards);
    }

    #[test]
    fn flags_override_the_file_and_bitrate_follows_the_eye_size() {
        let file = parse_server_conf("eye_width=1600\neye_height=1792\nabr=off\n");
        let cli = [u32_setting(SettingKey::EyeWidth, 1_832)];
        let (settings, _) = resolve_startup_settings(&file.changes, &cli).unwrap();
        assert_eq!((settings.eye_width, settings.eye_height), (1_832, 1_792));
        assert!(!settings.abr);
        assert_eq!(settings.bitrate_kbps, 80_000, "1832x1792 is above 1800²");
    }

    #[test]
    fn bad_file_values_warn_but_bad_flags_fail() {
        let file = [
            u32_setting(SettingKey::BitrateKbps, 500_000),
            u32_setting(SettingKey::DrsMinPercent, 90),
            u32_setting(SettingKey::DrsMaxPercent, 80),
        ];
        let (settings, warnings) = resolve_startup_settings(&file, &[]).unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(
            (settings.drs_min_percent, settings.drs_max_percent),
            (70, 100)
        );
        assert_eq!(settings.bitrate_kbps, 8_000, "derived from the eye size");

        let crossed = [
            u32_setting(SettingKey::DrsMinPercent, 90),
            u32_setting(SettingKey::DrsMaxPercent, 80),
        ];
        assert!(resolve_startup_settings(&[], &crossed)
            .unwrap_err()
            .contains("--min-scale"));
        assert!(resolve_startup_settings(&[], &[u32_setting(SettingKey::RefreshHz, 0)]).is_err());
    }

    #[test]
    fn manual_scale_is_clamped_into_the_bounds_and_auto_starts_at_full() {
        let manual = [
            SettingChange::new(SettingKey::AutoDrs, SettingValue::Bool(false)),
            u32_setting(SettingKey::RenderScalePercent, 140),
        ];
        let (settings, _) = resolve_startup_settings(&manual, &[]).unwrap();
        assert_eq!(settings.render_scale_percent, 100);
        // Default has Auto-DRS off, so a saved manual scale is kept.
        let (settings, _) =
            resolve_startup_settings(&[u32_setting(SettingKey::RenderScalePercent, 80)], &[])
                .unwrap();
        assert!(!settings.auto_drs);
        assert_eq!(settings.render_scale_percent, 80);
        // Enabling Auto-DRS starts at 100 % instead of the manual scale.
        let (settings, _) = resolve_startup_settings(
            &[
                SettingChange::new(SettingKey::AutoDrs, SettingValue::Bool(true)),
                u32_setting(SettingKey::RenderScalePercent, 80),
            ],
            &[],
        )
        .unwrap();
        assert!(settings.auto_drs);
        assert_eq!(
            settings.render_scale_percent, 100,
            "Auto-DRS starts at 100 %"
        );
    }

    #[test]
    fn save_writes_atomically_and_load_reads_back() {
        let directory = std::env::temp_dir().join(format!(
            "snailxr-server-conf-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let path = directory.join("nested").join("server.conf");
        assert_eq!(load_server_conf(&path).unwrap(), None);
        let settings = ServerSettings {
            refresh_hz: 72,
            ..ServerSettings::default()
        };
        save_server_conf(&path, &settings).unwrap();
        let conf = load_server_conf(&path).unwrap().unwrap();
        assert!(conf
            .changes
            .contains(&u32_setting(SettingKey::RefreshHz, 72)));
        assert!(!path.with_extension("conf.tmp").exists());
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn inline_comments_and_duplicate_unknown_keys_are_handled_cleanly() {
        let conf = parse_server_conf(
            "version=1 # format\nbitrate_mbps=70 # default for 1600x1792\nfec_mode=auto\nfec_mode=off # override\n",
        );
        assert_eq!(conf.version, Some(1));
        assert_eq!(conf.changes, [u32_setting(SettingKey::BitrateKbps, 70_000)]);
        assert_eq!(conf.unknown_keys, ["fec_mode"]);
        assert!(conf.warnings.is_empty(), "{:?}", conf.warnings);

        let rendered = render_server_conf(
            &ServerSettings::default(),
            Some("# bitrate_mbps=50\nfec_mode=auto\nfec_mode=off\n"),
        );
        assert!(rendered.ends_with("# Kept from a newer server:\nfec_mode=off\n"));
    }
}
