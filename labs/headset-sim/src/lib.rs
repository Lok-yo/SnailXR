//! Headless simulated SnailXR headset client and synthetic Linux IPC VR app.

pub mod assembler;
pub mod discovery;
pub mod impairment;
#[cfg(target_os = "linux")]
pub mod mock_vr;
pub mod motion;
pub mod recorder;
pub mod repl;
pub mod session;
pub mod settings_cli;
pub mod ssw;

pub use assembler::{AssemblyReport, CompletedFrame, VideoAssembler, VideoPacketTracker};
pub use discovery::{discover_servers, DiscoveredServer, DiscoveryQuery};
pub use impairment::{LinkImpairment, LinkImpairmentConfig, LinkStats};
#[cfg(target_os = "linux")]
pub use mock_vr::{run_mock_vr, MockVrConfig, MockVrReport};
pub use motion::{InputPattern, MotionPattern, TrackingGenerator};
pub use recorder::{
    verify_with_ffprobe, BitstreamValidator, FfprobeSummary, FrameCsvRow, FrameCsvWriter,
    LivePreview, StreamRecorder,
};
pub use repl::{parse_repl_command, spawn_stdin_reader, ReplCommand};
pub use session::{
    run_simulation, DelaySummary, SimConfig, SimExpectations, SimProfile, SimReport,
};
pub use settings_cli::{
    format_settings_result, format_settings_snapshot, parse_setting_assignment,
};
pub use ssw::{MotionFieldAssembler, SswSimState, SswSummary};

/// Escape a string for safe embedding inside a JSON string literal.
pub fn escape_json_str(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}
