//! SSW frame recorder (plan PR-4): dumps the composited stream at full rate
//! as **recording format v1** for `labs/ssw-lab`.
//!
//! The frame-host worker reads the luma of every game frame back from the
//! GPU ([`snail_gpu::ZeroCopyVaapiSession::read_last_luma`]) and hands it to
//! an [`SswRecorder`]. A writer thread halves it (2×2 box, the ½-res luma the
//! SSW estimator works on), writes one PGM per frame and appends the frame's
//! [`FrameMetadata`](snail_protocol::FrameMetadata) fields to `manifest.txt`.
//! The manifest is flushed after every frame, so a recording cut short by a
//! crash is still readable up to its last line.
//!
//! The worker never waits on the disk: frames go through a bounded queue,
//! and if the disk falls behind the recording **stops** (a recording with
//! holes would mislead the lab, which assumes consecutive frames).
//!
//! Format v1 is specified in `labs/ssw-lab/README.md`.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// First manifest line of format v1.
pub const SSW_RECORDING_MAGIC: &str = "snailxr-ssw-recording 1";
/// Recording length when none is given.
pub const DEFAULT_SSW_RECORD_SECONDS: u32 = 10;
/// Longest recording accepted (≈ 6.7 GB at 1600×1792 per eye and 90 Hz).
pub const MAX_SSW_RECORD_SECONDS: u32 = 60;
/// Frames that may wait for the disk before the recording stops. At
/// 3200×1792 this holds ≈ 69 MB of full-resolution luma.
pub const SSW_RECORD_QUEUE: usize = 12;

/// What to record. `delay_seconds` counts from the first game frame seen
/// after the request, so `--ssw-record` can be armed before the game runs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SswRecordRequest {
    pub dir: PathBuf,
    pub seconds: u32,
    pub delay_seconds: u32,
}

impl SswRecordRequest {
    /// Checks the bounds; the directory is checked by [`SswRecorder::start`].
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=MAX_SSW_RECORD_SECONDS).contains(&self.seconds) {
            return Err(format!(
                "SSW recording length must be 1..={MAX_SSW_RECORD_SECONDS} s"
            ));
        }
        if self.delay_seconds > 3_600 {
            return Err("SSW recording delay must be at most 3600 s".into());
        }
        Ok(())
    }
}

/// One game frame: the full-resolution side-by-side luma of the stream and
/// the metadata the headset receives with it.
#[derive(Clone, Debug, PartialEq)]
pub struct SswRecordFrame {
    pub frame_id: u64,
    /// `render_pose_time` in ns.
    pub render_ns: u64,
    pub config_revision: u32,
    pub reference_space_generation: u32,
    pub position: [f32; 3],
    /// `[x, y, z, w]`.
    pub orientation: [f32; 4],
    /// Full SBS stream width (both eyes).
    pub width: u32,
    pub height: u32,
    /// `width × height` bytes, rows tightly packed.
    pub luma: Vec<u8>,
}

/// Where a recording is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SswRecordPhase {
    /// Armed: waiting for the first game frame, or for the delay to pass.
    Waiting,
    Recording,
    /// All frames queued; the writer may still be flushing.
    Finished,
    /// Ended early; the reason says why. Frames already written stay valid.
    Stopped(String),
}

/// Snapshot shared with the console (`ssw-record` without arguments).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SswRecordStatus {
    pub dir: PathBuf,
    pub phase: SswRecordPhase,
    /// Frames to record (`seconds × refresh`).
    pub target_frames: u32,
    /// Frames handed to the writer.
    pub queued_frames: u32,
    /// Frames on disk with their manifest line.
    pub written_frames: u32,
    /// Game frames not recorded because they reused the previous render
    /// pose time (the lab needs strictly increasing times).
    pub skipped_same_pose: u32,
    /// Frames whose GPU readback failed (the recording stops at the first).
    pub readback_errors: u32,
    pub bytes_written: u64,
}

impl fmt::Display for SswRecordStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let phase = match &self.phase {
            SswRecordPhase::Waiting => "waiting".to_owned(),
            SswRecordPhase::Recording => "recording".to_owned(),
            SswRecordPhase::Finished if self.written_frames < self.queued_frames => {
                "writing".to_owned()
            }
            SswRecordPhase::Finished => "done".to_owned(),
            SswRecordPhase::Stopped(reason) => format!("stopped ({reason})"),
        };
        write!(
            f,
            "SSW-RECORD {phase}: {}/{} frames written ({} queued, {} skipped same pose) {:.1} MB in {}",
            self.written_frames,
            self.target_frames,
            self.queued_frames,
            self.skipped_same_pose,
            self.bytes_written as f64 / 1e6,
            self.dir.display()
        )
    }
}

/// Owned by the frame-host worker while a recording is armed or running.
pub struct SswRecorder {
    status: Arc<Mutex<SswRecordStatus>>,
    tx: Option<SyncSender<SswRecordFrame>>,
    writer: Option<JoinHandle<()>>,
    delay: Duration,
    first_seen: Option<Instant>,
    extent: Option<(u32, u32)>,
    last_render_ns: Option<u64>,
}

impl SswRecorder {
    /// Creates `request.dir` (it must be missing or empty) and starts the
    /// writer. `refresh_hz` turns seconds into frames; `fov_tan` is the
    /// `[left, right, up, down]` tangent FOV of each eye of the stream.
    pub fn start(
        request: &SswRecordRequest,
        refresh_hz: u32,
        fov_tan: [[f32; 4]; 2],
    ) -> Result<Self, String> {
        request.validate()?;
        prepare_dir(&request.dir).map_err(|e| format!("{}: {e}", request.dir.display()))?;
        let target_frames = request.seconds.saturating_mul(refresh_hz.max(1));
        let status = Arc::new(Mutex::new(SswRecordStatus {
            dir: request.dir.clone(),
            phase: SswRecordPhase::Waiting,
            target_frames,
            queued_frames: 0,
            written_frames: 0,
            skipped_same_pose: 0,
            readback_errors: 0,
            bytes_written: 0,
        }));
        let (tx, rx) = mpsc::sync_channel(SSW_RECORD_QUEUE);
        let dir = request.dir.clone();
        let writer_status = Arc::clone(&status);
        let writer = thread::Builder::new()
            .name("snailxr-ssw-record".into())
            .spawn(move || {
                let result = write_recording(&dir, fov_tan, &rx, &writer_status);
                drop(rx);
                if let Ok(mut status) = writer_status.lock() {
                    if let Err(error) = result {
                        status.phase = SswRecordPhase::Stopped(format!("write failed: {error}"));
                    }
                    eprintln!("{status}");
                }
            })
            .map_err(|e| format!("SSW recorder thread: {e}"))?;
        Ok(Self {
            status,
            tx: Some(tx),
            writer: Some(writer),
            delay: Duration::from_secs(u64::from(request.delay_seconds)),
            first_seen: None,
            extent: None,
            last_render_ns: None,
        })
    }

    /// Current state, for the console.
    pub fn status(&self) -> SswRecordStatus {
        self.status
            .lock()
            .map_or_else(|poisoned| poisoned.into_inner().clone(), |s| s.clone())
    }

    /// True when the caller should read this frame back and [`Self::push`]
    /// it. Starts the delay at the first call.
    pub fn wants_frame(&mut self, now: Instant) -> bool {
        if self.tx.is_none() {
            return false;
        }
        let first = *self.first_seen.get_or_insert(now);
        if now.duration_since(first) < self.delay {
            return false;
        }
        let mut status = self.lock();
        if status.phase == SswRecordPhase::Waiting {
            status.phase = SswRecordPhase::Recording;
            eprintln!(
                "SSW-RECORD recording {} frames to {}",
                status.target_frames,
                status.dir.display()
            );
        }
        true
    }

    /// Queues one frame. Never blocks.
    pub fn push(&mut self, frame: SswRecordFrame) {
        let Some(tx) = &self.tx else { return };
        if frame.luma.len() != frame.width as usize * frame.height as usize
            || frame.width < 4
            || frame.height < 2
        {
            self.stop("frame buffer does not match its size".into());
            return;
        }
        if self
            .last_render_ns
            .is_some_and(|last| frame.render_ns <= last)
        {
            let mut status = self.lock();
            status.skipped_same_pose = status.skipped_same_pose.saturating_add(1);
            return;
        }
        let extent = (frame.width, frame.height);
        if *self.extent.get_or_insert(extent) != extent {
            self.stop(format!(
                "stream size changed to {}x{} (turn Auto-DRS resizes off while recording)",
                extent.0, extent.1
            ));
            return;
        }
        let render_ns = frame.render_ns;
        match tx.try_send(frame) {
            Ok(()) => {
                self.last_render_ns = Some(render_ns);
                let done = {
                    let mut status = self.lock();
                    status.queued_frames += 1;
                    status.queued_frames >= status.target_frames
                };
                if done {
                    self.lock().phase = SswRecordPhase::Finished;
                    self.tx = None;
                }
            }
            Err(TrySendError::Full(_)) => self.stop("the disk did not keep up".into()),
            // The writer failed and already recorded why.
            Err(TrySendError::Disconnected(_)) => self.tx = None,
        }
    }

    /// The GPU readback of a wanted frame failed: stop rather than leave a hole.
    pub fn readback_failed(&mut self, error: &str) {
        self.lock().readback_errors += 1;
        self.stop(format!("GPU readback failed: {error}"));
    }

    /// Ends the recording now; frames already queued are still written.
    pub fn stop(&mut self, reason: String) {
        if self.tx.take().is_some() {
            let mut status = self.lock();
            if !matches!(status.phase, SswRecordPhase::Finished) {
                status.phase = SswRecordPhase::Stopped(reason);
            }
        }
    }

    /// True once no more frames will be accepted.
    pub fn is_closed(&self) -> bool {
        self.tx.is_none()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SswRecordStatus> {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for SswRecorder {
    fn drop(&mut self) {
        // Closing the queue lets the writer drain it and end.
        self.stop("server stopped".into());
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

fn prepare_dir(dir: &Path) -> io::Result<()> {
    match fs::read_dir(dir) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "directory is not empty (choose a new one)",
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir_all(dir),
        Err(error) => Err(error),
    }
}

/// Halves one side-by-side luma image per eye with a 2×2 box filter. Each
/// eye is `width / 2` wide in the input and `width / 4` in the output.
pub fn halve_sbs_luma(luma: &[u8], width: usize, height: usize) -> (Vec<u8>, usize, usize) {
    let eye_in = width / 2;
    let eye_out = eye_in / 2;
    let out_w = eye_out * 2;
    let out_h = height / 2;
    let mut out = vec![0u8; out_w * out_h];
    for (y, row) in out.chunks_exact_mut(out_w.max(1)).enumerate().take(out_h) {
        let top = &luma[2 * y * width..][..width];
        let bottom = &luma[(2 * y + 1) * width..][..width];
        for eye in 0..2 {
            let base = eye * eye_in;
            for x in 0..eye_out {
                let sx = base + 2 * x;
                let sum = u16::from(top[sx])
                    + u16::from(top[sx + 1])
                    + u16::from(bottom[sx])
                    + u16::from(bottom[sx + 1]);
                row[eye * eye_out + x] = ((sum + 2) / 4) as u8;
            }
        }
    }
    (out, out_w, out_h)
}

fn normalized(q: [f32; 4]) -> [f32; 4] {
    let n = q.iter().map(|v| v * v).sum::<f32>().sqrt();
    if n.is_finite() && n > 1e-6 {
        q.map(|v| v / n)
    } else {
        [0.0, 0.0, 0.0, 1.0]
    }
}

fn write_recording(
    dir: &Path,
    fov_tan: [[f32; 4]; 2],
    rx: &mpsc::Receiver<SswRecordFrame>,
    status: &Mutex<SswRecordStatus>,
) -> io::Result<()> {
    let mut manifest: Option<BufWriter<File>> = None;
    let mut written = 0u32;
    while let Ok(frame) = rx.recv() {
        let (half, w, h) = halve_sbs_luma(&frame.luma, frame.width as usize, frame.height as usize);
        drop(frame.luma);
        if manifest.is_none() {
            let mut out = BufWriter::new(File::create(dir.join("manifest.txt"))?);
            writeln!(out, "{SSW_RECORDING_MAGIC}")?;
            writeln!(
                out,
                "# snail-server --ssw-record: composited stream luma, 2x2 box to ½ res"
            )?;
            writeln!(
                out,
                "# eye FOV: snail-vrclient defaults (edit if SNAILXR_FOV_* was set)"
            )?;
            writeln!(out, "plane_scale 2")?;
            for (eye, t) in fov_tan.iter().enumerate() {
                writeln!(
                    out,
                    "eye {eye} {} {h} {} {} {} {}",
                    w / 2,
                    t[0],
                    t[1],
                    t[2],
                    t[3]
                )?;
            }
            manifest = Some(out);
        }
        let out = manifest.as_mut().expect("created above");
        let name = format!("{:06}.pgm", written);
        let mut pgm = BufWriter::new(File::create(dir.join(&name))?);
        write!(pgm, "P5\n{w} {h}\n255\n")?;
        pgm.write_all(&half)?;
        pgm.into_inner().map_err(io::IntoInnerError::into_error)?;
        let q = normalized(frame.orientation);
        let p = frame.position;
        writeln!(
            out,
            "frame {name} {} {} {} {} {} {} {} {} {} {} {}",
            frame.frame_id,
            frame.render_ns,
            frame.config_revision,
            frame.reference_space_generation,
            p[0],
            p[1],
            p[2],
            q[0],
            q[1],
            q[2],
            q[3]
        )?;
        out.flush()?;
        written += 1;
        if let Ok(mut status) = status.lock() {
            status.written_frames = written;
            status.bytes_written += half.len() as u64 + 16;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FOV: [[f32; 4]; 2] = [[-1.15, 1.0, 1.11, -1.19], [-1.0, 1.15, 1.11, -1.19]];

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("snailxr-sswrec-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn frame(i: u64, render_ns: u64, width: u32, height: u32) -> SswRecordFrame {
        let luma = (0..width * height)
            .map(|p| ((p % width + p / width + i as u32 * 3) % 251) as u8)
            .collect();
        SswRecordFrame {
            frame_id: 10 + i,
            render_ns,
            config_revision: 2,
            reference_space_generation: 1,
            position: [0.0, 1.6, 0.0],
            orientation: [0.0, 0.2, 0.0, 0.9],
            width,
            height,
            luma,
        }
    }

    fn request(dir: &Path, seconds: u32) -> SswRecordRequest {
        SswRecordRequest {
            dir: dir.to_owned(),
            seconds,
            delay_seconds: 0,
        }
    }

    #[test]
    fn halving_averages_each_eye_separately() {
        // 8×2 SBS: left eye columns 0..4, right eye 4..8.
        let luma = [
            0, 10, 100, 100, 200, 202, 7, 7, //
            20, 30, 100, 100, 200, 202, 7, 9,
        ];
        let (out, w, h) = halve_sbs_luma(&luma, 8, 2);
        assert_eq!((w, h), (4, 1));
        assert_eq!(out, [15, 100, 201, 8]);
        // Odd eye widths drop the last column of each eye.
        let (out, w, h) = halve_sbs_luma(&[1; 12 * 4], 12, 4);
        assert_eq!((w, h, out.len()), (6, 2, 12));
    }

    #[test]
    fn records_format_v1_and_stops_at_the_target() {
        let dir = temp_dir("v1");
        let mut rec = SswRecorder::start(&request(&dir, 1), 3, FOV).unwrap();
        let now = Instant::now();
        for i in 0..5 {
            if rec.wants_frame(now) {
                rec.push(frame(i, 1_000 + i * 100, 16, 8));
            }
        }
        assert!(rec.is_closed());
        drop(rec); // joins the writer
        let manifest = fs::read_to_string(dir.join("manifest.txt")).unwrap();
        let lines: Vec<&str> = manifest.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(lines[0], SSW_RECORDING_MAGIC);
        assert_eq!(lines[1], "plane_scale 2");
        assert_eq!(lines[2], "eye 0 4 4 -1.15 1 1.11 -1.19");
        assert_eq!(lines[3], "eye 1 4 4 -1 1.15 1.11 -1.19");
        assert_eq!(lines.len(), 4 + 3, "1 s × 3 Hz");
        let fields: Vec<&str> = lines[5].split_whitespace().collect();
        assert_eq!(&fields[..5], ["frame", "000001.pgm", "11", "1100", "2"]);
        let q: Vec<f32> = fields[9..].iter().map(|v| v.parse().unwrap()).collect();
        assert!((q.iter().map(|v| v * v).sum::<f32>() - 1.0).abs() < 1e-5);
        let pgm = fs::read(dir.join("000002.pgm")).unwrap();
        assert!(pgm.starts_with(b"P5\n8 4\n255\n"));
        assert_eq!(pgm.len(), b"P5\n8 4\n255\n".len() + 32);
        assert!(!dir.join("000003.pgm").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn delay_counts_from_the_first_game_frame() {
        let dir = temp_dir("delay");
        let mut req = request(&dir, 1);
        req.delay_seconds = 2;
        let mut rec = SswRecorder::start(&req, 2, FOV).unwrap();
        let t0 = Instant::now();
        assert!(!rec.wants_frame(t0));
        assert_eq!(rec.status().phase, SswRecordPhase::Waiting);
        assert!(!rec.wants_frame(t0 + Duration::from_millis(1_999)));
        assert!(rec.wants_frame(t0 + Duration::from_secs(2)));
        assert_eq!(rec.status().phase, SswRecordPhase::Recording);
        drop(rec);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn repeated_poses_are_skipped_and_resizes_stop() {
        let dir = temp_dir("stop");
        let mut rec = SswRecorder::start(&request(&dir, 10), 10, FOV).unwrap();
        let now = Instant::now();
        assert!(rec.wants_frame(now));
        rec.push(frame(0, 500, 16, 8));
        rec.push(frame(1, 500, 16, 8));
        rec.push(frame(2, 600, 16, 8));
        rec.push(frame(3, 700, 24, 8));
        assert!(rec.is_closed());
        let status = rec.status();
        assert_eq!(status.queued_frames, 2);
        assert_eq!(status.skipped_same_pose, 1);
        assert!(matches!(&status.phase, SswRecordPhase::Stopped(r) if r.contains("24x8")));
        drop(rec);
        let manifest = fs::read_to_string(dir.join("manifest.txt")).unwrap();
        assert_eq!(
            manifest.lines().filter(|l| l.starts_with("frame ")).count(),
            2
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_a_non_empty_directory_and_bad_lengths() {
        let dir = temp_dir("busy");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("old.pgm"), b"x").unwrap();
        let error = SswRecorder::start(&request(&dir, 1), 72, FOV)
            .err()
            .unwrap();
        assert!(error.contains("not empty"), "{error}");
        assert!(SswRecorder::start(&request(&dir, 0), 72, FOV).is_err());
        assert!(SswRecorder::start(&request(&dir, 61), 72, FOV).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
