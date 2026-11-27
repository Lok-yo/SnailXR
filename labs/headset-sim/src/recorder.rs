//! Annex B bitstream validation, recording, CSV trace logging, `mpv` preview, and `ffprobe` checks.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};

use snail_codec::{parse_annex_b_access_units_for_codec, VideoCodec};
use snail_protocol::{CodecId, FrameFlags};

use crate::assembler::CompletedFrame;

/// Validation summary over completed video frames.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ValidationReport {
    pub valid_annexb_frames: u64,
    pub invalid_annexb_frames: u64,
    pub idr_frames: u64,
    pub synthetic_frames: u64,
    pub total_bytes_validated: u64,
    pub last_error: Option<String>,
}

/// Validates assembled frames as Annex B AVC/HEVC access units.
#[derive(Debug, Default)]
pub struct BitstreamValidator {
    pub report: ValidationReport,
}

impl BitstreamValidator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inspect `frame` and return `(validated_ok, is_idr)`.
    pub fn validate(&mut self, frame: &CompletedFrame) -> (bool, bool) {
        let vc = match frame.codec {
            CodecId::AVC => VideoCodec::Avc,
            CodecId::HEVC => VideoCodec::Hevc,
            _ => {
                self.report.synthetic_frames = self.report.synthetic_frames.saturating_add(1);
                let key = frame.flags.contains(FrameFlags::KEYFRAME);
                if key {
                    self.report.idr_frames = self.report.idr_frames.saturating_add(1);
                }
                return (true, key);
            }
        };

        self.report.total_bytes_validated = self
            .report
            .total_bytes_validated
            .saturating_add(frame.payload.len() as u64);

        match parse_annex_b_access_units_for_codec::<1>(vc, &frame.payload) {
            Ok(_) => {
                self.report.valid_annexb_frames = self.report.valid_annexb_frames.saturating_add(1);
                let is_idr = frame.flags.contains(FrameFlags::KEYFRAME)
                    || annexb_contains_idr(frame.codec, &frame.payload);
                if is_idr {
                    self.report.idr_frames = self.report.idr_frames.saturating_add(1);
                }
                (true, is_idr)
            }
            Err(err) => {
                self.report.invalid_annexb_frames =
                    self.report.invalid_annexb_frames.saturating_add(1);
                self.report.last_error = Some(format!(
                    "frame {} Annex B parse error: {err:?}",
                    frame.frame_id.get()
                ));
                (false, false)
            }
        }
    }
}

fn annexb_contains_idr(codec: CodecId, data: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        let header_off = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            i + 3
        } else if i + 4 < data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            i + 4
        } else {
            i += 1;
            continue;
        };
        if header_off < data.len() {
            let b = data[header_off];
            if codec == CodecId::AVC && (b & 0x1f) == 5 {
                return true;
            }
            if codec == CodecId::HEVC {
                let nuh = (b >> 1) & 0x3f;
                if (16..=21).contains(&nuh) {
                    return true;
                }
            }
        }
        i = header_off + 1;
    }
    false
}

/// Writes received Annex B elementary video frames to `.h264` or `.h265`.
pub struct StreamRecorder {
    path: PathBuf,
    writer: BufWriter<File>,
    started: bool,
    wait_for_keyframe: bool,
    frames_written: u64,
    bytes_written: u64,
}

impl StreamRecorder {
    pub fn create(path: impl AsRef<Path>, wait_for_keyframe: bool) -> Result<Self, String> {
        let path_buf = path.as_ref().to_path_buf();
        if let Some(parent) = path_buf.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create output dir for {}: {e}", path_buf.display()))?;
            }
        }
        let file = File::create(&path_buf)
            .map_err(|e| format!("create recording file {}: {e}", path_buf.display()))?;
        Ok(Self {
            path: path_buf,
            writer: BufWriter::new(file),
            started: !wait_for_keyframe,
            wait_for_keyframe,
            frames_written: 0,
            bytes_written: 0,
        })
    }

    pub fn write_frame(&mut self, frame: &CompletedFrame, is_idr: bool) -> Result<(), String> {
        if !self.started {
            if frame.flags.contains(FrameFlags::KEYFRAME) || is_idr {
                self.started = true;
            } else if self.wait_for_keyframe {
                return Ok(());
            }
        }
        self.writer
            .write_all(&frame.payload)
            .map_err(|e| format!("write recording frame failed: {e}"))?;
        self.frames_written = self.frames_written.saturating_add(1);
        self.bytes_written = self
            .bytes_written
            .saturating_add(frame.payload.len() as u64);
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), String> {
        self.writer
            .flush()
            .map_err(|e| format!("flush recording {}: {e}", self.path.display()))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub const fn frames_written(&self) -> u64 {
        self.frames_written
    }

    pub const fn bytes_written(&self) -> u64 {
        self.bytes_written
    }
}

/// Optional live video preview piping received Annex B frames to `mpv` (or custom stdin consumer).
pub struct LivePreview {
    child: Child,
    stdin: Option<ChildStdin>,
    started: bool,
    failed: bool,
    frames_piped: u64,
}

impl LivePreview {
    pub fn spawn(custom_cmd: Option<&str>, fps: u32) -> Result<Self, String> {
        let mut cmd = if let Some(line) = custom_cmd {
            let mut c = Command::new("sh");
            c.arg("-c").arg(line);
            c
        } else {
            let mut c = Command::new("mpv");
            c.arg("--no-terminal")
                .arg("--profile=low-latency")
                .arg("--untimed")
                .arg(format!("--fps={}", fps.max(1)))
                .arg("--title=SnailXR Simulated Headset")
                .arg("-");
            c
        };
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn preview process: {e}"))?;
        let stdin = child.stdin.take();
        Ok(Self {
            child,
            stdin,
            started: false,
            failed: false,
            frames_piped: 0,
        })
    }

    pub fn push_frame(&mut self, frame: &CompletedFrame, is_idr: bool) {
        if self.failed {
            return;
        }
        if !self.started {
            if frame.flags.contains(FrameFlags::KEYFRAME) || is_idr {
                self.started = true;
            } else {
                return;
            }
        }
        let Some(ref mut stdin) = self.stdin else {
            self.failed = true;
            return;
        };
        if stdin.write_all(&frame.payload).is_err() || stdin.flush().is_err() {
            self.failed = true;
            self.stdin = None;
            return;
        }
        self.frames_piped = self.frames_piped.saturating_add(1);
    }

    pub const fn frames_piped(&self) -> u64 {
        self.frames_piped
    }
}

impl Drop for LivePreview {
    fn drop(&mut self) {
        self.stdin = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) if std::time::Instant::now() >= deadline => break,
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Per-frame telemetry row serialized to CSV when `--csv` is specified.
#[derive(Clone, Debug)]
pub struct FrameCsvRow {
    pub frame_id: u64,
    pub codec: &'static str,
    pub keyframe: bool,
    pub recovered_fec: bool,
    pub fec_recovered_shards: usize,
    pub payload_bytes: usize,
    pub packet_count: usize,
    pub assembly_us: u64,
    pub queueing_us: u64,
    pub encode_to_rx_us: Option<i64>,
    pub metadata_present: bool,
    pub config_revision: Option<u32>,
}

/// Writes per-frame stats CSV.
pub struct FrameCsvWriter {
    writer: BufWriter<File>,
}

impl FrameCsvWriter {
    pub fn create(path: impl AsRef<Path>) -> Result<Self, String> {
        if let Some(parent) = path.as_ref().parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| format!("create csv dir: {e}"))?;
            }
        }
        let file = File::create(path.as_ref())
            .map_err(|e| format!("create csv {}: {e}", path.as_ref().display()))?;
        let mut writer = BufWriter::new(file);
        writeln!(
            writer,
            "frame_id,codec,keyframe,recovered_fec,fec_recovered_shards,payload_bytes,packet_count,assembly_us,queueing_us,encode_to_rx_us,metadata_present,config_revision"
        )
        .map_err(|e| format!("write csv header: {e}"))?;
        Ok(Self { writer })
    }

    pub fn write_row(&mut self, row: &FrameCsvRow) -> Result<(), String> {
        let e2e = row
            .encode_to_rx_us
            .map_or_else(String::new, |v| v.to_string());
        let rev = row
            .config_revision
            .map_or_else(String::new, |v| v.to_string());
        writeln!(
            self.writer,
            "{},{},{},{},{},{},{},{},{},{},{},{}",
            row.frame_id,
            row.codec,
            u8::from(row.keyframe),
            u8::from(row.recovered_fec),
            row.fec_recovered_shards,
            row.payload_bytes,
            row.packet_count,
            row.assembly_us,
            row.queueing_us,
            e2e,
            u8::from(row.metadata_present),
            rev,
        )
        .map_err(|e| format!("write csv row: {e}"))
    }

    pub fn flush(&mut self) -> Result<(), String> {
        self.writer
            .flush()
            .map_err(|e| format!("flush csv writer: {e}"))
    }
}

/// Parsed media stream summary reported by external `ffprobe`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FfprobeSummary {
    pub codec_name: String,
    pub width: u32,
    pub height: u32,
    pub nb_read_frames: u64,
}

/// Inspect a recorded Annex B file using host `ffprobe`.
pub fn verify_with_ffprobe(path: &Path) -> Result<FfprobeSummary, String> {
    let output = Command::new("ffprobe")
        .arg("-v")
        .arg("error")
        .arg("-select_streams")
        .arg("v:0")
        .arg("-count_frames")
        .arg("-show_entries")
        .arg("stream=codec_name,width,height,nb_read_frames")
        .arg("-of")
        .arg("default=noprint_wrappers=1")
        .arg(path)
        .output()
        .map_err(|e| format!("failed to execute ffprobe: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ffprobe failed on {} (exit {:?}): {}",
            path.display(),
            output.status.code(),
            stderr.trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut summary = FfprobeSummary::default();
    for line in stdout.lines() {
        if let Some((k, v)) = line.split_once('=') {
            let val = v.trim();
            match k.trim() {
                "codec_name" => summary.codec_name = val.to_string(),
                "width" => summary.width = val.parse::<u32>().unwrap_or(0),
                "height" => summary.height = val.parse::<u32>().unwrap_or(0),
                "nb_read_frames" => summary.nb_read_frames = val.parse::<u64>().unwrap_or(0),
                _ => {}
            }
        }
    }
    if summary.codec_name.is_empty() || summary.width == 0 || summary.height == 0 {
        return Err(format!(
            "ffprobe returned incomplete metadata for {}: {}",
            path.display(),
            stdout.trim()
        ));
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::{ClockDomain, FrameId, TimestampNs};

    #[test]
    fn validator_accepts_minimal_avc_annexb_idr() {
        // AUD (0x09) + SPS (0x67) + PPS (0x68) + IDR slice (0x65), matching SnailXR Annex B rules.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0, 0, 0, 1, 0x09, 0xf0]);
        bytes.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x80, 0x1e]);
        bytes.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80]);
        bytes.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
        let frame = CompletedFrame {
            frame_id: FrameId::new(1),
            codec: CodecId::AVC,
            flags: FrameFlags::KEYFRAME,
            metadata: None,
            payload: bytes,
            first_packet_ns: TimestampNs::new(ClockDomain::Headset, 10),
            completed_at_ns: TimestampNs::new(ClockDomain::Headset, 20),
            packet_count: 1,
            recovered_with_fec: false,
            fec_recovered_shards: 0,
        };
        let mut v = BitstreamValidator::new();
        let (ok, idr) = v.validate(&frame);
        assert!(ok);
        assert!(idr);
        assert_eq!(v.report.valid_annexb_frames, 1);
        assert_eq!(v.report.invalid_annexb_frames, 0);
    }
}
