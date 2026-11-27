//! Quality guards over the built-in scenes and the recording format. Sizes
//! are small so the debug build stays fast; `ssw-lab` itself defaults to
//! larger frames.

use ssw_lab::run::{run_sequence, summarize, Cadence, LabConfig, Outcome, Summary};
use ssw_lab::scenes::catalog;
use ssw_lab::{Recording, RecordingWriter, Sequence, SyntheticSequence};

const SIZE: (usize, usize) = (128, 136);
const FRAMES: usize = 18;

fn scene(name: &str, eyes: usize) -> SyntheticSequence {
    let spec = catalog(SIZE.0, FRAMES)
        .into_iter()
        .find(|s| s.name == name)
        .unwrap();
    SyntheticSequence::new(spec, eyes, SIZE.0, SIZE.1, FRAMES).unwrap()
}

fn lab(name: &str, cadence: Cadence) -> Summary {
    let config = LabConfig {
        cadence,
        ..LabConfig::default()
    };
    let sequence = scene(name, 1);
    let summary = summarize(name, &run_sequence(&sequence, &config).unwrap());
    println!(
        "{name:<11} {cadence}: repeat {:.2} ATW {:.2} SSW {:.2} Δ{:+.2} p5 {:+.2} cuts {} worse {}",
        summary.repeat.psnr,
        summary.atw.psnr,
        summary.ssw.psnr,
        summary.delta_psnr(),
        summary.delta_p5,
        summary.scene_cuts,
        summary.worse_frames
    );
    summary
}

#[test]
fn no_motion_and_head_rotation_only_cost_nothing() {
    let s = lab("static", Cadence::Half);
    assert_eq!(s.synthesized, s.frames);
    assert_eq!((s.repeat.psnr, s.atw.psnr, s.ssw.psnr), (60.0, 60.0, 60.0));

    // Pure head rotation is ATW's job; the head-compensated field must be
    // (nearly) zero and SSW must not change the result.
    let s = lab("yaw", Cadence::Half);
    assert!(s.atw.psnr > s.repeat.psnr + 8.0);
    assert!(s.delta_psnr().abs() < 0.2, "{}", s.delta_psnr());
    assert_eq!(s.worse_frames, 0);
}

/// Smallest mean gain over ATW accepted on moving content at the test size
/// (the default 192×208 run gains 4.5–6 dB).
const MIN_GAIN_DB: f64 = 1.5;

#[test]
fn moving_content_beats_reprojection_in_both_cadences() {
    for name in ["object", "yaw-object", "crossing", "orbit"] {
        for cadence in [Cadence::Half, Cadence::Drop(3)] {
            let s = lab(name, cadence);
            assert_eq!(s.synthesized, s.frames, "{name} {cadence}");
            assert!(
                s.delta_psnr() > MIN_GAIN_DB,
                "{name} {cadence}: Δ {:.2}",
                s.delta_psnr()
            );
            assert!(s.ssw.ssim > s.atw.ssim, "{name} {cadence}");
            assert_eq!(s.worse_frames, 0, "{name} {cadence}");
            assert!(s.bytes_p95 < 1_352, "{name}: one chunk per field");
        }
    }
}

#[test]
fn scene_cut_falls_back_to_reprojection() {
    let s = lab("cut", Cadence::Half);
    assert_eq!(s.scene_cuts, 1);
    assert_eq!(s.worse_frames, 0);
    assert!(s.delta_psnr() > 2.0);
}

#[test]
fn tiny_budget_coarsens_then_drops_the_field() {
    let sequence = scene("crossing", 1);
    let run = |kbps| {
        let config = LabConfig {
            budget_kbps: kbps,
            ..LabConfig::default()
        };
        summarize("crossing", &run_sequence(&sequence, &config).unwrap())
    };
    let roomy = run(2_000);
    assert_eq!(roomy.coarsened, 0);
    // ~27.8 ms per field: 40 kbps ≈ 138 B, below the block-16 field but
    // enough at block 32; 4 kbps (14 B) fits nothing.
    let tight = run(40);
    assert!(tight.coarsened > 0 && tight.synthesized > 0, "{tight:?}");
    assert!(tight.bytes_p95 <= 138);
    let starved = run(4);
    assert_eq!(starved.synthesized, 0);
    assert_eq!(starved.over_budget, starved.frames);
    assert_eq!(starved.ssw, starved.atw);
}

#[test]
fn recording_round_trip_reproduces_the_synthetic_run() {
    let synthetic = scene("yaw-object", 2);
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("ssw-lab-roundtrip");
    let _ = std::fs::remove_dir_all(&dir);
    let mut writer =
        RecordingWriter::create(&dir, synthetic.plane_scale(), synthetic.eyes()).unwrap();
    for (i, meta) in synthetic.frames().iter().enumerate() {
        let planes = synthetic.load(i).unwrap();
        let views: Vec<_> = planes.iter().map(|p| p.view()).collect();
        writer.push(meta, &views).unwrap();
    }
    assert_eq!(writer.finish().unwrap(), FRAMES);

    let recording = Recording::open(&dir).unwrap();
    assert_eq!(recording.eyes(), synthetic.eyes());
    assert_eq!(recording.plane_scale(), 2);
    for (a, b) in recording.frames().iter().zip(synthetic.frames()) {
        assert_eq!(
            (a.frame_id, a.render_ns, a.config_revision),
            (b.frame_id, b.render_ns, b.config_revision)
        );
        // Orientation goes through text with full f32 precision.
        assert!(a
            .orientation
            .0
            .iter()
            .zip(b.orientation.0)
            .all(|(x, y)| (x - y).abs() < 1e-6));
    }
    assert_eq!(recording.load(5).unwrap(), synthetic.load(5).unwrap());

    let config = LabConfig::default();
    let from_disk = run_sequence(&recording, &config).unwrap();
    let in_memory = run_sequence(&synthetic, &config).unwrap();
    assert_eq!(from_disk.len(), in_memory.len());
    for (a, b) in from_disk.iter().zip(&in_memory) {
        assert_eq!(
            (a.index, a.outcome, a.field_bytes),
            (b.index, b.outcome, b.field_bytes)
        );
        assert!((a.ssw.psnr - b.ssw.psnr).abs() < 0.05, "{a:?} vs {b:?}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn recentering_resets_estimation() {
    // A reference-space change between real frames 8 and 10 leaves frame 11
    // (pair 8 → 10) without a field; later frames recover.
    struct Recentered(SyntheticSequence, Vec<ssw_lab::FrameMeta>);
    impl Sequence for Recentered {
        fn name(&self) -> &str {
            "recentered"
        }
        fn plane_scale(&self) -> u8 {
            2
        }
        fn eyes(&self) -> &[snail_ssw::EyeIntrinsics] {
            self.0.eyes()
        }
        fn frames(&self) -> &[ssw_lab::FrameMeta] {
            &self.1
        }
        fn load(&self, i: usize) -> Result<Vec<snail_ssw::Plane>, ssw_lab::LabError> {
            self.0.load(i)
        }
    }
    let base = scene("object", 1);
    let mut frames = base.frames().to_vec();
    for f in &mut frames[10..] {
        f.reference_space_generation = 2;
    }
    let results = run_sequence(&Recentered(base, frames), &LabConfig::default()).unwrap();
    let outcome = |i| results.iter().find(|r| r.index == i).unwrap().outcome;
    assert_eq!(outcome(11), Outcome::NoField);
    assert_eq!(outcome(9), Outcome::Synthesized { coarsened: 0 });
    assert_eq!(outcome(13), Outcome::Synthesized { coarsened: 0 });
}
