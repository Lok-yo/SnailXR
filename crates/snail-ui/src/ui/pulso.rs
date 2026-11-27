//! Pulso's live pieces (HUD-5): the cluster of drops with the latency and
//! its satellites, and the latency wave of the last 45 s. The wave is the
//! only live thing in the lens, so it is the one that takes the accent
//! (§3.3 of the plan). Both only paint; the screen repaints their region
//! with [`crate::Panel::invalidate_region`] when the numbers change.

use super::Ui;
use crate::color::Color;
use crate::fonts::{Align, TextStyle, Weight};
use crate::geom::{Point, Rect};
use crate::theme::{TextRole, Theme};

/// Samples the wave holds: 45 s at 2 Hz.
pub const LATENCY_WINDOW: usize = 90;

/// One drop of [`Ui::drop_cluster`]: a figure and what it counts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClusterDrop<'a> {
    pub value: &'a str,
    pub caption: &'a str,
}

/// Where the drops sit, in a 470 × 440 box: the main drop and up to three
/// satellites around its right side, touching like the drops outside.
const CLUSTER_BOX: (f32, f32) = (470.0, 440.0);
const CLUSTER: [(f32, f32, f32); 4] = [
    (20.0, 20.0, 300.0),
    (300.0, 0.0, 150.0),
    (318.0, 196.0, 142.0),
    (196.0, 330.0, 110.0),
];
/// Corner radius of the wave's pool and the space inside it.
const WAVE_RADIUS: f32 = 36.0;
const WAVE_INSET: f32 = 20.0;
/// Stroke of the wave and the dot on its newest sample.
const WAVE_STROKE: f32 = 3.0;
const WAVE_DOT: f32 = 7.0;
/// Segments of the smoothed curve between two samples.
const WAVE_STEPS: usize = 6;
/// Tops the latency scale can take, in ms.
const WAVE_SCALES: [f32; 11] = [
    20.0, 30.0, 40.0, 60.0, 80.0, 100.0, 150.0, 200.0, 300.0, 500.0, 1000.0,
];

impl Ui<'_> {
    /// A cluster of liquid drops: `main` large (Pulso's latency), up to
    /// three `satellites` around it (frames, round trip, late frames).
    /// Figures and captions are Bold in the liquid ink, as all text on
    /// liquid. The main figure keeps proportional digits: at this size
    /// fixed-width ones leave holes («3 6»), and it is centered alone in
    /// its drop, so a change of width moves nothing else. The cluster keeps its shape and scales to fit `rect`.
    pub fn drop_cluster(
        &mut self,
        rect: Rect,
        main: ClusterDrop<'_>,
        satellites: &[ClusterDrop<'_>],
    ) {
        let drops = std::iter::once(main).chain(satellites.iter().copied().take(3));
        for (index, drop) in drops.enumerate() {
            self.cluster_drop(drop_bounds(rect, index), drop, index == 0);
        }
    }

    fn cluster_drop(&mut self, bounds: Rect, drop: ClusterDrop<'_>, main: bool) {
        let radius = bounds.w * 0.5;
        let center = bounds.center();
        if self.is_painting() {
            let shadow = self.theme.text.with_alpha(40);
            self.canvas
                .fill_circle(Point::new(center.x, center.y + 4.0), radius, shadow);
            self.liquid(bounds, radius);
        }
        let (value, caption) = drop_styles(self.theme, main);
        let (value_rect, caption_rect) = drop_lines(self.theme, bounds, main);
        self.text(value_rect, value, Align::Center, drop.value);
        self.text(caption_rect, caption, Align::Center, drop.caption);
    }

    /// Latency over time in a pool: `samples` in ms, oldest first, the
    /// newest on the right edge; `None` is a gap (no stream). The x axis
    /// holds `window` samples ([`LATENCY_WINDOW`]); the y axis starts at 0
    /// and its top, written in the corner, follows the highest sample.
    pub fn latency_wave(&mut self, rect: Rect, samples: &[Option<f32>], window: usize) {
        if !self.is_painting() {
            return;
        }
        self.pool_rounded(rect, WAVE_RADIUS.min(rect.h * 0.5));
        let plot = rect.inset(WAVE_INSET);
        let highest = samples
            .iter()
            .flatten()
            .copied()
            .filter(|ms| ms.is_finite())
            .fold(0.0_f32, f32::max);
        let top = wave_scale(highest);
        let label = format!("{top:.0} ms");
        let style = self.theme.text_style(TextRole::Dim).tabular();
        let label_rect = Rect::new(plot.x, plot.y - 4.0, plot.w, style.size * 1.3);
        let faint = self.theme.text.with_alpha(40);
        let grid = Rect::new(plot.x, plot.y + label_rect.h, plot.w, super::RULE);
        self.canvas.fill_rect(grid, faint);
        let bottom = Rect::new(plot.x, plot.bottom() - super::RULE, plot.w, super::RULE);
        self.canvas.fill_rect(bottom, faint);
        self.text(label_rect, style, Align::Start, &label);

        let window = window.max(2);
        let shown = &samples[samples.len().saturating_sub(window)..];
        let step = plot.w / (window - 1) as f32;
        let floor = plot.bottom() - super::RULE;
        // The scale's top sits on the grid line under the label.
        let ceiling = grid.y + super::RULE * 0.5;
        let point = |index: usize, ms: f32| {
            let x = plot.right() - (shown.len() - 1 - index) as f32 * step;
            let t = (ms / top).clamp(0.0, 1.0);
            Point::new(x, floor - (floor - ceiling) * t)
        };
        let accent = self.theme.accent;
        let ink = self.theme.accent_ink;
        let mut runs: Vec<Vec<Point>> = Vec::new();
        let mut previous: Option<Point> = None;
        for (index, sample) in shown.iter().enumerate() {
            match sample {
                Some(ms) if ms.is_finite() => {
                    let next = point(index, *ms);
                    match (previous, runs.last_mut()) {
                        (Some(from), Some(run)) => run.extend(smooth(from, next)),
                        _ => runs.push(vec![next]),
                    }
                    previous = Some(next);
                }
                _ => previous = None,
            }
        }
        for run in &runs {
            if run.len() > 1 {
                let mut area = run.clone();
                area.push(Point::new(run[run.len() - 1].x, floor));
                area.push(Point::new(run[0].x, floor));
                self.canvas.fill_polygon(&area, accent.with_alpha(56));
            }
        }
        for run in &runs {
            for pair in run.windows(2) {
                self.canvas.line(pair[0], pair[1], WAVE_STROKE, ink);
            }
            if run.len() == 1 {
                self.canvas.fill_circle(run[0], WAVE_STROKE * 0.5, ink);
            }
        }
        // The newest sample, when there is one, is a live dot.
        if let (Some(Some(ms)), Some(last)) = (shown.last(), runs.last().and_then(|r| r.last())) {
            if ms.is_finite() {
                let plate = self.theme.background.with_alpha(255);
                self.canvas.fill_circle(*last, WAVE_DOT + 3.0, plate);
                self.canvas.fill_circle(*last, WAVE_DOT, accent);
                self.canvas
                    .fill_circle(*last, WAVE_DOT - 2.0, Color::WHITE.with_alpha(60));
            }
        }
    }
}

/// What changes in a [`Ui::drop_cluster`] in `rect` when its figures do:
/// the figure line of the main drop and of `satellites` drops. Captions
/// and liquid stay. For [`crate::Panel::invalidate_region`].
pub fn drop_cluster_figures(theme: &Theme, rect: Rect, satellites: usize) -> Vec<Rect> {
    (0..=satellites.min(3))
        .map(|index| drop_lines(theme, drop_bounds(rect, index), index == 0).0)
        .collect()
}

/// What changes in a [`Ui::latency_wave`] in `rect` with new samples: the
/// plot with its scale and the newest sample's dot, inside the pool's edge.
pub fn latency_wave_plot(rect: Rect) -> Rect {
    rect.inset(WAVE_INSET - WAVE_DOT - 5.0)
}

/// Drop `index` (0 the main one) of a cluster in `rect`.
fn drop_bounds(rect: Rect, index: usize) -> Rect {
    let scale = (rect.w / CLUSTER_BOX.0).min(rect.h / CLUSTER_BOX.1);
    let (x, y, diameter) = CLUSTER[index.min(CLUSTER.len() - 1)];
    Rect::new(
        rect.x + x * scale,
        rect.y + y * scale,
        diameter * scale,
        diameter * scale,
    )
}

/// Figure and caption styles of a cluster drop: Bold in the liquid ink.
fn drop_styles(theme: &Theme, main: bool) -> (TextStyle, TextStyle) {
    let ink = theme.liquid_ink;
    let value = if main {
        TextStyle {
            size: theme.hero_size * 1.5,
            color: ink,
            ..theme.text_style(TextRole::Hero)
        }
    } else {
        TextStyle {
            color: ink,
            ..theme.text_style(TextRole::Value)
        }
    };
    let caption = TextStyle {
        weight: Weight::Bold,
        color: ink,
        ..theme.text_style(TextRole::Small)
    };
    (value, caption)
}

/// Figure and caption lines of a cluster drop, centered in `bounds`.
fn drop_lines(theme: &Theme, bounds: Rect, main: bool) -> (Rect, Rect) {
    let (value, caption) = drop_styles(theme, main);
    let center = bounds.center();
    let value_h = value.size * 1.1;
    let caption_h = caption.size * 1.4;
    let gap = if main { 6.0 } else { 2.0 };
    let top = center.y - (value_h + gap + caption_h) * 0.5;
    // As wide as the circle allows at the lines' height: satellites are
    // small and their captions long («ida y vuelta»).
    let width = bounds.w * if main { 0.84 } else { 0.92 };
    let x = center.x - width * 0.5;
    (
        Rect::new(x, top, width, value_h),
        Rect::new(x, top + value_h + gap, width, caption_h),
    )
}

/// Top of the wave's scale: the first of [`WAVE_SCALES`] that leaves a
/// fifth of room above `highest`.
fn wave_scale(highest: f32) -> f32 {
    let wanted = highest * 1.25;
    WAVE_SCALES
        .into_iter()
        .find(|&top| top >= wanted)
        .unwrap_or(WAVE_SCALES[WAVE_SCALES.len() - 1])
}

/// Points after `from` up to `to` on an S curve with flat ends, so the
/// wave is smooth without overshooting between samples.
fn smooth(from: Point, to: Point) -> impl Iterator<Item = Point> {
    (1..=WAVE_STEPS).map(move |step| {
        let t = step as f32 / WAVE_STEPS as f32;
        let ease = t * t * (3.0 - 2.0 * t);
        Point::new(
            from.x + (to.x - from.x) * t,
            from.y + (to.y - from.y) * ease,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::{wave_scale, ClusterDrop, LATENCY_WINDOW};
    use crate::geom::Rect;
    use crate::ui::{Panel, PointerInput};
    use crate::{Appearance, Theme};

    #[test]
    fn wave_scale_leaves_room_above_the_highest_sample() {
        assert_eq!(wave_scale(0.0), 20.0);
        assert_eq!(wave_scale(38.0), 60.0);
        assert_eq!(wave_scale(64.0), 80.0);
        assert_eq!(wave_scale(5000.0), 1000.0);
    }

    #[test]
    fn latency_wave_puts_the_newest_sample_on_the_right_edge() {
        let theme = Theme::default();
        let mut panel = Panel::new(600, 300, theme).unwrap();
        let rect = Rect::new(20.0, 20.0, 460.0, 240.0);
        // A few samples: the wave covers only the right end.
        let samples = [Some(30.0), Some(40.0), Some(35.0)];
        panel.frame(PointerInput::default(), |ui| {
            ui.latency_wave(rect, &samples, LATENCY_WINDOW);
        });
        let canvas = panel.canvas();
        // Plot: x 40..460, floor y 238, ceiling y 67 (60 ms).
        let accent = theme.accent;
        let is_dot = |p: [u8; 4]| {
            (i32::from(p[0]) - i32::from(accent.r)).abs() < 40
                && (i32::from(p[1]) - i32::from(accent.g)).abs() < 40
        };
        let dot_y = (238.0 - (238.0 - 67.0) * 35.0 / 60.0) as u32;
        let dot = canvas.pixel(454, dot_y);
        assert!(is_dot(dot), "{dot:?}");
        // Halfway along there is no wave yet: only the pool.
        assert_eq!(canvas.pixel(250, 200), canvas.pixel(250, 120));
    }

    #[test]
    fn latency_wave_leaves_gaps_where_there_was_no_stream() {
        let theme = Theme::default();
        let rect = Rect::new(0.0, 0.0, 500.0, 240.0);
        let window = 5;
        let mut columns = Vec::new();
        for samples in [
            [Some(30.0), Some(30.0), Some(30.0), Some(30.0), Some(30.0)],
            [Some(30.0), Some(30.0), None, Some(30.0), Some(30.0)],
        ] {
            let mut panel = Panel::new(500, 240, theme).unwrap();
            panel.frame(PointerInput::default(), |ui| {
                ui.latency_wave(rect, &samples, window);
            });
            // Between the second and third sample (x 20 + 115 * 1.5).
            columns.push(panel.canvas().pixel(192, 200));
        }
        assert_ne!(columns[0], columns[1], "no fill under a gap");
    }

    #[test]
    fn drop_cluster_writes_on_liquid_and_scales_to_fit() {
        let theme = Appearance::PinkBubblegum.theme();
        let mut panel = Panel::new(600, 500, theme).unwrap();
        let main = ClusterDrop {
            value: "38",
            caption: "ms",
        };
        let satellites = [ClusterDrop {
            value: "72",
            caption: "fps",
        }];
        // Half size: the main drop is 150 px at (10, 10) + (10, 10).
        let rect = Rect::new(10.0, 10.0, 235.0, 220.0);
        panel.frame(PointerInput::default(), |ui| {
            ui.drop_cluster(rect, main, &satellites);
        });
        let canvas = panel.canvas();
        assert_ne!(canvas.pixel(40, 95)[3], 0, "inside the main drop");
        assert_eq!(canvas.pixel(40, 240)[3], 0, "the cluster stays in rect");
        // The third and fourth drops were not given.
        assert_eq!(canvas.pixel(204, 143)[3], 0);
    }
}
