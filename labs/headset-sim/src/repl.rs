//! Interactive stdin command line (`--interactive`) for live headset manipulation.

use std::io::BufRead;
use std::sync::mpsc::{self, Receiver};
use std::thread;

use crate::motion::{InputPattern, MotionPattern, BTN_A_X, BTN_B_Y, BTN_MENU, BTN_THUMBSTICK};

/// Action parsed from an interactive stdin line.
#[derive(Clone, Debug, PartialEq)]
pub enum ReplCommand {
    Help,
    Status,
    Recenter,
    SetMotion(MotionPattern),
    SetInput(InputPattern),
    ButtonPulse {
        controller: usize,
        mask: u16,
        trigger: f32,
        grip: f32,
    },
    PauseMotion(bool),
    QuerySettings,
    SetSetting(String),
    ListSources,
    SelectSource(String),
    SetLossPct(f64),
    SetReadMbps(Option<f64>),
    SetDelayMs(u64),
    Quit,
}

/// Parse one line entered by the user at the interactive prompt.
pub fn parse_repl_command(line: &str) -> Result<Option<ReplCommand>, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Ok(None);
    }
    let mut parts = trimmed.split_whitespace();
    let Some(cmd) = parts.next() else {
        return Ok(None);
    };
    let rest: Vec<&str> = parts.collect();

    match cmd.to_ascii_lowercase().as_str() {
        "help" | "?" => Ok(Some(ReplCommand::Help)),
        "status" | "st" => Ok(Some(ReplCommand::Status)),
        "recenter" | "rec" => Ok(Some(ReplCommand::Recenter)),
        "pause" => Ok(Some(ReplCommand::PauseMotion(true))),
        "resume" => Ok(Some(ReplCommand::PauseMotion(false))),
        "settings" => Ok(Some(ReplCommand::QuerySettings)),
        "sources" => Ok(Some(ReplCommand::ListSources)),
        "quit" | "exit" | "q" => Ok(Some(ReplCommand::Quit)),
        "motion" => {
            let arg = rest
                .first()
                .ok_or("usage: motion <static|figure8|headbob|fast-yaw|orbit>")?;
            Ok(Some(ReplCommand::SetMotion(MotionPattern::parse(arg)?)))
        }
        "input" => {
            let arg = rest
                .first()
                .ok_or("usage: input <idle|trigger|scroll|grip|combo>")?;
            Ok(Some(ReplCommand::SetInput(InputPattern::parse(arg)?)))
        }
        "set" => {
            let expr = rest.join(" ");
            if expr.is_empty() {
                return Err("usage: set <key>=<value>".to_string());
            }
            Ok(Some(ReplCommand::SetSetting(expr)))
        }
        "source" => {
            let target = rest.first().ok_or("usage: source <id|name>")?;
            Ok(Some(ReplCommand::SelectSource((*target).to_string())))
        }
        "loss" => {
            let arg = rest.first().ok_or("usage: loss <pct>")?;
            let pct = arg
                .parse::<f64>()
                .map_err(|e| format!("invalid loss pct '{arg}': {e}"))?;
            if !pct.is_finite() {
                return Err(format!("invalid non-finite loss pct '{arg}'"));
            }
            Ok(Some(ReplCommand::SetLossPct(pct.clamp(0.0, 100.0))))
        }
        "mbps" => {
            let arg = rest.first().ok_or("usage: mbps <value|none>")?;
            if arg.eq_ignore_ascii_case("none") || arg.eq_ignore_ascii_case("off") {
                Ok(Some(ReplCommand::SetReadMbps(None)))
            } else {
                let m = arg
                    .parse::<f64>()
                    .map_err(|e| format!("invalid Mbps '{arg}': {e}"))?;
                if !m.is_finite() {
                    return Err(format!("invalid non-finite Mbps '{arg}'"));
                }
                Ok(Some(ReplCommand::SetReadMbps((m > 0.0).then_some(m))))
            }
        }
        "delay" => {
            let arg = rest.first().ok_or("usage: delay <ms>")?;
            let ms = arg
                .parse::<u64>()
                .map_err(|e| format!("invalid delay ms '{arg}': {e}"))?;
            Ok(Some(ReplCommand::SetDelayMs(ms)))
        }
        "button" | "btn" => {
            if rest.len() < 2 {
                return Err(
                    "usage: button <left|right> <primary|secondary|menu|thumbstick> [trigger=0..1] [grip=0..1]"
                        .to_string(),
                );
            }
            let controller = match rest[0].to_ascii_lowercase().as_str() {
                "left" | "l" | "0" => 0,
                "right" | "r" | "1" => 1,
                other => return Err(format!("unknown controller '{other}' (left|right)")),
            };
            let mask = match rest[1].to_ascii_lowercase().as_str() {
                "primary" | "a" | "x" => BTN_A_X,
                "secondary" | "b" | "y" => BTN_B_Y,
                "menu" => BTN_MENU,
                "thumbstick" | "stick" => BTN_THUMBSTICK,
                "none" => 0,
                other => return Err(format!("unknown button '{other}'")),
            };
            let mut trigger = 0.0_f32;
            let mut grip = 0.0_f32;
            for kv in &rest[2..] {
                if let Some((k, v)) = kv.split_once('=') {
                    let f = v
                        .parse::<f32>()
                        .map_err(|e| format!("invalid axis '{v}': {e}"))?
                        .clamp(0.0, 1.0);
                    match k.to_ascii_lowercase().as_str() {
                        "trigger" | "trig" => trigger = f,
                        "grip" => grip = f,
                        _ => {}
                    }
                }
            }
            Ok(Some(ReplCommand::ButtonPulse {
                controller,
                mask,
                trigger,
                grip,
            }))
        }
        other => Err(format!("unknown command '{other}' (type 'help')")),
    }
}

/// Spawn a nonblocking stdin line reader emitting parsed commands or error strings.
pub fn spawn_stdin_reader() -> Receiver<Result<ReplCommand, String>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("headset-sim-repl".to_string())
        .spawn(move || {
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                match line {
                    Ok(text) => match parse_repl_command(&text) {
                        Ok(Some(cmd)) => {
                            let is_quit = matches!(cmd, ReplCommand::Quit);
                            if tx.send(Ok(cmd)).is_err() || is_quit {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let _ = tx.send(Err(err));
                        }
                    },
                    Err(_) => break,
                }
            }
        })
        .ok();
    rx
}

pub const REPL_HELP_TEXT: &str = "\
Interactive commands:
  status                               Show live counters, queueing delay, FEC, SSW
  recenter                             Increment ReferenceSpaceGeneration
  motion <static|figure8|headbob|fast-yaw|orbit>
  input <idle|trigger|scroll|grip|combo>
  button <left|right> <primary|secondary|menu|thumbstick> [trigger=0..1] [grip=0..1]
  pause | resume                       Freeze/unfreeze head waveform time
  settings                             Send v0.7 SettingsQuery
  set <key>=<value>                    Send v0.7 SettingsUpdate (e.g. set bitrate_mbps=40)
  sources                              Show discovered desktop sources
  source <id|name>                     Send v0.7 SourceSelect
  loss <pct> | mbps <val|none> | delay <ms>
  quit                                 Send ClientBye and exit";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_repl_commands() {
        assert_eq!(parse_repl_command("   ").unwrap(), None);
        assert_eq!(
            parse_repl_command("recenter").unwrap(),
            Some(ReplCommand::Recenter)
        );
        assert_eq!(
            parse_repl_command("motion fast-yaw").unwrap(),
            Some(ReplCommand::SetMotion(MotionPattern::FastYaw))
        );
        assert_eq!(
            parse_repl_command("set bitrate_mbps=35").unwrap(),
            Some(ReplCommand::SetSetting("bitrate_mbps=35".to_string()))
        );
        assert!(matches!(
            parse_repl_command("button right primary trigger=0.9").unwrap(),
            Some(ReplCommand::ButtonPulse { controller: 1, .. })
        ));
    }
}
