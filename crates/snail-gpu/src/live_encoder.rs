//! Persistent explicit hardware AVC, one credit, bounded nonblocking pipes.
use crate::encoder::{all_idr_with_headers, build_streaming_command, nonblocking};
use crate::{EncodedAccessUnit, EncoderFrame, HardwareAvcBackend};
use snail_codec::{parse_annex_b_access_units, AccessUnitDependency};
use snail_core::{ClockDomain, FrameId, TimestampNs};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

const HEADER_LIMIT: usize = 64 * 1024;
const UNIT_LIMIT: usize = 64 * 1024;
const DIAGNOSTIC_LIMIT: usize = 64 * 1024;
const INPUT_LIMIT: usize = 16 * 1024 * 1024;

/// Narrow private FFmpeg AVI pipe parser, not a general AVI demuxer. Packet
/// lengths identify a complete AU without waiting for a later frame's AUD.
#[derive(Default)]
struct AviPackets {
    bytes: Vec<u8>,
    riff: bool,
    header_seen: bool,
    movie: bool,
    header_bytes: usize,
}
impl AviPackets {
    fn push(&mut self, bytes: &[u8]) -> Result<(), String> {
        if self
            .bytes
            .len()
            .checked_add(bytes.len())
            .is_none_or(|n| n > HEADER_LIMIT + UNIT_LIMIT + 32)
        {
            return Err("live encoder framing buffer cap exceeded".into());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }
    fn header_consumed(&mut self, length: usize) -> Result<(), String> {
        self.header_bytes = self
            .header_bytes
            .checked_add(length)
            .ok_or("AVI header overflow")?;
        if self.header_bytes > HEADER_LIMIT {
            return Err("live encoder header cap exceeded".into());
        }
        self.bytes.drain(..length);
        Ok(())
    }
    fn packet(&mut self) -> Result<Option<Vec<u8>>, String> {
        // Even repeated legal JUNK chunks cannot make a scheduling pass unbounded.
        for _ in 0..32 {
            if !self.riff {
                if self.bytes.len() < 12 {
                    return Ok(None);
                }
                if &self.bytes[..4] != b"RIFF" || &self.bytes[8..12] != b"AVI " {
                    return Err("live encoder did not produce the declared AVI framing".into());
                }
                self.header_consumed(12)?;
                self.riff = true;
            }
            if self.bytes.len() < 8 {
                return Ok(None);
            }
            let id = [self.bytes[0], self.bytes[1], self.bytes[2], self.bytes[3]];
            let length =
                u32::from_le_bytes([self.bytes[4], self.bytes[5], self.bytes[6], self.bytes[7]])
                    as usize;
            if !self.movie && &id == b"LIST" {
                if self.bytes.len() < 12 {
                    return Ok(None);
                }
                let kind = &self.bytes[8..12];
                if kind == b"movi" {
                    if !self.header_seen {
                        return Err("AVI movie precedes header".into());
                    }
                    // Streaming FFmpeg cannot seek to rewrite this outer size.
                    self.header_consumed(12)?;
                    self.movie = true;
                    continue;
                }
                if !(4..=HEADER_LIMIT).contains(&length) || (kind != b"hdrl" && kind != b"INFO") {
                    return Err("unsupported or oversized AVI header list".into());
                }
                let whole = 8 + length + length % 2;
                if self.bytes.len() < whole {
                    return Ok(None);
                }
                if kind == b"hdrl" {
                    self.header_seen = true;
                }
                self.header_consumed(whole)?;
                continue;
            }
            if &id == b"JUNK" {
                if length > HEADER_LIMIT {
                    return Err("AVI padding cap exceeded".into());
                }
                let whole = 8 + length + length % 2;
                if self.bytes.len() < whole {
                    return Ok(None);
                }
                self.header_consumed(whole)?;
                continue;
            }
            if !self.movie || &id != b"00dc" || length == 0 || length > UNIT_LIMIT {
                return Err("unexpected/empty/oversized live encoder stream chunk".into());
            }
            let whole = 8 + length + length % 2;
            if self.bytes.len() < whole {
                return Ok(None);
            }
            let packet = self.bytes[8..8 + length].to_vec();
            self.bytes.drain(..whole);
            return Ok(Some(packet));
        }
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StreamingEncoderReport {
    pub submitted: u64,
    pub completed: u64,
    pub busy_drops: u64,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub input_would_block: u64,
    pub progress_waits: u64,
    pub first_credit_ns: u64,
    pub minimum_credit_ns: u64,
    pub total_credit_ns: u64,
    pub maximum_credit_ns: u64,
    pub credit_outstanding: bool,
}
struct Credit {
    frame: EncoderFrame,
    written: usize,
    started: Instant,
}

/// Process launch, pump, shutdown and pipe I/O belong on an owning worker,
/// never an XR callback. Exactly one frame can await the hardware backend.
pub struct StreamingAvcEncoder {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    stderr: ChildStderr,
    packets: AviPackets,
    diagnostics: Vec<u8>,
    frame_bytes: usize,
    timeout: Duration,
    pending: Option<Credit>,
    previous: Option<(FrameId, TimestampNs)>,
    report: StreamingEncoderReport,
    failed: bool,
}
impl StreamingAvcEncoder {
    pub fn start(
        backend: HardwareAvcBackend,
        width: u32,
        height: u32,
        timeout: Duration,
    ) -> Result<Self, String> {
        let frame_bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(3))
            .map(|n| n / 2)
            .ok_or("live NV12 overflow")?;
        if width == 0
            || height == 0
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
            || width > 2048
            || height > 2048
            || frame_bytes > INPUT_LIMIT
            || timeout < Duration::from_millis(1)
            || timeout > Duration::from_secs(5)
        {
            return Err("invalid live hardware encoder bounds".into());
        }
        Self::spawn(
            build_streaming_command(&backend, width, height),
            frame_bytes,
            timeout,
        )
    }
    fn spawn(mut command: Command, frame_bytes: usize, timeout: Duration) -> Result<Self, String> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("start live hardware encoder: {e}"))?;
        let result = (|| {
            let stdin = child.stdin.take().ok_or("missing live stdin")?;
            let stdout = child.stdout.take().ok_or("missing live stdout")?;
            let stderr = child.stderr.take().ok_or("missing live stderr")?;
            for fd in [stdin.as_raw_fd(), stdout.as_raw_fd(), stderr.as_raw_fd()] {
                nonblocking(fd)?;
            }
            Ok((stdin, stdout, stderr))
        })();
        let (stdin, stdout, stderr) = match result {
            Ok(pipes) => pipes,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        Ok(Self {
            child,
            stdin,
            stdout,
            stderr,
            packets: AviPackets::default(),
            diagnostics: Vec::new(),
            frame_bytes,
            timeout,
            pending: None,
            previous: None,
            report: StreamingEncoderReport::default(),
            failed: false,
        })
    }
    pub fn has_credit(&self) -> bool {
        !self.failed && self.pending.is_none()
    }
    pub fn report(&self) -> StreamingEncoderReport {
        StreamingEncoderReport {
            credit_outstanding: self.pending.is_some(),
            ..self.report
        }
    }
    /// Owning-worker-only wait, at most 1 ms, for the exact outstanding credit.
    /// Wake as soon as the child drains input or supplies output/diagnostics;
    /// no mandatory sleep between partial writes and no extra input queue.
    /// Do not watch writable stdin once its whole frame has been written.
    pub fn wait_for_progress(&mut self) -> Result<(), String> {
        let credit = self
            .pending
            .as_ref()
            .ok_or("no outstanding live encoder credit to wait on")?;
        let mut descriptors = [
            libc::pollfd {
                fd: if credit.written < credit.frame.nv12.len() {
                    self.stdin.as_raw_fd()
                } else {
                    -1
                },
                events: libc::POLLOUT,
                revents: 0,
            },
            libc::pollfd {
                fd: self.stdout.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.stderr.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        self.report.progress_waits = self.report.progress_waits.saturating_add(1);
        // SAFETY: three initialized owned pipe descriptors, retained throughout
        // this call; fixed finite timeout. Pump handles readiness/HUP next pass.
        let result = unsafe { libc::poll(descriptors.as_mut_ptr(), 3, 1) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(format!("wait for live hardware progress: {error}"));
            }
        }
        Ok(())
    }
    /// False means dropped Busy, not queued or accepted later.
    pub fn try_submit(&mut self, frame: EncoderFrame) -> Result<bool, String> {
        if self.failed {
            return Err("live encoder already failed; restart explicitly".into());
        }
        if frame.nv12.len() != self.frame_bytes
            || frame.frame_id.get() == 0
            || frame.source_time.domain() != ClockDomain::Pc
            || self
                .previous
                .is_some_and(|(id, time)| frame.frame_id <= id || frame.source_time < time)
        {
            return Err("invalid live encoder input identity/domain/length".into());
        }
        if self.pending.is_some() {
            self.report.busy_drops = self.report.busy_drops.saturating_add(1);
            return Ok(false);
        }
        self.previous = Some((frame.frame_id, frame.source_time));
        self.report.submitted = self.report.submitted.saturating_add(1);
        self.pending = Some(Credit {
            frame,
            written: 0,
            started: Instant::now(),
        });
        Ok(true)
    }
    pub fn poll(&mut self) -> Result<Option<EncodedAccessUnit>, String> {
        if self.failed {
            return Err("live encoder already failed".into());
        }
        let result = self.pump();
        if result.is_err() {
            self.failed = true;
            self.pending = None;
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        result
    }
    fn pump(&mut self) -> Result<Option<EncodedAccessUnit>, String> {
        if self
            .pending
            .as_ref()
            .is_some_and(|c| c.started.elapsed() >= self.timeout)
        {
            return Err("live hardware whole-credit deadline expired".into());
        }
        // Drain stderr first, with finite byte/pass caps; it cannot block stdin.
        let mut buffer = [0u8; 8192];
        for _ in 0..8 {
            match self.stderr.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if self.diagnostics.len() + n > DIAGNOSTIC_LIMIT {
                        return Err("live diagnostic cap exceeded".into());
                    }
                    self.diagnostics.extend_from_slice(&buffer[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        // Whole-frame input can be large, but each pump pass has a fixed budget.
        for _ in 0..32 {
            let Some(credit) = self.pending.as_mut() else {
                break;
            };
            if credit.written == credit.frame.nv12.len() {
                break;
            }
            let end = (credit.written + 64 * 1024).min(credit.frame.nv12.len());
            match self.stdin.write(&credit.frame.nv12[credit.written..end]) {
                Ok(0) => return Err("live encoder stdin made no progress".into()),
                Ok(n) => {
                    credit.written += n;
                    self.report.input_bytes = self.report.input_bytes.saturating_add(n as u64);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.report.input_would_block = self.report.input_would_block.saturating_add(1);
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    return Err(format!(
                        "live encoder stdin: {e}; {}",
                        String::from_utf8_lossy(&self.diagnostics)
                    ))
                }
            }
        }
        for _ in 0..16 {
            match self.stdout.read(&mut buffer) {
                Ok(0) => {
                    return Err(format!(
                        "live encoder stdout closed: {}",
                        String::from_utf8_lossy(&self.diagnostics)
                    ))
                }
                Ok(n) => self.packets.push(&buffer[..n])?,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.to_string()),
            }
            // One credit means no valid second packet can be pending.
            if let Some(bytes) = self.packets.packet()? {
                return self.complete(bytes).map(Some);
            }
        }
        if let Some(bytes) = self.packets.packet()? {
            return self.complete(bytes).map(Some);
        }
        if let Some(status) = self.child.try_wait().map_err(|e| e.to_string())? {
            return Err(format!(
                "live hardware process exited ({status}): {}",
                String::from_utf8_lossy(&self.diagnostics)
            ));
        }
        Ok(None)
    }
    fn complete(&mut self, bytes: Vec<u8>) -> Result<EncodedAccessUnit, String> {
        let credit = self
            .pending
            .take()
            .ok_or("unsolicited encoder packet without a credit")?;
        if credit.written != credit.frame.nv12.len()
            || !all_idr_with_headers(&bytes)
            || parse_annex_b_access_units::<1>(&bytes).is_err()
        {
            return Err(
                "live hardware packet lacks exact input/independent AUD IDR headers".into(),
            );
        }
        let elapsed = u64::try_from(credit.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        if self.report.completed == 0 {
            self.report.first_credit_ns = elapsed;
            self.report.minimum_credit_ns = elapsed;
        }
        self.report.completed = self.report.completed.saturating_add(1);
        self.report.minimum_credit_ns = self.report.minimum_credit_ns.min(elapsed);
        self.report.total_credit_ns = self.report.total_credit_ns.saturating_add(elapsed);
        self.report.maximum_credit_ns = self.report.maximum_credit_ns.max(elapsed);
        self.report.output_bytes = self.report.output_bytes.saturating_add(bytes.len() as u64);
        Ok(EncodedAccessUnit {
            frame_id: credit.frame.frame_id,
            source_time: credit.frame.source_time,
            dependency: AccessUnitDependency::Independent,
            bytes,
        })
    }
}
impl Drop for StreamingAvcEncoder {
    fn drop(&mut self) {
        // Only this owned process is terminated/reaped. No process-name kill.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stream(packet: &[u8]) -> Vec<u8> {
        let mut v = b"RIFF\xff\xff\xff\xffAVI LIST\x04\0\0\0hdrlLIST\0\0\0\0movi00dc".to_vec();
        v.extend_from_slice(&(packet.len() as u32).to_le_bytes());
        v.extend_from_slice(packet);
        if !packet.len().is_multiple_of(2) {
            v.push(0);
        }
        v
    }
    #[test]
    fn length_framing_emits_without_waiting_for_a_next_aud_or_eof() {
        let packet = b"a frame with odd length";
        let bytes = stream(packet);
        let mut p = AviPackets::default();
        let mut result = None;
        for b in bytes {
            p.push(&[b]).unwrap();
            if let Some(v) = p.packet().unwrap() {
                result = Some(v);
            }
        }
        assert_eq!(result.as_deref(), Some(packet.as_slice()));
        assert!(p.packet().unwrap().is_none());
    }
    #[test]
    fn malformed_framing_and_byte_caps_fail_without_resync_or_allocation_growth() {
        let mut p = AviPackets::default();
        p.push(b"NOTAVIHEADER").unwrap();
        assert!(p.packet().is_err());
        let mut p = AviPackets::default();
        let mut bytes = stream(b"x");
        let offset = bytes.len() - 6;
        bytes[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        p.push(&bytes).unwrap();
        assert!(p.packet().is_err());
        let mut p = AviPackets::default();
        assert!(p.push(&vec![0; HEADER_LIMIT + UNIT_LIMIT + 33]).is_err());
    }
    #[test]
    fn truncated_credit_times_out_and_busy_does_not_create_a_second_credit() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec sleep 10"]);
        let mut encoder = StreamingAvcEncoder::spawn(cmd, 6, Duration::from_millis(30)).unwrap();
        let frame = |id| EncoderFrame {
            frame_id: FrameId::new(id),
            source_time: TimestampNs::new(ClockDomain::Pc, id),
            nv12: vec![0; 6],
        };
        assert!(encoder.try_submit(frame(1)).unwrap());
        assert!(!encoder.try_submit(frame(2)).unwrap());
        assert_eq!(encoder.report().submitted, 1);
        let started = Instant::now();
        loop {
            if encoder.poll().is_err() {
                break;
            }
            encoder.wait_for_progress().unwrap();
        }
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(!encoder.has_credit());
        assert!(!encoder.report().credit_outstanding);
    }

    #[test]
    fn readiness_wait_requires_a_credit_and_never_accepts_or_changes_input() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec sleep 10"]);
        let mut encoder = StreamingAvcEncoder::spawn(cmd, 6, Duration::from_secs(1)).unwrap();
        assert!(encoder.wait_for_progress().is_err());
        assert_eq!(encoder.report().progress_waits, 0);
        let frame = EncoderFrame {
            frame_id: FrameId::new(7),
            source_time: TimestampNs::new(ClockDomain::Pc, 99),
            nv12: vec![0; 6],
        };
        assert!(encoder.try_submit(frame).unwrap());
        assert!(encoder.poll().unwrap().is_none());
        assert_eq!(encoder.pending.as_ref().unwrap().written, 6);
        encoder.wait_for_progress().unwrap();
        let pending = encoder.pending.as_ref().unwrap();
        assert_eq!(pending.frame.frame_id, FrameId::new(7));
        assert_eq!(pending.frame.source_time.as_nanos(), 99);
        assert_eq!(pending.written, 6);
        assert_eq!(encoder.report().submitted, 1);
        assert_eq!(encoder.report().completed, 0);
        assert_eq!(encoder.report().progress_waits, 1);
    }
}
