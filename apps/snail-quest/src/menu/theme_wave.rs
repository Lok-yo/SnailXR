//! The appearance «wave» of the «Gota» layers (plan
//! `BUBBLE_MENU_ROCIO_PLAN.md`, §4, BUB-8): when another appearance is
//! picked, the new liquid style spreads from the lens (or the watch face)
//! outward in 400 ms instead of switching at once.
//!
//! The layer switches when its new atlas arrives, painted in the new
//! appearance, so icons and liquid never disagree for long.

use snail_ui::{Appearance, GooScene, GooWave, Point};

/// Length of the wave.
pub(crate) const WAVE_SECONDS: f64 = 0.4;
/// Width of the soft front, in layer pixels.
const SOFTNESS: f32 = 32.0;

/// Appearance of one «Gota» layer and the wave towards it, if running.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ThemeWave {
    current: Appearance,
    /// Appearance being washed away and when the wave started.
    from: Option<(Appearance, f64)>,
}

impl ThemeWave {
    pub(crate) fn new(current: Appearance) -> Self {
        Self {
            current,
            from: None,
        }
    }

    /// The appearance the layer is turning into (or shows).
    pub(crate) fn current(&self) -> Appearance {
        self.current
    }

    /// Starts a wave to `appearance` at `now`, unless it is already the
    /// layer's. A wave interrupted midway restarts from the newest look.
    pub(crate) fn follow(&mut self, appearance: Appearance, now: f64) {
        if appearance != self.current {
            self.from = Some((self.current, now));
            self.current = appearance;
        }
    }

    /// The wave still moves at `now` (the layer redraws every frame).
    pub(crate) fn animating(&self, now: f64) -> bool {
        self.progress(now).is_some()
    }

    /// `0..1` while running.
    fn progress(&self, now: f64) -> Option<(Appearance, f32)> {
        let (from, start) = self.from?;
        let t = (now - start) / WAVE_SECONDS;
        (0.0..1.0).contains(&t).then_some((from, t.max(0.0) as f32))
    }

    /// `scene`, built in [`Self::current`], with the old look outside a
    /// front growing from `center` (layer pixels) while the wave runs.
    pub(crate) fn apply(&self, mut scene: GooScene, center: Point, now: f64) -> GooScene {
        let Some((from, t)) = self.progress(now) else {
            return scene;
        };
        let bounds = scene.field.cull_bounds();
        let reach = [
            (bounds.x, bounds.y),
            (bounds.right(), bounds.y),
            (bounds.x, bounds.bottom()),
            (bounds.right(), bounds.bottom()),
        ]
        .into_iter()
        .map(|(x, y)| ((x - center.x).powi(2) + (y - center.y).powi(2)).sqrt())
        .fold(0.0_f32, f32::max);
        // Smoothstep: the front is seen leaving the lens and reaching the
        // drops, instead of the lens flipping in the first frames.
        let eased = t * t * (3.0 - 2.0 * t);
        scene.wave = Some(GooWave {
            next: scene.style,
            center,
            radius: -SOFTNESS + eased * (reach + 2.0 * SOFTNESS),
            softness: SOFTNESS,
        });
        scene.style = from.liquid();
        scene
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_ui::{GooField, GooShape, Rect};

    fn scene(appearance: Appearance) -> GooScene {
        let mut field = GooField::new(4.0);
        field.push(GooShape::rounded_rect(
            Rect::new(0.0, 0.0, 400.0, 200.0),
            20.0,
        ));
        GooScene::new(field, appearance.liquid())
    }

    #[test]
    fn a_new_appearance_washes_over_the_layer_in_400_ms() {
        let mut wave = ThemeWave::new(Appearance::Nacar);
        wave.follow(Appearance::Nacar, 1.0);
        assert!(!wave.animating(1.0), "same look: no wave");
        assert_eq!(
            wave.apply(scene(Appearance::Nacar), Point::default(), 1.0),
            scene(Appearance::Nacar)
        );

        wave.follow(Appearance::CreamBubbles, 2.0);
        assert_eq!(wave.current(), Appearance::CreamBubbles);
        let center = Point::new(200.0, 100.0);
        let start = wave.apply(scene(Appearance::CreamBubbles), center, 2.0);
        assert_eq!(start.style, Appearance::Nacar.liquid(), "old look first");
        let front = start.wave.unwrap();
        assert_eq!(front.next, Appearance::CreamBubbles.liquid());
        assert!(front.radius <= -SOFTNESS + 1e-3, "nothing tinted yet");

        let half = wave
            .apply(scene(Appearance::CreamBubbles), center, 2.2)
            .wave
            .unwrap();
        assert!(
            half.radius > 60.0 && half.radius < 160.0,
            "{}",
            half.radius
        );
        assert!(wave.animating(2.0 + WAVE_SECONDS - 0.01));

        let done = 2.0 + WAVE_SECONDS + 1e-3;
        assert!(!wave.animating(done));
        let end = wave.apply(scene(Appearance::CreamBubbles), center, done);
        assert_eq!(end, scene(Appearance::CreamBubbles), "settled: plain scene");
    }

    /// With `SNAIL_ROCIO_PREVIEW=dir`, writes the menu layer during a wave
    /// from Nácar to Pink bubblegum (`wave_<ms>.ppm`).
    #[test]
    fn wave_preview_on_the_menu() {
        use super::super::rocio::{self, Bubble, Rocio};
        let Some(dir) = std::env::var_os("SNAIL_ROCIO_PREVIEW") else {
            return;
        };
        std::fs::create_dir_all(&dir).unwrap();
        let next = Appearance::PinkBubblegum;
        let mut fonts = snail_ui::Fonts::with_set(next.font_category().set()).unwrap();
        let (atlas, layout) = rocio::paint_atlas(&mut fonts, next, snail_ui::Language::Spanish);
        let mut menu = Rocio::new(Bubble::Image);
        menu.open(0.0);
        let mut wave = ThemeWave::new(Appearance::Nacar);
        wave.follow(next, 10.0);
        for ms in [0, 100, 200, 300, 400] {
            let now = 10.0 + f64::from(ms) / 1000.0;
            let scene = wave.apply(
                menu.scene(wave.current(), &layout, now),
                rocio::to_layer(Point::default()),
                now,
            );
            let mut canvas = snail_ui::Canvas::new(rocio::GOO_SIZE_PX.0, rocio::GOO_SIZE_PX.1);
            canvas.goo_scene(&scene, &atlas);
            std::fs::write(
                std::path::Path::new(&dir).join(format!("wave_{ms:03}.ppm")),
                snail_ui::encode_ppm(&canvas, snail_ui::Color::hex(0x2B3036)),
            )
            .unwrap();
        }
    }

    #[test]
    fn a_wave_changed_midway_restarts_from_the_newest_look() {
        let mut wave = ThemeWave::new(Appearance::Nacar);
        wave.follow(Appearance::FrutigerAereo, 0.0);
        wave.follow(Appearance::PinkBubblegum, 0.2);
        let scene = wave.apply(scene(Appearance::PinkBubblegum), Point::default(), 0.2);
        assert_eq!(scene.style, Appearance::FrutigerAereo.liquid());
        assert!(wave.animating(0.2 + WAVE_SECONDS - 0.01));
    }
}
