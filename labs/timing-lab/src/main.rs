//! Deterministic SnailXR M3 timing experiments.

use snail_core::{ClockDomain, DurationNs, SessionId, TimestampNs};
use snail_timing::{
    check_deadline, AutoDrsConfig, AutoDrsController, ClockMapper, ClockSyncConfig,
    ClockSyncEstimator, ClockSyncSample, DeadlineStatus, DrsBudgetSample, ObserveOutcome,
};

const SESSION: SessionId = SessionId::new(1);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("SnailXR timing-lab: deterministic clock vectors");
    for scenario in scenarios() {
        let observation = scenario.sample.observe()?;
        let error = observation.offset_pc_to_headset.as_nanos() - scenario.true_offset;
        println!(
            "{:<18} offset={:>4} ns  rtt={:>3} ns  error={:>3} ns",
            scenario.name,
            observation.offset_pc_to_headset.as_nanos(),
            observation.rtt.as_nanos(),
            error,
        );
        assert_eq!(
            observation.offset_pc_to_headset.as_nanos(),
            scenario.expected_estimate
        );
    }

    let config = ClockSyncConfig::new(8, 3, DurationNs::new(10))?;
    let mut estimator = ClockSyncEstimator::new(ClockDomain::Pc, config);
    for (index, sample) in [
        sample(1_000, 902, 903, 1_005),
        sample(2_000, 1_901, 1_902, 2_004),
        sample(3_000, 2_902, 2_903, 3_005),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            estimator.observe(sample, pc_time(index as u64 + 10))?,
            ObserveOutcome::Accepted
        );
    }
    let outlier = estimator.observe(sample(4_000, 3_950, 3_951, 4_101), pc_time(20))?;
    assert!(matches!(outlier, ObserveOutcome::RejectedOutlier { .. }));

    let estimate = estimator
        .estimate()
        .ok_or("estimator did not publish after three valid samples")?;
    println!(
        "bounded estimator  offset={} ns  best_rtt={} ns  uncertainty={} ns  used={} rejected={}",
        estimate.offset_pc_to_headset.as_nanos(),
        estimate.best_rtt.as_nanos(),
        estimate.uncertainty.as_nanos(),
        estimate.samples_used,
        estimator.rejected_outliers(),
    );

    let mapper = ClockMapper::new(SESSION, estimate, DurationNs::new(100))?;
    let headset_target = TimestampNs::new(ClockDomain::Headset, 1_200);
    let pc_target = mapper.headset_to_pc(SESSION, headset_target, pc_time(21))?;
    let status = check_deadline(
        pc_time(1_000),
        pc_target,
        DurationNs::new(50),
        mapper.uncertainty(),
        DurationNs::new(10),
    )?;
    assert!(matches!(status, DeadlineStatus::OnTime { .. }));
    println!(
        "deadline check     target_pc={} ns  status={status:?}",
        pc_target.as_nanos()
    );

    run_auto_drs_simulation()?;

    Ok(())
}

fn run_auto_drs_simulation() -> Result<(), Box<dyn std::error::Error>> {
    let config = AutoDrsConfig::for_refresh_rate_millihz(90_000)?;
    let mut drs = AutoDrsController::new(config)?;
    let window = drs.config().window_frames;
    println!("SnailXR timing-lab: Auto-DRS 90 Hz simulation (window={window} frames)");

    let phases = [
        ("overload_a", 10_300_000_u64, false, 2_usize),
        ("cooldown_spike", 10_500_000, true, 3),
        ("overload_b", 10_300_000, false, 2),
        ("cooldown_2", 5_000_000, false, 3),
        ("empty_corner", 5_200_000, false, 4),
    ];

    for (label, work_ns, missed, windows) in phases {
        for _ in 0..windows {
            let mut last = None;
            for _ in 0..window {
                last = drs.observe(DrsBudgetSample::new(work_ns, missed));
            }
            if let Some(event) = last {
                println!("  [{label:<14}] {event}");
            }
        }
    }
    let report = drs.report();
    assert_eq!(report.downscales, 2);
    assert_eq!(report.upscales, 1);
    assert_eq!(report.final_scale.get(), 750);
    Ok(())
}

#[derive(Clone, Copy)]
struct Scenario {
    name: &'static str,
    sample: ClockSyncSample,
    true_offset: i64,
    expected_estimate: i64,
}

fn scenarios() -> [Scenario; 4] {
    [
        Scenario {
            name: "aligned",
            sample: sample(1_000, 1_002, 1_003, 1_005),
            true_offset: 0,
            expected_estimate: 0,
        },
        Scenario {
            name: "headset ahead",
            sample: sample(1_000, 902, 903, 1_005),
            true_offset: 100,
            expected_estimate: 100,
        },
        Scenario {
            name: "headset behind",
            sample: sample(1_000, 1_102, 1_103, 1_005),
            true_offset: -100,
            expected_estimate: -100,
        },
        Scenario {
            name: "asymmetric path",
            sample: sample(1_000, 901, 902, 1_007),
            true_offset: 100,
            expected_estimate: 102,
        },
    ]
}

fn sample(t1: u64, t2: u64, t3: u64, t4: u64) -> ClockSyncSample {
    ClockSyncSample::new(
        TimestampNs::new(ClockDomain::Headset, t1),
        TimestampNs::new(ClockDomain::Pc, t2),
        TimestampNs::new(ClockDomain::Pc, t3),
        TimestampNs::new(ClockDomain::Headset, t4),
    )
    .expect("built-in experiment uses valid domains and local ordering")
}

fn pc_time(nanos: u64) -> TimestampNs {
    TimestampNs::new(ClockDomain::Pc, nanos)
}
