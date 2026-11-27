//! Whole chain on the CPU: estimate on the PC → wire codec → headset mesh warp,
//! scored against the real frame that a half-rate game would have skipped.

use snail_ssw::testscene::Scene;
use snail_ssw::{
    decode_payload, encode_payload, estimate, mesh_warp, psnr, Encoding, EstimatorConfig, EyeInput,
    EyeIntrinsics, Quat,
};

#[test]
fn synthesized_frame_beats_repeating_the_last_one() {
    // ½-res luma of a 256×192 encoded eye, as the PC estimator sees it.
    let scene = Scene::object_over_background(128, 96);
    let previous = scene.render(0.0);
    let current = scene.render(1.0);
    let truth = scene.render(1.5);
    let config = EstimatorConfig::default();
    let estimate = estimate(
        &[EyeInput {
            previous: previous.view(),
            current: current.view(),
            intrinsics: EyeIntrinsics::symmetric(1.0, 128, 96),
        }],
        Quat::IDENTITY,
        Quat::IDENTITY,
        &config,
        None,
    )
    .unwrap();
    assert!(!estimate.scene_cut);

    let wire = encode_payload(&estimate.field, Encoding::DeltaZeroRun);
    assert!(wire.len() < 1_352, "fits one chunk: {}", wire.len());
    let received = decode_payload(estimate.field.shape(), Encoding::DeltaZeroRun, &wire).unwrap();
    assert_eq!(received, estimate.field);

    // Half a source interval later, on the ½-res plane (0.5 px per encoded px).
    let synthesized = mesh_warp(current.view(), &received, 0, 0.5, 0.5);
    let repeat = psnr(current.view(), truth.view(), 8);
    let ssw = psnr(synthesized.view(), truth.view(), 8);
    println!(
        "PSNR repeat {repeat:.2} dB, SSW {ssw:.2} dB, field {} B",
        wire.len()
    );
    assert!(
        ssw > repeat + 2.5,
        "ssw {ssw:.2} dB vs repeat {repeat:.2} dB"
    );
}
