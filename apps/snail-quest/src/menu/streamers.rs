//! The «Streamers» bubble (RFC-0010 §5, plan STR-7): a liquid drop floating
//! to the right of the menu lens. Folded it is a round drop with the
//! broadcast icon and two status dots; tapped, it unfolds with a spring into
//! a small panel with the clip and OBS mirror controls.
//!
//! Pure and on the XR thread like [`super::watch`]: placement, the fold
//! spring, the idle float, the laser hit test and the [`GooScene`] of its
//! «Gota» layer. The pictures come from [`super::streamers_face`].
//!
//! Coordinates are metres on the menu plane with the origin at the lens
//! centre and `y` down, like [`super::rocio`].

use snail_openxr_client::RigidPose;
use snail_ui::motion::{idle_float, Spring, SpringParams, ACTIVE_FLOAT, CLUSTER_FLOAT};
use snail_ui::{Appearance, GooField, GooScene, GooShape, GooSprite, Point, Rect};

use super::streamers_face::{ControlHit, PanelLayout, BUBBLE_CELL, BUBBLE_CONTENT, PANEL_PX};

/// Pixels per metre of the layer: the density of the lens screen, so the
/// panel text is as sharp as the lens.
pub(crate) const STREAMERS_PX_PER_M: f32 = 1280.0;
/// Left edge of the bubble and the panel: lens half width (0.359) + rim
/// (0.014) + a 4 cm gap.
const LEFT_EDGE: f32 = 0.415;
/// Folded drop: 9 cm across, near the top of the lens.
const BUBBLE_RADIUS: f32 = 0.045;
pub(crate) const BUBBLE_CENTER: Point = Point::new(LEFT_EDGE + BUBBLE_RADIUS, -0.2);
/// Unfolded panel (30 × 56.9 cm), vertically centred on the lens.
const PANEL: Rect = Rect::new(
    LEFT_EDGE,
    -0.25,
    PANEL_PX.0 / STREAMERS_PX_PER_M,
    PANEL_PX.1 / STREAMERS_PX_PER_M,
);
const PANEL_RADIUS: f32 = 0.03;
/// Room around the panel for the bounce and the float.
const MARGIN: f32 = 0.03;
pub(crate) const LAYER_SIZE_PX: (u32, u32) = (
    ((PANEL_PX.0 / STREAMERS_PX_PER_M + 2.0 * MARGIN) * STREAMERS_PX_PER_M) as u32,
    ((PANEL_PX.1 / STREAMERS_PX_PER_M + 2.0 * MARGIN) * STREAMERS_PX_PER_M) as u32,
);
pub(crate) const LAYER_SIZE_M: [f32; 2] = [
    LAYER_SIZE_PX.0 as f32 / STREAMERS_PX_PER_M,
    LAYER_SIZE_PX.1 as f32 / STREAMERS_PX_PER_M,
];
/// Layer centre on the menu plane: the panel centre.
pub(crate) const LAYER_CENTER: Point = Point::new(PANEL.x + PANEL.w * 0.5, PANEL.y + PANEL.h * 0.5);
/// Float id (any value different from the Rocío drops).
const FLOAT_ID: u32 = 0x5354_524d;
/// Scale under which nothing is drawn.
const MIN_SCALE: f32 = 0.02;
const HIT_MARGIN: f32 = 0.006;

/// What the laser points at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum StreamersTarget {
    /// The folded drop.
    Bubble,
    /// A control of the unfolded panel.
    Control(ControlHit),
    /// The panel, between controls.
    Panel,
}

/// The bubble's state on the XR thread.
pub(crate) struct StreamersBubble {
    /// Unfolded (remembered across menu openings, `streamers_open=`).
    open: bool,
    /// 0 folded … 1 unfolded, with the arrive spring's small bounce.
    fold: Spring,
    /// Pop-in when the menu opens.
    appear: Spring,
    reduce_motion: bool,
}

impl StreamersBubble {
    pub(crate) fn new(open: bool, reduce_motion: bool) -> Self {
        let at = if open { 1.0 } else { 0.0 };
        Self {
            open,
            fold: Spring::at_rest(SpringParams::ARRIVE, at),
            appear: Spring::at_rest(SpringParams::ARRIVE, 0.0),
            reduce_motion,
        }
    }

    pub(crate) fn set_reduce_motion(&mut self, reduce_motion: bool) {
        if reduce_motion && !self.reduce_motion {
            self.fold.snap(self.fold.target());
            self.appear.snap(self.appear.target());
        }
        self.reduce_motion = reduce_motion;
    }

    /// Unfolds (`true`) or folds the bubble.
    pub(crate) fn set_open(&mut self, open: bool, now: f64) {
        if open == self.open {
            return;
        }
        self.open = open;
        let target = if open { 1.0 } else { 0.0 };
        if self.reduce_motion {
            self.fold.snap(target);
        } else {
            self.fold.set_target(target, now);
        }
    }

    /// The menu opened (`true`) or closed: pop in from nothing.
    pub(crate) fn set_shown(&mut self, shown: bool, now: f64) {
        if shown {
            self.appear.snap(0.0);
            if self.reduce_motion {
                self.appear.snap(1.0);
            } else {
                self.appear.set_target(1.0, now);
            }
        } else {
            self.appear.snap(0.0);
        }
    }

    /// Something moves at `now` (the scene must be repacked).
    pub(crate) fn animating(&self, now: f64) -> bool {
        self.springs_moving(now) || !self.reduce_motion
    }

    /// Whether the fold or pop-in spring is still moving at `now`.
    pub(crate) fn springs_moving(&self, now: f64) -> bool {
        !self.fold.is_settled(now, 0.001) || !self.appear.is_settled(now, 0.001)
    }

    fn fold_t(&self, now: f64) -> f32 {
        if self.fold.is_settled(now, 0.001) {
            self.fold.target()
        } else {
            self.fold.value(now).clamp(-0.03, 1.04)
        }
    }

    fn appear_scale(&self, now: f64) -> f32 {
        if self.appear.is_settled(now, 0.001) {
            self.appear.target()
        } else {
            self.appear.value(now).clamp(0.0, 1.05)
        }
    }

    fn float_offset(&self, now: f64) -> Point {
        if self.reduce_motion {
            return Point::default();
        }
        let t = self.fold_t(now).clamp(0.0, 1.0);
        let amount = CLUSTER_FLOAT + (ACTIVE_FLOAT * 0.4 - CLUSTER_FLOAT) * t;
        idle_float(FLOAT_ID, now, amount).offset
    }

    /// The liquid shape (menu plane) at `now`: a circle folded, the panel
    /// unfolded, scaled by the pop-in.
    fn shape(&self, now: f64) -> (Rect, f32) {
        let t = self.fold_t(now);
        let folded = Rect::new(
            BUBBLE_CENTER.x - BUBBLE_RADIUS,
            BUBBLE_CENTER.y - BUBBLE_RADIUS,
            2.0 * BUBBLE_RADIUS,
            2.0 * BUBBLE_RADIUS,
        );
        let lerp = |a: f32, b: f32| a + (b - a) * t;
        let mut rect = Rect::new(
            lerp(folded.x, PANEL.x),
            lerp(folded.y, PANEL.y),
            lerp(folded.w, PANEL.w).max(0.01),
            lerp(folded.h, PANEL.h).max(0.01),
        );
        let float = self.float_offset(now);
        rect.x += float.x;
        rect.y += float.y;
        let scale = self.appear_scale(now);
        let (cx, cy) = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
        rect = Rect::new(
            cx - rect.w * scale * 0.5,
            cy - rect.h * scale * 0.5,
            rect.w * scale,
            rect.h * scale,
        );
        let radius =
            lerp(BUBBLE_RADIUS, PANEL_RADIUS).min(rect.w.min(rect.h) * 0.5) * scale.min(1.0);
        (rect, radius)
    }

    /// Pose of the layer quad for the menu `panel_pose` (the Rocío layer,
    /// whose centre is `rocio_center` from the lens).
    pub(crate) fn layer_pose(panel_pose: RigidPose, rocio_center: Point) -> RigidPose {
        super::offset_pose(
            panel_pose,
            LAYER_CENTER.x - rocio_center.x,
            LAYER_CENTER.y - rocio_center.y,
        )
    }

    /// Menu-plane point under a hit on the layer quad (`local` in metres from
    /// its centre, `+y` up).
    pub(crate) fn plane_point(local: [f32; 2]) -> Point {
        Point::new(local[0] + LAYER_CENTER.x, -local[1] + LAYER_CENTER.y)
    }

    /// What is under `point` (menu plane) at `now`.
    pub(crate) fn target(&self, point: Point, help: bool, now: f64) -> Option<StreamersTarget> {
        let (rect, _) = self.shape(now);
        if self.appear_scale(now) < 0.5 {
            return None;
        }
        // Only a settled panel takes control clicks.
        if !self.open || self.fold_t(now) < 0.9 {
            let inside = if !self.open && self.fold_t(now) <= 0.1 {
                let (cx, cy) = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
                (point.x - cx).hypot(point.y - cy) <= rect.w * 0.5 + HIT_MARGIN
            } else {
                point.x >= rect.x - HIT_MARGIN
                    && point.x <= rect.x + rect.w + HIT_MARGIN
                    && point.y >= rect.y - HIT_MARGIN
                    && point.y <= rect.y + rect.h + HIT_MARGIN
            };
            return inside.then_some(StreamersTarget::Bubble);
        }
        let inside = point.x >= rect.x - HIT_MARGIN
            && point.x <= rect.x + rect.w + HIT_MARGIN
            && point.y >= rect.y - HIT_MARGIN
            && point.y <= rect.y + rect.h + HIT_MARGIN;
        if !inside {
            return None;
        }
        let px = Point::new(
            (point.x - rect.x) / rect.w * PANEL_PX.0,
            (point.y - rect.y) / rect.h * PANEL_PX.1,
        );
        Some(PanelLayout::hit(px, help).map_or(StreamersTarget::Panel, StreamersTarget::Control))
    }

    /// Maps a menu-plane point onto the nearest clip-length slider stop while unfolded.
    pub(crate) fn slider_stop(&self, point: Point, now: f64) -> Option<u8> {
        let (rect, _) = self.shape(now);
        if !self.open || self.fold_t(now) < 0.9 {
            return None;
        }
        let px_x = (point.x - rect.x) / rect.w * PANEL_PX.0;
        Some(PanelLayout::slider_stop_at_x(px_x))
    }

    /// Menu-plane point of a point of the unfolded panel picture.
    #[cfg(test)]
    pub(crate) fn panel_point(px: Point) -> Point {
        Point::new(
            PANEL.x + px.x / STREAMERS_PX_PER_M,
            PANEL.y + px.y / STREAMERS_PX_PER_M,
        )
    }

    fn to_layer(point: Point) -> Point {
        Point::new(
            (point.x - LAYER_CENTER.x) * STREAMERS_PX_PER_M + LAYER_SIZE_PX.0 as f32 * 0.5,
            (point.y - LAYER_CENTER.y) * STREAMERS_PX_PER_M + LAYER_SIZE_PX.1 as f32 * 0.5,
        )
    }

    /// Where the appearance wave starts.
    pub(crate) fn wave_center(&self, now: f64) -> Point {
        let (rect, _) = self.shape(now);
        Self::to_layer(Point::new(rect.x + rect.w * 0.5, rect.y + rect.h * 0.5))
    }

    /// The «Gota» layer at `now`; `None` when nothing is visible.
    pub(crate) fn scene(&self, appearance: Appearance, now: f64) -> Option<GooScene> {
        let scale = self.appear_scale(now);
        if scale < MIN_SCALE {
            return None;
        }
        let (rect, radius) = self.shape(now);
        let origin = Self::to_layer(Point::new(rect.x, rect.y));
        let size = Point::new(rect.w * STREAMERS_PX_PER_M, rect.h * STREAMERS_PX_PER_M);
        let mut field = GooField::new(0.004 * STREAMERS_PX_PER_M);
        field.push(GooShape::rounded_rect(
            Rect::new(origin.x, origin.y, size.x, size.y),
            radius * STREAMERS_PX_PER_M,
        ));
        let mut scene = GooScene::new(field, appearance.liquid());
        let t = self.fold_t(now).clamp(0.0, 1.0);
        let center = Point::new(origin.x + size.x * 0.5, origin.y + size.y * 0.5);
        // Folded: the icon, fading out as the panel grows.
        let icon_opacity = (1.0 - t * 2.0).clamp(0.0, 1.0) * scale.min(1.0);
        if icon_opacity > 0.0 {
            let diameter = size.x.min(size.y);
            let sprite = diameter * BUBBLE_CELL.w / BUBBLE_CONTENT;
            scene.push_sprite(
                GooSprite::new(BUBBLE_CELL, center)
                    .sized(sprite, sprite)
                    .with_opacity(icon_opacity),
            );
        }
        // Unfolded: the panel picture over the whole rectangle.
        let panel_opacity = ((t - 0.5) * 2.0).clamp(0.0, 1.0) * scale.min(1.0);
        if panel_opacity > 0.0 {
            scene.push_sprite(
                GooSprite::new(Rect::new(0.0, 0.0, PANEL_PX.0, PANEL_PX.1), center)
                    .sized(size.x, size.y)
                    .with_opacity(panel_opacity),
            );
        }
        Some(scene)
    }
}

#[cfg(test)]
mod tests {
    use super::super::streamers_face::Control;
    use super::*;

    #[test]
    fn layer_fits_and_sits_right_of_the_lens() {
        assert!(LAYER_SIZE_PX.0 <= 2048 && LAYER_SIZE_PX.1 <= 2048);
        let lens_right = 0.359 + 0.014;
        assert!(LAYER_CENTER.x - LAYER_SIZE_M[0] * 0.5 > lens_right);
        assert!((PANEL.w - 0.30).abs() < 1e-6 && (PANEL.h - 0.56875).abs() < 1e-6);
    }

    #[test]
    fn folded_bubble_unfolds_with_a_spring_and_hits_controls_when_settled() {
        let mut bubble = StreamersBubble::new(false, false);
        bubble.set_shown(true, 0.0);
        let bubble_point = BUBBLE_CENTER;
        assert_eq!(
            bubble.target(bubble_point, false, 5.0),
            Some(StreamersTarget::Bubble)
        );
        // A point of the panel area is not the folded drop.
        assert_eq!(bubble.target(Point::new(0.68, 0.2), false, 5.0), None);
        bubble.set_open(true, 10.0);
        assert!(bubble.animating(10.1));
        let overshoot = (0..60)
            .map(|i| bubble.fold.value(10.0 + f64::from(i) * 0.01))
            .fold(0.0_f32, f32::max);
        assert!(overshoot > 1.0, "bouncy unfold");
        // Settled: the save button (panel px 192, 240) is a control.
        let save = Point::new(
            PANEL.x + 192.0 / STREAMERS_PX_PER_M,
            PANEL.y + 240.0 / STREAMERS_PX_PER_M,
        );
        let mut still = StreamersBubble::new(true, true);
        still.set_shown(true, 0.0);
        match still.target(save, false, 1.0) {
            Some(StreamersTarget::Control(hit)) => assert_eq!(hit.control, Control::Save),
            other => panic!("{other:?}"),
        }
        assert!(still.scene(Appearance::Nacar, 1.0).is_some());
    }

    #[test]
    fn hidden_bubble_draws_nothing() {
        let bubble = StreamersBubble::new(false, true);
        assert!(bubble.scene(Appearance::Nacar, 0.0).is_none());
        assert_eq!(bubble.target(BUBBLE_CENTER, false, 0.0), None);
    }

    #[test]
    fn plane_point_inverts_the_layer_pose() {
        let point = StreamersBubble::plane_point([0.0, 0.0]);
        assert_eq!(point, LAYER_CENTER);
        let up = StreamersBubble::plane_point([0.0, 0.1]);
        assert!((up.y - (LAYER_CENTER.y - 0.1)).abs() < 1e-6);
    }

    #[test]
    fn overshoot_stays_inside_layer_bounds() {
        let (width, height) = (LAYER_SIZE_PX.0 as f32, LAYER_SIZE_PX.1 as f32);
        let mut bubble = StreamersBubble::new(true, false);
        bubble.set_shown(true, 0.0);
        for i in 0..=150 {
            let t = f64::from(i) * 0.01;
            if i == 30 {
                bubble.set_open(false, t);
            } else if i == 60 {
                bubble.set_open(true, t);
            }
            if let Some(scene) = bubble.scene(Appearance::Nacar, t) {
                let bounds = scene.field.cull_bounds();
                assert!(
                    bounds.x >= 0.0
                        && bounds.y >= 0.0
                        && bounds.right() <= width
                        && bounds.bottom() <= height,
                    "t={t:.2}: {bounds:?}"
                );
            }
        }
    }
}
