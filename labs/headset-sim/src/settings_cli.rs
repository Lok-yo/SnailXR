//! Helpers to parse CLI/REPL settings assignments and format v0.7 settings responses.

use snail_protocol::{SettingEntry, SettingId, SettingValue, SettingsResult, SettingsSnapshot};

/// Parse a `<key>=<value>` setting assignment into a [`SettingEntry`] for `SettingsUpdate`.
pub fn parse_setting_assignment(expr: &str) -> Result<SettingEntry, String> {
    let (raw_key, raw_val) = expr
        .split_once('=')
        .ok_or_else(|| format!("expected '<setting>=<value>', got '{expr}'"))?;
    let key = raw_key.trim().to_ascii_lowercase();
    let val = raw_val.trim();

    if let Some(rest) = key.strip_prefix("id:") {
        let (id_str, kind_str) = rest.split_once(':').ok_or_else(|| {
            format!("expected 'id:<num>:<u32|bool|enum|f32>=<val>', got '{expr}'")
        })?;
        let raw_id: u16 = id_str
            .parse()
            .map_err(|e| format!("invalid setting id '{id_str}': {e}"))?;
        let id = SettingId::new(raw_id).ok_or_else(|| "setting id must be nonzero".to_string())?;
        let value = match kind_str {
            "u32" => SettingValue::U32(parse_u32(val, &key)?),
            "bool" => SettingValue::Bool(parse_bool(val, &key)?),
            "enum" => SettingValue::Enum(parse_u8(val, &key)?),
            "f32" => {
                let f: f32 = val
                    .parse()
                    .map_err(|e| format!("invalid f32 '{val}': {e}"))?;
                if !f.is_finite() {
                    return Err(format!("non-finite f32 '{val}'"));
                }
                SettingValue::F32(f)
            }
            other => return Err(format!("unknown setting type '{other}'")),
        };
        return Ok(SettingEntry { id, value });
    }

    let (id, value) = match key.as_str() {
        "bitrate_kbps" => (
            SettingId::BITRATE_KBPS,
            SettingValue::U32(parse_u32(val, &key)?),
        ),
        "bitrate_mbps" | "bitrate" => {
            let mbps = val
                .parse::<f64>()
                .map_err(|e| format!("invalid Mbps value '{val}': {e}"))?;
            if !(mbps.is_finite() && mbps > 0.0) {
                return Err("bitrate_mbps must be positive".to_string());
            }
            (
                SettingId::BITRATE_KBPS,
                SettingValue::U32((mbps * 1_000.0).round() as u32),
            )
        }
        "render_scale" | "scale" => (
            SettingId::RENDER_SCALE_PERCENT,
            SettingValue::U32(parse_u32(val, &key)?),
        ),
        "eye_width" => (
            SettingId::EYE_WIDTH,
            SettingValue::U32(parse_u32(val, &key)?),
        ),
        "eye_height" => (
            SettingId::EYE_HEIGHT,
            SettingValue::U32(parse_u32(val, &key)?),
        ),
        "fps" | "refresh" | "refresh_hz" => (
            SettingId::REFRESH_HZ,
            SettingValue::U32(parse_u32(val, &key)?),
        ),
        "codec" => {
            let idx = match val.to_ascii_lowercase().as_str() {
                "auto" | "0" => 0,
                "avc" | "h264" | "1" => 1,
                "hevc" | "h265" | "2" => 2,
                _ => parse_u8(val, &key)?,
            };
            (SettingId::CODEC, SettingValue::Enum(idx))
        }
        "abr" => (SettingId::ABR, SettingValue::Bool(parse_bool(val, &key)?)),
        "auto_drs" | "drs" => (
            SettingId::AUTO_DRS,
            SettingValue::Bool(parse_bool(val, &key)?),
        ),
        "drs_min" => (
            SettingId::DRS_MIN_PERCENT,
            SettingValue::U32(parse_u32(val, &key)?),
        ),
        "drs_max" => (
            SettingId::DRS_MAX_PERCENT,
            SettingValue::U32(parse_u32(val, &key)?),
        ),
        "resample" => {
            let idx = match val.to_ascii_lowercase().as_str() {
                "lanczos" | "0" => 0,
                "bilinear-cas" | "cas" | "1" => 1,
                "bilinear" | "2" => 2,
                "sgsr" | "3" => 3,
                _ => parse_u8(val, &key)?,
            };
            (SettingId::RESAMPLE, SettingValue::Enum(idx))
        }
        "ssw" | "ssw_mode" => {
            let idx = match val.to_ascii_lowercase().as_str() {
                "off" | "0" => 0,
                "auto" | "1" => 1,
                "locked-half" | "half" | "2" => 2,
                "adaptive" | "3" => 3,
                _ => parse_u8(val, &key)?,
            };
            (SettingId::SSW_MODE, SettingValue::Enum(idx))
        }
        "ssw_budget_kbps" => (
            SettingId::SSW_MOTION_BUDGET_KBPS,
            SettingValue::U32(parse_u32(val, &key)?),
        ),
        "ssw_estimator" => {
            let idx = match val.to_ascii_lowercase().as_str() {
                "pc" | "0" => 0,
                "headset" | "1" => 1,
                _ => parse_u8(val, &key)?,
            };
            (SettingId::SSW_ESTIMATOR, SettingValue::Enum(idx))
        }
        "audio" | "audio_enabled" => (
            SettingId::AUDIO_ENABLED,
            SettingValue::Bool(parse_bool(val, &key)?),
        ),
        "audio_volume" | "audio_volume_percent" => (
            SettingId::AUDIO_VOLUME_PERCENT,
            SettingValue::U32(parse_u32(val, &key)?),
        ),
        "mic" | "mic_enabled" => (
            SettingId::MIC_ENABLED,
            SettingValue::Bool(parse_bool(val, &key)?),
        ),
        "mic_gain" | "mic_gain_percent" => (
            SettingId::MIC_GAIN_PERCENT,
            SettingValue::U32(parse_u32(val, &key)?),
        ),
        "controller_safeguards" => (
            SettingId::CONTROLLER_SAFEGUARDS,
            SettingValue::Bool(parse_bool(val, &key)?),
        ),
        _ => {
            return Err(format!(
                "unknown setting '{raw_key}' (supported: bitrate_kbps, bitrate_mbps, render_scale, eye_width, eye_height, fps, codec, abr, auto_drs, drs_min, drs_max, resample, ssw_mode, ssw_budget_kbps, ssw_estimator, audio, audio_volume, mic, mic_gain, controller_safeguards, or id:<num>:<type>)"
            ));
        }
    };

    Ok(SettingEntry { id, value })
}

fn parse_u32(val: &str, key: &str) -> Result<u32, String> {
    val.parse::<u32>()
        .map_err(|e| format!("invalid unsigned integer for {key} ('{val}'): {e}"))
}

fn parse_u8(val: &str, key: &str) -> Result<u8, String> {
    val.parse::<u8>()
        .map_err(|e| format!("invalid enum index for {key} ('{val}'): {e}"))
}

fn parse_bool(val: &str, key: &str) -> Result<bool, String> {
    match val.to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" => Ok(true),
        "false" | "0" | "off" | "no" => Ok(false),
        _ => Err(format!("invalid boolean for {key} ('{val}')")),
    }
}

/// Human-readable one-line formatting of a [`SettingsSnapshot`].
pub fn format_settings_snapshot(snap: &SettingsSnapshot<'_>) -> String {
    let mut parts = Vec::with_capacity(snap.settings.len());
    for desc in snap.settings.iter() {
        parts.push(format!("id={}={:?}", desc.id.get(), desc.value));
    }
    format!("rev={} [{}]", snap.revision, parts.join(", "))
}

/// Human-readable formatting of a [`SettingsResult`].
pub fn format_settings_result(res: &SettingsResult<'_>) -> String {
    let mut parts = Vec::with_capacity(res.results.len());
    for r in res.results.iter() {
        parts.push(format!("id={}:{:?}", r.id.get(), r.outcome));
    }
    format!("rev={} [{}]", res.revision, parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_and_custom_settings() {
        assert_eq!(
            parse_setting_assignment("bitrate_mbps=45").unwrap(),
            SettingEntry {
                id: SettingId::BITRATE_KBPS,
                value: SettingValue::U32(45_000),
            }
        );
        assert_eq!(
            parse_setting_assignment("abr=off").unwrap(),
            SettingEntry {
                id: SettingId::ABR,
                value: SettingValue::Bool(false),
            }
        );
        assert_eq!(
            parse_setting_assignment("ssw=locked-half").unwrap(),
            SettingEntry {
                id: SettingId::SSW_MODE,
                value: SettingValue::Enum(2),
            }
        );
        assert_eq!(
            parse_setting_assignment("id:42:u32=123").unwrap(),
            SettingEntry {
                id: SettingId::new(42).unwrap(),
                value: SettingValue::U32(123),
            }
        );
        assert_eq!(
            parse_setting_assignment("audio=off").unwrap(),
            SettingEntry {
                id: SettingId::AUDIO_ENABLED,
                value: SettingValue::Bool(false),
            }
        );
        assert_eq!(
            parse_setting_assignment("audio_volume=85").unwrap(),
            SettingEntry {
                id: SettingId::AUDIO_VOLUME_PERCENT,
                value: SettingValue::U32(85),
            }
        );
        assert_eq!(
            parse_setting_assignment("mic=on").unwrap(),
            SettingEntry {
                id: SettingId::MIC_ENABLED,
                value: SettingValue::Bool(true),
            }
        );
        assert_eq!(
            parse_setting_assignment("mic_gain=125").unwrap(),
            SettingEntry {
                id: SettingId::MIC_GAIN_PERCENT,
                value: SettingValue::U32(125),
            }
        );
        assert_eq!(
            parse_setting_assignment("resample=sgsr").unwrap(),
            SettingEntry {
                id: SettingId::RESAMPLE,
                value: SettingValue::Enum(3),
            }
        );
        assert_eq!(
            parse_setting_assignment("controller_safeguards=on").unwrap(),
            SettingEntry {
                id: SettingId::CONTROLLER_SAFEGUARDS,
                value: SettingValue::Bool(true),
            }
        );
    }
}
