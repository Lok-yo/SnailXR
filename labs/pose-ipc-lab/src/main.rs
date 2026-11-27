use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use snail_core::{
    ClockDomain, DurationNs, Pose, PoseComponentState, PoseSample, PoseValidity,
    ReferenceSpaceGeneration, SessionId, TimestampNs,
};
use snail_local_ipc::{
    serve_connection, InvalidationReason, LatestPoseSlot, PoseClient, PoseCursor, PoseIpcListener,
    PoseReplyState, PoseSource, PoseUpdate, ServerEpoch, SystemMonotonicClock,
};

fn main() {
    if let Err(error) = run() {
        eprintln!("pose-ipc-lab error: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args().skip(1);
    match arguments.next().as_deref() {
        Some("serve") => {
            let path = parse_path(arguments.next())?;
            let sample_count = parse_nonzero_u32(arguments.next(), "sample count")?;
            let interval_ms = parse_nonzero_u64(arguments.next(), "publish interval")?;
            reject_extra(arguments)?;
            serve(path, sample_count, Duration::from_millis(interval_ms))
        }
        Some("consume") => {
            let path = parse_path(arguments.next())?;
            let request_count = parse_nonzero_u32(arguments.next(), "request count")?;
            let interval_ms = parse_nonzero_u64(arguments.next(), "poll interval")?;
            reject_extra(arguments)?;
            consume(path, request_count, Duration::from_millis(interval_ms))
        }
        _ => Err(usage().into()),
    }
}

fn serve(
    path: PathBuf,
    sample_count: u32,
    publish_interval: Duration,
) -> Result<(), Box<dyn std::error::Error>> {
    let listener = PoseIpcListener::bind(&path)?;
    println!("READY socket={}", path.display());
    use std::io::Write as _;
    std::io::stdout().flush()?;

    let stream = listener.accept()?;
    let slot = Arc::new(LatestPoseSlot::default());
    let publisher_slot = Arc::clone(&slot);
    let publisher =
        thread::spawn(move || publish_samples(&publisher_slot, sample_count, publish_interval));
    let epoch = ServerEpoch::generate()?;
    let report = serve_connection(stream, epoch, &slot)?;
    let published = publisher
        .join()
        .map_err(|_| io::Error::other("synthetic publisher panicked"))??;
    let stats = slot.stats();
    println!(
        "server requests={} replies={} published={} replaced={} busy_writes={} busy_reads={} epoch={:02x?}",
        report.requests,
        report.updated + report.unchanged + report.no_sample + report.invalidated + report.busy,
        published,
        stats.replaced,
        stats.busy_writes,
        stats.busy_reads,
        epoch.as_bytes(),
    );
    Ok(())
}

fn publish_samples(
    slot: &LatestPoseSlot,
    sample_count: u32,
    interval: Duration,
) -> io::Result<u64> {
    let clock = SystemMonotonicClock;
    let mut published = 0_u64;
    for sequence in 0..sample_count {
        let now = clock.now()?;
        let update = synthetic_pose(sequence, now)?;
        slot.try_publish(update).map_err(io::Error::other)?;
        published = published.saturating_add(1);
        if sequence + 1 < sample_count {
            thread::sleep(interval);
        }
    }
    // Publish an explicit terminal state so a connected consumer never mistakes
    // the last finite test sample for a live stream.
    slot.try_invalidate(InvalidationReason::ServerStopping)
        .map_err(io::Error::other)?;
    Ok(published)
}

fn synthetic_pose(sequence: u32, now: TimestampNs) -> io::Result<PoseUpdate> {
    let next_display = now
        .checked_add(DurationNs::new(11_111_111))
        .ok_or_else(|| io::Error::other("synthetic display time overflow"))?;
    Ok(PoseUpdate {
        source: PoseSource::SyntheticAppSpace,
        source_space_id: 1,
        session_id: SessionId::new(1),
        sequence,
        reference_space_generation: ReferenceSpaceGeneration::INITIAL,
        clock_mapping_revision: 1,
        spatial_transform_revision: 1,
        // Synthetic input has no headset clock. Zero is explicitly tagged by
        // PoseSource::SyntheticAppSpace and is not real M6 provenance.
        observed_at_headset: TimestampNs::new(ClockDomain::Headset, 0),
        pose_time_headset: TimestampNs::new(ClockDomain::Headset, 0),
        target_display_time_headset: TimestampNs::new(ClockDomain::Headset, 0),
        received_at_pc: now,
        observed_at_pc: now,
        pose_time_pc: now,
        target_display_time_pc: next_display,
        mapping_uncertainty: DurationNs::ZERO,
        head: PoseSample {
            pose: Pose {
                position: [sequence as f32 * 0.001, 0.0, 0.0],
                ..Pose::IDENTITY
            },
            validity: PoseValidity {
                position: PoseComponentState::Tracked,
                orientation: PoseComponentState::Tracked,
                linear_velocity_valid: true,
                angular_velocity_valid: true,
            },
            predicted: true,
        },
    })
}

fn consume(
    path: PathBuf,
    request_count: u32,
    poll_interval: Duration,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut client = PoseClient::connect(path)?;
    client.set_read_timeout(Some(Duration::from_secs(2)))?;
    client.set_write_timeout(Some(Duration::from_secs(2)))?;
    let clock = SystemMonotonicClock;
    let mut cursor = PoseCursor::EMPTY;
    let mut requests = 0_u64;
    let mut updated = 0_u64;
    let mut unchanged = 0_u64;
    let mut no_sample = 0_u64;
    let mut invalidated = 0_u64;
    let mut busy = 0_u64;
    let mut skipped_updates = 0_u64;
    let mut max_sample_age_ns = 0_u64;
    let mut last_sequence = None;

    for index in 0..request_count {
        let reply = client.request_latest(cursor)?;
        requests = requests.saturating_add(1);
        match reply.state {
            PoseReplyState::Updated(update) => {
                updated = updated.saturating_add(1);
                observe_sequence(update.sequence, &mut last_sequence, &mut skipped_updates);
                record_age(update, &clock, &mut max_sample_age_ns)?;
            }
            PoseReplyState::Unchanged(update) => {
                unchanged = unchanged.saturating_add(1);
                record_age(update, &clock, &mut max_sample_age_ns)?;
            }
            PoseReplyState::NoSample => no_sample = no_sample.saturating_add(1),
            PoseReplyState::Invalidated(_) => invalidated = invalidated.saturating_add(1),
            PoseReplyState::Busy => busy = busy.saturating_add(1),
        }
        cursor = cursor.after(reply);
        if index + 1 < request_count {
            thread::sleep(poll_interval);
        }
    }

    println!(
        "client requests={requests} updated={updated} unchanged={unchanged} no_sample={no_sample} invalidated={invalidated} busy={busy} skipped_updates={skipped_updates} max_sample_age_ns={max_sample_age_ns} last_sequence={last_sequence:?}"
    );
    Ok(())
}

fn observe_sequence(sequence: u32, last: &mut Option<u32>, skipped: &mut u64) {
    if let Some(previous) = *last {
        let difference = sequence.wrapping_sub(previous);
        if difference > 1 && difference < (1 << 31) {
            *skipped = skipped.saturating_add(u64::from(difference - 1));
        }
    }
    *last = Some(sequence);
}

fn record_age(
    update: PoseUpdate,
    clock: &SystemMonotonicClock,
    maximum: &mut u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let now = clock.now()?;
    let age = now
        .checked_duration_since(update.pose_time_pc)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    *maximum = (*maximum).max(age);
    Ok(())
}

fn parse_path(value: Option<String>) -> Result<PathBuf, Box<dyn std::error::Error>> {
    value.map(PathBuf::from).ok_or_else(|| usage().into())
}

fn parse_nonzero_u32(
    value: Option<String>,
    label: &'static str,
) -> Result<u32, Box<dyn std::error::Error>> {
    let parsed = value
        .ok_or_else(usage)?
        .parse::<u32>()
        .map_err(|_| format!("invalid {label}"))?;
    if parsed == 0 || parsed > 100_000 {
        return Err(format!("{label} must be between 1 and 100000").into());
    }
    Ok(parsed)
}

fn parse_nonzero_u64(
    value: Option<String>,
    label: &'static str,
) -> Result<u64, Box<dyn std::error::Error>> {
    let parsed = value
        .ok_or_else(usage)?
        .parse::<u64>()
        .map_err(|_| format!("invalid {label}"))?;
    if parsed == 0 || parsed > 1_000 {
        return Err(format!("{label} must be between 1 and 1000 ms").into());
    }
    Ok(parsed)
}

fn reject_extra(
    mut arguments: impl Iterator<Item = String>,
) -> Result<(), Box<dyn std::error::Error>> {
    if arguments.next().is_some() {
        return Err(usage().into());
    }
    Ok(())
}

fn usage() -> String {
    "usage:\n  pose-ipc-lab serve <socket-path> <sample-count:1..100000> <publish-interval-ms:1..1000>\n  pose-ipc-lab consume <socket-path> <request-count:1..100000> <poll-interval-ms:1..1000>".to_owned()
}
