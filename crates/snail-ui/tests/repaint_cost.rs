//! Pulso's region repaint (HUD-5): it must give the same pixels as a full
//! repaint, and cost less. The cost is printed by an ignored test:
//!
//! `cargo test --release -p snail-ui --test repaint_cost -- --ignored --nocapture`

use std::time::{Duration, Instant};

use snail_ui::{demo, Appearance, Panel, PointerInput};

/// The samples after `shift` new ones arrived: the oldest fall off.
fn samples(shift: usize) -> Vec<Option<f32>> {
    let mut samples = demo::demo_latency_samples();
    let len = samples.len();
    samples.rotate_left(shift % len);
    samples
}

fn panel(appearance: Appearance) -> Panel {
    let (width, height) = demo::LENS_SKELETON_SIZE;
    Panel::with_appearance(width, height, appearance).unwrap()
}

#[test]
fn pulso_region_repaint_matches_a_full_repaint() {
    for appearance in Appearance::ALL {
        let mut live = panel(appearance);
        let regions = demo::pulso_live_regions(live.theme(), live.canvas().bounds());
        live.frame(PointerInput::default(), |ui| {
            demo::pulso_live(ui, &samples(0))
        });
        for shift in 1..4 {
            for region in &regions {
                live.invalidate_region(*region);
            }
            let outcome = live.frame(PointerInput::default(), |ui| {
                demo::pulso_live(ui, &samples(shift))
            });
            assert!(outcome.partial);
        }
        let mut full = panel(appearance);
        full.frame(PointerInput::default(), |ui| {
            demo::pulso_live(ui, &samples(3))
        });
        assert!(
            live.canvas().pixels() == full.canvas().pixels(),
            "{}: region and full repaints differ",
            appearance.key()
        );
    }
}

#[test]
fn pulso_region_repaint_matches_when_peak_and_p95_change() {
    let mut elevated = demo::demo_latency_samples();
    for ms in elevated.iter_mut().flatten() {
        *ms += 45.0;
    }
    for appearance in Appearance::ALL {
        let mut live = panel(appearance);
        let regions = demo::pulso_live_regions(live.theme(), live.canvas().bounds());
        live.frame(PointerInput::default(), |ui| {
            demo::pulso_live(ui, &samples(0))
        });
        for region in &regions {
            live.invalidate_region(*region);
        }
        let outcome = live.frame(PointerInput::default(), |ui| {
            demo::pulso_live(ui, &elevated)
        });
        assert!(outcome.partial);
        let mut full = panel(appearance);
        full.frame(PointerInput::default(), |ui| {
            demo::pulso_live(ui, &elevated)
        });
        assert!(
            live.canvas().pixels() == full.canvas().pixels(),
            "{}: region and full repaints differ after peak/p95 change",
            appearance.key()
        );
    }
}

/// Mean time of `frames` repaints, each after `invalidate`.
fn mean(panel: &mut Panel, frames: usize, mut invalidate: impl FnMut(&mut Panel)) -> Duration {
    let started = Instant::now();
    for shift in 0..frames {
        invalidate(panel);
        let data = samples(shift);
        panel.frame(PointerInput::default(), |ui| demo::pulso_live(ui, &data));
    }
    started.elapsed() / frames as u32
}

#[test]
#[ignore = "timing; run in release with --nocapture"]
fn pulso_region_repaint_costs_less_than_a_full_one() {
    for appearance in Appearance::ALL {
        let mut panel = panel(appearance);
        let regions = demo::pulso_live_regions(panel.theme(), panel.canvas().bounds());
        panel.frame(PointerInput::default(), |ui| {
            demo::pulso_live(ui, &samples(0))
        });
        let full = mean(&mut panel, 60, Panel::invalidate);
        let part = mean(&mut panel, 60, |panel| {
            for region in &regions {
                panel.invalidate_region(*region);
            }
        });
        println!(
            "{:>15}: full {:.2} ms, region {:.2} ms",
            appearance.key(),
            full.as_secs_f64() * 1e3,
            part.as_secs_f64() * 1e3
        );
        assert!(part < full);
    }
}
