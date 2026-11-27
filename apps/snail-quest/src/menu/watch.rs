//! The controller watch (plan `BUBBLE_MENU_ROCIO_PLAN.md`, §5, BUB-7): a
//! liquid face with the local time and date, a separate drop with the
//! headset battery and a «Monitor» drop, floating over the top of the
//! controller of the watch hand.
//!
//! This module is pure and runs on the XR thread: the look-at-the-watch
//! gesture, where the watch floats, its pop-in and pop-out, hover and the
//! laser hit test, and the [`GooScene`] of its «Gota» layer. The face
//! pictures (digits, battery ring, monitor icon) are painted once a minute by
//! the watch thread ([`super::watch_face`]).
//!
//! Coordinates are metres on the watch plane, origin at the centre of the
//! face, `x` towards the outside of the watch hand and `y` down.

use snail_openxr_client::RigidPose;
use snail_ui::motion::{Spring, SpringParams, HOVER_SCALE};
use snail_ui::{Appearance, GooField, GooScene, GooShape, GooSprite, Point, Rect};

use super::geometry::{self, Vec3};
use super::pointer::{LEFT, RIGHT};
use super::watch_face::{FaceLayout, CONTENT_DIAMETER};
use crate::settings::{WatchHand, WatchMode, WatchSettings};

impl WatchHand {
    /// `[left, right]` index of the controller wearing the watch.
    pub(crate) const fn index(self) -> usize {
        match self {
            Self::Right => RIGHT,
            Self::Left => LEFT,
        }
    }

    /// The other hand, whose laser operates the watch.
    pub(crate) const fn laser(self) -> usize {
        match self {
            Self::Right => LEFT,
            Self::Left => RIGHT,
        }
    }

    /// `+1` when the outside of the hand is towards +X of the watch plane.
    const fn outward(self) -> f32 {
        match self {
            Self::Right => 1.0,
            Self::Left => -1.0,
        }
    }
}

// ------------------------------------------------------------------ Layout

/// The «Gota» layer of the watch: pixels per metre (about the display
/// density at 35 cm), size, and centre on the watch plane.
pub(crate) const WATCH_PX_PER_M: f32 = 3000.0;
pub(crate) const WATCH_SIZE_PX: (u32, u32) = (390, 368);
pub(crate) const WATCH_SIZE_M: [f32; 2] = [
    WATCH_SIZE_PX.0 as f32 / WATCH_PX_PER_M,
    WATCH_SIZE_PX.1 as f32 / WATCH_PX_PER_M,
];
/// Layer centre for the right hand; mirrored in X for the left.
const LAYER_CENTER: Point = Point::new(0.015, 0.010);

/// The face: a liquid pill 7.2 × 4 cm.
pub(crate) const FACE_SIZE: Point = Point::new(0.072, 0.040);
const FACE_RADIUS: f32 = 0.016;
/// Battery drop, up and out; Monitor drop, down and out (right hand).
pub(crate) const BATTERY_CENTER: Point = Point::new(0.054, -0.022);
const BATTERY_RADIUS: f32 = 0.0135;
pub(crate) const MONITOR_CENTER: Point = Point::new(0.053, 0.026);
const MONITOR_RADIUS: f32 = 0.0145;
/// Clip drop (RFC-0010 R8), under the face towards the inside, only while
/// clips are on.
pub(crate) const CLIP_CENTER: Point = Point::new(-0.014, 0.041);
const CLIP_RADIUS: f32 = 0.0135;
/// The drops are separate but close: the liquid bulges between them.
const SMOOTHNESS: f32 = 0.006;
const HIT_MARGIN: f32 = 0.006;

/// Face centre in the controller's grip frame: 4–5 cm over the top face
/// and a little towards the user.
const GRIP_OFFSET: Vec3 = [0.0, 0.085, 0.015];

/// The parts of the watch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WatchDrop {
    Face,
    Battery,
    Monitor,
    Clip,
}

impl WatchDrop {
    const ALL: [Self; 4] = [Self::Face, Self::Battery, Self::Monitor, Self::Clip];

    const fn index(self) -> usize {
        self as usize
    }

    /// Pop-in delay after the face (the three drops bud one after another).
    const fn stagger(self) -> f32 {
        match self {
            Self::Face => 0.0,
            Self::Battery => 0.05,
            Self::Monitor => 0.09,
            Self::Clip => 0.12,
        }
    }
}

// ------------------------------------------------------------------ Gesture

/// Watch normal · direction to the head to show it, and under which it hides.
const FACING_SHOW: f32 = 0.75;
const FACING_HIDE: f32 = 0.5;
/// Head forward · direction to the watch: the user looks at it (within
/// 30°), and stops looking (beyond 45°).
const LOOKING_SHOW: f32 = 0.866;
const LOOKING_HIDE: f32 = 0.707;
/// The hand is raised towards the face (metres from the head).
const RAISED_SHOW: f32 = 0.5;
const RAISED_HIDE: f32 = 0.6;
const SHOW_HOLD: f64 = 0.25;
const HIDE_HOLD: f64 = 0.4;

/// One look-at-the-watch sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GazeSample {
    /// Watch normal (grip +Y) · unit direction from the watch to the head.
    pub facing: f32,
    /// Head forward · unit direction from the head to the watch.
    pub looking: f32,
    /// Metres from the head to the watch.
    pub distance: f32,
}

impl GazeSample {
    pub(crate) fn measure(grip: RigidPose, watch: Vec3, head: RigidPose) -> Option<Self> {
        let normal = geometry::rotate(grip.orientation, [0.0, 1.0, 0.0]);
        let to_head = geometry::sub(head.position, watch);
        let distance = geometry::length(to_head);
        let to_head = geometry::normalize(to_head)?;
        let forward = geometry::rotate(head.orientation, [0.0, 0.0, -1.0]);
        Some(Self {
            facing: geometry::dot(normal, to_head),
            looking: -geometry::dot(forward, to_head),
            distance,
        })
    }

    fn raised(self) -> bool {
        self.facing > FACING_SHOW && self.looking > LOOKING_SHOW && self.distance < RAISED_SHOW
    }

    fn lowered(self) -> bool {
        self.facing < FACING_HIDE || self.looking < LOOKING_HIDE || self.distance > RAISED_HIDE
    }
}

/// The look-at-the-watch gesture (plan §5.2): the watch turned to the face
/// for 250 ms shows it; turned away for 400 ms hides it. The plan's facing
/// test alone fires with the hands at rest, so the user must also look at
/// the watch with the hand raised.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct GazeGesture {
    shown: bool,
    since: Option<f64>,
}

impl GazeGesture {
    /// Whether the watch is shown after `sample` (`None`: not tracked).
    pub(crate) fn update(&mut self, sample: Option<GazeSample>, now: f64) -> bool {
        let Some(sample) = sample else {
            self.shown = false;
            self.since = None;
            return false;
        };
        let (changing, hold) = if self.shown {
            (sample.lowered(), HIDE_HOLD)
        } else {
            (sample.raised(), SHOW_HOLD)
        };
        if !changing {
            self.since = None;
        } else if now - *self.since.get_or_insert(now) >= hold {
            self.shown = !self.shown;
            self.since = None;
        }
        self.shown
    }
}

// ------------------------------------------------------------------ Watch

/// Pop-out: seconds after which every drop is surely gone.
const HIDE_SECONDS: f32 = 0.45;
/// Scale error under which a spring counts as settled.
const SETTLED: f32 = 0.001;
/// Scale under which a drop is not drawn.
const MIN_SCALE: f32 = 0.02;

/// What the watch looks like this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WatchFrame {
    /// Pose of the «Gota» layer quad.
    pub layer_pose: RigidPose,
    /// Pose of the watch plane (origin at the face centre).
    pub plane: RigidPose,
}

/// Visibility, pop-in, hover and the scene of the watch.
pub(crate) struct Watch {
    config: WatchSettings,
    gaze: GazeGesture,
    shown: bool,
    /// When `shown` last changed, and each drop's scale then.
    changed_at: f64,
    from: [f32; 4],
    hover: [Spring; 4],
    hovered: Option<WatchDrop>,
}

impl Watch {
    pub(crate) fn new(config: WatchSettings) -> Self {
        Self {
            config,
            gaze: GazeGesture::default(),
            shown: false,
            changed_at: f64::NEG_INFINITY,
            from: [0.0; 4],
            hover: [Spring::at_rest(SpringParams::HOVER, 1.0); 4],
            hovered: None,
        }
    }

    pub(crate) fn config(&self) -> WatchSettings {
        self.config
    }

    /// New settings from the menu (BUB-8). Moving it to the other hand
    /// starts over: hidden, then popping in on that hand if wanted.
    pub(crate) fn set_config(&mut self, config: WatchSettings) {
        if config.hand != self.config.hand {
            self.gaze = GazeGesture::default();
            self.shown = false;
            self.changed_at = f64::NEG_INFINITY;
            self.hovered = None;
        }
        self.config = config;
    }

    /// Where the appearance wave starts: the face centre, in layer pixels.
    pub(crate) fn wave_center(&self) -> Point {
        self.to_layer(Point::default())
    }

    #[cfg(test)]
    pub(crate) fn shown(&self) -> bool {
        self.shown
    }

    /// Where the watch floats for `grip` seen from `head`: over the top
    /// face of the controller, upright and turned to the eyes.
    pub(crate) fn place(&self, grip: RigidPose, head: RigidPose) -> Option<WatchFrame> {
        let center = geometry::add(
            grip.position,
            geometry::rotate(grip.orientation, GRIP_OFFSET),
        );
        let plane = geometry::billboard(center, head.position)?;
        let layer = self.layer_center();
        let layer_pose = RigidPose {
            position: geometry::add(
                center,
                geometry::rotate(plane.orientation, [layer.x, -layer.y, 0.0]),
            ),
            orientation: plane.orientation,
        };
        Some(WatchFrame { layer_pose, plane })
    }

    /// Updates visibility at `now`. `grip`/`head` are `None` when not
    /// tracked; with the menu open the watch always shows (plan §5.2).
    pub(crate) fn update(
        &mut self,
        grip: Option<RigidPose>,
        head: Option<RigidPose>,
        menu_open: bool,
        now: f64,
    ) {
        let tracked = grip.zip(head);
        let wanted = match self.config.mode {
            WatchMode::Off => false,
            WatchMode::Always => tracked.is_some(),
            WatchMode::Gaze => {
                let sample = tracked.and_then(|(grip, head)| {
                    let frame = self.place(grip, head)?;
                    GazeSample::measure(grip, frame.plane.position, head)
                });
                let gaze = self.gaze.update(sample, now);
                tracked.is_some() && (gaze || menu_open)
            }
        };
        if wanted != self.shown {
            self.from = WatchDrop::ALL.map(|drop| self.appear_scale(drop, now));
            self.shown = wanted;
            self.changed_at = now;
            if !wanted {
                self.set_hovered(None, now);
            }
        }
    }

    /// Something is drawn (shown, or still popping out).
    pub(crate) fn drawn(&self, now: f64) -> bool {
        self.shown || (now - self.changed_at) < f64::from(HIDE_SECONDS)
    }

    /// The scale changes at `now` (used to skip repacking uniforms while
    /// settled).
    pub(crate) fn animating(&self, now: f64) -> bool {
        let settle = if self.shown { 2.0 } else { HIDE_SECONDS };
        (now - self.changed_at) < f64::from(settle)
            || self
                .hover
                .iter()
                .any(|spring| !spring.is_settled(now, 0.001))
    }

    /// Pop-in (arrive spring with its short bounce) or pop-out of `drop`.
    fn appear_scale(&self, drop: WatchDrop, now: f64) -> f32 {
        let from = self.from[drop.index()];
        let t = (now - self.changed_at) as f32;
        if self.shown {
            let t = t - drop.stagger();
            if t <= 0.0 {
                return from;
            }
            // Snapped once settled, so the uniforms (and the GPU) rest.
            if SpringParams::ARRIVE.envelope(from - 1.0, 0.0, t) < SETTLED {
                return 1.0;
            }
            (1.0 + SpringParams::ARRIVE.solve(from - 1.0, 0.0, t).0).max(0.0)
        } else if t >= HIDE_SECONDS {
            0.0
        } else {
            SpringParams::LEAVE.solve(from, 0.0, t).0.max(0.0)
        }
    }

    /// Hover growth of `drop`, snapped to its target once settled.
    fn hover_scale(&self, drop: WatchDrop, now: f64) -> f32 {
        let spring = &self.hover[drop.index()];
        if spring.is_settled(now, SETTLED) {
            spring.target()
        } else {
            spring.value(now)
        }
    }

    pub(crate) fn hovered(&self) -> Option<WatchDrop> {
        self.hovered
    }

    pub(crate) fn set_hovered(&mut self, drop: Option<WatchDrop>, now: f64) {
        if drop == self.hovered {
            return;
        }
        if let Some(old) = self.hovered {
            self.hover[old.index()].set_target(1.0, now);
        }
        if let Some(new) = drop {
            self.hover[new.index()].set_target(HOVER_SCALE, now);
        }
        self.hovered = drop;
    }

    fn layer_center(&self) -> Point {
        Point::new(LAYER_CENTER.x * self.config.hand.outward(), LAYER_CENTER.y)
    }

    fn mirrored(&self, point: Point) -> Point {
        Point::new(point.x * self.config.hand.outward(), point.y)
    }

    /// Centre and radius of a round drop (`Battery`, `Monitor`) at `now`.
    fn circle(&self, drop: WatchDrop, now: f64) -> (Point, f32) {
        let (center, radius) = match drop {
            WatchDrop::Battery => (BATTERY_CENTER, BATTERY_RADIUS),
            WatchDrop::Clip => (CLIP_CENTER, CLIP_RADIUS),
            _ => (MONITOR_CENTER, MONITOR_RADIUS),
        };
        let scale = self.appear_scale(drop, now);
        // Budding from the face: the drop slides out while it grows.
        let travel = scale.min(1.0);
        let center = self.mirrored(Point::new(
            center.x * (0.5 + 0.5 * travel),
            center.y * travel,
        ));
        (center, radius * scale * self.hover_scale(drop, now))
    }

    fn face_rect(&self, now: f64) -> Rect {
        let scale =
            self.appear_scale(WatchDrop::Face, now) * self.hover_scale(WatchDrop::Face, now);
        let (w, h) = (FACE_SIZE.x * scale, FACE_SIZE.y * scale);
        Rect::new(-w * 0.5, -h * 0.5, w, h)
    }

    /// The drop under `point` (watch plane, metres) at `now`. The battery
    /// and clip drops only count when they are drawn.
    pub(crate) fn target(
        &self,
        point: Point,
        battery: bool,
        clip: bool,
        now: f64,
    ) -> Option<WatchDrop> {
        if !self.shown {
            return None;
        }
        for drop in [WatchDrop::Clip, WatchDrop::Monitor, WatchDrop::Battery] {
            if (drop == WatchDrop::Battery && !battery) || (drop == WatchDrop::Clip && !clip) {
                continue;
            }
            let (center, radius) = self.circle(drop, now);
            let (dx, dy) = (point.x - center.x, point.y - center.y);
            if (dx * dx + dy * dy).sqrt() <= radius + HIT_MARGIN {
                return Some(drop);
            }
        }
        let face = self.face_rect(now);
        (point.x.abs() <= face.w * 0.5 + HIT_MARGIN && point.y.abs() <= face.h * 0.5 + HIT_MARGIN)
            .then_some(WatchDrop::Face)
    }

    /// Watch-plane point under a hit on the layer quad (`local` in metres
    /// from its centre, `+y` up, as `geometry::QuadHit::local`).
    pub(crate) fn plane_point(&self, local: [f32; 2]) -> Point {
        let center = self.layer_center();
        Point::new(local[0] + center.x, -local[1] + center.y)
    }

    fn to_layer(&self, point: Point) -> Point {
        let center = self.layer_center();
        Point::new(
            (point.x - center.x) * WATCH_PX_PER_M + WATCH_SIZE_PX.0 as f32 * 0.5,
            (point.y - center.y) * WATCH_PX_PER_M + WATCH_SIZE_PX.1 as f32 * 0.5,
        )
    }

    /// The «Gota» layer at `now`; `None` when nothing is visible.
    pub(crate) fn scene(
        &self,
        appearance: Appearance,
        face: &FaceLayout,
        now: f64,
    ) -> Option<GooScene> {
        let mut field = GooField::new(SMOOTHNESS * WATCH_PX_PER_M);
        let mut sprites: [Option<GooSprite>; 4] = [None; 4];
        let mut sprite_count = 0usize;
        let rect = self.face_rect(now);
        if rect.w >= FACE_SIZE.x * MIN_SCALE {
            let origin = self.to_layer(Point::new(rect.x, rect.y));
            let scale = rect.w / FACE_SIZE.x;
            field.push(GooShape::rounded_rect(
                Rect::new(
                    origin.x,
                    origin.y,
                    rect.w * WATCH_PX_PER_M,
                    rect.h * WATCH_PX_PER_M,
                ),
                FACE_RADIUS * scale * WATCH_PX_PER_M,
            ));
            sprites[sprite_count] = Some(
                GooSprite::new(face.face, self.to_layer(Point::new(0.0, 0.0)))
                    .sized(face.face.w * scale, face.face.h * scale)
                    .with_opacity(scale.min(1.0)),
            );
            sprite_count += 1;
        }
        for (drop, source) in [
            (WatchDrop::Battery, face.battery),
            (WatchDrop::Monitor, Some(face.monitor)),
            (WatchDrop::Clip, face.clip),
        ] {
            let Some(source) = source else {
                continue;
            };
            let base = match drop {
                WatchDrop::Battery => BATTERY_RADIUS,
                WatchDrop::Clip => CLIP_RADIUS,
                _ => MONITOR_RADIUS,
            };
            let (center, radius) = self.circle(drop, now);
            if radius < MIN_SCALE * base {
                continue;
            }
            let center = self.to_layer(center);
            field.push(GooShape::circle(center, radius * WATCH_PX_PER_M));
            let size = 2.0 * radius * WATCH_PX_PER_M * source.w / CONTENT_DIAMETER;
            sprites[sprite_count] = Some(
                GooSprite::new(source, center)
                    .sized(size, size)
                    .with_opacity((radius / base).min(1.0)),
            );
            sprite_count += 1;
        }
        if field.shapes().is_empty() {
            return None;
        }
        let mut scene = GooScene::new(field, appearance.liquid());
        for sprite in sprites.into_iter().take(sprite_count).flatten() {
            scene.push_sprite(sprite);
        }
        Some(scene)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::menu::watch_face::{self, FaceContent};
    use snail_ui::Fonts;

    const HEAD: RigidPose = RigidPose {
        position: [0.0, 1.6, 0.0],
        orientation: [0.0, 0.0, 0.0, 1.0],
    };

    /// A grip `distance` metres down-forward of the eyes, its +Y (top face)
    /// turned to them when `facing`, level otherwise.
    fn grip(facing: bool) -> RigidPose {
        let position = [0.05, 1.32, -0.25];
        let orientation = if facing {
            // Top face (+Y) pointing back-up towards the eyes.
            let to_eye = geometry::normalize(geometry::sub(HEAD.position, position)).unwrap();
            let x = [1.0, 0.0, 0.0];
            let z = geometry::normalize(geometry::cross(x, to_eye)).unwrap();
            geometry::from_axes(x, to_eye, z)
        } else {
            // Pointing forward, top face up: the eyes are above and behind.
            geometry::from_axes([1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, -1.0, 0.0])
        };
        RigidPose {
            position,
            orientation,
        }
    }

    /// The head looking down at `target`.
    fn looking_at(target: Vec3) -> RigidPose {
        let back = geometry::normalize(geometry::sub(HEAD.position, target)).unwrap();
        let x = geometry::normalize(geometry::cross([0.0, 1.0, 0.0], back)).unwrap();
        RigidPose {
            orientation: geometry::from_axes(x, geometry::cross(back, x), back),
            ..HEAD
        }
    }

    #[test]
    fn gaze_shows_after_a_quarter_second_and_hides_after_a_glance_away() {
        let mut gaze = GazeGesture::default();
        let raised = GazeSample {
            facing: 0.9,
            looking: 0.95,
            distance: 0.4,
        };
        assert!(!gaze.update(Some(raised), 0.0));
        assert!(!gaze.update(Some(raised), 0.2));
        assert!(gaze.update(Some(raised), 0.26));
        // Between the thresholds nothing changes.
        let between = GazeSample {
            facing: 0.6,
            ..raised
        };
        assert!(gaze.update(Some(between), 1.0));
        let away = GazeSample {
            looking: 0.3,
            ..raised
        };
        assert!(gaze.update(Some(away), 2.0));
        assert!(gaze.update(Some(away), 2.3));
        assert!(
            gaze.update(Some(raised), 2.35),
            "a glance back restarts the hold"
        );
        assert!(gaze.update(Some(away), 2.4));
        assert!(!gaze.update(Some(away), 2.81));
        // Losing tracking hides at once.
        assert!(!gaze.update(None, 3.0));
    }

    #[test]
    fn the_hands_at_rest_or_unwatched_do_not_show_the_watch() {
        let watch = Watch::new(WatchSettings::default());
        let facing = grip(true);
        let frame = watch.place(facing, HEAD).unwrap();
        let watched = looking_at(frame.plane.position);
        let sample = GazeSample::measure(facing, frame.plane.position, watched).unwrap();
        assert!(sample.raised(), "{sample:?}");
        // Looking ahead instead of at the hand.
        let ahead = GazeSample::measure(facing, frame.plane.position, HEAD).unwrap();
        assert!(!ahead.raised(), "{ahead:?}");
        // Controller held level: its top face does not face the eyes.
        let level = grip(false);
        let frame = watch.place(level, HEAD).unwrap();
        let level = GazeSample::measure(
            level,
            frame.plane.position,
            looking_at(frame.plane.position),
        )
        .unwrap();
        assert!(!level.raised(), "{level:?}");
    }

    #[test]
    fn watch_floats_over_the_controller_and_faces_the_eyes() {
        let watch = Watch::new(WatchSettings::default());
        let grip = grip(false);
        let frame = watch.place(grip, HEAD).unwrap();
        let rise = geometry::sub(frame.plane.position, grip.position);
        assert!((geometry::length(rise) - 0.086).abs() < 0.002, "{rise:?}");
        let normal = geometry::rotate(frame.plane.orientation, [0.0, 0.0, 1.0]);
        let to_eye =
            geometry::normalize(geometry::sub(HEAD.position, frame.plane.position)).unwrap();
        assert!(geometry::dot(normal, to_eye) > 0.999);
        // The layer is shifted towards the outside drops (+X for the right hand).
        let shift = geometry::sub(frame.layer_pose.position, frame.plane.position);
        let x = geometry::rotate(frame.plane.orientation, [1.0, 0.0, 0.0]);
        assert!((geometry::dot(shift, x) - LAYER_CENTER.x).abs() < 1e-5);

        let left = Watch::new(WatchSettings {
            hand: WatchHand::Left,
            ..WatchSettings::default()
        });
        let frame = left.place(grip, HEAD).unwrap();
        let shift = geometry::sub(frame.layer_pose.position, frame.plane.position);
        assert!(
            (geometry::dot(shift, x) + LAYER_CENTER.x).abs() < 1e-5,
            "mirrored"
        );
        assert_eq!(WatchHand::Left.laser(), RIGHT);
        assert_eq!(WatchHand::Right.laser(), LEFT);
    }

    #[test]
    fn drops_pop_in_with_a_bounce_and_pop_out() {
        let mut watch = Watch::new(WatchSettings {
            mode: WatchMode::Always,
            ..WatchSettings::default()
        });
        let grip = Some(grip(false));
        watch.update(grip, Some(HEAD), false, 10.0);
        assert!(watch.shown());
        assert_eq!(
            watch.appear_scale(WatchDrop::Battery, 10.02),
            0.0,
            "staggered"
        );
        let peak = (0..60)
            .map(|step| watch.appear_scale(WatchDrop::Face, 10.0 + f64::from(step) * 0.01))
            .fold(0.0_f32, f32::max);
        assert!(peak > 1.02 && peak < 1.3, "short bounce, peak {peak}");
        assert!((watch.appear_scale(WatchDrop::Monitor, 12.0) - 1.0).abs() < 1e-3);
        assert!(!watch.animating(12.0));
        // Settled drops are exactly still: the layer is not redrawn.
        let face = FaceLayout {
            face: Rect::new(0.0, 0.0, 216.0, 120.0),
            battery: Some(Rect::new(0.0, 124.0, 96.0, 96.0)),
            monitor: Rect::new(104.0, 124.0, 96.0, 96.0),
            clip: None,
        };
        let scene = |now| {
            watch
                .scene(Appearance::Nacar, &face, now)
                .unwrap()
                .uniforms()
        };
        assert_eq!(scene(12.1), scene(13.0));
        assert_ne!(scene(10.3), scene(10.31), "still popping");

        // Tracking lost: the drops shrink away, then nothing is drawn.
        watch.update(None, Some(HEAD), false, 20.0);
        assert!(!watch.shown());
        assert!(watch.drawn(20.1) && watch.animating(20.1));
        assert!(watch.appear_scale(WatchDrop::Face, 20.2) < 0.7);
        assert!(!watch.drawn(20.5));

        // Off never shows, not even with the menu open.
        let mut off = Watch::new(WatchSettings {
            mode: WatchMode::Off,
            ..WatchSettings::default()
        });
        off.update(grip, Some(HEAD), true, 1.0);
        assert!(!off.shown());
        // Gaze mode shows with the menu open.
        let mut gaze = Watch::new(WatchSettings::default());
        gaze.update(grip, Some(HEAD), true, 1.0);
        assert!(gaze.shown());
    }

    #[test]
    fn laser_targets_follow_the_drawn_drops_and_the_hand() {
        let mut watch = Watch::new(WatchSettings {
            mode: WatchMode::Always,
            ..WatchSettings::default()
        });
        assert_eq!(
            watch.target(MONITOR_CENTER, true, false, 0.0),
            None,
            "hidden"
        );
        watch.update(Some(grip(false)), Some(HEAD), false, 0.0);
        let now = 5.0;
        assert_eq!(
            watch.target(MONITOR_CENTER, true, false, now),
            Some(WatchDrop::Monitor)
        );
        assert_eq!(
            watch.target(BATTERY_CENTER, true, false, now),
            Some(WatchDrop::Battery)
        );
        assert_eq!(watch.target(BATTERY_CENTER, false, false, now), None);
        assert_eq!(
            watch.target(Point::new(-0.02, 0.01), true, false, now),
            Some(WatchDrop::Face)
        );
        assert_eq!(watch.target(Point::new(-0.07, 0.0), true, false, now), None);
        // Hit on the layer quad: its centre is the layer centre.
        assert_eq!(watch.plane_point([0.0, 0.0]), LAYER_CENTER);
        let monitor = Point::new(MONITOR_CENTER.x - LAYER_CENTER.x, -MONITOR_CENTER.y);
        assert_eq!(
            watch.target(watch.plane_point([monitor.x, monitor.y]), true, false, now),
            Some(WatchDrop::Monitor)
        );

        let mut left = Watch::new(WatchSettings {
            mode: WatchMode::Always,
            hand: WatchHand::Left,
            ..WatchSettings::default()
        });
        left.update(Some(grip(false)), Some(HEAD), false, 0.0);
        let mirrored = Point::new(-MONITOR_CENTER.x, MONITOR_CENTER.y);
        assert_eq!(
            left.target(mirrored, true, false, now),
            Some(WatchDrop::Monitor)
        );
        assert_eq!(left.target(MONITOR_CENTER, true, false, now), None);
        // The Clip drop (RFC-0010 R8) only counts while clips are on, and is
        // mirrored on the left hand too.
        let clip_left = Point::new(-CLIP_CENTER.x, CLIP_CENTER.y);
        assert_eq!(
            left.target(clip_left, true, true, now),
            Some(WatchDrop::Clip)
        );
        assert_ne!(
            left.target(clip_left, true, false, now),
            Some(WatchDrop::Clip)
        );
    }

    #[test]
    fn scene_stays_inside_the_layer_in_both_hands() {
        let mut fonts = Fonts::with_set(Appearance::Nacar.font_category().set()).unwrap();
        let content = FaceContent {
            clip: Some(watch_face::ClipBadge {
                recording: true,
                saving: true,
            }),
            ..FaceContent::sample()
        };
        let (atlas, layout) = watch_face::paint(&mut fonts, Appearance::Nacar, &content);
        for hand in [WatchHand::Right, WatchHand::Left] {
            let mut watch = Watch::new(WatchSettings {
                mode: WatchMode::Always,
                hand,
                ..WatchSettings::default()
            });
            watch.update(Some(grip(false)), Some(HEAD), false, 0.0);
            watch.set_hovered(Some(WatchDrop::Monitor), 0.1);
            let (width, height) = (WATCH_SIZE_PX.0 as f32, WATCH_SIZE_PX.1 as f32);
            // Check every step of the pop-in bounce peak with Monitor and Clip hovered.
            for (hover, offset) in [(WatchDrop::Monitor, 0.0), (WatchDrop::Clip, 2.0)] {
                if offset > 0.0 {
                    watch.set_hovered(Some(hover), offset);
                }
                for step in 1..=100 {
                    let t = offset + step as f64 * 0.02;
                    let Some(scene) = watch.scene(Appearance::Nacar, &layout, t) else {
                        continue;
                    };
                    let bounds = scene.field.cull_bounds();
                    assert!(
                        bounds.x >= 0.0
                            && bounds.y >= 0.0
                            && bounds.right() <= width
                            && bounds.bottom() <= height,
                        "{hand:?} {hover:?} t={t:.2}: {bounds:?}"
                    );
                    for sprite in scene.sprites() {
                        let b = sprite.bounds();
                        assert!(
                            b.x >= 0.0 && b.right() <= width && b.y >= 0.0 && b.bottom() <= height,
                            "{hand:?} {hover:?} t={t:.2}: sprite {b:?}"
                        );
                    }
                }
            }
            watch.set_hovered(Some(WatchDrop::Battery), 4.1);
            let scene = watch.scene(Appearance::Nacar, &layout, 5.0).unwrap();
            let bounds = scene.field.bounds();
            assert!(
                bounds.x >= 2.0
                    && bounds.y >= 2.0
                    && bounds.right() <= width - 2.0
                    && bounds.bottom() <= height - 2.0,
                "{hand:?}: {bounds:?}"
            );
            assert_eq!(scene.sprites().len(), 4);
            for sprite in scene.sprites() {
                let b = sprite.bounds();
                assert!(b.x >= 0.0 && b.right() <= width && b.y >= 0.0 && b.bottom() <= height);
            }
            preview(&scene, &atlas, &format!("watch_{hand:?}"));
        }
        // Without a battery reading there is no battery drop.
        let content = FaceContent {
            battery: None,
            ..FaceContent::sample()
        };
        let (_, layout) = watch_face::paint(&mut fonts, Appearance::Nacar, &content);
        let mut watch = Watch::new(WatchSettings {
            mode: WatchMode::Always,
            ..WatchSettings::default()
        });
        watch.update(Some(grip(false)), Some(HEAD), false, 0.0);
        let scene = watch.scene(Appearance::Nacar, &layout, 3.0).unwrap();
        assert_eq!(scene.field.shapes().len(), 2);
    }

    /// With `SNAIL_ROCIO_PREVIEW=dir`, writes the watch as a PPM.
    fn preview(scene: &GooScene, atlas: &snail_ui::Canvas, name: &str) {
        let Some(dir) = std::env::var_os("SNAIL_ROCIO_PREVIEW") else {
            return;
        };
        let mut canvas = snail_ui::Canvas::new(WATCH_SIZE_PX.0, WATCH_SIZE_PX.1);
        canvas.goo_scene(scene, atlas);
        std::fs::create_dir_all(&dir).expect("preview directory");
        let path = std::path::Path::new(&dir).join(format!("{name}.ppm"));
        std::fs::write(
            path,
            snail_ui::encode_ppm(&canvas, snail_ui::Color::hex(0x2B3036)),
        )
        .expect("write");
    }
}
