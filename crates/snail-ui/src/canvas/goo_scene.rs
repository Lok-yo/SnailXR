//! A whole «Gota» layer: the liquid field plus content sprites from an atlas
//! (icons riding their drops, the lens screen), and its GPU form.
//!
//! [`Canvas::goo_scene`] is the CPU reference. The compute shader
//! [`GOO_SHADER_SPV`] (source `shaders/goo.comp`) mirrors it step by step and
//! reads the scene from [`GooUniforms`], so the PC previews, the golden
//! images and the headset draw the same thing. Byte math (rounding, the
//! premultiplied source-over) is integer on both sides; only float details of
//! the GPU (`sqrt`, `atan`, fused multiply-add) can move a channel by a step.

use super::goo::{GooField, GooShape, GooWave, LiquidStyle, MAX_GOO_SHAPES};
use super::{Canvas, RoundedRect};
use crate::color::{mul255, Color};
use crate::geom::{Point, Rect};
use crate::math;

/// Sprite budget of one scene; the GPU uniform buffer has the same size.
pub const MAX_GOO_SPRITES: usize = 16;

/// SPIR-V of the compute shader that draws a [`GooScene`] (`glslc -O`, see
/// `tools/compile_goo_shader.sh`). Bindings: 0 = [`GooUniforms`] (uniform
/// buffer), 1 = the atlas (`rgba8` storage image, read only), 2 = the output
/// (`rgba8` storage image). Push constants: `uvec4(width, height, bgra, 0)`.
/// Workgroups of 8×8. Specialization constant 0 (`bool`, default false)
/// compiles in the appearance wave; see [`GooUniforms::has_wave`].
pub const GOO_SHADER_SPV: &[u8] = include_bytes!("../../shaders/goo.comp.spv");

/// Workgroup side of [`GOO_SHADER_SPV`].
pub const GOO_WORKGROUP: u32 = 8;

/// A rectangle of the atlas drawn over the liquid, following a drop's squash.
///
/// The source rectangle must be on whole atlas pixels. Texels outside it read
/// as transparent, so the sprite edge is antialiased by the bilinear filter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GooSprite {
    /// Atlas pixels to draw.
    pub source: Rect,
    /// Center on the layer, in layer pixels.
    pub center: Point,
    /// Drawn size before squash, in layer pixels.
    pub width: f32,
    pub height: f32,
    /// Squash of the drop it rides (`1` = none), along the unit `axis`,
    /// with the area preserved like `GooShape::drop`.
    pub stretch: f32,
    pub axis: Point,
    /// `0..=1`.
    pub opacity: f32,
}

impl GooSprite {
    /// `source` drawn at its own size, centered on `center`.
    pub fn new(source: Rect, center: Point) -> Self {
        Self {
            source,
            center,
            width: source.w,
            height: source.h,
            stretch: 1.0,
            axis: Point::new(1.0, 0.0),
            opacity: 1.0,
        }
    }

    /// Drawn at `width × height` layer pixels.
    pub fn sized(self, width: f32, height: f32) -> Self {
        Self {
            width,
            height,
            ..self
        }
    }

    /// Squashed like the drop under it.
    pub fn squashed(self, stretch: f32, axis: Point) -> Self {
        let length = math::length(axis.x, axis.y);
        if length < 1e-6 {
            return self;
        }
        Self {
            stretch: stretch.clamp(0.25, 4.0),
            axis: Point::new(axis.x / length, axis.y / length),
            ..self
        }
    }

    pub fn with_opacity(self, opacity: f32) -> Self {
        Self {
            opacity: opacity.clamp(0.0, 1.0),
            ..self
        }
    }

    /// Layer pixels the sprite can touch: its squashed corners plus one
    /// pixel of filter spread (scaled when upscaling the atlas rect).
    pub fn bounds(&self) -> Rect {
        let stretch = sanitized_stretch(self.stretch);
        let (hw, hh) = (self.width * 0.5, self.height * 0.5);
        let (ax, ay) = (self.axis.x, self.axis.y);
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for (lx, ly) in [(-hw, -hh), (hw, -hh), (-hw, hh), (hw, hh)] {
            let along = (lx * ax + ly * ay) * stretch;
            let across = (ly * ax - lx * ay) / stretch;
            let x = self.center.x + along * ax - across * ay;
            let y = self.center.y + along * ay + across * ax;
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
        let scale = (self.width / self.source.w.max(1.0))
            .max(self.height / self.source.h.max(1.0))
            .max(1.0);
        let spread = 1.0 + scale * stretch.max(1.0 / stretch);
        Rect::new(
            x0 - spread,
            y0 - spread,
            x1 - x0 + spread * 2.0,
            y1 - y0 + spread * 2.0,
        )
    }

    /// Atlas position (pixels, texel centers at `.5`) of the layer pixel
    /// center `(x, y)`: undo the squash, then scale into the source.
    fn atlas_position(&self, x: f32, y: f32) -> (f32, f32) {
        let stretch = sanitized_stretch(self.stretch);
        let (ax, ay) = (self.axis.x, self.axis.y);
        let (dx, dy) = (x - self.center.x, y - self.center.y);
        let along = (dx * ax + dy * ay) / stretch;
        let across = (dy * ax - dx * ay) * stretch;
        let lx = along * ax - across * ay;
        let ly = along * ay + across * ax;
        (
            self.source.x + (lx / self.width + 0.5) * self.source.w,
            self.source.y + (ly / self.height + 0.5) * self.source.h,
        )
    }
}

fn sanitized_stretch(stretch: f32) -> f32 {
    if stretch.is_finite() && stretch > 0.0 {
        stretch.clamp(0.25, 4.0)
    } else {
        1.0
    }
}

/// Everything one «Gota» layer shows: the liquid and up to
/// [`MAX_GOO_SPRITES`] sprites drawn over it in order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GooScene {
    pub field: GooField,
    pub style: LiquidStyle,
    /// A new style sweeping over the liquid (appearance change), if any.
    pub wave: Option<GooWave>,
    sprites: [GooSprite; MAX_GOO_SPRITES],
    sprite_count: usize,
}

impl GooScene {
    pub fn new(field: GooField, style: LiquidStyle) -> Self {
        Self {
            field,
            style,
            wave: None,
            sprites: [GooSprite::new(Rect::default(), Point::default()); MAX_GOO_SPRITES],
            sprite_count: 0,
        }
    }

    /// Adds a sprite on top of the previous ones; returns `false` (and drops
    /// it) when full.
    pub fn push_sprite(&mut self, sprite: GooSprite) -> bool {
        if self.sprite_count == MAX_GOO_SPRITES {
            return false;
        }
        self.sprites[self.sprite_count] = sprite;
        self.sprite_count += 1;
        true
    }

    pub fn sprites(&self) -> &[GooSprite] {
        &self.sprites[..self.sprite_count]
    }

    /// The scene as the shader reads it.
    pub fn uniforms(&self) -> GooUniforms {
        GooUniforms::pack(self)
    }
}

/// Size of [`GooUniforms`] in 32-bit words.
pub const GOO_UNIFORM_WORDS: usize = GooUniforms::VEC4S * 4;

/// A [`GooScene`] in the std140 layout of the shader's uniform block:
///
/// | vec4 | Content |
/// |---|---|
/// | 0 | `uvec4(shape_count, sprite_count, 0, 0)` |
/// | 1 | `smoothness, rim_width, rim_strength, glare_strength` |
/// | 2 | `core_opacity, light.x, light.y, edge_band` (light normalized) |
/// | 3 | body gradient from `(x0, y0)` to `(x1, y1)` (field bounds) |
/// | 4–6 | body colors, bytes as floats |
/// | 7–9 | rim colors |
/// | 10 | glare color |
/// | 11–42 | 16 shapes × 2: `(kind, a, b, c), (d, e, f, 0)` |
/// | 43–106 | 16 sprites × 4: `(cx, cy, width, height)`, source `(x, y, w, h)`, `(axis.x, axis.y, stretch, opacity)`, bounds `(x0, y0, x1, y1)` |
/// | 107 | wave `(center.x, center.y, radius, softness)`; `counts.z` is 1 with a wave |
/// | 108 | next style `0, rim_width, rim_strength, glare_strength` (like vec4 1) |
/// | 109 | next style `core_opacity, light.x, light.y, edge_band` (like vec4 2) |
/// | 110–112 | next body colors |
/// | 113–115 | next rim colors |
/// | 116 | next glare color |
///
/// Shape kinds: 0 circle `(cx, cy, r)`; 1 ellipse `(cx, cy, along), (across,
/// axis.x, axis.y)`; 2 rounded rectangle `(cx, cy, half_w), (half_h,
/// radius)` with the radius already clamped like the CPU does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GooUniforms {
    words: [u32; GOO_UNIFORM_WORDS],
}

impl GooUniforms {
    const VEC4S: usize = Self::WAVE + 10;
    const SHAPES: usize = 11;
    const SPRITES: usize = Self::SHAPES + MAX_GOO_SHAPES * 2;
    const WAVE: usize = Self::SPRITES + MAX_GOO_SPRITES * 4;

    pub fn words(&self) -> &[u32; GOO_UNIFORM_WORDS] {
        &self.words
    }

    /// A style wave is running: draw with the wave pipeline (specialization
    /// constant 0 of [`GOO_SHADER_SPV`] set to true).
    pub fn has_wave(&self) -> bool {
        self.words[2] != 0
    }

    /// Little-endian bytes written directly into a caller-provided buffer (no
    /// heap allocation).
    pub fn write_le_bytes(&self, out: &mut [u8; GOO_UNIFORM_WORDS * 4]) {
        let (chunks, _) = out.as_chunks_mut::<4>();
        for (word, chunk) in self.words.iter().zip(chunks) {
            *chunk = word.to_le_bytes();
        }
    }

    /// Little-endian bytes on the stack, ready for a mapped uniform buffer.
    pub fn to_le_bytes(&self) -> [u8; GOO_UNIFORM_WORDS * 4] {
        let mut out = [0u8; GOO_UNIFORM_WORDS * 4];
        self.write_le_bytes(&mut out);
        out
    }

    /// Little-endian bytes, ready for a mapped uniform buffer.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(GOO_UNIFORM_WORDS * 4);
        for word in &self.words {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out
    }

    fn pack(scene: &GooScene) -> Self {
        let mut uniforms = Self {
            words: [0; GOO_UNIFORM_WORDS],
        };
        let style = &scene.style;
        let field = &scene.field;
        let shapes = field.shapes();
        let bounds = field.bounds();
        let light = normalized_light(style.light);
        uniforms.set_words(
            0,
            [
                shapes.len() as u32,
                scene.sprite_count as u32,
                u32::from(scene.wave.is_some()),
                0,
            ],
        );
        uniforms.set(
            1,
            [
                field.smoothness,
                style.rim_width.max(0.5),
                style.rim_strength,
                style.glare_strength,
            ],
        );
        uniforms.set(
            2,
            [
                style.core_opacity.clamp(0.0, 1.0),
                light.x,
                light.y,
                style.edge_band(),
            ],
        );
        uniforms.set(3, [bounds.x, bounds.y, bounds.right(), bounds.bottom()]);
        for (index, color) in style.body.iter().enumerate() {
            uniforms.set(4 + index, color_floats(*color));
        }
        for (index, color) in style.rim.iter().enumerate() {
            uniforms.set(7 + index, color_floats(*color));
        }
        uniforms.set(10, color_floats(style.glare));
        for (index, shape) in shapes.iter().enumerate() {
            let (a, b) = match *shape {
                GooShape::Circle { center, radius } => {
                    ([0.0, center.x, center.y, radius], [0.0; 4])
                }
                GooShape::Ellipse {
                    center,
                    along,
                    across,
                    axis,
                } => {
                    if !along.is_finite() || !across.is_finite() || along <= 1e-6 || across <= 1e-6
                    {
                        ([0.0, center.x, center.y, 0.0], [0.0; 4])
                    } else {
                        (
                            [1.0, center.x, center.y, along],
                            [across, axis.x, axis.y, 0.0],
                        )
                    }
                }
                GooShape::RoundedRect { rect, radius } => {
                    let r = RoundedRect::new(rect, radius);
                    ([2.0, r.cx, r.cy, r.hx], [r.hy, r.radius, 0.0, 0.0])
                }
            };
            uniforms.set(Self::SHAPES + index * 2, a);
            uniforms.set(Self::SHAPES + index * 2 + 1, b);
        }
        for (index, sprite) in scene.sprites().iter().enumerate() {
            let base = Self::SPRITES + index * 4;
            let box_ = sprite.bounds();
            uniforms.set(
                base,
                [
                    sprite.center.x,
                    sprite.center.y,
                    sprite.width,
                    sprite.height,
                ],
            );
            uniforms.set(
                base + 1,
                [
                    sprite.source.x,
                    sprite.source.y,
                    sprite.source.w,
                    sprite.source.h,
                ],
            );
            uniforms.set(
                base + 2,
                [
                    sprite.axis.x,
                    sprite.axis.y,
                    sanitized_stretch(sprite.stretch),
                    sprite.opacity,
                ],
            );
            uniforms.set(base + 3, [box_.x, box_.y, box_.right(), box_.bottom()]);
        }
        if let Some(wave) = &scene.wave {
            let next = &wave.next;
            let light = normalized_light(next.light);
            uniforms.set(
                Self::WAVE,
                [
                    wave.center.x,
                    wave.center.y,
                    wave.radius,
                    wave.sanitized_softness(),
                ],
            );
            uniforms.set(
                Self::WAVE + 1,
                [
                    0.0,
                    next.rim_width.max(0.5),
                    next.rim_strength,
                    next.glare_strength,
                ],
            );
            uniforms.set(
                Self::WAVE + 2,
                [
                    next.core_opacity.clamp(0.0, 1.0),
                    light.x,
                    light.y,
                    next.edge_band(),
                ],
            );
            for (index, color) in next.body.iter().enumerate() {
                uniforms.set(Self::WAVE + 3 + index, color_floats(*color));
            }
            for (index, color) in next.rim.iter().enumerate() {
                uniforms.set(Self::WAVE + 6 + index, color_floats(*color));
            }
            uniforms.set(Self::WAVE + 9, color_floats(next.glare));
        }
        uniforms
    }

    fn set(&mut self, vec4: usize, values: [f32; 4]) {
        self.set_words(vec4, values.map(f32::to_bits));
    }

    fn set_words(&mut self, vec4: usize, values: [u32; 4]) {
        self.words[vec4 * 4..vec4 * 4 + 4].copy_from_slice(&values);
    }
}

fn color_floats(color: Color) -> [f32; 4] {
    [color.r, color.g, color.b, color.a].map(f32::from)
}

/// The light direction exactly as `Canvas::goo` normalizes it.
pub(super) fn normalized_light(light: Point) -> Point {
    let length = math::length(light.x, light.y);
    if length < 1e-6 {
        Point::new(0.0, -1.0)
    } else {
        Point::new(light.x / length, light.y / length)
    }
}

impl Canvas {
    /// Draws `scene` with its sprites read from `atlas`: the CPU reference
    /// of the «Gota» layer shader (which starts from a transparent layer).
    pub fn goo_scene(&mut self, scene: &GooScene, atlas: &Canvas) {
        self.goo_wave(&scene.field, &scene.style, scene.wave.as_ref());
        for sprite in scene.sprites() {
            self.draw_sprite(sprite, atlas);
        }
    }

    fn draw_sprite(&mut self, sprite: &GooSprite, atlas: &Canvas) {
        let opacity = (sprite.opacity.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        if opacity == 0 || sprite.width <= 0.0 || sprite.height <= 0.0 {
            return;
        }
        let Some((x0, y0, x1, y1)) = self.span(sprite.bounds()) else {
            return;
        };
        let clipped = self.clip != self.bounds();
        for y in y0..y1 {
            for x in x0..x1 {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                let pixel_opacity = if clipped {
                    let clip_alpha = (self.clip_coverage(px, py) * 255.0 + 0.5) as u8;
                    if clip_alpha == 0 {
                        continue;
                    }
                    mul255(opacity, clip_alpha)
                } else {
                    opacity
                };
                let (u, v) = sprite.atlas_position(px, py);
                let texel = sample_bilinear(atlas, sprite.source, u, v);
                let source = texel.map(|channel| mul255(channel, pixel_opacity));
                if source[3] == 0 {
                    continue;
                }
                let index = (y * self.width + x) as usize;
                let destination = &mut self.pixels[index];
                let inverse = 255 - source[3];
                for channel in 0..4 {
                    destination[channel] =
                        source[channel].saturating_add(mul255(destination[channel], inverse));
                }
            }
        }
    }
}

/// Bilinear sample of premultiplied `atlas` at `(u, v)` (texel centers at
/// `.5`). Texels outside `source` count as transparent. Rounded to bytes.
fn sample_bilinear(atlas: &Canvas, source: Rect, u: f32, v: f32) -> [u8; 4] {
    let (tx, ty) = (u - 0.5, v - 0.5);
    let (fx, fy) = (tx.floor(), ty.floor());
    let (wx, wy) = (tx - fx, ty - fy);
    let (ix, iy) = (fx as i64, fy as i64);
    let (sx0, sy0) = (source.x as i64, source.y as i64);
    let (sx1, sy1) = ((source.x + source.w) as i64, (source.y + source.h) as i64);
    let fetch = |x: i64, y: i64| -> [f32; 4] {
        if x < sx0 || y < sy0 || x >= sx1 || y >= sy1 {
            return [0.0; 4];
        }
        if x < 0 || y < 0 || x >= i64::from(atlas.width) || y >= i64::from(atlas.height) {
            return [0.0; 4];
        }
        atlas.pixels[(y as u32 * atlas.width + x as u32) as usize].map(f32::from)
    };
    let (a, b) = (fetch(ix, iy), fetch(ix + 1, iy));
    let (c, d) = (fetch(ix, iy + 1), fetch(ix + 1, iy + 1));
    let mut out = [0u8; 4];
    for channel in 0..4 {
        let top = a[channel] + (b[channel] - a[channel]) * wx;
        let bottom = c[channel] + (d[channel] - c[channel]) * wx;
        let value = top + (bottom - top) * wy;
        out[channel] = (value.clamp(0.0, 255.0) + 0.5) as u8;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atlas() -> Canvas {
        let mut atlas = Canvas::new(32, 16);
        atlas.fill_rect(Rect::new(1.0, 1.0, 14.0, 14.0), Color::rgb(200, 40, 40));
        atlas.fill_rect(
            Rect::new(17.0, 1.0, 14.0, 14.0),
            Color::rgba(40, 200, 40, 128),
        );
        atlas
    }

    fn scene() -> GooScene {
        let mut field = GooField::new(0.0);
        field.push(GooShape::circle(Point::new(20.0, 20.0), 4.0));
        GooScene::new(
            field,
            LiquidStyle {
                body: [Color::rgb(10, 20, 30); 3],
                core_opacity: 1.0,
                rim: [Color::WHITE; 3],
                rim_width: 2.0,
                rim_strength: 0.0,
                glare: Color::WHITE,
                glare_strength: 0.0,
                light: Point::new(0.0, -1.0),
            },
        )
    }

    #[test]
    fn unsquashed_sprite_at_its_own_size_copies_the_atlas() {
        let atlas = atlas();
        let mut scene = scene();
        scene.push_sprite(GooSprite::new(
            Rect::new(0.0, 0.0, 16.0, 16.0),
            Point::new(48.0, 40.0),
        ));
        let mut canvas = Canvas::new(80, 60);
        canvas.goo_scene(&scene, &atlas);
        // Sprite top-left at (40, 32): atlas (x, y) lands on (40 + x, 32 + y).
        for y in 0..16 {
            for x in 0..16 {
                assert_eq!(
                    canvas.pixel(40 + x, 32 + y),
                    atlas.pixel(x, y),
                    "({x}, {y})"
                );
            }
        }
        // Only its source rectangle: the green neighbor never bleeds in.
        assert_eq!(canvas.pixel(56, 40), [0; 4]);
    }

    #[test]
    fn opacity_and_source_over_are_premultiplied() {
        let atlas = atlas();
        let mut scene = scene();
        let red = GooSprite::new(Rect::new(0.0, 0.0, 16.0, 16.0), Point::new(48.0, 40.0));
        scene.push_sprite(red);
        scene.push_sprite(
            GooSprite::new(Rect::new(16.0, 0.0, 16.0, 16.0), Point::new(48.0, 40.0))
                .with_opacity(0.5),
        );
        let mut canvas = Canvas::new(80, 60);
        canvas.goo_scene(&scene, &atlas);
        let green = atlas.pixel(24, 8).map(|c| mul255(c, 128));
        let under = atlas.pixel(8, 8);
        let expected: Vec<u8> = (0..4)
            .map(|c| green[c] + mul255(under[c], 255 - green[3]))
            .collect();
        assert_eq!(canvas.pixel(48, 40).to_vec(), expected);
        assert!(canvas.pixel(48, 40)[0] <= canvas.pixel(48, 40)[3]);
    }

    #[test]
    fn squash_stretches_along_the_axis_and_keeps_the_area() {
        let mut atlas = Canvas::new(22, 22);
        atlas.fill_rect(Rect::new(1.0, 1.0, 20.0, 20.0), Color::WHITE);
        let mut scene = scene();
        scene.field.clear();
        scene.push_sprite(
            GooSprite::new(Rect::new(0.0, 0.0, 22.0, 22.0), Point::new(50.0, 30.0))
                .squashed(2.0, Point::new(1.0, 0.0)),
        );
        let mut canvas = Canvas::new(100, 60);
        canvas.goo_scene(&scene, &atlas);
        let ink = |canvas: &Canvas| -> u32 {
            canvas.pixels().iter().map(|p| u32::from(p[3])).sum::<u32>() / 255
        };
        // 20×20 white becomes about 40×10 around the center.
        assert_eq!(canvas.pixel(50 + 18, 30)[3], 255);
        assert_eq!(canvas.pixel(50, 30 + 7)[3], 0);
        let area = ink(&canvas);
        assert!((360..=440).contains(&area), "area {area}");
        let b = scene.sprites()[0].bounds();
        assert!(
            b.w > 44.0 && b.w < 52.0 && b.h > 11.0 && b.h < 18.0,
            "{b:?}"
        );
    }

    #[test]
    fn uniforms_follow_the_documented_layout() {
        let mut scene = scene();
        scene.field.push(GooShape::drop(
            Point::new(5.0, 6.0),
            4.0,
            2.0,
            Point::new(0.0, 1.0),
        ));
        scene
            .field
            .push(GooShape::rounded_rect(Rect::new(0.0, 0.0, 10.0, 4.0), 9.0));
        scene.push_sprite(GooSprite::new(
            Rect::new(1.0, 2.0, 3.0, 4.0),
            Point::new(7.0, 8.0),
        ));
        let u = scene.uniforms();
        let w = u.words();
        let f = |i: usize| f32::from_bits(w[i]);
        assert_eq!(&w[0..4], &[3, 1, 0, 0]);
        assert_eq!(f(9), 0.0, "light normalized: (0, -1)");
        assert_eq!(f(10), -1.0);
        assert_eq!(f(16), 10.0, "first body color red channel");
        // Shape 1: ellipse kind, along 8, across 2, axis down.
        let s1 = (11 + 2) * 4;
        assert_eq!(
            (f(s1), f(s1 + 3), f(s1 + 4), f(s1 + 6)),
            (1.0, 8.0, 2.0, 1.0)
        );
        // Shape 2: rounded rect with the radius clamped to the half height.
        let s2 = (11 + 4) * 4;
        assert_eq!(
            (f(s2), f(s2 + 1), f(s2 + 3), f(s2 + 4), f(s2 + 5)),
            (2.0, 5.0, 5.0, 2.0, 2.0)
        );
        let sp = (11 + 32) * 4;
        assert_eq!(
            (f(sp), f(sp + 2), f(sp + 4), f(sp + 7)),
            (7.0, 3.0, 1.0, 4.0)
        );
        assert_eq!(f(sp + 10), 1.0, "stretch");
        assert_eq!(u.to_bytes().len(), GOO_UNIFORM_WORDS * 4);
        assert_eq!(GOO_UNIFORM_WORDS * 4, 1872);
        // No wave: the flag is off and its block stays zero.
        let wave = 107 * 4;
        assert_eq!(w[2], 0);
        assert!(w[wave..].iter().all(|word| *word == 0));
    }

    #[test]
    fn wave_follows_the_documented_layout() {
        let mut scene = scene();
        let mut next = scene.style;
        next.rim_width = 6.0;
        next.light = Point::new(0.0, -2.0);
        next.body[2] = Color::rgba(9, 8, 7, 6);
        next.glare = Color::rgba(1, 2, 3, 4);
        scene.wave = Some(GooWave {
            next,
            center: Point::new(30.0, 40.0),
            radius: 50.0,
            softness: 0.0,
        });
        let u = scene.uniforms();
        let w = u.words();
        let f = |index: usize| f32::from_bits(w[index]);
        assert_eq!(w[2], 1, "wave flag");
        let base = 107 * 4;
        assert_eq!(
            (f(base), f(base + 1), f(base + 2), f(base + 3)),
            (30.0, 40.0, 50.0, 1.0),
            "softness is at least a pixel"
        );
        assert_eq!(f(base + 5), 6.0, "rim width");
        assert_eq!((f(base + 9), f(base + 10), f(base + 11)), (0.0, -1.0, 15.0));
        assert_eq!(f(base + 5 * 4 + 3), 6.0, "body[2].a");
        assert_eq!((f(base + 9 * 4), f(base + 9 * 4 + 3)), (1.0, 4.0), "glare");
    }

    #[test]
    fn wave_paints_the_next_style_inside_and_the_old_one_outside() {
        let mut field = GooField::new(0.0);
        field.push(GooShape::RoundedRect {
            rect: Rect::new(4.0, 4.0, 120.0, 40.0),
            radius: 12.0,
        });
        let old = crate::Appearance::Nacar.liquid();
        let new = crate::Appearance::PinkBubblegum.liquid();
        let paint = |style: &LiquidStyle, wave: Option<GooWave>| {
            let mut scene = GooScene::new(field, *style);
            scene.wave = wave;
            let mut canvas = Canvas::new(128, 48);
            canvas.goo_scene(&scene, &Canvas::new(1, 1));
            canvas
        };
        let wave = |radius| GooWave {
            next: new,
            center: Point::new(4.0, 24.0),
            radius,
            softness: 16.0,
        };
        let before = paint(&old, None);
        let after = paint(&new, None);
        // Not started and finished waves are the plain styles.
        assert_eq!(paint(&old, Some(wave(-40.0))).pixels(), before.pixels());
        assert_eq!(paint(&old, Some(wave(400.0))).pixels(), after.pixels());
        // Halfway: the new style near the center, the old one far from it.
        let half = paint(&old, Some(wave(60.0)));
        assert_eq!(half.pixel(20, 24), after.pixel(20, 24));
        assert_eq!(half.pixel(110, 24), before.pixel(110, 24));
        let front = half.pixel(64, 24);
        assert_ne!(front, before.pixel(64, 24));
        assert_ne!(front, after.pixel(64, 24));
    }

    #[test]
    fn sprites_are_capped() {
        let mut scene = scene();
        for _ in 0..MAX_GOO_SPRITES {
            assert!(scene.push_sprite(GooSprite::new(Rect::default(), Point::default())));
        }
        assert!(!scene.push_sprite(GooSprite::new(Rect::default(), Point::default())));
    }

    #[test]
    fn embedded_shader_is_spirv() {
        let bytes = GOO_SHADER_SPV;
        assert!(bytes.len() >= 20 && bytes.len().is_multiple_of(4));
        assert_eq!(
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            0x0723_0203
        );
    }
}
