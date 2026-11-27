//! Explicit native hardware check, never run by default host tests.
use snail_core::{ClockDomain, FrameId};
use snail_gpu::{
    verify_avc_bt709_vui, verify_finite_avc_decode, EncoderFrame, EncoderReport,
    HardwareAvcBackend, StreamingAvcEncoder,
};
use snail_local_ipc::SystemMonotonicClock;
use std::time::{Duration, Instant};

pub fn run(backend: HardwareAvcBackend) -> Result<(), String> {
    run_dimensions(backend, 128, 64)
}

pub fn run_stereo(backend: HardwareAvcBackend) -> Result<(), String> {
    run_dimensions(backend, 640, 360)
}

fn run_dimensions(backend: HardwareAvcBackend, width: u32, height: u32) -> Result<(), String> {
    let selected_backend = format!("{backend:?}");
    let mut encoder =
        StreamingAvcEncoder::start(backend.clone(), width, height, Duration::from_secs(3))?;
    let plane = width as usize * height as usize;
    let mut durations = [0u64; 24];
    let mut originals = Vec::with_capacity(4);
    let mut units = Vec::with_capacity(4);
    for (index, latency) in durations.iter_mut().enumerate() {
        let id = FrameId::new(3 + 2 * index as u64);
        let source_time = SystemMonotonicClock.now().map_err(|e| e.to_string())?;
        let mut nv12 = vec![32 + (index % 4) as u8 * 16; plane];
        nv12.extend(std::iter::repeat_n(128, plane / 2));
        if index < 4 {
            originals.push(EncoderFrame {
                frame_id: id,
                source_time,
                nv12: nv12.clone(),
            });
        }
        if !encoder.try_submit(EncoderFrame {
            frame_id: id,
            source_time,
            nv12,
        })? {
            return Err("single-credit serial submission unexpectedly busy".into());
        }
        let started = Instant::now();
        let unit = loop {
            if let Some(unit) = encoder.poll()? {
                break unit;
            }
            encoder.wait_for_progress()?;
        };
        *latency = started
            .elapsed()
            .as_nanos()
            .try_into()
            .map_err(|_| "credit time overflow")?;
        if unit.frame_id != id
            || unit.source_time != source_time
            || unit.source_time.domain() != ClockDomain::Pc
        {
            return Err("live hardware encoder changed source identity/time".into());
        }
        if index < 4 {
            units.push(unit);
        }
    }
    let report = encoder.report();
    let first_credit = durations[0];
    let mut steady = durations[1..].to_vec();
    steady.sort_unstable();
    verify_avc_bt709_vui(&units[0], Duration::from_secs(5))?;
    let max_error = verify_finite_avc_decode(
        &EncoderReport {
            backend,
            access_units: units,
            input_bytes: originals.iter().map(|f| f.nv12.len()).sum(),
            encoded_bytes: 0,
            finite_batch_time: Duration::ZERO,
        },
        width,
        height,
        &originals,
        Duration::from_secs(5),
    )?;
    if max_error > 8 || report.completed != 24 || report.credit_outstanding {
        return Err("persistent hardware output/decode/credit qualification failed".into());
    }
    println!("LIVE_ENCODER_CHECK passed: extent={width}x{height} {report:?}; first_credit_ns={first_credit} steady_p50_ns={} steady_p95_ns={} steady_p99_ns={} steady_max_ns={} decoded_max_error={max_error}; backend={selected_backend}, first_actual_idr_vui=BT709/limited/BT709-transfer/BT709-primaries, one credit, readiness-driven pump, AVI length framing and exact FrameId/PC time. NOT Quest/physical alignment/end-to-end latency.",
        steady[steady.len()/2], steady[steady.len()-2], steady[steady.len()-1], steady[steady.len()-1]);
    Ok(())
}
