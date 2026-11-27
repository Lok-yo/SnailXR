//! Motion of the «Rocío» menu (plan `BUBBLE_MENU_ROCIO_PLAN.md`, §3.3–3.4):
//! springs solved in closed form, squash & stretch from velocity, the swap
//! timeline, the idle float and «reduce motion».
//!
//! Everything is a pure function of time. The same start state sampled at the
//! same `now` gives the same numbers at 72, 90 or 120 Hz, and the numbers are
//! bit-identical on every host: only IEEE operations, `sqrt` and the
//! polynomials of the private `math` module are used.
//!
//! Times are absolute seconds as `f64` (the XR display time), so long sessions
//! keep sub-microsecond precision; durations are `f32` seconds. Distances are
//! meters on the plane of the Gota layer, `y` down like the rest of the crate.
//! Squash and scale are unit-free.

use crate::geom::Point;
use crate::math;

/// Damped harmonic oscillator: undamped frequency in Hz and damping ratio ζ
/// (`< 1` bounces, `1` is critical, `> 1` creeps).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpringParams {
    pub frequency: f32,
    pub damping: f32,
}

impl SpringParams {
    /// The drop that arrives at the active slot: overshoots ~20 % (plan
    /// §3.3). The plan's ζ ≈ 0.38 would overshoot 27 %, so ζ = 0.45.
    pub const ARRIVE: Self = Self::new(1.35, 0.45);
    /// The drop that goes back to the cluster: ζ ≈ 0.5.
    pub const LEAVE: Self = Self::new(1.35, 0.5);
    /// Landing jelly on the scale: ζ ≈ 0.2, 2–3 visible cycles.
    pub const JELLY: Self = Self::new(3.2, 0.2);
    /// Radius change when a drop moves between slots of different size.
    pub const RADIUS: Self = Self::new(1.6, 0.6);
    /// Hover grow and float on/off ([`HOVER_SCALE`], [`idle_float`]).
    pub const HOVER: Self = Self::new(3.0, 0.7);
    /// The lens bounce when the new neck reconnects.
    pub const LENS: Self = Self::new(4.5, 0.35);
    /// Liquid flowing to a new choice inside the lens (HUD-9): 95 % of the
    /// way in about 150 ms, a hint of overshoot, a sub-pixel tail after.
    pub const FLOW: Self = Self::new(4.6, 0.8);

    pub const fn new(frequency: f32, damping: f32) -> Self {
        Self { frequency, damping }
    }

    fn omega(self) -> f32 {
        core::f32::consts::TAU * self.frequency.max(0.0)
    }

    /// Offset from the target and velocity `t` seconds after starting with
    /// `offset` and `velocity`. Exact solution, no integration error.
    pub fn solve(self, offset: f32, velocity: f32, t: f32) -> (f32, f32) {
        if t <= 0.0 || self.frequency <= 0.0 {
            return (offset, velocity);
        }
        let (w0, z) = (self.omega(), self.damping.max(0.0));
        if z < 1.0 - 1e-4 {
            let root = (1.0 - z * z).sqrt();
            let wd = w0 * root;
            let decay = math::exp(-z * w0 * t);
            if decay == 0.0 {
                return (0.0, 0.0);
            }
            let (s, c) = math::sin_cos_turns(self.frequency * root * t);
            let a = offset;
            let b = (velocity + z * w0 * a) / wd;
            let x = decay * (a * c + b * s);
            let v = decay * ((b * wd - z * w0 * a) * c - (a * wd + z * w0 * b) * s);
            (x, v)
        } else if z <= 1.0 + 1e-4 {
            let decay = math::exp(-w0 * t);
            if decay == 0.0 {
                return (0.0, 0.0);
            }
            let b = velocity + w0 * offset;
            let x = (offset + b * t) * decay;
            (x, (b - w0 * (offset + b * t)) * decay)
        } else {
            let root = w0 * (z * z - 1.0).sqrt();
            // Compute the larger-magnitude root directly and derive r1 from
            // r1 * r2 = w0^2 to avoid catastrophic cancellation at large z.
            let r2 = -z * w0 - root;
            let r1 = (w0 * w0) / r2;
            let c1 = (velocity - r2 * offset) / (2.0 * root);
            let c2 = offset - c1;
            let (e1, e2) = (math::exp(r1 * t), math::exp(r2 * t));
            if e1 == 0.0 && e2 == 0.0 {
                return (0.0, 0.0);
            }
            (c1 * e1 + c2 * e2, r1 * c1 * e1 + r2 * c2 * e2)
        }
    }

    /// An upper bound of `|offset|` at `t` and every later time. It never
    /// grows, so «settled» never flickers back.
    pub fn envelope(self, offset: f32, velocity: f32, t: f32) -> f32 {
        if self.frequency <= 0.0 {
            return offset.abs();
        }
        let t = t.max(0.0);
        let (w0, z) = (self.omega(), self.damping.max(0.0));
        if z < 1.0 - 1e-4 {
            let decay = math::exp(-z * w0 * t);
            if decay == 0.0 {
                return 0.0;
            }
            let wd = w0 * (1.0 - z * z).sqrt();
            let b = (velocity + z * w0 * offset) / wd;
            decay * math::length(offset, b)
        } else if z <= 1.0 + 1e-4 {
            // |(a + b·t)·e^(-w0·t)| ≤ (|a| + |b|·t)·e^(-w0·t), and that bound
            // only decreases once t ≥ 1/w0 - |a|/|b|; clamp to its peak before.
            let b = (velocity + w0 * offset).abs();
            let peak = if b > 0.0 {
                (1.0 / w0 - offset.abs() / b).max(0.0)
            } else {
                0.0
            };
            let t = t.max(peak);
            let decay = math::exp(-w0 * t);
            if decay == 0.0 {
                return 0.0;
            }
            (offset.abs() + b * t) * decay
        } else {
            let root = w0 * (z * z - 1.0).sqrt();
            let r2 = -z * w0 - root;
            let r1 = (w0 * w0) / r2;
            let c1 = (velocity - r2 * offset) / (2.0 * root);
            let c2 = offset - c1;
            let (e1, e2) = (math::exp(r1 * t), math::exp(r2 * t));
            if e1 == 0.0 && e2 == 0.0 {
                return 0.0;
            }
            c1.abs() * e1 + c2.abs() * e2
        }
    }
}

/// A scalar spring toward a target that can be retargeted or kicked at any
/// time without a jump in value or velocity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spring {
    pub params: SpringParams,
    target: f32,
    offset: f32,
    velocity: f32,
    since: f64,
}

impl Spring {
    /// Resting at `value`.
    pub const fn at_rest(params: SpringParams, value: f32) -> Self {
        Self {
            params,
            target: value,
            offset: 0.0,
            velocity: 0.0,
            since: 0.0,
        }
    }

    pub fn target(&self) -> f32 {
        self.target
    }

    /// Value and velocity at `now`.
    pub fn sample(&self, now: f64) -> (f32, f32) {
        let (offset, velocity) =
            self.params
                .solve(self.offset, self.velocity, (now - self.since) as f32);
        (self.target + offset, velocity)
    }

    pub fn value(&self, now: f64) -> f32 {
        self.sample(now).0
    }

    /// Moves the target from `now` on; value and velocity stay continuous.
    pub fn set_target(&mut self, target: f32, now: f64) {
        if target == self.target {
            return;
        }
        self.restart(now);
        self.offset += self.target - target;
        self.target = target;
    }

    /// Adds `velocity` at `now` (a flick, a landing).
    pub fn kick(&mut self, velocity: f32, now: f64) {
        self.restart(now);
        self.velocity += velocity;
    }

    /// Jumps to `value` at rest, for «reduce motion».
    pub fn snap(&mut self, value: f32) {
        *self = Self::at_rest(self.params, value);
    }

    /// Within `tolerance` of the target now and forever after.
    pub fn is_settled(&self, now: f64, tolerance: f32) -> bool {
        self.params
            .envelope(self.offset, self.velocity, (now - self.since) as f32)
            <= tolerance
    }

    fn restart(&mut self, now: f64) {
        let (offset, velocity) =
            self.params
                .solve(self.offset, self.velocity, (now - self.since) as f32);
        self.offset = offset;
        self.velocity = velocity;
        self.since = now;
    }
}

/// Elongation of a drop along its motion. `along · across = 1`, so the area
/// of the drop is preserved (`GooShape::drop` in `canvas::goo` takes it).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Squash {
    /// `1` round, up to [`MAX_STRETCH`].
    pub stretch: f32,
    /// Unit direction of the long axis.
    pub axis: Point,
}

/// Maximum elongation, ×1.25 along the motion (plan §3.3).
pub const MAX_STRETCH: f32 = 1.25;

/// Speed, in drop radii per second, at which a drop reaches about 70 % of its
/// maximum stretch.
pub const STRETCH_SPEED: f32 = 10.0;

/// A glide eases its stretch in over this time, so the launch kick does not
/// pop the drop into an ellipse in one frame.
const STRETCH_EASE_IN: f32 = 0.08;

impl Squash {
    pub const NONE: Self = Self {
        stretch: 1.0,
        axis: Point::new(1.0, 0.0),
    };

    /// Stretch for a drop of `radius` moving at `velocity`. Saturates
    /// smoothly at [`MAX_STRETCH`], so a fast flick never flattens a drop.
    pub fn from_velocity(velocity: Point, radius: f32) -> Self {
        let speed = math::length(velocity.x, velocity.y);
        if speed <= 0.0 || radius <= 0.0 {
            return Self::NONE;
        }
        let x = speed / (radius * STRETCH_SPEED);
        let saturation = x / (1.0 + x * x).sqrt();
        Self {
            stretch: 1.0 + (MAX_STRETCH - 1.0) * saturation,
            axis: Point::new(velocity.x / speed, velocity.y / speed),
        }
    }

    /// `(along, across)` radii of a drop of `radius`; same area as the circle.
    pub fn radii(self, radius: f32) -> (f32, f32) {
        (radius * self.stretch, radius / self.stretch)
    }
}

/// Where a drop is and how it moves; the start of a [`Glide`] or [`Swap`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DropState {
    pub center: Point,
    pub velocity: Point,
    pub radius: f32,
}

impl DropState {
    /// A drop at rest.
    pub const fn at(center: Point, radius: f32) -> Self {
        Self {
            center,
            velocity: Point::new(0.0, 0.0),
            radius,
        }
    }
}

/// A drop as it should be drawn this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DropMotion {
    pub center: Point,
    pub velocity: Point,
    /// Radius including anticipation, jelly and hover scale.
    pub radius: f32,
    pub squash: Squash,
    /// `1` opaque; below 1 only with «reduce motion».
    pub opacity: f32,
}

impl DropMotion {
    /// State to start a new [`Glide`] or [`Swap`] from, for interruptions.
    pub fn state(&self) -> DropState {
        DropState {
            center: self.center,
            velocity: self.velocity,
            radius: self.radius,
        }
    }
}

/// Tolerance under which a drop counts as arrived: 0.2 mm.
pub const SETTLE_DISTANCE: f32 = 0.000_2;

/// One drop springing to a slot along an arc, changing radius on the way.
/// Used by [`Swap`] and on its own (the active drop going back to the cluster
/// when the lens closes, a drop interrupted mid-swap).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Glide {
    start: f64,
    target: Point,
    offset: Point,
    velocity: Point,
    params: SpringParams,
    to_radius: f32,
    radius_offset: f32,
    initial_stretch: f32,
}

/// Perpendicular launch speed of a glide, in path lengths per second. It
/// curves the path to the left of the motion, so two drops swapping places
/// take opposite arcs (plan §3.3).
pub const ARC_SPEED: f32 = 2.2;

impl Glide {
    /// Starts at `start` from `from` toward `to`, ending with `to_radius`.
    /// `arc` multiplies [`ARC_SPEED`]: `0` for a straight path.
    pub fn new(
        from: DropState,
        to: Point,
        to_radius: f32,
        params: SpringParams,
        arc: f32,
        start: f64,
    ) -> Self {
        let (dx, dy) = (to.x - from.center.x, to.y - from.center.y);
        let launch = ARC_SPEED * arc;
        let initial_stretch = Squash::from_velocity(from.velocity, from.radius).stretch;
        Self {
            start,
            target: to,
            offset: Point::new(-dx, -dy),
            velocity: Point::new(from.velocity.x - dy * launch, from.velocity.y + dx * launch),
            params,
            to_radius,
            radius_offset: from.radius - to_radius,
            initial_stretch,
        }
    }

    pub fn target(&self) -> Point {
        self.target
    }

    fn elapsed(&self, now: f64) -> f32 {
        (now - self.start) as f32
    }

    /// The drop at `now`. Before `start` it stays where it began.
    pub fn sample(&self, now: f64) -> DropMotion {
        let t = self.elapsed(now);
        let (x, vx) = self.params.solve(self.offset.x, self.velocity.x, t);
        let (y, vy) = self.params.solve(self.offset.y, self.velocity.y, t);
        let (r, _) = SpringParams::RADIUS.solve(self.radius_offset, 0.0, t);
        let radius = (self.to_radius + r).max(0.0);
        let velocity = Point::new(vx, vy);
        let ease = smoothstep(0.0, STRETCH_EASE_IN, t);
        let mut squash = Squash::from_velocity(velocity, radius);
        squash.stretch = self.initial_stretch + (squash.stretch - self.initial_stretch) * ease;
        DropMotion {
            center: Point::new(self.target.x + x, self.target.y + y),
            velocity,
            radius,
            squash,
            opacity: 1.0,
        }
    }

    /// Seconds after `start` at which the drop first reaches the slot
    /// (crosses the line through the slot perpendicular to the path), found
    /// by scanning the exact solution every millisecond for up to 2 s.
    pub fn arrival(&self) -> Option<f32> {
        let distance = math::length(self.offset.x, self.offset.y);
        if distance <= SETTLE_DISTANCE {
            return Some(0.0);
        }
        let (ux, uy) = (-self.offset.x / distance, -self.offset.y / distance);
        (1..=2000).map(|ms| ms as f32 / 1000.0).find(|&t| {
            let (x, _) = self.params.solve(self.offset.x, self.velocity.x, t);
            let (y, _) = self.params.solve(self.offset.y, self.velocity.y, t);
            x * ux + y * uy >= 0.0
        })
    }

    /// Within [`SETTLE_DISTANCE`] of the slot (and the radius within 1 %) now
    /// and forever after.
    pub fn is_settled(&self, now: f64) -> bool {
        let t = self.elapsed(now);
        let x = self.params.envelope(self.offset.x, self.velocity.x, t);
        let y = self.params.envelope(self.offset.y, self.velocity.y, t);
        let r = SpringParams::RADIUS.envelope(self.radius_offset, 0.0, t);
        math::length(x, y) <= SETTLE_DISTANCE
            && r <= (self.to_radius.abs() * 0.01).max(SETTLE_DISTANCE)
    }
}

/// The neck between the active slot and the lens during a swap.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Neck {
    /// The old neck thinning toward the outgoing drop: thickness `1 → 0`.
    Breaking(f32),
    /// No neck.
    Broken,
    /// The new neck growing from the incoming drop to the lens: length
    /// fraction `0 → 1`.
    Growing(f32),
    /// Fully joined again.
    Joined,
}

/// The droplet left when the old neck snaps, absorbed by the lens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Droplet {
    /// `0` at the active slot … `1` at the lens.
    pub along: f32,
    /// Radius as a fraction of the full neck thickness: `1 → 0`.
    pub size: f32,
}

/// Which screen the lens shows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LensScreen {
    /// The screen of the drop that is leaving.
    Old,
    /// The screen of the drop that arrives.
    New,
}

/// The lens screen this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LensContent {
    pub screen: LensScreen,
    pub opacity: f32,
    /// Downward offset in lens pixels; the new screen rises 6 px into place.
    pub offset_px: f32,
}

/// Rise of the new lens screen (plan §3.3).
pub const CONTENT_RISE_PX: f32 = 6.0;

/// One frame of a [`Swap`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SwapFrame {
    /// The chosen drop, going to the active slot.
    pub incoming: DropMotion,
    /// The previously active drop, going to the slot the chosen one left.
    pub outgoing: DropMotion,
    pub neck: Neck,
    pub droplet: Option<Droplet>,
    /// Vertical offset of the lens in meters, `+` down. The lens only moves
    /// here, never while idle.
    pub lens_offset: f32,
    pub content: LensContent,
}

/// A haptic cue of the swap. The caller plays it on the controller that
/// chose the drop.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SwapCue {
    /// t = 0: the chosen drop squeezes before leaving. 8 ms.
    Anticipate,
    /// The chosen drop reaches the active slot. Soft, 12 ms.
    Land,
}

impl SwapCue {
    pub const fn duration_s(self) -> f32 {
        match self {
            Self::Anticipate => 0.008,
            Self::Land => 0.012,
        }
    }

    /// Normalized amplitude, `0..=1`.
    pub const fn amplitude(self) -> f32 {
        match self {
            Self::Anticipate => 0.35,
            Self::Land => 0.2,
        }
    }
}

/// What the caller describes to start a swap.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SwapSpec {
    /// The chosen drop, wherever it is now (idle float, or mid-glide).
    pub incoming: DropState,
    /// The active drop, wherever it is now.
    pub outgoing: DropState,
    /// Where the chosen drop ends, and its radius there.
    pub active_slot: Point,
    pub active_radius: f32,
    /// The slot the chosen drop leaves, where the active one goes.
    pub home_slot: Point,
    pub home_radius: f32,
    /// 200 ms cross-fade, no squash, arc or bounce.
    pub reduce_motion: bool,
}

/// Timeline of the swap (plan §3.3), in seconds after the tap.
pub mod timing {
    /// Anticipation: the chosen drop squeezes to [`super::ANTICIPATION_SCALE`].
    pub const DEPART: f32 = 0.04;
    /// The old neck thins and snaps.
    pub const NECK_BROKEN: f32 = 0.12;
    /// The droplet left by the neck travels into the lens.
    pub const DROPLET: (f32, f32) = (0.09, 0.22);
    /// The old screen fades out.
    pub const CONTENT_OUT: f32 = 0.12;
    /// The new neck grows to the lens; the lens bounces when it joins.
    pub const NECK_GROW: (f32, f32) = (0.30, 0.48);
    /// The new screen fades in and rises.
    pub const CONTENT_IN: (f32, f32) = (0.32, 0.50);
    /// «Reduce motion»: everything is a cross-fade of this length.
    pub const REDUCED: f32 = 0.2;
}

/// Scale of the chosen drop at the end of the anticipation.
pub const ANTICIPATION_SCALE: f32 = 0.9;
/// The squeezed drop regaining its size after it departs.
const RECOVER: SpringParams = SpringParams::new(4.0, 0.6);
/// Initial scale velocity of the landing jelly (about ±6 % at its peak).
const JELLY_KICK: f32 = -1.7;
/// Initial speed of the lens bounce, m/s (about 2 mm at its peak).
const LENS_KICK: f32 = 0.09;

/// The swap of plan §3.3: the chosen drop arcs to the active slot and lands
/// with jelly while the active one arcs back to the cluster, the neck snaps
/// and regrows, and the lens screen cross-fades.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Swap {
    start: f64,
    spec: SwapSpec,
    incoming: Glide,
    outgoing: Glide,
    /// Seconds after the tap.
    landing: f32,
    cues_played: u8,
}

impl Swap {
    pub fn new(spec: SwapSpec, now: f64) -> Self {
        let depart = now + f64::from(timing::DEPART);
        // The chosen drop coasts on its velocity during the anticipation.
        let coasted = DropState {
            center: advance(spec.incoming.center, spec.incoming.velocity, timing::DEPART),
            ..spec.incoming
        };
        let incoming = Glide::new(
            coasted,
            spec.active_slot,
            spec.active_radius,
            SpringParams::ARRIVE,
            1.0,
            depart,
        );
        let outgoing = Glide::new(
            spec.outgoing,
            spec.home_slot,
            spec.home_radius,
            SpringParams::LEAVE,
            1.0,
            now,
        );
        let landing = if spec.reduce_motion {
            timing::REDUCED
        } else {
            timing::DEPART + incoming.arrival().unwrap_or(0.38)
        };
        Self {
            start: now,
            spec,
            incoming,
            outgoing,
            landing,
            cues_played: 0,
        }
    }

    /// Seconds after the tap at which the chosen drop lands.
    pub fn landing(&self) -> f32 {
        self.landing
    }

    fn elapsed(&self, now: f64) -> f32 {
        (now - self.start) as f32
    }

    /// The swap at `now`.
    pub fn sample(&self, now: f64) -> SwapFrame {
        let t = self.elapsed(now);
        if self.spec.reduce_motion {
            return self.sample_reduced(t);
        }

        let mut incoming = if t < timing::DEPART {
            let squeeze = smoothstep(0.0, timing::DEPART, t);
            let scale = 1.0 + (ANTICIPATION_SCALE - 1.0) * squeeze;
            let start = self.spec.incoming;
            DropMotion {
                center: advance(start.center, start.velocity, t.max(0.0)),
                velocity: start.velocity,
                radius: start.radius * scale,
                squash: Squash::from_velocity(start.velocity, start.radius),
                opacity: 1.0,
            }
        } else {
            let mut drop = self.incoming.sample(now);
            let (recover, _) = RECOVER.solve(ANTICIPATION_SCALE - 1.0, 0.0, t - timing::DEPART);
            drop.radius *= 1.0 + recover;
            drop
        };
        if t >= self.landing {
            let (jelly, _) = SpringParams::JELLY.solve(0.0, JELLY_KICK, t - self.landing);
            incoming.radius *= 1.0 + jelly;
        }

        let neck = if t < timing::NECK_BROKEN {
            Neck::Breaking(1.0 - smoothstep(0.0, timing::NECK_BROKEN, t))
        } else if t < timing::NECK_GROW.0 {
            Neck::Broken
        } else if t < timing::NECK_GROW.1 {
            Neck::Growing(smoothstep(timing::NECK_GROW.0, timing::NECK_GROW.1, t))
        } else {
            Neck::Joined
        };

        let (d0, d1) = timing::DROPLET;
        let droplet = (t >= d0 && t < d1).then(|| {
            let p = smoothstep(d0, d1, t);
            Droplet {
                along: p,
                size: 1.0 - p,
            }
        });

        let lens_offset = if t >= timing::NECK_GROW.1 {
            SpringParams::LENS
                .solve(0.0, LENS_KICK, t - timing::NECK_GROW.1)
                .0
        } else {
            0.0
        };

        let content = if t < timing::CONTENT_IN.0 {
            LensContent {
                screen: LensScreen::Old,
                opacity: 1.0 - smoothstep(0.0, timing::CONTENT_OUT, t),
                offset_px: 0.0,
            }
        } else {
            let p = smoothstep(timing::CONTENT_IN.0, timing::CONTENT_IN.1, t);
            LensContent {
                screen: LensScreen::New,
                opacity: p,
                offset_px: CONTENT_RISE_PX * (1.0 - p),
            }
        };

        SwapFrame {
            incoming,
            outgoing: self.outgoing.sample(now),
            neck,
            droplet,
            lens_offset,
            content,
        }
    }

    fn sample_reduced(&self, t: f32) -> SwapFrame {
        let half = timing::REDUCED / 2.0;
        let out = smoothstep(0.0, half, t);
        let back = smoothstep(half, timing::REDUCED, t);
        let first_half = t < half;
        let place = |center: Point, radius: f32, opacity: f32| DropMotion {
            center,
            velocity: Point::new(0.0, 0.0),
            radius,
            squash: Squash::NONE,
            opacity,
        };
        let spec = &self.spec;
        let (incoming, outgoing) = if first_half {
            (
                place(spec.incoming.center, spec.incoming.radius, 1.0 - out),
                place(spec.outgoing.center, spec.outgoing.radius, 1.0 - out),
            )
        } else {
            (
                place(spec.active_slot, spec.active_radius, back),
                place(spec.home_slot, spec.home_radius, back),
            )
        };
        let (neck, content) = if first_half {
            (
                Neck::Breaking(1.0 - out),
                LensContent {
                    screen: LensScreen::Old,
                    opacity: 1.0 - out,
                    offset_px: 0.0,
                },
            )
        } else {
            (
                if back < 1.0 {
                    Neck::Growing(back)
                } else {
                    Neck::Joined
                },
                LensContent {
                    screen: LensScreen::New,
                    opacity: back,
                    offset_px: 0.0,
                },
            )
        };
        SwapFrame {
            incoming,
            outgoing,
            neck,
            droplet: None,
            lens_offset: 0.0,
            content,
        }
    }

    /// Cues whose time has come and that were not returned before. Call once
    /// per frame; each cue comes out exactly once at any frame rate.
    pub fn take_cues(&mut self, now: f64) -> impl Iterator<Item = SwapCue> {
        let t = self.elapsed(now);
        let due = [(SwapCue::Anticipate, 0.0), (SwapCue::Land, self.landing)];
        let mut fired = [None; 2];
        for (index, (cue, at)) in due.into_iter().enumerate() {
            let bit = 1 << index;
            if t >= at && self.cues_played & bit == 0 {
                self.cues_played |= bit;
                fired[index] = Some(cue);
            }
        }
        fired.into_iter().flatten()
    }

    /// Every part of the swap has come to rest: the caller can drop the swap
    /// and go back to idle (and to the half-rate repaint of plan §2).
    pub fn is_finished(&self, now: f64) -> bool {
        let t = self.elapsed(now);
        if self.spec.reduce_motion {
            return t >= timing::REDUCED;
        }
        let since_landing = t - self.landing;
        t >= timing::CONTENT_IN.1
            && self.incoming.is_settled(now)
            && self.outgoing.is_settled(now)
            && SpringParams::JELLY.envelope(0.0, JELLY_KICK, since_landing) <= 0.003
            && SpringParams::LENS.envelope(0.0, LENS_KICK, t - timing::NECK_GROW.1) <= 0.000_1
    }
}

/// Scale of the drop under the laser (plan §3.4); drive it with a [`Spring`]
/// using [`SpringParams::HOVER`].
pub const HOVER_SCALE: f32 = 1.1;
/// Float amount of the drops in the cluster.
pub const CLUSTER_FLOAT: f32 = 1.0;
/// Float amount of the active drop: half, so the neck does not snap.
pub const ACTIVE_FLOAT: f32 = 0.5;

/// Idle float of one drop at one instant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Float {
    /// Offset from the slot in meters.
    pub offset: Point,
    /// Radius factor, `1 ± 1.5 %`.
    pub breath: f32,
    /// Rotation of the specular glare in turns, `±8°`.
    pub glare_turns: f32,
}

impl Float {
    pub const STILL: Self = Self {
        offset: Point::new(0.0, 0.0),
        breath: 1.0,
        glare_turns: 0.0,
    };
}

/// Idle float of plan §3.4: each drop bobs 3–5 mm with a period between
/// 3.4 and 5.2 s, drifts 1–2 mm sideways, breathes ±1.5 % and turns its glare
/// ±8°. Periods, amplitudes and phases come from `id` (no randomness), so a
/// drop always floats the same way.
///
/// `amount` scales everything: [`CLUSTER_FLOAT`], [`ACTIVE_FLOAT`], and `0`
/// for the lens, which never moves, for a hovered drop (ease it with a
/// [`Spring`]) and with «reduce motion».
pub fn idle_float(id: u32, now: f64, amount: f32) -> Float {
    if amount <= 0.0 {
        return Float::STILL;
    }
    let u = |salt: u32| unit_hash(id, salt);
    let period = |salt: u32| 3.4 + 1.8 * u(salt);
    let bob = (0.003 + 0.002 * u(1)) * wave(now, period(2), u(3));
    let drift = (0.001 + 0.001 * u(4)) * wave(now, period(5), u(6));
    let breath = 0.015 * wave(now, period(7), u(8));
    let glare = 8.0 / 360.0 * wave(now, period(9), u(10));
    Float {
        offset: Point::new(drift * amount, bob * amount),
        breath: 1.0 + breath * amount,
        glare_turns: glare * amount,
    }
}

/// `sin` of a slow wave; the phase is reduced in `f64` so it stays smooth
/// after days of uptime.
fn wave(now: f64, period: f32, phase: f32) -> f32 {
    let turns = now / f64::from(period) + f64::from(phase);
    math::sin_cos_turns((turns - turns.floor()) as f32).0
}

/// Uniform value in `[0, 1)` from a drop id and a salt (integer mixer).
fn unit_hash(id: u32, salt: u32) -> f32 {
    let mut x = id.wrapping_mul(0x9E37_79B9) ^ salt.wrapping_mul(0x85EB_CA6B);
    x ^= x >> 16;
    x = x.wrapping_mul(0x7FEB_352D);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846C_A68B);
    x ^= x >> 16;
    (x >> 8) as f32 / (1u32 << 24) as f32
}

/// `0` before `edge0`, `1` after `edge1`, cubic ease in between.
pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if edge1 <= edge0 {
        return if x < edge0 { 0.0 } else { 1.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn advance(point: Point, velocity: Point, t: f32) -> Point {
    Point::new(point.x + velocity.x * t, point.y + velocity.y * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Semi-implicit Euler at 0.1 ms: the reference the closed form must match.
    fn integrate(params: SpringParams, offset: f32, velocity: f32, t: f32) -> (f64, f64) {
        let w0 = core::f64::consts::TAU * f64::from(params.frequency);
        let z = f64::from(params.damping);
        let (mut x, mut v) = (f64::from(offset), f64::from(velocity));
        let dt = 1e-5;
        for _ in 0..(f64::from(t) / dt).round() as u32 {
            v += (-w0 * w0 * x - 2.0 * z * w0 * v) * dt;
            x += v * dt;
        }
        (x, v)
    }

    #[test]
    fn closed_form_matches_integration_for_every_damping() {
        for damping in [0.0, 0.2, 0.38, 0.5, 1.0, 1.6] {
            let params = SpringParams::new(1.35, damping);
            for (offset, velocity) in [(1.0, 0.0), (-0.3, 2.0), (0.0, -1.5)] {
                for t in [0.05, 0.2, 0.42, 0.9] {
                    let (x, v) = params.solve(offset, velocity, t);
                    let (rx, rv) = integrate(params, offset, velocity, t);
                    assert!(
                        (f64::from(x) - rx).abs() < 2e-3 && (f64::from(v) - rv).abs() < 2e-2,
                        "ζ={damping} ({offset}, {velocity}) t={t}: ({x}, {v}) vs ({rx}, {rv})"
                    );
                }
            }
        }
    }

    #[test]
    fn envelope_bounds_the_motion_and_never_grows() {
        for damping in [0.2, 0.38, 0.5, 1.0, 1.6] {
            let params = SpringParams::new(1.35, damping);
            for (offset, velocity) in [(1.0, 0.0), (-0.3, 2.0), (0.0, -1.5), (0.5, 9.0)] {
                let mut last = f32::INFINITY;
                for ms in 0..3000 {
                    let t = ms as f32 / 1000.0;
                    let bound = params.envelope(offset, velocity, t);
                    let (x, _) = params.solve(offset, velocity, t);
                    assert!(x.abs() <= bound * 1.0001 + 1e-6, "ζ={damping} t={t}");
                    assert!(bound <= last * 1.0001 + 1e-7, "ζ={damping} t={t} grows");
                    last = bound;
                }
            }
        }
    }

    #[test]
    fn step_overshoot_follows_damping() {
        let peak = |params: SpringParams| {
            (0..2000)
                .map(|ms| params.solve(-1.0, 0.0, ms as f32 / 1000.0).0)
                .fold(f32::MIN, f32::max)
        };
        // Overshoot of a step: e^(-πζ/√(1-ζ²)).
        assert!((peak(SpringParams::ARRIVE) - 0.205).abs() < 0.01);
        assert!((peak(SpringParams::LEAVE) - 0.163).abs() < 0.01);
        assert!(peak(SpringParams::new(2.0, 1.0)) <= 1e-6);
    }

    #[test]
    fn retarget_and_kick_keep_value_and_velocity_continuous() {
        let mut spring = Spring::at_rest(SpringParams::ARRIVE, 0.0);
        spring.set_target(1.0, 10.0);
        let before = spring.sample(10.3);
        spring.set_target(-2.0, 10.3);
        let after = spring.sample(10.3);
        assert!((before.0 - after.0).abs() < 1e-6 && (before.1 - after.1).abs() < 1e-5);
        assert_eq!(spring.target(), -2.0);

        spring.kick(1.0, 10.5);
        let (_, v0) = spring.sample(10.5);
        let mut unkicked = spring;
        unkicked.kick(-1.0, 10.5);
        assert!((v0 - unkicked.sample(10.5).1 - 1.0).abs() < 1e-5);

        assert!(!spring.is_settled(10.6, 1e-3));
        assert!(spring.is_settled(20.0, 1e-3));
        assert!((spring.value(20.0) + 2.0).abs() < 1e-3);
        spring.snap(4.0);
        assert_eq!(spring.sample(0.0), (4.0, 0.0));
    }

    #[test]
    fn squash_preserves_area_and_saturates() {
        assert_eq!(
            Squash::from_velocity(Point::new(0.0, 0.0), 0.04),
            Squash::NONE
        );
        let radius = 0.04;
        let mut last = 1.0;
        for speed in [0.01, 0.1, 0.24, 0.6, 2.0, 50.0] {
            let squash = Squash::from_velocity(Point::new(0.0, -speed), radius);
            let (along, across) = squash.radii(radius);
            assert!((along * across - radius * radius).abs() < 1e-9);
            assert!(squash.stretch > last && squash.stretch < MAX_STRETCH);
            assert!((squash.axis.y + 1.0).abs() < 1e-6 && squash.axis.x.abs() < 1e-6);
            last = squash.stretch;
        }
        // At STRETCH_SPEED radii per second: about 70 % of the way.
        let at_reference = Squash::from_velocity(Point::new(STRETCH_SPEED * radius, 0.0), radius);
        assert!(
            (at_reference.stretch - (1.0 + 0.25 * core::f32::consts::FRAC_1_SQRT_2)).abs() < 1e-5
        );
    }

    /// The layout of the plan in meters: active slot by the lens, a cluster
    /// drop 16 cm away.
    fn spec(reduce_motion: bool) -> SwapSpec {
        SwapSpec {
            incoming: DropState::at(Point::new(-0.12, 0.10), 0.035),
            outgoing: DropState::at(Point::new(0.0, 0.0), 0.055),
            active_slot: Point::new(0.0, 0.0),
            active_radius: 0.055,
            home_slot: Point::new(-0.12, 0.10),
            home_radius: 0.035,
            reduce_motion,
        }
    }

    fn frames(swap: &Swap, hz: f64, seconds: f64) -> Vec<(f32, SwapFrame)> {
        (0..=(seconds * hz) as u32)
            .map(|i| {
                let t = f64::from(i) / hz;
                (t as f32, swap.sample(100.0 + t))
            })
            .collect()
    }

    #[test]
    fn swap_starts_where_the_drops_are_and_ends_in_the_slots() {
        let swap = Swap::new(spec(false), 100.0);
        let first = swap.sample(100.0);
        assert_eq!(first.incoming.center, Point::new(-0.12, 0.10));
        assert_eq!(first.outgoing.center, Point::new(0.0, 0.0));
        assert_eq!(first.incoming.radius, 0.035);
        assert_eq!(first.neck, Neck::Breaking(1.0));
        assert_eq!(first.content.screen, LensScreen::Old);

        assert!(!swap.is_finished(100.5));
        let end = (1..400)
            .map(|i| 100.0 + f64::from(i) * 0.01)
            .find(|&now| swap.is_finished(now))
            .expect("the swap settles");
        assert!(end - 100.0 < 2.5, "settles in {:.2} s", end - 100.0);
        let last = swap.sample(end);
        let close = |a: Point, b: Point| math::length(a.x - b.x, a.y - b.y) <= SETTLE_DISTANCE;
        assert!(close(last.incoming.center, Point::new(0.0, 0.0)));
        assert!(close(last.outgoing.center, Point::new(-0.12, 0.10)));
        assert!((last.incoming.radius - 0.055).abs() < 0.055 * 0.015);
        assert!((last.outgoing.radius - 0.035).abs() < 0.035 * 0.015);
        assert_eq!(last.neck, Neck::Joined);
        assert_eq!(last.content.screen, LensScreen::New);
        assert_eq!(last.content.opacity, 1.0);
        assert_eq!(last.content.offset_px, 0.0);
        assert!(last.lens_offset.abs() < 0.000_1);
    }

    #[test]
    fn swap_follows_the_timeline_of_the_plan() {
        let swap = Swap::new(spec(false), 100.0);
        let frames = frames(&swap, 1000.0, 1.0);
        let at = |t: f32| frames[(t * 1000.0).round() as usize].1;

        // Anticipation: squeezes to 90 % and has not moved yet.
        let squeezed = at(timing::DEPART);
        assert!((squeezed.incoming.radius / 0.035 - ANTICIPATION_SCALE).abs() < 0.01);
        assert_eq!(squeezed.incoming.center, Point::new(-0.12, 0.10));

        // Lands near 0.3 s, then overshoots the slot by ~20 % at ~0.45 s.
        let landing = swap.landing();
        assert!((0.25..0.36).contains(&landing), "landing at {landing}");
        let path = 0.12f32.hypot(0.10);
        let overshoot = frames
            .iter()
            .map(|(_, f)| -(f.incoming.center.x * -0.12 + f.incoming.center.y * 0.10) / path)
            .fold(f32::MIN, f32::max);
        assert!(
            (0.16 * path..0.26 * path).contains(&overshoot),
            "{}",
            overshoot / path
        );

        // Stretches with the speed, up to ×1.25, and the area is kept.
        let peak = frames
            .iter()
            .map(|(_, f)| f.incoming.squash.stretch)
            .fold(1.0, f32::max);
        assert!((1.15..MAX_STRETCH).contains(&peak), "peak stretch {peak}");

        // Jelly after landing: 2–3 visible cycles above 0.5 %.
        let after = |t: f32| t > landing + 0.02;
        let wobble: Vec<f32> = frames
            .iter()
            .filter(|(t, _)| after(*t))
            .map(|(t, f)| {
                let radius = swap.incoming.sample(100.0 + f64::from(*t)).radius;
                f.incoming.radius / radius - 1.0
            })
            .collect();
        let swings = wobble
            .windows(2)
            .filter(|w| w[0].signum() != w[1].signum() && w[0].abs().max(w[1].abs()) > 0.0)
            .count();
        let big = wobble.iter().fold(0.0f32, |m, w| m.max(w.abs()));
        assert!((0.04..0.09).contains(&big), "jelly peak {big}");
        assert!((4..=7).contains(&swings), "jelly swings {swings}");

        // Neck: breaks by 120 ms, regrows 300–480 ms; the droplet in between.
        assert_eq!(at(0.13).neck, Neck::Broken);
        assert!(matches!(at(0.39).neck, Neck::Growing(p) if p > 0.3 && p < 0.7));
        assert_eq!(at(0.48).neck, Neck::Joined);
        assert!(at(0.08).droplet.is_none() && at(0.25).droplet.is_none());
        let droplet = at(0.155).droplet.expect("droplet mid-way");
        assert!((droplet.along - 0.5).abs() < 0.05 && (droplet.size - 0.5).abs() < 0.05);

        // Lens: still until the neck joins, then a ~2 mm bounce.
        assert!(frames
            .iter()
            .filter(|(t, _)| *t < 0.48)
            .all(|(_, f)| f.lens_offset == 0.0));
        let bounce = frames
            .iter()
            .map(|(_, f)| f.lens_offset)
            .fold(0.0, f32::max);
        assert!((0.0015..0.0025).contains(&bounce), "lens bounce {bounce}");

        // Content: old out by 120 ms, new in 320–500 ms rising 6 px.
        assert_eq!(at(0.12).content.opacity, 0.0);
        assert_eq!(at(0.31).content.screen, LensScreen::Old);
        let rising = at(0.41).content;
        assert_eq!(rising.screen, LensScreen::New);
        assert!((rising.opacity - 0.5).abs() < 0.05 && (rising.offset_px - 3.0).abs() < 0.3);
        assert_eq!(at(0.5).content.opacity, 1.0);
    }

    #[test]
    fn drops_take_opposite_arcs() {
        let swap = Swap::new(spec(false), 100.0);
        // Signed distance from the straight line between the two slots.
        let (dx, dy) = (0.12f32, -0.10f32);
        let side = |p: Point| ((p.x + 0.12) * dy - (p.y - 0.10) * dx) / dx.hypot(dy);
        let frames = frames(&swap, 500.0, 0.6);
        let widest = |pick: fn(&SwapFrame) -> Point| {
            frames
                .iter()
                .map(|(_, f)| side(pick(f)))
                .fold(0.0f32, |m, s| if s.abs() > m.abs() { s } else { m })
        };
        let incoming = widest(|f| f.incoming.center);
        let outgoing = widest(|f| f.outgoing.center);
        let path = dx.hypot(dy);
        assert!(
            incoming * outgoing < 0.0,
            "same side: {incoming} {outgoing}"
        );
        for arc in [incoming, outgoing] {
            assert!(
                (0.12 * path..0.4 * path).contains(&arc.abs()),
                "arc {}",
                arc / path
            );
        }
    }

    #[test]
    fn cues_fire_once_at_any_frame_rate() {
        for hz in [72.0, 90.0, 120.0, 37.0] {
            let mut swap = Swap::new(spec(false), 100.0);
            let mut cues = Vec::new();
            for i in 0..=(hz as u32) {
                let now = 100.0 + f64::from(i) / hz;
                for cue in swap.take_cues(now) {
                    cues.push((cue, (now - 100.0) as f32));
                }
            }
            assert_eq!(cues.len(), 2, "{hz} Hz: {cues:?}");
            assert_eq!(cues[0], (SwapCue::Anticipate, 0.0));
            assert_eq!(cues[1].0, SwapCue::Land);
            let late = cues[1].1 - swap.landing();
            assert!(
                (0.0..1.0 / hz as f32 + 1e-4).contains(&late),
                "{hz} Hz: late {late}"
            );
        }
    }

    #[test]
    fn sampling_is_pure_and_frame_rate_independent() {
        let swap = Swap::new(spec(false), 100.0);
        let a = frames(&swap, 72.0, 1.0);
        let b = frames(&swap, 144.0, 1.0);
        for (i, (t, frame)) in a.iter().enumerate() {
            assert_eq!(b[i * 2].0, *t);
            assert_eq!(b[i * 2].1, *frame);
        }
    }

    #[test]
    fn interrupting_a_swap_continues_from_where_the_drops_are() {
        let first = Swap::new(spec(false), 100.0);
        let mid = first.sample(100.25);
        // The user picks a third drop: the arriving one becomes the outgoing.
        let next = Swap::new(
            SwapSpec {
                incoming: DropState::at(Point::new(0.10, 0.12), 0.03),
                outgoing: mid.incoming.state(),
                active_slot: Point::new(0.0, 0.0),
                active_radius: 0.055,
                home_slot: Point::new(0.10, 0.12),
                home_radius: 0.03,
                reduce_motion: false,
            },
            100.25,
        );
        let now = next.sample(100.25);
        let gap = |a: Point, b: Point| math::length(a.x - b.x, a.y - b.y);
        assert!(gap(now.outgoing.center, mid.incoming.center) < 1e-6);
        let soon = next.sample(100.26).outgoing.center;
        let step = math::length(
            soon.x - mid.incoming.center.x,
            soon.y - mid.incoming.center.y,
        );
        assert!(step < 0.01, "jumped {step} m in 10 ms");

        // The interrupted outgoing drop keeps going home with a plain glide.
        let glide = Glide::new(
            first.sample(100.25).outgoing.state(),
            Point::new(-0.12, 0.10),
            0.035,
            SpringParams::LEAVE,
            0.0,
            100.25,
        );
        assert!(
            gap(
                glide.sample(100.25).center,
                first.sample(100.25).outgoing.center
            ) < 1e-6
        );
        assert!(glide.is_settled(103.0));
    }

    #[test]
    fn reduce_motion_is_a_short_cross_fade() {
        let mut swap = Swap::new(spec(true), 100.0);
        let frames = frames(&swap, 1000.0, 0.3);
        for (_, f) in &frames {
            assert_eq!(f.incoming.squash, Squash::NONE);
            assert_eq!(f.outgoing.squash, Squash::NONE);
            assert_eq!(f.lens_offset, 0.0);
            assert_eq!(f.content.offset_px, 0.0);
            assert!(f.droplet.is_none());
            assert!(f.incoming.radius == 0.035 || f.incoming.radius == 0.055);
        }
        let at = |t: f32| frames[(t * 1000.0).round() as usize].1;
        assert_eq!(at(0.0).incoming.opacity, 1.0);
        assert!(at(0.099).incoming.opacity < 0.01);
        assert_eq!(at(0.1).incoming.center, Point::new(0.0, 0.0));
        assert_eq!(at(0.2).incoming.opacity, 1.0);
        assert_eq!(at(0.2).neck, Neck::Joined);
        assert_eq!(at(0.2).content.screen, LensScreen::New);
        assert!(!swap.is_finished(100.19) && swap.is_finished(100.2));
        let cues: Vec<_> = swap.take_cues(100.0).collect();
        assert_eq!(cues, [SwapCue::Anticipate]);
        assert_eq!(swap.take_cues(100.2).collect::<Vec<_>>(), [SwapCue::Land]);
    }

    #[test]
    fn idle_float_stays_within_the_plan() {
        let mut periods = Vec::new();
        for id in 0..6 {
            let (mut max_y, mut max_x, mut max_breath, mut max_glare) =
                (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            let mut crossings = 0;
            let mut last = idle_float(id, 0.0, 1.0);
            for step in 1..=6000 {
                let float = idle_float(id, f64::from(step) * 0.01, 1.0);
                max_y = max_y.max(float.offset.y.abs());
                max_x = max_x.max(float.offset.x.abs());
                max_breath = max_breath.max((float.breath - 1.0).abs());
                max_glare = max_glare.max(float.glare_turns.abs());
                if float.offset.y.signum() != last.offset.y.signum() {
                    crossings += 1;
                }
                // Smooth: under 1 mm/s at 100 Hz sampling of a 5 mm wave.
                assert!((float.offset.y - last.offset.y).abs() < 0.000_1);
                last = float;
            }
            assert!((0.0029..=0.005).contains(&max_y), "id {id}: bob {max_y}");
            assert!(
                (0.000_95..=0.002).contains(&max_x),
                "id {id}: drift {max_x}"
            );
            assert!(max_breath <= 0.015 && max_breath > 0.014);
            assert!(max_glare <= 8.0 / 360.0 + 1e-6);
            // 60 s at 3.4–5.2 s per cycle: 23–36 zero crossings.
            assert!((22..=36).contains(&crossings), "id {id}: {crossings}");
            periods.push(crossings);
        }
        periods.sort_unstable();
        periods.dedup();
        assert!(periods.len() >= 3, "drops float in step: {periods:?}");
    }

    #[test]
    fn idle_float_is_deterministic_scaled_and_stable_over_days() {
        assert_eq!(idle_float(3, 12.5, 1.0), idle_float(3, 12.5, 1.0));
        assert_ne!(idle_float(3, 12.5, 1.0), idle_float(4, 12.5, 1.0));
        assert_eq!(idle_float(3, 12.5, 0.0), Float::STILL);
        let full = idle_float(2, 7.3, 1.0);
        let half = idle_float(2, 7.3, ACTIVE_FLOAT);
        assert!((half.offset.y - full.offset.y * 0.5).abs() < 1e-9);
        assert!((half.breath - 1.0 - (full.breath - 1.0) * 0.5).abs() < 1e-7);
        // Three days of uptime: still smooth at 90 Hz.
        let later = 3.0 * 86_400.0;
        let a = idle_float(1, later, 1.0);
        let b = idle_float(1, later + 1.0 / 90.0, 1.0);
        assert!((a.offset.y - b.offset.y).abs() < 0.000_1);
    }

    /// Pins the exact bits of a swap and of the idle float: a change in the
    /// math shows up here, and debug, release and every host must agree.
    #[test]
    fn motion_is_bit_identical() {
        let mut bytes = Vec::new();
        let mut push = |values: &[f32]| {
            for value in values {
                bytes.extend_from_slice(&value.to_bits().to_le_bytes());
            }
        };
        for reduce_motion in [false, true] {
            let swap = Swap::new(spec(reduce_motion), 100.0);
            for (_, f) in frames(&swap, 90.0, 1.5) {
                for d in [f.incoming, f.outgoing] {
                    push(&[
                        d.center.x,
                        d.center.y,
                        d.radius,
                        d.squash.stretch,
                        d.opacity,
                    ]);
                    push(&[d.squash.axis.x, d.squash.axis.y]);
                }
                push(&[f.lens_offset, f.content.opacity, f.content.offset_px]);
            }
        }
        for id in 0..6 {
            for step in 0..200 {
                let float = idle_float(id, 1_000.0 + f64::from(step) * 0.05, 1.0);
                push(&[
                    float.offset.x,
                    float.offset.y,
                    float.breath,
                    float.glare_turns,
                ]);
            }
        }
        assert_eq!(
            crate::ui::fnv1a64(&bytes),
            MOTION_HASH,
            "{:#x}",
            crate::ui::fnv1a64(&bytes)
        );
    }

    const MOTION_HASH: u64 = 0xb40a_7a61_afe8_8801;

    #[test]
    fn smoothstep_clamps_and_eases() {
        assert_eq!(smoothstep(0.0, 1.0, -1.0), 0.0);
        assert_eq!(smoothstep(0.0, 1.0, 0.5), 0.5);
        assert_eq!(smoothstep(0.0, 1.0, 2.0), 1.0);
        assert_eq!(smoothstep(1.0, 1.0, 0.5), 0.0);
        assert_eq!(smoothstep(1.0, 1.0, 1.0), 1.0);
    }
}
