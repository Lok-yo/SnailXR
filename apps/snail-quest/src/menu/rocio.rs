//! The «Rocío» menu (plan `BUBBLE_MENU_ROCIO_PLAN.md`, §3, BUB-6): six
//! liquid drops float next to a lens; the active one is joined to it by a
//! neck, and choosing another swaps them with the bouncy timeline of
//! `snail_ui::motion`.
//!
//! This module is pure and runs on the XR thread: it keeps which drop sits
//! in which slot, samples the motion at the display time, hit-tests the laser
//! against the drops where they are drawn and builds the [`GooScene`] of the
//! «Gota» layer. The lens screen itself is the menu panel (an image quad
//! drawn by the menu thread, sharp at 1280 px/m) laid over the lens.
//!
//! Coordinates are metres on the menu plane with the origin at the lens
//! centre and `y` down, like `snail_ui::motion`.

use snail_ui::motion::{
    idle_float, DropMotion, DropState, Glide, LensScreen, Neck, Spring, SpringParams, Swap,
    SwapCue, SwapSpec, ACTIVE_FLOAT, CLUSTER_FLOAT, HOVER_SCALE,
};
use snail_ui::{
    draw_icon, Align, Appearance, Canvas, Fonts, GooField, GooScene, GooShape, GooSprite, Icon,
    Language, Point, Rect, TextId, TextStyle, Weight,
};

use super::model::Tab;

/// Panel pixels per metre, the density of the lens screen.
pub(crate) const PANEL_PX_PER_M: f32 = 1280.0;
/// Where the lens screen sits on the 1280×800 panel canvas; the rest of the
/// canvas is transparent.
pub(crate) const LENS_PX: Rect = Rect::new(120.0, 32.0, 1040.0, 736.0);
/// Half size of the lens screen in metres.
const LENS_HALF: Point = Point::new(
    LENS_PX.w * 0.5 / PANEL_PX_PER_M,
    LENS_PX.h * 0.5 / PANEL_PX_PER_M,
);
/// Liquid rim of the lens around its screen.
const LENS_RIM: f32 = 0.014;
/// Corner radius of the lens screen plate (theme radius × 1.5 = 24 px).
const PLATE_RADIUS: f32 = 24.0 / PANEL_PX_PER_M;

/// The «Gota» layer: pixels per metre, size and centre (from the lens).
pub(crate) const GOO_PX_PER_M: f32 = 720.0;
pub(crate) const GOO_SIZE_PX: (u32, u32) = (880, 504);
pub(crate) const GOO_SIZE_M: [f32; 2] = [
    GOO_SIZE_PX.0 as f32 / GOO_PX_PER_M,
    GOO_SIZE_PX.1 as f32 / GOO_PX_PER_M,
];
pub(crate) const LAYER_CENTER: Point = Point::new(-0.165, 0.0);
/// Atlas of the layer: drop icons and hover labels.
pub(crate) const ATLAS_SIZE: (u32, u32) = (576, 384);

/// Liquid smoothness: drops closer than this melt into each other.
const SMOOTHNESS: f32 = 0.02;
/// Full neck thickness (radius of its circles).
const NECK_RADIUS: f32 = 0.016;

/// A slot of the menu: centre and radius in metres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Slot {
    pub center: Point,
    pub radius: f32,
}

const fn slot(x: f32, y: f32, radius: f32) -> Slot {
    Slot {
        center: Point::new(x, y),
        radius,
    }
}

/// Slot 0 is the active one, next to the lens (5.5 cm radius, plan §3.2);
/// slots 1–5 form the cluster (2.8–4.5 cm, at least 5.6 cm across).
pub(crate) const SLOTS: [Slot; 6] = [
    slot(-0.495, 0.0, 0.055),
    slot(-0.585, -0.245, 0.036),
    slot(-0.665, -0.13, 0.042),
    slot(-0.69, 0.0, 0.045),
    slot(-0.665, 0.13, 0.042),
    slot(-0.585, 0.245, 0.036),
];

/// The hit area of a drop is a little larger than the drop.
const HIT_MARGIN: f32 = 0.008;

/// The six drops (plan §3.1), grouping the eight tabs.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Bubble {
    Pc,
    Image,
    Desktop,
    Audio,
    Pulse,
    Settings,
}

impl Bubble {
    pub(crate) const ALL: [Self; 6] = [
        Self::Pc,
        Self::Image,
        Self::Desktop,
        Self::Audio,
        Self::Pulse,
        Self::Settings,
    ];

    pub(crate) const fn index(self) -> usize {
        self as usize
    }

    /// The tabs shown in the lens for this drop; the first is the default.
    pub(crate) const fn tabs(self) -> &'static [Tab] {
        match self {
            // Connect and Connection are one screen in the lens (HUD-6).
            Self::Pc => &[Tab::Connect],
            Self::Image => &[Tab::Stream, Tab::Display],
            Self::Desktop => &[Tab::Desktop],
            Self::Audio => &[Tab::Audio],
            Self::Pulse => &[Tab::Stats],
            Self::Settings => &[Tab::General, Tab::Brightness],
        }
    }

    pub(crate) fn of_tab(tab: Tab) -> Self {
        Self::ALL
            .into_iter()
            .find(|bubble| bubble.tabs().contains(&tab))
            .unwrap_or(Self::Pc)
    }

    pub(crate) const fn icon(self) -> Icon {
        match self {
            Self::Pc => Icon::Pc,
            Self::Image => Icon::Image,
            Self::Desktop => Icon::Desktop,
            Self::Audio => Icon::Audio,
            Self::Pulse => Icon::Pulse,
            Self::Settings => Icon::Settings,
        }
    }

    pub(crate) const fn label(self) -> TextId {
        match self {
            Self::Pc => TextId::DropPc,
            Self::Image => TextId::DropImage,
            Self::Desktop => TextId::TabDesktop,
            Self::Audio => TextId::TabAudio,
            Self::Pulse => TextId::DropPulse,
            Self::Settings => TextId::DropSettings,
        }
    }
}

// ------------------------------------------------------------------ Atlas

/// Icon cells: one row of 96 px squares, icon drawn 64 px wide.
const ICON_CELL: f32 = 96.0;
const ICON_DRAWN: f32 = 64.0;
/// Label pills below the icons.
const LABEL_TOP: f32 = 104.0;
const LABEL_HEIGHT: f32 = 40.0;
const LABEL_PITCH: f32 = 46.0;
const LABEL_TEXT: f32 = 22.0;
const LABEL_PADDING: f32 = 16.0;

/// Where each picture is in the atlas.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct AtlasLayout {
    pub labels: [Rect; 6],
}

fn icon_cell(bubble: Bubble) -> Rect {
    Rect::new(bubble.index() as f32 * ICON_CELL, 0.0, ICON_CELL, ICON_CELL)
}

/// Paints the drop icons and the hover labels of `appearance` in `language`.
pub(crate) fn paint_atlas(
    fonts: &mut Fonts,
    appearance: Appearance,
    language: Language,
) -> (Canvas, AtlasLayout) {
    let (width, height) = ATLAS_SIZE;
    let mut canvas = Canvas::new(width, height);
    let theme = appearance.theme();
    let mut labels = [Rect::new(0.0, 0.0, 0.0, 0.0); 6];
    for bubble in Bubble::ALL {
        let cell = icon_cell(bubble);
        draw_icon(
            &mut canvas,
            bubble.icon(),
            cell.center(),
            ICON_DRAWN,
            appearance.on_liquid(),
        );
        let style = TextStyle::new(LABEL_TEXT, Weight::Bold, theme.text).display();
        let text = bubble.label().text(language);
        let max = width as f32 - 2.0 - 2.0 * LABEL_PADDING;
        let text_width = fonts.measure(style, text).min(max).ceil();
        // Whole pixels with a transparent 1 px margin (sprite rule).
        let pill = Rect::new(
            1.0,
            LABEL_TOP + bubble.index() as f32 * LABEL_PITCH + 1.0,
            text_width + 2.0 * LABEL_PADDING,
            LABEL_HEIGHT,
        );
        canvas.fill_rounded_rect(pill, LABEL_HEIGHT * 0.5, appearance.lens_plate());
        fonts.draw_in(&mut canvas, style, pill, Align::Center, text);
        labels[bubble.index()] = Rect::new(pill.x - 1.0, pill.y - 1.0, pill.w + 2.0, pill.h + 2.0);
    }
    (canvas, AtlasLayout { labels })
}

// ------------------------------------------------------------------ Motion

struct SwapRun {
    swap: Swap,
    incoming: Bubble,
    outgoing: Bubble,
}

/// What the laser points at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Target {
    /// The lens screen, at this panel pixel.
    Lens(Point),
    Bubble(Bubble),
    /// Somewhere on the layer, over nothing.
    Nothing,
}

/// Lens state of one frame, for the panel quad.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LensFrame {
    /// The panel quad is shown (the screen fades out and back in during a
    /// swap; quads have no opacity, so it hides around the midpoint).
    pub visible: bool,
    /// Downward offset of the lens screen in metres (lens bounce and the
    /// rise of the new screen).
    pub offset: f32,
    /// The drop whose screen the lens should show now.
    pub screen: Bubble,
}

/// Opening: drops grow from this scale with the arrive spring, one after
/// the other.
const OPEN_SCALE: f32 = 0.4;
const OPEN_STAGGER: f32 = 0.035;
/// Seconds after which the opening is surely over.
const OPEN_SECONDS: f32 = 1.6;

/// Drop slots, swaps, hover and the scene of the «Gota» layer.
pub(crate) struct Rocio {
    /// `slots[i]` is the drop in slot `i`; slot 0 is the active one.
    slots: [Bubble; 6],
    swap: Option<SwapRun>,
    /// Drops still gliding home after an interrupted swap.
    glides: Vec<(Bubble, Glide)>,
    hover: [Spring; 6],
    hovered: Option<Bubble>,
    opened_at: f64,
    /// Stagger delay captured per bubble at `open()`, so swapping mid-open
    /// does not snap drop radii.
    open_delay: [f32; 6],
    reduce_motion: bool,
}

impl Rocio {
    pub(crate) fn new(active: Bubble) -> Self {
        let mut slots = Bubble::ALL;
        let at = slots
            .iter()
            .position(|bubble| *bubble == active)
            .unwrap_or(0);
        slots[..=at].rotate_right(1);
        Self {
            slots,
            swap: None,
            glides: Vec::new(),
            hover: [Spring::at_rest(SpringParams::HOVER, 1.0); 6],
            hovered: None,
            opened_at: f64::NEG_INFINITY,
            open_delay: [0.0; 6],
            reduce_motion: false,
        }
    }

    pub(crate) fn active(&self) -> Bubble {
        self.slots[0]
    }

    /// Without motion the drops stop floating, open at full size and swap
    /// with a short cross-fade (HUD-8).
    pub(crate) fn set_reduce_motion(&mut self, on: bool) {
        self.reduce_motion = on;
    }

    fn slot_of(&self, bubble: Bubble) -> usize {
        self.slots
            .iter()
            .position(|other| *other == bubble)
            .unwrap_or(0)
    }

    /// The menu opened at `now`: drops pop in, nothing is mid-swap.
    pub(crate) fn open(&mut self, now: f64) {
        self.swap = None;
        self.glides.clear();
        self.hovered = None;
        for spring in &mut self.hover {
            spring.snap(1.0);
        }
        for (slot, bubble) in self.slots.iter().enumerate() {
            self.open_delay[bubble.index()] = OPEN_STAGGER * slot as f32;
        }
        self.opened_at = now;
    }

    fn open_scale(&self, bubble: Bubble, now: f64) -> f32 {
        if self.reduce_motion {
            return 1.0;
        }
        let delay = self.open_delay[bubble.index()];
        let t = (now - self.opened_at) as f32 - delay;
        if t >= OPEN_SECONDS {
            1.0
        } else if t <= 0.0 {
            OPEN_SCALE
        } else {
            1.0 + SpringParams::ARRIVE.solve(OPEN_SCALE - 1.0, 0.0, t).0
        }
    }

    /// Where `bubble` is drawn at `now`, before hover and opening scale.
    fn base_motion(&self, bubble: Bubble, now: f64) -> DropMotion {
        if let Some(run) = &self.swap {
            if bubble == run.incoming {
                return run.swap.sample(now).incoming;
            }
            if bubble == run.outgoing {
                return run.swap.sample(now).outgoing;
            }
        }
        if let Some((_, glide)) = self.glides.iter().find(|(other, _)| *other == bubble) {
            return glide.sample(now);
        }
        let index = self.slot_of(bubble);
        let slot = SLOTS[index];
        let hover = self.hover_progress(bubble, now);
        let amount = if index == 0 {
            ACTIVE_FLOAT
        } else {
            CLUSTER_FLOAT
        } * (1.0 - hover);
        let amount = if self.reduce_motion { 0.0 } else { amount };
        let float = idle_float(bubble.index() as u32, now, amount);
        DropMotion {
            center: Point::new(
                slot.center.x + float.offset.x,
                slot.center.y + float.offset.y,
            ),
            velocity: Point::new(0.0, 0.0),
            radius: slot.radius * float.breath,
            squash: snail_ui::motion::Squash::NONE,
            opacity: 1.0,
        }
    }

    fn hover_progress(&self, bubble: Bubble, now: f64) -> f32 {
        let scale = self.hover[bubble.index()].value(now);
        ((scale - 1.0) / (HOVER_SCALE - 1.0)).clamp(0.0, 1.0)
    }

    /// `bubble` as drawn at `now`.
    pub(crate) fn motion(&self, bubble: Bubble, now: f64) -> DropMotion {
        let mut motion = self.base_motion(bubble, now);
        motion.radius *= self.hover[bubble.index()].value(now) * self.open_scale(bubble, now);
        motion
    }

    /// Hovers `bubble` (or nothing) from `now` on.
    pub(crate) fn set_hovered(&mut self, bubble: Option<Bubble>, now: f64) {
        if bubble == self.hovered {
            return;
        }
        if let Some(old) = self.hovered {
            self.hover[old.index()].set_target(1.0, now);
        }
        if let Some(new) = bubble {
            self.hover[new.index()].set_target(HOVER_SCALE, now);
        }
        self.hovered = bubble;
    }

    pub(crate) fn hovered(&self) -> Option<Bubble> {
        self.hovered
    }

    /// Makes `bubble` the active drop with the swap of plan §3.3. Returns
    /// `false` when it already is.
    pub(crate) fn choose(&mut self, bubble: Bubble, now: f64) -> bool {
        let active = self.active();
        if bubble == active {
            return false;
        }
        let home = self.slot_of(bubble);
        self.set_hovered(None, now);
        // Drops of an interrupted swap that take no part in the new one
        // glide on to their slots from where they are.
        if let Some(run) = self.swap.take() {
            let frame = run.swap.sample(now);
            for (other, motion) in [
                (run.incoming, frame.incoming),
                (run.outgoing, frame.outgoing),
            ] {
                if other != bubble && other != active {
                    let target = SLOTS[self.slot_of(other)];
                    self.glides.push((
                        other,
                        Glide::new(
                            motion.state(),
                            target.center,
                            target.radius,
                            SpringParams::LEAVE,
                            0.0,
                            now,
                        ),
                    ));
                }
            }
            // The interrupted pair continues from its current state below.
            let incoming = self.state_during(bubble, &run, &frame, now);
            let outgoing = self.state_during(active, &run, &frame, now);
            self.start_swap(bubble, active, home, incoming, outgoing, now);
            return true;
        }
        let incoming = self.base_motion(bubble, now).state();
        let outgoing = self.base_motion(active, now).state();
        self.start_swap(bubble, active, home, incoming, outgoing, now);
        true
    }

    fn state_during(
        &self,
        bubble: Bubble,
        run: &SwapRun,
        frame: &snail_ui::motion::SwapFrame,
        now: f64,
    ) -> DropState {
        if bubble == run.incoming {
            frame.incoming.state()
        } else if bubble == run.outgoing {
            frame.outgoing.state()
        } else {
            self.base_motion(bubble, now).state()
        }
    }

    fn start_swap(
        &mut self,
        incoming: Bubble,
        outgoing: Bubble,
        home: usize,
        incoming_state: DropState,
        outgoing_state: DropState,
        now: f64,
    ) {
        self.glides
            .retain(|(other, _)| *other != incoming && *other != outgoing);
        self.slots[0] = incoming;
        self.slots[home] = outgoing;
        let swap = Swap::new(
            SwapSpec {
                incoming: incoming_state,
                outgoing: outgoing_state,
                active_slot: SLOTS[0].center,
                active_radius: SLOTS[0].radius,
                home_slot: SLOTS[home].center,
                home_radius: SLOTS[home].radius,
                reduce_motion: self.reduce_motion,
            },
            now,
        );
        self.swap = Some(SwapRun {
            swap,
            incoming,
            outgoing,
        });
    }

    /// Haptic cues due at `now`; drops finished swaps and glides.
    pub(crate) fn advance(&mut self, now: f64) -> Vec<SwapCue> {
        let mut cues = Vec::new();
        if let Some(run) = &mut self.swap {
            cues.extend(run.swap.take_cues(now));
            if run.swap.is_finished(now) {
                self.swap = None;
            }
        }
        self.glides.retain(|(_, glide)| !glide.is_settled(now));
        cues
    }

    /// Whether drops skip floating and arrival bounces (HUD-8).
    pub(crate) fn reduce_motion(&self) -> bool {
        self.reduce_motion
    }

    /// Something moves faster than the idle float: the layer should be
    /// redrawn every frame (plan §2: half rate otherwise).
    pub(crate) fn animating(&self, now: f64) -> bool {
        self.swap.is_some()
            || !self.glides.is_empty()
            || (!self.reduce_motion
                && (now - self.opened_at) < f64::from(OPEN_SECONDS + 6.0 * OPEN_STAGGER))
            || self
                .hover
                .iter()
                .any(|spring| !spring.is_settled(now, 0.001))
    }

    /// The lens this frame.
    pub(crate) fn lens(&self, now: f64) -> LensFrame {
        let Some(run) = &self.swap else {
            return LensFrame {
                visible: true,
                offset: 0.0,
                screen: self.active(),
            };
        };
        let frame = run.swap.sample(now);
        let screen = match frame.content.screen {
            LensScreen::Old => run.outgoing,
            LensScreen::New => run.incoming,
        };
        LensFrame {
            visible: frame.content.opacity >= 0.5,
            offset: frame.lens_offset + frame.content.offset_px / PANEL_PX_PER_M,
            screen,
        }
    }

    fn lens_offset(&self, now: f64) -> f32 {
        self.swap
            .as_ref()
            .map_or(0.0, |run| run.swap.sample(now).lens_offset)
    }

    /// What `point` (menu plane, metres) is over at `now`.
    pub(crate) fn target(&self, point: Point, now: f64) -> Target {
        let lens = self.lens(now);
        if lens.visible {
            let local = Point::new(point.x, point.y - lens.offset);
            if local.x.abs() <= LENS_HALF.x && local.y.abs() <= LENS_HALF.y {
                return Target::Lens(Point::new(
                    LENS_PX.x + (local.x + LENS_HALF.x) * PANEL_PX_PER_M,
                    LENS_PX.y + (local.y + LENS_HALF.y) * PANEL_PX_PER_M,
                ));
            }
        }
        let mut best: Option<(f32, Bubble)> = None;
        for bubble in Bubble::ALL {
            let motion = self.motion(bubble, now);
            let distance = distance(point, motion.center);
            if distance <= motion.radius + HIT_MARGIN
                && best.is_none_or(|(closest, _)| distance < closest)
            {
                best = Some((distance, bubble));
            }
        }
        best.map_or(Target::Nothing, |(_, bubble)| Target::Bubble(bubble))
    }

    /// The «Gota» layer at `now`.
    pub(crate) fn scene(&self, appearance: Appearance, layout: &AtlasLayout, now: f64) -> GooScene {
        let mut field = GooField::new(SMOOTHNESS * GOO_PX_PER_M);
        let offset = self.lens_offset(now);
        let lens = Rect::new(
            -LENS_HALF.x - LENS_RIM,
            -LENS_HALF.y - LENS_RIM + offset,
            2.0 * (LENS_HALF.x + LENS_RIM),
            2.0 * (LENS_HALF.y + LENS_RIM),
        );
        field.push(GooShape::rounded_rect(
            to_layer_rect(lens),
            (PLATE_RADIUS + LENS_RIM) * GOO_PX_PER_M,
        ));

        let motions = Bubble::ALL.map(|bubble| self.motion(bubble, now));
        for motion in &motions {
            let (stretch, axis) = (motion.squash.stretch, motion.squash.axis);
            field.push(GooShape::drop(
                to_layer(motion.center),
                motion.radius * GOO_PX_PER_M,
                stretch,
                axis,
            ));
        }
        self.push_neck(&mut field, &motions, lens, now);

        let mut scene = GooScene::new(field, appearance.liquid());
        for bubble in Bubble::ALL {
            let motion = motions[bubble.index()];
            let size = 2.0 * motion.radius * GOO_PX_PER_M * 0.62 * ICON_CELL / ICON_DRAWN;
            scene.push_sprite(
                GooSprite::new(icon_cell(bubble), to_layer(motion.center))
                    .sized(size, size)
                    .squashed(motion.squash.stretch, motion.squash.axis)
                    .with_opacity(motion.opacity),
            );
        }
        if let Some(bubble) = self.hovered.filter(|bubble| *bubble != self.active()) {
            let progress = self.hover_progress(bubble, now);
            let motion = motions[bubble.index()];
            let source = layout.labels[bubble.index()];
            if progress > 0.05 && source.w > 0.0 {
                scene.push_sprite(label_sprite(source, motion).with_opacity(progress));
            }
        }
        scene
    }

    fn push_neck(&self, field: &mut GooField, motions: &[DropMotion; 6], lens: Rect, now: f64) {
        let (neck, droplet) = match &self.swap {
            Some(run) => {
                let frame = run.swap.sample(now);
                (frame.neck, frame.droplet)
            }
            None => (Neck::Joined, None),
        };
        // The neck is a horizontal capsule from the drop centre to the lens
        // edge (one smooth shape: separate beads would ripple the rim).
        let capsule = |field: &mut GooField, motion: &DropMotion, length: f32, thickness: f32| {
            let radius = NECK_RADIUS * thickness;
            if radius < 0.001 || length <= 0.0 {
                return;
            }
            let y = motion.center.y.clamp(
                lens.y + PLATE_RADIUS + LENS_RIM + radius,
                lens.y + lens.h - PLATE_RADIUS - LENS_RIM - radius,
            );
            let start = motion.center.x;
            let end = start + (lens.x + 0.004 - start) * length;
            if end - start < 2.0 * radius {
                return;
            }
            field.push(GooShape::rounded_rect(
                to_layer_rect(Rect::new(start, y - radius, end - start, 2.0 * radius)),
                radius * GOO_PX_PER_M,
            ));
        };
        match (neck, &self.swap) {
            (Neck::Joined, _) => capsule(field, &motions[self.active().index()], 1.0, 1.0),
            (Neck::Breaking(thickness), Some(run)) => {
                capsule(field, &motions[run.outgoing.index()], 1.0, thickness);
            }
            (Neck::Growing(length), Some(run)) => {
                capsule(
                    field,
                    &motions[run.incoming.index()],
                    length,
                    0.6 + 0.4 * length,
                );
            }
            _ => {}
        }
        if let Some(droplet) = droplet {
            let from = Point::new(SLOTS[0].center.x + SLOTS[0].radius, SLOTS[0].center.y);
            let to = Point::new(lens.x + 0.004, SLOTS[0].center.y);
            let radius = NECK_RADIUS * 1.1 * droplet.size;
            if radius > 0.001 {
                let center = Point::new(from.x + (to.x - from.x) * droplet.along, from.y);
                field.push(GooShape::circle(to_layer(center), radius * GOO_PX_PER_M));
            }
        }
    }
}

/// The label of a hovered drop: above it in the upper half, below in the
/// lower half, kept inside the layer.
fn label_sprite(source: Rect, motion: DropMotion) -> GooSprite {
    let gap = 0.012 * GOO_PX_PER_M + source.h * 0.5;
    let center = to_layer(motion.center);
    let reach = motion.radius * GOO_PX_PER_M + gap;
    let raw_y = if motion.center.y <= 0.0 {
        center.y - reach
    } else {
        center.y + reach
    };
    let half_x = source.w * 0.5 + 2.0;
    let half_y = source.h * 0.5 + 2.0;
    let x = center.x.clamp(half_x, GOO_SIZE_PX.0 as f32 - half_x);
    let y = raw_y.clamp(half_y, GOO_SIZE_PX.1 as f32 - half_y);
    GooSprite::new(source, Point::new(x, y))
}

fn distance(a: Point, b: Point) -> f32 {
    let (dx, dy) = (a.x - b.x, a.y - b.y);
    (dx * dx + dy * dy).sqrt()
}

/// Menu-plane metres to layer pixels.
pub(crate) fn to_layer(point: Point) -> Point {
    Point::new(
        (point.x - LAYER_CENTER.x) * GOO_PX_PER_M + GOO_SIZE_PX.0 as f32 * 0.5,
        (point.y - LAYER_CENTER.y) * GOO_PX_PER_M + GOO_SIZE_PX.1 as f32 * 0.5,
    )
}

fn to_layer_rect(rect: Rect) -> Rect {
    let origin = to_layer(Point::new(rect.x, rect.y));
    Rect::new(
        origin.x,
        origin.y,
        rect.w * GOO_PX_PER_M,
        rect.h * GOO_PX_PER_M,
    )
}

/// Menu-plane point under a hit on the layer quad (`local` in metres from
/// its centre, `+y` up, as `geometry::QuadHit::local`).
pub(crate) fn from_layer_local(local: [f32; 2]) -> Point {
    Point::new(local[0] + LAYER_CENTER.x, -local[1] + LAYER_CENTER.y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_ui::canvas_hash;

    const T0: f64 = 1000.0;

    #[test]
    fn slots_are_far_enough_apart_not_to_melt() {
        for (i, a) in SLOTS.iter().enumerate() {
            assert!(a.radius >= 0.028, "slot {i} is at least 5.6 cm across");
            for b in &SLOTS[i + 1..] {
                let gap = distance(a.center, b.center) - (a.radius + b.radius) * HOVER_SCALE;
                assert!(
                    gap > SMOOTHNESS + 0.006,
                    "slots {a:?} and {b:?} melt ({gap})"
                );
            }
            // Inside the layer with room for the hover and the float.
            let p = to_layer(a.center);
            let r = a.radius * HOVER_SCALE * GOO_PX_PER_M + 6.0;
            assert!(p.x - r >= 0.0 && p.x + r <= GOO_SIZE_PX.0 as f32);
            assert!(p.y - r >= 0.0 && p.y + r <= GOO_SIZE_PX.1 as f32);
            if i > 0 {
                let lens_gap = -LENS_HALF.x - LENS_RIM - (a.center.x + a.radius * HOVER_SCALE);
                assert!(
                    lens_gap > SMOOTHNESS * 2.0,
                    "cluster slot {i} touches the lens"
                );
            }
        }
        let lens = to_layer(Point::new(LENS_HALF.x + LENS_RIM, LENS_HALF.y + LENS_RIM));
        assert!(lens.x <= GOO_SIZE_PX.0 as f32 && lens.y <= GOO_SIZE_PX.1 as f32);
    }

    #[test]
    fn bubbles_group_every_tab_once() {
        for tab in Tab::ALL {
            let owners = Bubble::ALL
                .iter()
                .filter(|bubble| bubble.tabs().contains(&tab))
                .count();
            if tab == Tab::Connection {
                // Merged into the PC screen (HUD-6): no drop lists it, and
                // it still belongs to the PC drop.
                assert_eq!(owners, 0);
                assert_eq!(Bubble::of_tab(tab), Bubble::Pc);
                continue;
            }
            assert_eq!(owners, 1, "{tab:?}");
            assert!(Bubble::of_tab(tab).tabs().contains(&tab));
        }
        let rocio = Rocio::new(Bubble::Audio);
        assert_eq!(rocio.active(), Bubble::Audio);
        let mut seen = rocio.slots.to_vec();
        seen.sort_by_key(|bubble| bubble.index());
        assert_eq!(seen, Bubble::ALL.to_vec());
    }

    #[test]
    fn reduced_motion_opens_at_full_size_and_holds_still() {
        let mut rocio = Rocio::new(Bubble::Pc);
        rocio.open(T0);
        let floats = |rocio: &Rocio| {
            Bubble::ALL.iter().any(|bubble| {
                let slot = SLOTS[rocio.slot_of(*bubble)];
                rocio.base_motion(*bubble, T0 + 0.7).center != slot.center
            })
        };
        assert!(floats(&rocio));
        assert!(rocio.open_scale(Bubble::Audio, T0) < 1.0);
        rocio.set_reduce_motion(true);
        assert!(!floats(&rocio));
        for bubble in Bubble::ALL {
            assert_eq!(rocio.open_scale(bubble, T0), 1.0);
        }
    }

    #[test]
    fn choosing_swaps_slots_with_cues_and_settles() {
        let mut rocio = Rocio::new(Bubble::Pc);
        rocio.open(T0 - 10.0);
        assert!(!rocio.choose(Bubble::Pc, T0), "already active");
        let home = rocio.slot_of(Bubble::Audio);
        assert!(rocio.choose(Bubble::Audio, T0));
        assert_eq!(rocio.active(), Bubble::Audio);
        assert_eq!(rocio.slot_of(Bubble::Pc), home);

        let mut cues = Vec::new();
        let mut hidden = false;
        let mut screens = Vec::new();
        let mut t = T0;
        while t < T0 + 3.0 {
            cues.extend(rocio.advance(t));
            let lens = rocio.lens(t);
            hidden |= !lens.visible;
            if screens.last() != Some(&lens.screen) {
                screens.push(lens.screen);
            }
            t += 1.0 / 72.0;
        }
        assert_eq!(cues, vec![SwapCue::Anticipate, SwapCue::Land]);
        assert!(hidden, "the panel hides while the screens change");
        assert_eq!(screens, vec![Bubble::Pc, Bubble::Audio]);
        assert!(!rocio.animating(t), "back to idle");
        let audio = rocio.motion(Bubble::Audio, t);
        assert!(distance(audio.center, SLOTS[0].center) < 0.006);
        let pc = rocio.motion(Bubble::Pc, t);
        assert!(distance(pc.center, SLOTS[home].center) < 0.006);
        assert_eq!(rocio.lens(t).offset, 0.0);
    }

    #[test]
    fn interrupting_a_swap_keeps_drops_continuous() {
        let mut rocio = Rocio::new(Bubble::Pc);
        rocio.open(T0 - 10.0);
        rocio.choose(Bubble::Audio, T0);
        let mid = T0 + 0.2;
        let before = Bubble::ALL.map(|bubble| rocio.motion(bubble, mid));
        assert!(rocio.choose(Bubble::Settings, mid));
        let after = Bubble::ALL.map(|bubble| rocio.motion(bubble, mid));
        for (a, b) in before.iter().zip(&after) {
            assert!(distance(a.center, b.center) < 1e-4, "{a:?} → {b:?}");
        }
        assert_eq!(rocio.active(), Bubble::Settings);
        let mut t = mid;
        while t < mid + 4.0 {
            rocio.advance(t);
            t += 1.0 / 90.0;
        }
        assert!(!rocio.animating(t));
        for (index, bubble) in rocio.slots.iter().enumerate() {
            let motion = rocio.motion(*bubble, t);
            assert!(
                distance(motion.center, SLOTS[index].center) < 0.006,
                "{bubble:?} reached slot {index}"
            );
        }
        let mut seen = rocio.slots.to_vec();
        seen.sort_by_key(|bubble| bubble.index());
        assert_eq!(seen, Bubble::ALL.to_vec());
    }

    #[test]
    fn hit_test_finds_the_lens_and_the_drops_where_they_are() {
        let mut rocio = Rocio::new(Bubble::Pc);
        rocio.open(T0 - 10.0);
        let now = T0;
        match rocio.target(Point::new(0.0, 0.0), now) {
            Target::Lens(pixel) => {
                assert!((pixel.x - 640.0).abs() < 0.01 && (pixel.y - 400.0).abs() < 0.01);
            }
            other => panic!("{other:?}"),
        }
        match rocio.target(Point::new(-LENS_HALF.x + 0.001, -LENS_HALF.y + 0.001), now) {
            Target::Lens(pixel) => {
                assert!((pixel.x - (LENS_PX.x + 1.28)).abs() < 0.01);
                assert!((pixel.y - (LENS_PX.y + 1.28)).abs() < 0.01);
            }
            other => panic!("{other:?}"),
        }
        for bubble in Bubble::ALL {
            let center = rocio.motion(bubble, now).center;
            assert_eq!(rocio.target(center, now), Target::Bubble(bubble));
        }
        assert_eq!(rocio.target(Point::new(-0.4, 0.31), now), Target::Nothing);
        // Layer-local hits map back to the plane.
        let p = from_layer_local([0.165, 0.0]);
        assert!(distance(p, Point::new(0.0, 0.0)) < 1e-6);
    }

    #[test]
    fn hover_grows_the_drop_and_stops_its_float() {
        let mut rocio = Rocio::new(Bubble::Pc);
        rocio.open(T0 - 10.0);
        let bubble = Bubble::Pulse;
        rocio.set_hovered(Some(bubble), T0);
        assert!(rocio.animating(T0));
        let later = T0 + 2.0;
        let motion = rocio.motion(bubble, later);
        let slot = SLOTS[rocio.slot_of(bubble)];
        assert!((motion.radius / slot.radius - HOVER_SCALE).abs() < 0.005);
        assert!(
            distance(motion.center, slot.center) < 1e-4,
            "no float while hovered"
        );
        rocio.set_hovered(None, later);
        assert!(rocio.motion(bubble, later + 2.0).radius < slot.radius * 1.02);
    }

    #[test]
    fn hover_labels_stay_inside_layer_for_every_cluster_slot() {
        let mut fonts = Fonts::with_set(Appearance::Nacar.font_category().set()).unwrap();
        let (_, layout) = paint_atlas(&mut fonts, Appearance::Nacar, Language::Spanish);
        let mut rocio = Rocio::new(Bubble::Pc);
        rocio.open(T0 - 10.0);
        for bubble in Bubble::ALL {
            if bubble == rocio.active() {
                continue;
            }
            rocio.set_hovered(Some(bubble), T0 - 2.0);
            let scene = rocio.scene(Appearance::Nacar, &layout, T0);
            let label = scene.sprites().last().expect("hover label sprite");
            let b = label.bounds();
            assert!(
                b.x >= 0.0
                    && b.y >= 0.0
                    && b.right() <= GOO_SIZE_PX.0 as f32
                    && b.bottom() <= GOO_SIZE_PX.1 as f32,
                "{bubble:?} label clipped: {b:?}"
            );
        }
    }

    #[test]
    fn opening_pops_the_drops_in() {
        let mut rocio = Rocio::new(Bubble::Pc);
        rocio.open(T0);
        let start = rocio.motion(Bubble::Pc, T0).radius;
        assert!((start / SLOTS[0].radius - OPEN_SCALE).abs() < 0.02);
        assert!(rocio.animating(T0 + 0.5));
        let later = T0 + f64::from(OPEN_SECONDS) + 0.5;
        assert!(!rocio.animating(later));
        assert!((rocio.motion(Bubble::Pc, later).radius / SLOTS[0].radius - 1.0).abs() < 0.02);
    }

    /// Renders the layer with the CPU reference and the lens plate, for a
    /// look (`SNAIL_ROCIO_PREVIEW=dir`), and checks it is deterministic.
    #[test]
    fn scene_renders_in_every_appearance() {
        let directory = std::env::var_os("SNAIL_ROCIO_PREVIEW").map(std::path::PathBuf::from);
        for appearance in Appearance::ALL {
            let mut fonts =
                Fonts::with_set(appearance.font_category().set()).expect("embedded fonts");
            let (atlas, layout) = paint_atlas(&mut fonts, appearance, Language::Spanish);
            let mut rocio = Rocio::new(Bubble::Image);
            rocio.open(T0 - 10.0);
            rocio.set_hovered(Some(Bubble::Audio), T0 - 2.0);
            let render = |rocio: &Rocio, now: f64| {
                let scene = rocio.scene(appearance, &layout, now);
                assert!(scene.sprites().len() <= snail_ui::MAX_GOO_SPRITES);
                let mut canvas = Canvas::new(GOO_SIZE_PX.0, GOO_SIZE_PX.1);
                canvas.goo_scene(&scene, &atlas);
                canvas
            };
            let still = render(&rocio, T0);
            assert_eq!(canvas_hash(&still), canvas_hash(&render(&rocio, T0)));
            rocio.choose(Bubble::Audio, T0);
            let swapping = render(&rocio, T0 + 0.2);
            if let Some(directory) = &directory {
                std::fs::create_dir_all(directory).expect("preview directory");
                for (name, canvas) in [("still", &still), ("swap", &swapping)] {
                    let mut with_plate = canvas.clone();
                    let plate = to_layer_rect(Rect::new(
                        -LENS_HALF.x,
                        -LENS_HALF.y,
                        2.0 * LENS_HALF.x,
                        2.0 * LENS_HALF.y,
                    ));
                    if name == "still" {
                        with_plate.fill_rounded_rect(
                            plate,
                            PLATE_RADIUS * GOO_PX_PER_M,
                            appearance.lens_plate(),
                        );
                    }
                    let path = directory.join(format!("rocio_{}_{name}.ppm", appearance.key()));
                    std::fs::write(
                        path,
                        snail_ui::encode_ppm(&with_plate, snail_ui::Color::hex(0x2B3036)),
                    )
                    .expect("write");
                }
                // The lens screen as the menu thread paints it (raw RGBA,
                // premultiplied), to lay over the layer in a preview.
                let mut panel = snail_ui::Panel::with_appearance(1280, 800, appearance)
                    .expect("embedded fonts");
                let mut model = super::super::model::MenuModel {
                    rocio: true,
                    tab: super::super::screen::tab_index(Tab::Stream),
                    ..Default::default()
                };
                panel.frame(snail_ui::PointerInput::default(), |ui| {
                    super::super::screen::build(
                        ui,
                        &mut model,
                        &mut super::super::model::ScreenActions::default(),
                    );
                });
                let path = directory.join(format!("lens_{}.rgba", appearance.key()));
                std::fs::write(path, panel.canvas().as_bytes()).expect("write");
            }
        }
    }
}
