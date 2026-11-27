//! Steady desktop clicks with the laser: a short pull clicks where the cursor
//! was before the pull, holding for [`HOLD_TO_DRAG_S`] starts a drag or text
//! selection (plan `docs/plans/LASER_CLICK_HOLD_PLAN.md`).
//!
//! Pulling the trigger rotates the controller by 0.5–2°, which on a desktop
//! screen at arm's length is tens of pixels: without this the PC receives
//! *button down → motion → button up* and selects text instead of clicking.
//! [`ClickStabilizer`] freezes the cursor while a click is being made and
//! decides, frame by frame, which `PointerMotion` and button states go to the
//! PC, so that a button never changes in the same frame as a new motion that
//! it depends on.
//!
//! Pure logic: no OpenXR, no I/O. Thresholds are ray angles, not pixels, so
//! they behave the same for any screen size or distance.

use super::geometry::{self, Quat, Vec3};

/// The trigger starting to move (well below the 0.6 click) freezes the
/// cursor before the pull jerks the controller.
const PREARM_TRIGGER: f32 = 0.15;
/// Below this the trigger counts as released and may pre-arm again.
const PREARM_REARM: f32 = 0.10;
/// A pre-armed freeze that does not become a click thaws after this.
const PREARM_TIMEOUT_S: f64 = 0.150;
/// Holding a button this long starts a drag (text selection, window move).
pub(crate) const HOLD_TO_DRAG_S: f64 = 0.250;
/// Moving the laser this far with a button held starts a drag at once.
const DRAG_BREAKOUT_RAD: f32 = 3.0 * core::f32::consts::PI / 180.0;
/// After a short click the cursor stays put this long (double/triple click)…
const STICKY_S: f64 = 0.300;
/// …unless the laser moves further than this.
const STICKY_RADIUS_RAD: f32 = 1.0 * core::f32::consts::PI / 180.0;
/// A thawed cursor glides back to the laser in this time instead of jumping.
const CATCH_UP_S: f64 = 0.080;
/// UV change that counts as a new motion (≈0.8 px on a 1920 px desktop).
const MOTION_EPSILON: f32 = 4e-4;

/// Mouse buttons in [`ClickInput::want`] / [`ClickOutput::buttons`] order.
pub(crate) const BUTTONS: usize = 3;

/// Where the desktop cursor is: desktop UV plus the world pose of its quad.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CursorPoint {
    /// Normalized desktop coordinates, top-left origin.
    pub uv: [f32; 2],
    pub point: Vec3,
    pub normal: Vec3,
    pub orientation: Quat,
}

impl From<geometry::DesktopHit> for CursorPoint {
    fn from(hit: geometry::DesktopHit) -> Self {
        Self {
            uv: hit.uv,
            point: hit.point,
            normal: hit.normal,
            orientation: hit.orientation,
        }
    }
}

impl CursorPoint {
    fn lerp(self, to: Self, t: f32) -> Self {
        Self {
            uv: [
                self.uv[0] + (to.uv[0] - self.uv[0]) * t,
                self.uv[1] + (to.uv[1] - self.uv[1]) * t,
            ],
            point: geometry::lerp_vec3(self.point, to.point, t),
            normal: to.normal,
            orientation: to.orientation,
        }
    }
}

/// One frame of the mouse hand.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClickInput {
    pub now_s: f64,
    /// Unit direction of the laser.
    pub direction: Vec3,
    /// Where the laser meets the desktop this frame.
    pub hit: Option<CursorPoint>,
    /// Analog trigger of the mouse hand (`0.0` when it may not click).
    pub trigger: f32,
    /// Whether the trigger is permitted to initiate a click or pre-arm freeze
    /// (false when entry-masked or waiting for release after a hand switch).
    pub trigger_allowed: bool,
    /// Buttons the user is holding (left, right, middle), already gated.
    pub want: [bool; BUTTONS],
    /// Buttons the PC currently has pressed.
    pub held: [bool; BUTTONS],
}

/// What to show and send this frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ClickOutput {
    /// Cursor to draw (frozen while a click is being made).
    pub cursor: Option<CursorPoint>,
    /// New `PointerMotion` to send, if the cursor moved.
    pub motion: Option<[f32; 2]>,
    /// Button states to send (left, right, middle).
    pub buttons: [bool; BUTTONS],
    /// A hold just turned into a drag (for a light haptic tick).
    pub drag_started: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Anchor {
    cursor: CursorPoint,
    direction: Vec3,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    /// The cursor follows the laser.
    Free,
    /// The trigger started moving: frozen, waiting for the click.
    PreArm { since: f64, anchor: Anchor },
    /// A button is down at the frozen point.
    Pressed {
        since: f64,
        anchor: Anchor,
        sticky_eligible: bool,
    },
    /// A held button drags: the cursor follows the laser again.
    Dragging,
    /// Just clicked left: frozen briefly so a second click lands on the same pixel.
    Sticky {
        until: f64,
        anchor: Anchor,
        min_trigger: f32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CatchUp {
    from: CursorPoint,
    start: f64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ClickStabilizer {
    phase: Phase,
    catch_up: Option<CatchUp>,
    /// Cursor output last frame (what the PC already has, give or take
    /// [`MOTION_EPSILON`]) and the laser direction then.
    last: Option<Anchor>,
    sent_uv: Option<[f32; 2]>,
    prearm_armed: bool,
    /// Presses held back one frame so their motion arrives first.
    deferred: [bool; BUTTONS],
}

impl Default for ClickStabilizer {
    fn default() -> Self {
        Self {
            phase: Phase::Free,
            catch_up: None,
            last: None,
            sent_uv: None,
            prearm_armed: true,
            deferred: [false; BUTTONS],
        }
    }
}

impl ClickStabilizer {
    /// Forgets everything (hand change, laser left the screen, session end).
    /// The caller releases any held buttons itself.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// True while a click or pre-arm freeze is in progress (including a press
    /// deferred one frame so its motion arrives first).
    pub(crate) fn is_engaged(&self) -> bool {
        matches!(self.phase, Phase::PreArm { .. } | Phase::Pressed { .. })
            || self.deferred.iter().any(|&d| d)
    }

    /// True while the cursor is anchored at a frozen click position.
    pub(crate) fn has_anchor(&self) -> bool {
        matches!(
            self.phase,
            Phase::PreArm { .. } | Phase::Pressed { .. } | Phase::Sticky { .. }
        )
    }

    pub(crate) fn update(&mut self, input: ClickInput) -> ClickOutput {
        let now = input.now_s;
        let carried = self.deferred;
        self.deferred = [false; BUTTONS];
        let want: [bool; BUTTONS] = core::array::from_fn(|i| input.want[i] || carried[i]);
        let any_want = want.iter().any(|&w| w);
        let left_only = want[0] && !want[1] && !want[2];
        let rising = (0..BUTTONS).any(|i| want[i] && !input.held[i]);
        let trigger_finite = input.trigger.is_finite();
        if !input.trigger_allowed || !trigger_finite {
            self.prearm_armed = false;
        } else if input.trigger < PREARM_REARM {
            self.prearm_armed = true;
        }
        let can_prearm = input.trigger_allowed
            && trigger_finite
            && self.prearm_armed
            && input.trigger >= PREARM_TRIGGER;
        let current = input.hit.map(|cursor| Anchor {
            cursor,
            direction: input.direction,
        });
        // Freeze where the cursor already was, not where the pull moved it.
        let freeze = self.last.or(current);
        let mut drag_started = false;
        let away = |anchor: &Anchor| geometry::angle_between(input.direction, anchor.direction);

        self.phase = match self.phase {
            Phase::Free => {
                if any_want {
                    match freeze.filter(|_| rising) {
                        Some(anchor) => Phase::Pressed {
                            since: now,
                            anchor,
                            sticky_eligible: left_only,
                        },
                        // Already held (e.g. after a reset): keep dragging.
                        None => Phase::Dragging,
                    }
                } else if let Some(anchor) = freeze.filter(|_| can_prearm) {
                    self.prearm_armed = false;
                    Phase::PreArm { since: now, anchor }
                } else {
                    Phase::Free
                }
            }
            Phase::PreArm { since, anchor } => {
                if any_want {
                    Phase::Pressed {
                        since: now,
                        anchor,
                        sticky_eligible: left_only,
                    }
                } else if !input.trigger_allowed
                    || !trigger_finite
                    || input.trigger < PREARM_REARM
                    || elapsed_gt(now, since, PREARM_TIMEOUT_S)
                    || away_gt(away(&anchor), DRAG_BREAKOUT_RAD)
                {
                    self.thaw(anchor, now)
                } else {
                    Phase::PreArm { since, anchor }
                }
            }
            Phase::Pressed {
                since,
                anchor,
                sticky_eligible,
            } => {
                let sticky_eligible = sticky_eligible && !want[1] && !want[2];
                if !any_want {
                    if sticky_eligible && now.is_finite() {
                        Phase::Sticky {
                            until: now + STICKY_S,
                            anchor,
                            min_trigger: if trigger_finite { input.trigger } else { 0.0 },
                        }
                    } else {
                        self.thaw(anchor, now)
                    }
                } else if elapsed_ge(now, since, HOLD_TO_DRAG_S)
                    || away_gt(away(&anchor), DRAG_BREAKOUT_RAD)
                {
                    drag_started = true;
                    self.thaw(anchor, now);
                    Phase::Dragging
                } else {
                    Phase::Pressed {
                        since,
                        anchor,
                        sticky_eligible,
                    }
                }
            }
            Phase::Dragging => {
                if any_want {
                    Phase::Dragging
                } else {
                    Phase::Free
                }
            }
            Phase::Sticky {
                until,
                anchor,
                min_trigger,
            } => {
                let min_trigger = if trigger_finite {
                    min_trigger.min(input.trigger)
                } else {
                    min_trigger
                };
                let repull = input.trigger_allowed
                    && trigger_finite
                    && input.trigger >= PREARM_TRIGGER
                    && (self.prearm_armed || input.trigger - min_trigger >= 0.08);
                if rising {
                    Phase::Pressed {
                        since: now,
                        anchor,
                        sticky_eligible: left_only,
                    }
                } else if repull {
                    self.prearm_armed = false;
                    Phase::PreArm { since: now, anchor }
                } else if !now.is_finite()
                    || now >= until
                    || now < until - STICKY_S
                    || away_gt(away(&anchor), STICKY_RADIUS_RAD)
                {
                    self.thaw(anchor, now)
                } else {
                    Phase::Sticky {
                        until,
                        anchor,
                        min_trigger,
                    }
                }
            }
        };

        let cursor = match self.phase {
            Phase::PreArm { anchor, .. }
            | Phase::Pressed { anchor, .. }
            | Phase::Sticky { anchor, .. } => {
                self.catch_up = None;
                Some(anchor.cursor)
            }
            Phase::Free | Phase::Dragging => match (input.hit, self.catch_up) {
                (Some(target), Some(glide)) => {
                    let t = if !now.is_finite() || now < glide.start {
                        1.0
                    } else {
                        ((now - glide.start) / CATCH_UP_S) as f32
                    };
                    if t >= 1.0 || !t.is_finite() {
                        self.catch_up = None;
                        Some(target)
                    } else {
                        let t = t.max(0.0);
                        Some(glide.from.lerp(target, t * t * (3.0 - 2.0 * t)))
                    }
                }
                (hit, _) => {
                    self.catch_up = None;
                    hit
                }
            },
        };
        self.last = cursor.map(|cursor| Anchor {
            cursor,
            direction: input.direction,
        });

        let motion = cursor.map(|c| c.uv).filter(|uv| {
            self.sent_uv.is_none_or(|sent| {
                (sent[0] - uv[0]).abs() > MOTION_EPSILON || (sent[1] - uv[1]).abs() > MOTION_EPSILON
            })
        });
        if motion.is_some() {
            self.sent_uv = motion;
        }

        let mut buttons = want;
        if motion.is_some() {
            for i in 0..BUTTONS {
                // A press waits one frame for the motion it lands on (motion
                // is UDP, buttons are TCP). Only once, so it cannot starve.
                if want[i] && !input.held[i] && !carried[i] {
                    buttons[i] = false;
                    self.deferred[i] = true;
                }
            }
        }

        ClickOutput {
            cursor,
            motion,
            buttons,
            drag_started,
        }
    }

    /// Leaves a frozen phase: the cursor glides from `anchor` to the laser.
    fn thaw(&mut self, anchor: Anchor, now: f64) -> Phase {
        self.catch_up = now.is_finite().then_some(CatchUp {
            from: anchor.cursor,
            start: now,
        });
        Phase::Free
    }
}

fn elapsed_gt(now: f64, since: f64, limit: f64) -> bool {
    !now.is_finite() || !since.is_finite() || now < since || now - since > limit
}

fn elapsed_ge(now: f64, since: f64, limit: f64) -> bool {
    !now.is_finite() || !since.is_finite() || now < since || now - since >= limit
}

fn away_gt(angle: f32, limit: f32) -> bool {
    !angle.is_finite() || angle > limit
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME_S: f64 = 1.0 / 72.0;
    const LEFT_ONLY: [bool; BUTTONS] = [true, false, false];
    const NONE: [bool; BUTTONS] = [false; BUTTONS];

    /// Ray pointing down -Z, yawed by `deg` degrees; the screen at 1.35 m.
    fn aim(deg: f32) -> (Vec3, CursorPoint) {
        let rad = deg.to_radians();
        let direction = [rad.sin(), 0.0, -rad.cos()];
        let x = 1.35 * rad.tan();
        let cursor = CursorPoint {
            uv: [0.5 + x / 1.4, 0.5],
            point: [x, 1.5, -1.35],
            normal: [0.0, 0.0, 1.0],
            orientation: [0.0, 0.0, 0.0, 1.0],
        };
        (direction, cursor)
    }

    /// Drives the stabilizer like `point_desktop` does, tracking what the PC
    /// has pressed and every event it receives in order.
    struct Rig {
        click: ClickStabilizer,
        held: [bool; BUTTONS],
        frame: u32,
        events: Vec<Event>,
        drags: u32,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Event {
        Motion([f32; 2]),
        Button(usize, bool),
    }

    impl Rig {
        fn new() -> Self {
            Self {
                click: ClickStabilizer::default(),
                held: NONE,
                frame: 0,
                events: Vec::new(),
                drags: 0,
            }
        }

        fn now(&self) -> f64 {
            f64::from(self.frame) * FRAME_S
        }

        fn step_with(
            &mut self,
            deg: f32,
            trigger: f32,
            trigger_allowed: bool,
            want: [bool; BUTTONS],
        ) -> ClickOutput {
            let (direction, cursor) = aim(deg);
            let out = self.click.update(ClickInput {
                now_s: self.now(),
                direction,
                hit: Some(cursor),
                trigger,
                trigger_allowed,
                want,
                held: self.held,
            });
            if let Some(uv) = out.motion {
                self.events.push(Event::Motion(uv));
            }
            for i in 0..BUTTONS {
                if out.buttons[i] != self.held[i] {
                    self.events.push(Event::Button(i, out.buttons[i]));
                }
            }
            self.held = out.buttons;
            self.drags += u32::from(out.drag_started);
            self.frame += 1;
            out
        }

        fn step(&mut self, deg: f32, trigger: f32, want: [bool; BUTTONS]) -> ClickOutput {
            self.step_with(deg, trigger, true, want)
        }

        /// Steady aim for `frames` frames, trigger released.
        fn rest(&mut self, deg: f32, frames: u32) {
            for _ in 0..frames {
                self.step(deg, 0.0, NONE);
            }
        }

        /// A trigger pull that jerks the laser by `jerk` degrees and lasts
        /// `held_frames` frames above the click threshold.
        fn pull(&mut self, deg: f32, jerk: f32, held_frames: u32) {
            let ramp = [0.2, 0.45, 0.75];
            for (k, &t) in ramp.iter().enumerate() {
                let d = deg + jerk * (k as f32 + 1.0) / ramp.len() as f32;
                self.step(d, t, [t >= 0.6, false, false]);
            }
            for _ in 0..held_frames {
                self.step(deg + jerk, 0.9, LEFT_ONLY);
            }
            self.step(deg + jerk * 0.6, 0.3, NONE);
            self.step(deg + jerk * 0.3, 0.05, NONE);
        }

        fn events_since(&self, start: usize) -> &[Event] {
            &self.events[start..]
        }
    }

    fn uv_of(deg: f32) -> [f32; 2] {
        aim(deg).1.uv
    }

    /// Equal within the smallest motion that is sent.
    fn close(a: [f32; 2], b: [f32; 2]) -> bool {
        (a[0] - b[0]).abs() <= MOTION_EPSILON && (a[1] - b[1]).abs() <= MOTION_EPSILON
    }

    #[test]
    fn a_jerky_short_pull_clicks_where_the_cursor_was() {
        let mut rig = Rig::new();
        rig.rest(2.0, 10);
        let start = rig.events.len();
        // 1.5° of pull jerk, held ~0.1 s: a click, never a drag.
        rig.pull(2.0, 1.5, 6);
        let events = rig.events_since(start).to_vec();
        let down = events
            .iter()
            .position(|e| *e == Event::Button(0, true))
            .expect("pressed");
        let up = events
            .iter()
            .position(|e| *e == Event::Button(0, false))
            .expect("released");
        assert!(down < up);
        assert!(
            events[..up].iter().all(|e| !matches!(e, Event::Motion(_))),
            "no motion before the click ends: {events:?}"
        );
        assert_eq!(rig.drags, 0);
    }

    #[test]
    fn holding_starts_a_drag_from_the_click_point_and_glides_to_the_laser() {
        let mut rig = Rig::new();
        rig.rest(0.0, 10);
        let start = rig.events.len();
        rig.step(0.0, 0.2, NONE);
        rig.step(0.5, 0.9, LEFT_ONLY);
        assert_eq!(
            rig.events_since(start),
            &[Event::Button(0, true)],
            "press at the frozen point"
        );
        let hold_frames = (HOLD_TO_DRAG_S / FRAME_S).ceil() as u32 + 1;
        let mut first_drag_frame = None;
        for k in 0..hold_frames + 12 {
            // 0.1° per frame: reaches the 3° breakout only after the hold time.
            let out = rig.step(0.5 + k as f32 * 0.1, 0.9, LEFT_ONLY);
            if out.drag_started {
                first_drag_frame = Some(k);
            }
        }
        assert_eq!(rig.drags, 1);
        let first = first_drag_frame.unwrap();
        assert!((16..=19).contains(&first), "drag started at frame {first}");
        // Motion only after the press, starting near the click point and
        // never jumping more than the glide allows.
        let motions: Vec<[f32; 2]> = rig
            .events_since(start)
            .iter()
            .filter_map(|e| match e {
                Event::Motion(uv) => Some(*uv),
                Event::Button(..) => None,
            })
            .collect();
        assert!(!motions.is_empty());
        let click_u = uv_of(0.0)[0];
        let step_limit = uv_of(1.2)[0] - click_u;
        let mut prev = click_u;
        for uv in &motions {
            assert!(
                (uv[0] - prev).abs() < step_limit,
                "jump {prev} -> {}",
                uv[0]
            );
            prev = uv[0];
        }
        // Caught up with the laser by the end.
        let last_deg = 0.5 + (hold_frames + 11) as f32 * 0.1;
        assert!(close(*motions.last().unwrap(), uv_of(last_deg)));
    }

    #[test]
    fn a_big_move_with_the_button_held_drags_at_once() {
        let mut rig = Rig::new();
        rig.rest(0.0, 5);
        rig.step(0.0, 0.9, LEFT_ONLY);
        rig.step(1.0, 0.9, LEFT_ONLY);
        assert_eq!(rig.drags, 0);
        let out = rig.step(3.5, 0.9, LEFT_ONLY);
        assert!(out.drag_started, "3.5° within 30 ms breaks out");
    }

    #[test]
    fn double_click_with_tremor_lands_on_the_same_pixel() {
        let mut rig = Rig::new();
        rig.rest(1.0, 10);
        let start = rig.events.len();
        rig.pull(1.0, 0.8, 4);
        // Hand drifts 0.5° between the clicks.
        rig.step(1.3, 0.0, NONE);
        rig.step(1.5, 0.0, NONE);
        rig.pull(1.5, 0.8, 4);
        let events = rig.events_since(start);
        let buttons: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, Event::Button(..)))
            .collect();
        assert_eq!(buttons.len(), 4, "{events:?}");
        let last_button = events
            .iter()
            .rposition(|e| matches!(e, Event::Button(..)))
            .unwrap();
        assert!(
            events[..last_button]
                .iter()
                .all(|e| !matches!(e, Event::Motion(_))),
            "{events:?}"
        );
    }

    #[test]
    fn sticky_releases_on_timeout_or_a_real_move() {
        let mut rig = Rig::new();
        rig.rest(0.0, 5);
        rig.pull(0.0, 0.3, 3);
        let start = rig.events.len();
        // Small drift: still stuck.
        rig.step(0.6, 0.0, NONE);
        assert!(rig.events_since(start).is_empty());
        // Moving 2°: free again (gliding).
        rig.step(2.0, 0.0, NONE);
        rig.rest(2.0, 8);
        assert!(close(rig.click.sent_uv.unwrap(), uv_of(2.0)));

        // Timeout with the hand still.
        rig.pull(2.0, 0.3, 3);
        let stuck = rig.click.sent_uv.unwrap();
        rig.rest(2.4, 6);
        assert!(close(rig.click.sent_uv.unwrap(), stuck), "within 300 ms");
        rig.rest(2.4, 25);
        assert!(close(rig.click.sent_uv.unwrap(), uv_of(2.4)));
    }

    #[test]
    fn a_resting_finger_does_not_freeze_the_cursor() {
        let mut rig = Rig::new();
        rig.rest(0.0, 5);
        // Finger rests at 0.25: frozen at most PREARM_TIMEOUT, then follows.
        for k in 0..30 {
            rig.step(k as f32 * 0.1, 0.25, NONE);
        }
        assert!(close(rig.click.sent_uv.unwrap(), uv_of(2.9)));
        assert!(rig.events.iter().all(|e| !matches!(e, Event::Button(..))));
    }

    #[test]
    fn digital_buttons_freeze_too_and_a_press_waits_for_its_motion() {
        let mut rig = Rig::new();
        // First frame ever with a button already down: the PC has no
        // position yet, so the motion goes first and the press one frame later.
        rig.step(0.0, 0.0, [false, true, false]);
        assert_eq!(rig.events, vec![Event::Motion(uv_of(0.0))]);
        rig.step(0.4, 0.0, [false, true, false]);
        assert_eq!(rig.events.last(), Some(&Event::Button(1, true)));
        rig.step(0.6, 0.0, NONE);
        assert_eq!(rig.events.last(), Some(&Event::Button(1, false)));
        assert_eq!(rig.events.len(), 3, "{:?}", rig.events);

        // A one-frame tap that had to wait is still delivered.
        let mut rig = Rig::new();
        rig.step(0.0, 0.0, [false, false, true]);
        rig.step(0.0, 0.0, NONE);
        rig.step(0.0, 0.0, NONE);
        assert_eq!(
            rig.events,
            vec![
                Event::Motion(uv_of(0.0)),
                Event::Button(2, true),
                Event::Button(2, false)
            ]
        );
    }

    #[test]
    fn reset_forgets_the_frozen_point() {
        let mut rig = Rig::new();
        rig.rest(0.0, 3);
        rig.step(0.0, 0.2, NONE);
        rig.click.reset();
        let out = rig.step(2.0, 0.0, NONE);
        assert!(close(out.cursor.unwrap().uv, uv_of(2.0)));
        assert_eq!(out.motion, Some(uv_of(2.0)));
    }

    #[test]
    fn tiny_angles_are_measured_precisely() {
        let (a, _) = aim(0.0);
        let (b, _) = aim(0.05);
        let got = geometry::angle_between(a, b).to_degrees();
        assert!((got - 0.05).abs() < 0.005, "{got}");
    }

    #[test]
    fn right_and_middle_clicks_do_not_enter_sticky() {
        for btn in [1_usize, 2] {
            let mut rig = Rig::new();
            rig.rest(0.0, 5);
            let mut want = NONE;
            want[btn] = true;
            rig.step(0.0, 0.0, want);
            rig.step(0.3, 0.0, NONE);
            // Immediately moving 0.4° (which would stay stuck under Sticky) moves at once.
            let out = rig.step(0.4, 0.0, NONE);
            assert!(
                out.motion.is_some(),
                "button {btn} should thaw immediately instead of entering Sticky"
            );
        }
    }

    #[test]
    fn fast_double_click_with_partial_trigger_release_re_enters_prearm() {
        let mut rig = Rig::new();
        rig.rest(1.0, 5);
        let start = rig.events.len();
        rig.pull(1.0, 0.8, 4);
        // Finger only releases partway (0.25, below 0.40 release but above 0.10 rearm).
        rig.step(1.1, 0.25, NONE);
        // Second quick pull starts from 0.25 -> 0.35 -> 0.75 with a 0.8° jerk.
        rig.step(1.4, 0.35, NONE);
        rig.step(1.9, 0.75, LEFT_ONLY);
        rig.step(1.9, 0.75, LEFT_ONLY);
        rig.step(1.5, 0.0, NONE);

        let events = rig.events_since(start);
        let buttons: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, Event::Button(0, _)))
            .collect();
        assert_eq!(buttons.len(), 4, "{events:?}");
        let last_button = events
            .iter()
            .rposition(|e| matches!(e, Event::Button(0, _)))
            .unwrap();
        assert!(
            events[..last_button]
                .iter()
                .all(|e| !matches!(e, Event::Motion(_))),
            "double-click should land on the same pixel: {events:?}"
        );
    }

    #[test]
    fn blocked_trigger_does_not_spuriously_prearm_when_unblocked() {
        let mut rig = Rig::new();
        rig.rest(0.0, 5);
        // Trigger arrives held while blocked (e.g. hand-switch wait_release or entry mask).
        rig.step_with(0.0, 0.8, false, NONE);
        // Trigger starts releasing past 0.5 so trigger_allowed turns back on at 0.45.
        let out = rig.step_with(0.5, 0.45, true, NONE);
        assert!(
            out.motion.is_some(),
            "releasing a blocked trigger must not freeze the cursor in PreArm"
        );
    }

    #[test]
    fn non_monotonic_and_nan_timestamps_never_stick() {
        let mut click = ClickStabilizer::default();
        let (dir, cursor) = aim(0.0);
        click.update(ClickInput {
            now_s: 1.0,
            direction: dir,
            hit: Some(cursor),
            trigger: 0.0,
            trigger_allowed: true,
            want: NONE,
            held: NONE,
        });
        // Enter PreArm at t = 1.014.
        click.update(ClickInput {
            now_s: 1.014,
            direction: dir,
            hit: Some(cursor),
            trigger: 0.25,
            trigger_allowed: true,
            want: NONE,
            held: NONE,
        });
        assert!(click.has_anchor());

        // Clock jumps backward: must thaw instead of staying frozen.
        let (dir2, cursor2) = aim(0.5);
        let out_back = click.update(ClickInput {
            now_s: 0.5,
            direction: dir2,
            hit: Some(cursor2),
            trigger: 0.25,
            trigger_allowed: true,
            want: NONE,
            held: NONE,
        });
        assert!(!click.has_anchor());
        assert_eq!(out_back.cursor, Some(cursor));
        let out_after_glide = click.update(ClickInput {
            now_s: 0.6,
            direction: dir2,
            hit: Some(cursor2),
            trigger: 0.25,
            trigger_allowed: true,
            want: NONE,
            held: NONE,
        });
        assert_eq!(out_after_glide.motion, Some(cursor2.uv));

        // NaN timestamp while Sticky must also thaw cleanly.
        click.update(ClickInput {
            now_s: 2.0,
            direction: dir,
            hit: Some(cursor),
            trigger: 0.9,
            trigger_allowed: true,
            want: LEFT_ONLY,
            held: NONE,
        });
        click.update(ClickInput {
            now_s: 2.02,
            direction: dir,
            hit: Some(cursor),
            trigger: 0.0,
            trigger_allowed: true,
            want: NONE,
            held: LEFT_ONLY,
        });
        assert!(click.has_anchor());
        let (dir3, cursor3) = aim(1.0);
        let out_nan = click.update(ClickInput {
            now_s: f64::NAN,
            direction: dir3,
            hit: Some(cursor3),
            trigger: 0.0,
            trigger_allowed: true,
            want: NONE,
            held: NONE,
        });
        assert!(!click.has_anchor());
        assert_eq!(out_nan.motion, Some(cursor3.uv));
    }
}
