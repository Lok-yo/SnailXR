//! Separate-process declared references, not a physical Quest calibration.
use super::*;
use snail_core::{DurationNs, Pose, PoseComponentState, ReferenceSpaceGeneration};
use snail_local_ipc::SystemMonotonicClock;
use snail_openxr_provider::{
    app_space_binding, calibration_status, CalibrationWorker, CalibrationWorkerConfig,
};
use snail_runtime::{AppAnchor, TrackingSink};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};

pub(super) fn fixture(socket: &str) -> Result<(), String> {
    let service = snail_server::CalibrationIpcService::bind(socket).map_err(|e| e.to_string())?;
    let mailbox = service.mailbox();
    let mut sink = snail_server::CalibrationTrackingSink::new(mailbox.clone(), 1)
        .map_err(|e| e.to_string())?;
    // This input thread is test-process-only and never belongs to a provider or
    // server library. Process lifetime is finite even if its parent disappears.
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        loop {
            let mut byte = [0; 1];
            match input.read(&mut byte) {
                Ok(0) | Err(_) => {
                    let _ = send.try_send(b'q');
                    break;
                }
                Ok(_) => {
                    let _ = send.try_send(byte[0]);
                }
            }
        }
    });
    println!(
        "READY declared-calibration-fixture epoch={:?}",
        service.epoch()
    );
    std::io::stdout().flush().map_err(|e| e.to_string())?;
    let started = Instant::now();
    let mut sequence = 0_u32;
    let mut generation = 1_u32;
    let mut mapping_revision = 1_u64;
    let mut inferred = false;
    let mut uncertain = false;
    let mut calibration_requested = false;
    while started.elapsed() < Duration::from_secs(12) {
        if let Ok(command) = receive.try_recv() {
            match command {
                b'c' => calibration_requested = true,
                b'g' => {
                    generation += 1;
                    mapping_revision += 1;
                }
                b'm' => mapping_revision += 1,
                b'i' => inferred = true,
                b'u' => uncertain = true,
                b't' => {
                    inferred = false;
                    uncertain = false;
                }
                b'q' => break,
                _ => return Err("unknown fixture command".into()),
            }
        }
        let mut raw = super::calibration::sample(sequence)?;
        sequence = sequence.wrapping_add(1);
        raw.mapping_revision = mapping_revision;
        raw.source.reference_space_generation =
            ReferenceSpaceGeneration::new(generation).ok_or("generation overflow")?;
        if inferred {
            raw.source.head.validity.position = PoseComponentState::Valid;
        }
        if uncertain {
            raw.mapping_uncertainty = DurationNs::new(2_000_001);
        }
        sink.try_submit_tracking(raw);
        if calibration_requested {
            if let Ok(Some(binding)) = mailbox.negotiated_target() {
                let revision = mailbox
                    .last_control_revision()
                    .map_err(|e| e.to_string())?
                    .checked_add(1)
                    .ok_or("spatial revision exhausted")?;
                let s = std::f32::consts::FRAC_1_SQRT_2;
                let anchor = AppAnchor {
                    binding,
                    pose: Pose {
                        position: [0.0, 1.7, -0.5],
                        orientation: [0.0, s, 0.0, s],
                        ..Pose::IDENTITY
                    },
                    pose_time_pc: raw.pose_time_pc,
                };
                if mailbox
                    .request_calibration(
                        anchor,
                        revision,
                        SystemMonotonicClock.now().map_err(|e| e.to_string())?,
                    )
                    .is_ok()
                {
                    calibration_requested = false;
                    println!(
                        "EXPLICIT_FIXTURE_CONTROL revision={revision} generation={generation}"
                    );
                    std::io::stdout().flush().map_err(|e| e.to_string())?;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let report = service.shutdown().map_err(|e| e.to_string())?;
    println!("FIXTURE_STOP source={:?} service={report:?}", sink.report());
    Ok(())
}

struct Directory(PathBuf);
impl Directory {
    fn new() -> Result<Self, String> {
        let epoch = snail_local_ipc::ServerEpoch::generate().map_err(|e| e.to_string())?;
        let suffix = u128::from_le_bytes(epoch.as_bytes());
        let path =
            std::env::temp_dir().join(format!("snailxr-cal-ipc-{}-{suffix:x}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| e.to_string())?;
        Ok(Self(path))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}
struct Fixture {
    child: Child,
    input: ChildStdin,
    socket: PathBuf,
}
impl Fixture {
    fn start(socket: &Path) -> Result<Self, String> {
        let mut child = Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
            .arg("calibration-ipc-fixture")
            .arg(socket)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let input = child.stdin.take().ok_or("missing fixture control stdin")?;
        Ok(Self {
            child,
            input,
            socket: socket.to_owned(),
        })
    }
    fn command(&mut self, command: u8) -> Result<(), String> {
        self.input.write_all(&[command]).map_err(|e| e.to_string())
    }
    fn kill(&mut self) -> Result<(), String> {
        let owned = std::fs::symlink_metadata(&self.socket).ok();
        self.child.kill().map_err(|e| e.to_string())?;
        self.child.wait().map_err(|e| e.to_string())?;
        // A killed process cannot run its socket guard. Remove only its observed
        // socket inode, not any replacement or arbitrary entry in the directory.
        if let Some(owned) = owned {
            if std::fs::symlink_metadata(&self.socket).is_ok_and(|m| {
                m.file_type().is_socket() && m.dev() == owned.dev() && m.ino() == owned.ino()
            }) {
                std::fs::remove_file(&self.socket).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.kill();
        }
    }
}

fn wait(label: &str, mut predicate: impl FnMut() -> Result<bool, String>) -> Result<(), String> {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(2) {
        if predicate()? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Err(format!("timed out waiting for {label}"))
}
fn views(app: &Application) -> Result<(xr::ViewStateFlags, [xr::View; 2]), String> {
    let time = SystemMonotonicClock
        .now()
        .map_err(|e| e.to_string())?
        .checked_add(DurationNs::new(10_000_000))
        .ok_or("PC time overflow")?;
    app.views_in(app.space, xr::Time::from_nanos(time.as_nanos() as i64))
}
fn wait_flags(
    app: &Application,
    label: &str,
    predicate: impl Fn(xr::ViewStateFlags) -> bool,
) -> Result<(), String> {
    wait(label, || match views(app) {
        Ok((flags, _)) => Ok(predicate(flags)),
        Err(error) if error.contains("ERROR_RUNTIME_FAILURE") => Ok(false),
        Err(error) => Err(error),
    })
}
fn wait_revision(app: &Application, revision: u64) -> Result<(), String> {
    wait("explicit spatial revision", || {
        match calibration_status(app.session) {
            Ok(status) => Ok(status.active && status.last_installed_revision == revision),
            Err(xr::Result::ERROR_RUNTIME_FAILURE) => Ok(false),
            Err(error) => Err(format!("{error:?}")),
        }
    })
}
fn destroy_space(app: &Application, target: xr::Space) -> Result<(), String> {
    let destroy: xr::pfn::DestroySpace = app.command(c"xrDestroySpace")?;
    wait("target destruction", || {
        // SAFETY: live caller-owned space; a Busy result leaves the handle valid for retry.
        let result = unsafe { destroy(target) };
        if result == xr::Result::ERROR_RUNTIME_FAILURE {
            return Ok(false);
        }
        success(result)?;
        Ok(true)
    })
}
pub(super) fn run() -> Result<(), String> {
    let directory = Directory::new()?;
    let socket = directory.0.join("cal.sock");
    let mut source = Fixture::start(&socket)?;
    let app = Application::new(None)?;
    app.begin(true)?;
    // Losing a native target must terminate even if no publisher ever answers.
    let absent_target = app.new_space_at(xr::ReferenceSpaceType::LOCAL, [0.0; 3])?;
    let mut invalid_config = CalibrationWorkerConfig::new(&socket);
    invalid_config.poll_interval = Duration::from_nanos(1);
    check(
        CalibrationWorker::start(app.session, absent_target, invalid_config).is_err(),
        "sub-millisecond polling accepted despite the worker's bounds",
    )?;
    let mut absent_worker = CalibrationWorker::start(
        app.session,
        absent_target,
        CalibrationWorkerConfig::new(directory.0.join("absent.sock")),
    )
    .map_err(|e| e.to_string())?;
    wait("unreachable publisher", || {
        Ok(absent_worker.report().io_errors > 0)
    })?;
    destroy_space(&app, absent_target)?;
    wait("terminated disconnected target worker", || {
        Ok(!absent_worker.is_running())
    })?;
    absent_worker.stop();
    let target = app.new_space_at(xr::ReferenceSpaceType::LOCAL, [2.0, 0.0, 3.0])?;
    let binding = app_space_binding(app.session, target).map_err(|e| format!("{e:?}"))?;
    let mut worker =
        CalibrationWorker::start(app.session, target, CalibrationWorkerConfig::new(&socket))
            .map_err(|e| e.to_string())?;
    check(
        CalibrationWorker::start(app.session, target, CalibrationWorkerConfig::new(&socket))
            .is_err(),
        "a second worker claimed the session",
    )?;
    wait("raw input before control", || {
        Ok(worker.report().samples_rejected > 0)
    })?;
    wait_flags(&app, "no first-packet/synthetic activation", |f| {
        f == xr::ViewStateFlags::EMPTY
    })?;
    source.command(b'c')?;
    wait_revision(&app, 1)?;
    let tracked = xr::ViewStateFlags::POSITION_TRACKED | xr::ViewStateFlags::ORIENTATION_TRACKED;
    wait_flags(&app, "calibrated stereo", |f| f.contains(tracked))?;
    let mut snapshot = None;
    wait("calibrated stereo snapshot", || match views(&app) {
        Ok((flags, eyes)) if flags.contains(tracked) => {
            snapshot = Some(eyes);
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(error) if error.contains("ERROR_RUNTIME_FAILURE") => Ok(false),
        Err(error) => Err(error),
    })?;
    let eyes = snapshot.ok_or("no tracked stereo snapshot")?;
    check(
        (eyes[0].pose.position.x - 2.0).abs() < 0.00001
            && (eyes[0].pose.position.y - 1.7).abs() < 0.00001
            && (eyes[0].pose.position.z - 2.532).abs() < 0.00001
            && (eyes[1].pose.position.z - 2.468).abs() < 0.00001,
        "remote stereo differs from declared transform",
    )?;
    source.command(b'm')?;
    wait("clock revision independent", || {
        Ok(worker.report().last_mapping_revision == 2)
    })?;
    wait_revision(&app, 1)?;
    source.command(b'i')?;
    wait_flags(&app, "inferred position preserved", |f| {
        f.contains(xr::ViewStateFlags::POSITION_VALID)
            && !f.contains(xr::ViewStateFlags::POSITION_TRACKED)
            && f.contains(xr::ViewStateFlags::ORIENTATION_TRACKED)
    })?;
    source.command(b'u')?;
    wait_flags(&app, "uncertain input rejected", |f| {
        f == xr::ViewStateFlags::EMPTY
    })?;
    wait_revision(&app, 1)?; // Temporal loss clears a sample, not spatial correspondence.
    source.command(b't')?;
    wait_flags(&app, "fresh input recovery", |f| f.contains(tracked))?;
    source.command(b'g')?;
    wait(
        "source generation revocation",
        || match calibration_status(app.session) {
            Ok(s) => Ok(!s.active),
            Err(xr::Result::ERROR_RUNTIME_FAILURE) => Ok(false),
            Err(e) => Err(format!("{e:?}")),
        },
    )?;
    wait_flags(&app, "recenter requires explicit rebind", |f| {
        f == xr::ViewStateFlags::EMPTY
    })?;
    source.command(b'c')?;
    wait_revision(&app, 2)?;
    wait_flags(&app, "fresh source rebind", |f| f.contains(tracked))?;
    source.kill()?;
    wait_flags(&app, "publisher death fails closed", |f| {
        f == xr::ViewStateFlags::EMPTY
    })?;
    wait(
        "publisher disconnect revocation",
        || match calibration_status(app.session) {
            Ok(s) => Ok(!s.active),
            Err(xr::Result::ERROR_RUNTIME_FAILURE) => Ok(false),
            Err(e) => Err(format!("{e:?}")),
        },
    )?;
    let connections = worker.report().connections;
    source = Fixture::start(&socket)?;
    wait("publisher restart", || {
        Ok(worker.report().connections > connections && worker.report().replies > 0)
    })?;
    wait_flags(&app, "restart does not restore calibration", |f| {
        f == xr::ViewStateFlags::EMPTY
    })?;
    source.command(b'c')?;
    wait_revision(&app, 3)?;
    wait_flags(&app, "explicit publisher rebind", |f| f.contains(tracked))?;
    destroy_space(&app, target)?;
    wait_flags(&app, "target destruction clears views", |f| {
        f == xr::ViewStateFlags::EMPTY
    })?;
    wait("terminated target worker", || Ok(!worker.is_running()))?;
    let replacement = app.new_space_at(xr::ReferenceSpaceType::LOCAL, [2.0, 0.0, 3.0])?;
    let mut replacement_worker = None;
    wait(
        "old worker releases only its own claim",
        || match CalibrationWorker::start(
            app.session,
            replacement,
            CalibrationWorkerConfig::new(&socket),
        ) {
            Ok(w) => {
                replacement_worker = Some(w);
                Ok(true)
            }
            Err(e)
                if e.to_string().contains("ERROR_LIMIT_REACHED")
                    || e.to_string().contains("ERROR_RUNTIME_FAILURE") =>
            {
                Ok(false)
            }
            Err(e) => Err(e.to_string()),
        },
    )?;
    let mut replacement_worker = replacement_worker.ok_or("no replacement worker")?;
    let next = app_space_binding(app.session, replacement).map_err(|e| format!("{e:?}"))?;
    check(
        next.space_id != binding.space_id,
        "logical target ID reused",
    )?;
    wait("replacement connection", || {
        Ok(replacement_worker.report().replies > 0)
    })?;
    wait_flags(&app, "replacement requires fresh control", |f| {
        f == xr::ViewStateFlags::EMPTY
    })?;
    source.command(b'c')?;
    wait_revision(&app, 4)?;
    wait_flags(&app, "replacement calibrated", |f| f.contains(tracked))?;
    worker.stop(); // The old, already-ended worker must not revoke this replacement.
    wait_revision(&app, 4)?;
    check(
        CalibrationWorker::start(
            app.session,
            replacement,
            CalibrationWorkerConfig::new(&socket),
        )
        .is_err(),
        "old stop released the replacement's claim",
    )?;
    wait_flags(&app, "old handle cannot invalidate replacement", |f| {
        f.contains(tracked)
    })?;
    let first_report = worker.report();
    replacement_worker.stop();
    wait_flags(&app, "explicit worker stop never falls back", |f| {
        f == xr::ViewStateFlags::EMPTY
    })?;
    source.command(b'q')?;
    let status = source.child.wait().map_err(|e| e.to_string())?;
    check(status.success(), "fixture did not stop cleanly")?;
    println!("CALIBRATION_IPC_CHECK passed: explicit control; real own-provider stereo callbacks; clock/spatial independence; inferred flags; uncertain rejection; source generation rebind; publisher death/restart; disconnected target destruction; target replacement; old worker isolation. first={first_report:?} replacement={:?}. Physical Quest alignment NOT validated.", replacement_worker.report());
    Ok(())
}
