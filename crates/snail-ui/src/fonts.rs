//! Embedded fonts, glyph cache and single-line text layout.
//!
//! A [`Fonts`] holds one [`FontSet`]: a display family for titles and a text
//! family for everything else, each in Medium and Bold. Every family is
//! scaled so its cap height matches Noto Sans, so layouts do not shift when
//! the appearance changes.
//!
//! Glyphs are rasterized on first use per (face, weight, pixel size) and kept in a
//! bounded cache. Pens snap to whole pixels: no subpixel positioning, so text
//! is crisp and deterministic. No kerning (EN/ES UI text does not need it).

use std::collections::BTreeMap;

use crate::canvas::Canvas;
use crate::color::Color;
use crate::raster::Rasterizer;
use crate::ttf::{Font, FontError};

/// Noto Sans Medium, Latin-1 subset (OFL-1.1, see `assets/fonts/OFL.txt`).
pub const MEDIUM_TTF: &[u8] = include_bytes!("../assets/fonts/NotoSans-Medium-Latin1.ttf");
/// Noto Sans Bold, Latin-1 subset (OFL-1.1).
pub const BOLD_TTF: &[u8] = include_bytes!("../assets/fonts/NotoSans-Bold-Latin1.ttf");

/// Families embedded for the appearances (plan `BUBBLE_MENU_ROCIO_PLAN.md`,
/// §4). Static Medium (500) and Bold (700) instances, Latin-1 subsets, all
/// OFL-1.1 (`assets/fonts/OFL-*.txt`). Only the active set is parsed.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Family {
    #[default]
    NotoSans,
    Sora,
    Nunito,
    OpenSans,
    Fredoka,
    Lexend,
    Baloo2,
}

impl Family {
    pub const ALL: [Self; 7] = [
        Self::NotoSans,
        Self::Sora,
        Self::Nunito,
        Self::OpenSans,
        Self::Fredoka,
        Self::Lexend,
        Self::Baloo2,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::NotoSans => "Noto Sans",
            Self::Sora => "Sora",
            Self::Nunito => "Nunito",
            Self::OpenSans => "Open Sans",
            Self::Fredoka => "Fredoka",
            Self::Lexend => "Lexend",
            Self::Baloo2 => "Baloo 2",
        }
    }

    /// Embedded TrueType bytes of one weight.
    pub const fn ttf(self, weight: Weight) -> &'static [u8] {
        macro_rules! font {
            ($file:literal) => {
                include_bytes!(concat!("../assets/fonts/", $file))
            };
        }
        match (self, weight) {
            (Self::NotoSans, Weight::Medium) => MEDIUM_TTF,
            (Self::NotoSans, Weight::Bold) => BOLD_TTF,
            (Self::Sora, Weight::Medium) => font!("Sora-Medium-Latin1.ttf"),
            (Self::Sora, Weight::Bold) => font!("Sora-Bold-Latin1.ttf"),
            (Self::Nunito, Weight::Medium) => font!("Nunito-Medium-Latin1.ttf"),
            (Self::Nunito, Weight::Bold) => font!("Nunito-Bold-Latin1.ttf"),
            (Self::OpenSans, Weight::Medium) => font!("OpenSans-Medium-Latin1.ttf"),
            (Self::OpenSans, Weight::Bold) => font!("OpenSans-Bold-Latin1.ttf"),
            (Self::Fredoka, Weight::Medium) => font!("Fredoka-Medium-Latin1.ttf"),
            (Self::Fredoka, Weight::Bold) => font!("Fredoka-Bold-Latin1.ttf"),
            (Self::Lexend, Weight::Medium) => font!("Lexend-Medium-Latin1.ttf"),
            (Self::Lexend, Weight::Bold) => font!("Lexend-Bold-Latin1.ttf"),
            (Self::Baloo2, Weight::Medium) => font!("Baloo2-Medium-Latin1.ttf"),
            (Self::Baloo2, Weight::Bold) => font!("Baloo2-Bold-Latin1.ttf"),
        }
    }
}

/// Font category of an appearance: which family draws titles and which
/// draws the rest (plan §4).
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum FontCategory {
    /// Only Noto Sans: the toolkit default, used by [`Fonts::embedded`].
    #[default]
    Plain,
    /// Técnica geométrica: Sora / Noto Sans (Nácar).
    GeometricTech,
    /// Humanista brillante: Nunito / Open Sans (Frutiger aéreo).
    BrightHumanist,
    /// Redonda suave: Fredoka / Lexend (Cream & bubbles).
    SoftRounded,
    /// Chicle: Baloo 2 / Nunito (Pink bubblegum).
    Bubblegum,
}

impl FontCategory {
    pub const ALL: [Self; 5] = [
        Self::Plain,
        Self::GeometricTech,
        Self::BrightHumanist,
        Self::SoftRounded,
        Self::Bubblegum,
    ];

    pub const fn set(self) -> FontSet {
        let (display, text) = match self {
            Self::Plain => (Family::NotoSans, Family::NotoSans),
            Self::GeometricTech => (Family::Sora, Family::NotoSans),
            Self::BrightHumanist => (Family::Nunito, Family::OpenSans),
            Self::SoftRounded => (Family::Fredoka, Family::Lexend),
            Self::Bubblegum => (Family::Baloo2, Family::Nunito),
        };
        FontSet { display, text }
    }

    /// Category name for a future «Font» setting.
    pub const fn name(self, language: crate::i18n::Language) -> &'static str {
        use crate::i18n::Language;
        match (self, language) {
            (Self::Plain, _) => "Noto Sans",
            (Self::GeometricTech, Language::English) => "Geometric tech",
            (Self::GeometricTech, Language::Spanish) => "Técnica geométrica",
            (Self::BrightHumanist, Language::English) => "Bright humanist",
            (Self::BrightHumanist, Language::Spanish) => "Humanista brillante",
            (Self::SoftRounded, Language::English) => "Soft rounded",
            (Self::SoftRounded, Language::Spanish) => "Redonda suave",
            (Self::Bubblegum, Language::English) => "Bubblegum",
            (Self::Bubblegum, Language::Spanish) => "Chicle",
        }
    }
}

/// Families of one [`Fonts`].
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct FontSet {
    /// Titles ([`Typeface::Display`]).
    pub display: Family,
    /// Everything else ([`Typeface::Text`]).
    pub text: Family,
}

/// Which family of the set a run of text uses.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Typeface {
    #[default]
    Text,
    Display,
}

/// Cap height / em of Noto Sans (714 / 1000): every face is scaled to it.
const REFERENCE_CAP_RATIO: f32 = 714.0 / 1000.0;

/// One parsed face plus its size factor.
#[derive(Clone, Debug)]
struct Face {
    font: Font<'static>,
    /// Multiplies the requested size so the cap height matches Noto Sans.
    scale: f32,
}

impl Face {
    fn parse(family: Family, weight: Weight) -> Result<Self, FontError> {
        let font = Font::parse(family.ttf(weight))?;
        let metrics = font.metrics();
        let ratio = f32::from(metrics.cap_height) / f32::from(metrics.units_per_em);
        let scale = if ratio > 0.0 {
            REFERENCE_CAP_RATIO / ratio
        } else {
            1.0
        };
        Ok(Self { font, scale })
    }
}

/// Distinct (weight, size) pairs × glyphs kept before the cache is reset.
const MAX_CACHED_GLYPHS: usize = 2_048;
/// Masks larger than this per side are not rasterized (bounded memory).
const MAX_GLYPH_PIXELS: usize = 512;

#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Weight {
    #[default]
    Medium,
    Bold,
}

/// How a run of text is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextStyle {
    /// Em size in pixels.
    pub size: f32,
    pub weight: Weight,
    pub color: Color,
    pub typeface: Typeface,
    /// Extra space after every glyph but the last, in em (0 = none).
    pub tracking: f32,
    /// Digits 0–9 all take the advance of the widest one, so changing
    /// figures do not shift (`3.0 s` and `8.8 s` have the same width).
    pub tabular: bool,
    /// Letters are drawn as capitals (when the face has the capital).
    pub caps: bool,
}

impl TextStyle {
    /// A style in the text family.
    pub const fn new(size: f32, weight: Weight, color: Color) -> Self {
        Self {
            size,
            weight,
            color,
            typeface: Typeface::Text,
            tracking: 0.0,
            tabular: false,
            caps: false,
        }
    }

    /// The same style in the display family (titles).
    pub const fn display(self) -> Self {
        Self {
            typeface: Typeface::Display,
            ..self
        }
    }

    /// The same style with `em` of extra space between glyphs.
    pub const fn tracked(self, em: f32) -> Self {
        Self {
            tracking: em,
            ..self
        }
    }

    /// The same style with fixed-width digits.
    pub const fn tabular(self) -> Self {
        Self {
            tabular: true,
            ..self
        }
    }

    /// The same style drawn in capitals.
    pub const fn caps(self) -> Self {
        Self { caps: true, ..self }
    }

    /// Tracking in pixels.
    fn tracking_px(self) -> f32 {
        self.tracking * self.size
    }
}

/// Horizontal alignment within a box.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Align {
    #[default]
    Start,
    Center,
    End,
}

/// Rasterized glyph: coverage mask plus placement relative to the pen.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GlyphMask {
    pub width: u32,
    pub height: u32,
    /// Mask left edge relative to the pen x.
    pub left: i32,
    /// Mask top edge relative to the baseline (negative = above).
    pub top: i32,
    pub coverage: Vec<u8>,
}

#[derive(Clone, Debug)]
struct CachedGlyph {
    mask: GlyphMask,
    advance: f32,
}

/// The faces of one [`FontSet`] and the glyph cache.
#[derive(Clone, Debug)]
pub struct Fonts {
    set: FontSet,
    /// Text Medium, Text Bold, Display Medium, Display Bold.
    faces: [Face; 4],
    cache: BTreeMap<(Typeface, Weight, u32, char), CachedGlyph>,
    /// Advance of the widest digit per (typeface, weight, size bucket).
    digit_cells: BTreeMap<(Typeface, Weight, u32), f32>,
}

/// Where one character of a styled run lands.
#[derive(Clone, Copy, Debug)]
struct Step {
    /// Character actually drawn (the capital under [`TextStyle::caps`]).
    ch: char,
    /// Shift of the glyph inside its advance (centers tabular digits).
    offset: f32,
    /// Pen advance, tracking included.
    advance: f32,
}

impl Fonts {
    /// Noto Sans for everything ([`FontCategory::Plain`]).
    pub fn embedded() -> Result<Self, FontError> {
        Self::with_set(FontSet::default())
    }

    /// Parses the four faces of `set`.
    pub fn with_set(set: FontSet) -> Result<Self, FontError> {
        Ok(Self {
            set,
            faces: [
                Face::parse(set.text, Weight::Medium)?,
                Face::parse(set.text, Weight::Bold)?,
                Face::parse(set.display, Weight::Medium)?,
                Face::parse(set.display, Weight::Bold)?,
            ],
            cache: BTreeMap::new(),
            digit_cells: BTreeMap::new(),
        })
    }

    pub fn set(&self) -> FontSet {
        self.set
    }

    fn face_entry(&self, typeface: Typeface, weight: Weight) -> &Face {
        let index = match (typeface, weight) {
            (Typeface::Text, Weight::Medium) => 0,
            (Typeface::Text, Weight::Bold) => 1,
            (Typeface::Display, Weight::Medium) => 2,
            (Typeface::Display, Weight::Bold) => 3,
        };
        &self.faces[index]
    }

    /// Text-family face of `weight`.
    pub fn face(&self, weight: Weight) -> &Font<'static> {
        self.face_of(Typeface::Text, weight)
    }

    pub fn face_of(&self, typeface: Typeface, weight: Weight) -> &Font<'static> {
        &self.face_entry(typeface, weight).font
    }

    /// True when every character of `text` has a glyph in the text family.
    pub fn covers(&self, weight: Weight, text: &str) -> bool {
        self.covers_in(Typeface::Text, weight, text)
    }

    /// True when every character of `text` has a glyph in that face.
    pub fn covers_in(&self, typeface: Typeface, weight: Weight, text: &str) -> bool {
        let font = self.face_of(typeface, weight);
        text.chars().all(|ch| font.glyph_index(ch).is_some())
    }

    /// Pixel ascent (positive), descent (negative) and cap height.
    pub fn line_metrics(&self, style: TextStyle) -> LineMetrics {
        let face = self.face_entry(style.typeface, style.weight);
        let metrics = face.font.metrics();
        let scale = style.size * face.scale / f32::from(metrics.units_per_em);
        LineMetrics {
            ascent: f32::from(metrics.ascender) * scale,
            descent: f32::from(metrics.descender) * scale,
            line_gap: f32::from(metrics.line_gap) * scale,
            cap_height: f32::from(metrics.cap_height) * scale,
        }
    }

    /// Number of cached glyph masks.
    pub fn cached_glyphs(&self) -> usize {
        self.cache.len()
    }

    fn glyph(&mut self, style: TextStyle, ch: char) -> &CachedGlyph {
        let size_key = size_key(style);
        let key = (style.typeface, style.weight, size_key, ch);
        if !self.cache.contains_key(&key) {
            if self.cache.len() >= MAX_CACHED_GLYPHS {
                self.cache.clear();
                self.digit_cells.clear();
            }
            let face = self.face_entry(style.typeface, style.weight);
            let glyph = rasterize(&face.font, size_key as f32 / 4.0 * face.scale, ch);
            self.cache.insert(key, glyph);
        }
        &self.cache[&key]
    }

    /// Advance of the widest digit, shared by every digit of a tabular run.
    fn digit_cell(&mut self, style: TextStyle) -> f32 {
        let key = (style.typeface, style.weight, size_key(style));
        if let Some(cell) = self.digit_cells.get(&key) {
            return *cell;
        }
        let cell = ('0'..='9')
            .map(|digit| self.glyph(style, digit).advance)
            .fold(0.0_f32, f32::max);
        self.digit_cells.insert(key, cell);
        cell
    }

    /// Character, offset and advance of `ch` under `style`.
    fn step(&mut self, style: TextStyle, ch: char) -> Step {
        let ch = if style.caps {
            self.capital(style, ch)
        } else {
            ch
        };
        let own = self.glyph(style, ch).advance;
        let (offset, advance) = if style.tabular && ch.is_ascii_digit() {
            let cell = self.digit_cell(style);
            ((cell - own) * 0.5, cell)
        } else {
            (0.0, own)
        };
        Step {
            ch,
            offset,
            advance: advance + style.tracking_px(),
        }
    }

    /// The single-character capital of `ch` when the face has it, else `ch`
    /// (`ß` stays `ß`, `ÿ` stays `ÿ`: Latin-1 has no `Ÿ`).
    fn capital(&self, style: TextStyle, ch: char) -> char {
        let mut upper = ch.to_uppercase();
        match (upper.next(), upper.next()) {
            (Some(capital), None)
                if self
                    .face_of(style.typeface, style.weight)
                    .glyph_index(capital)
                    .is_some() =>
            {
                capital
            }
            _ => ch,
        }
    }

    /// Sum of the advances of `text`, without the tracking after the last glyph.
    fn run_width(&mut self, style: TextStyle, text: &str) -> f32 {
        let mut pen = 0.0_f32;
        let mut any = false;
        for ch in text.chars() {
            pen += self.step(style, ch).advance;
            any = true;
        }
        if any {
            pen -= style.tracking_px();
        }
        pen
    }

    /// Advance width of `text` in pixels, rounded to a whole pixel.
    pub fn measure(&mut self, style: TextStyle, text: &str) -> f32 {
        self.run_width(style, text).round()
    }

    /// Draws `text` with its baseline at `y`, starting at pen `x`.
    /// Returns the pen position after the last glyph (before its tracking).
    pub fn draw(
        &mut self,
        canvas: &mut Canvas,
        style: TextStyle,
        x: f32,
        y: f32,
        text: &str,
    ) -> f32 {
        let baseline = y.round() as i32;
        let mut pen = x;
        let mut any = false;
        for ch in text.chars() {
            let step = self.step(style, ch);
            let mask = &self.glyph(style, step.ch).mask;
            if !mask.coverage.is_empty() {
                canvas.blend_mask(
                    (pen + step.offset).round() as i32 + mask.left,
                    baseline + mask.top,
                    mask.width,
                    mask.height,
                    &mask.coverage,
                    style.color,
                );
            }
            pen += step.advance;
            any = true;
        }
        if any {
            pen -= style.tracking_px();
        }
        pen
    }

    /// `text` shortened with `…` to fit `max_width` (unchanged if it fits).
    pub fn ellipsize(&mut self, style: TextStyle, text: &str, max_width: f32) -> String {
        if text.is_empty() || !max_width.is_finite() || max_width <= 0.0 {
            return String::new();
        }
        if self.measure(style, text) <= max_width {
            return text.to_owned();
        }
        // `advance` from `step` already includes trailing tracking after each
        // character, so adding `run_width("…")` (without extra tracking) gives
        // the exact unrounded advance of `prefix + "…"`.
        let ellipsis = self.run_width(style, "…");
        let mut width = 0.0;
        let mut result = String::new();
        for ch in text.chars() {
            let advance = self.step(style, ch).advance;
            if (width + advance + ellipsis).round() > max_width {
                break;
            }
            width += advance;
            result.push(ch);
        }
        let trimmed = result.trim_end().len();
        result.truncate(trimmed);
        result.push('…');
        result
    }

    /// Greedy word wrap of `text` into lines no wider than `max_width`.
    /// Explicit `\n` starts a new line; a single word wider than the line
    /// is kept whole (drawing ellipsizes it).
    pub fn wrap(&mut self, style: TextStyle, text: &str, max_width: f32) -> Vec<String> {
        let space = self.step(style, ' ').advance + style.tracking_px();
        let mut lines = Vec::new();
        for paragraph in text.split('\n') {
            let mut line = String::new();
            let mut line_pen = 0.0_f32;
            for word in paragraph.split_whitespace() {
                let word_pen = self.run_width(style, word);
                if line.is_empty() {
                    line.push_str(word);
                    line_pen = word_pen;
                } else if (line_pen + space + word_pen).round() <= max_width {
                    line.push(' ');
                    line.push_str(word);
                    line_pen += space + word_pen;
                } else {
                    lines.push(std::mem::replace(&mut line, word.to_owned()));
                    line_pen = word_pen;
                }
            }
            lines.push(line);
        }
        lines
    }

    /// Number of lines [`Self::wrap`] would produce, without allocating.
    pub(crate) fn wrapped_line_count(&mut self, style: TextStyle, text: &str, max_width: f32) -> usize {
        let space = self.step(style, ' ').advance + style.tracking_px();
        let mut count = 0usize;
        for paragraph in text.split('\n') {
            let mut has_word = false;
            let mut line_pen = 0.0_f32;
            for word in paragraph.split_whitespace() {
                let word_pen = self.run_width(style, word);
                if !has_word {
                    has_word = true;
                    line_pen = word_pen;
                } else if (line_pen + space + word_pen).round() <= max_width {
                    line_pen += space + word_pen;
                } else {
                    count += 1;
                    line_pen = word_pen;
                }
            }
            count += 1;
        }
        count
    }

    /// Draws `text` in `rect`, vertically centered on the cap height and
    /// aligned horizontally; ellipsized when too wide.
    pub fn draw_in(
        &mut self,
        canvas: &mut Canvas,
        style: TextStyle,
        rect: crate::geom::Rect,
        align: Align,
        text: &str,
    ) {
        if rect.is_empty() || text.is_empty() {
            return;
        }
        let measured = self.measure(style, text);
        let owned;
        let (shown, width) = if measured <= rect.w {
            (text, measured)
        } else {
            owned = self.ellipsize(style, text, rect.w);
            let width = self.measure(style, &owned);
            (owned.as_str(), width)
        };
        let x = match align {
            Align::Start => rect.x,
            Align::Center => rect.x + (rect.w - width) * 0.5,
            Align::End => rect.right() - width,
        };
        let baseline = rect.y + (rect.h + self.line_metrics(style).cap_height) * 0.5;
        self.draw(canvas, style, x.round(), baseline, shown);
    }
}

/// Quarter-pixel size buckets keep the cache key exact and the cache small.
fn size_key(style: TextStyle) -> u32 {
    (style.size * 4.0).round().max(1.0) as u32
}

/// Vertical metrics in pixels for one style.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LineMetrics {
    pub ascent: f32,
    pub descent: f32,
    pub line_gap: f32,
    pub cap_height: f32,
}

fn rasterize(font: &Font<'static>, size: f32, ch: char) -> CachedGlyph {
    // Missing characters render as .notdef (glyph 0), a visible box.
    let glyph = font.glyph_index(ch).unwrap_or(0);
    let scale = size / f32::from(font.metrics().units_per_em);
    let advance = f32::from(font.advance_width(glyph).unwrap_or(0)) * scale;
    let Ok(outline) = font.outline(glyph) else {
        return CachedGlyph {
            mask: GlyphMask::default(),
            advance,
        };
    };
    if outline.segments.is_empty() {
        return CachedGlyph {
            mask: GlyphMask::default(),
            advance,
        };
    }
    if !scale.is_finite() || scale <= 0.0 {
        return CachedGlyph {
            mask: GlyphMask::default(),
            advance: 0.0,
        };
    }
    let [x_min, y_min, x_max, y_max] = outline.bounds;
    // One pixel of padding on each side keeps every point inside the mask.
    let left64 = (f64::from(x_min) * f64::from(scale)).floor() as i64 - 1;
    let top64 = (f64::from(-y_max) * f64::from(scale)).floor() as i64 - 1;
    let right64 = (f64::from(x_max) * f64::from(scale)).ceil() as i64 + 1;
    let bottom64 = (f64::from(-y_min) * f64::from(scale)).ceil() as i64 + 1;
    let width64 = (right64 - left64).max(1);
    let height64 = (bottom64 - top64).max(1);
    if width64 > MAX_GLYPH_PIXELS as i64 || height64 > MAX_GLYPH_PIXELS as i64 {
        return CachedGlyph {
            mask: GlyphMask::default(),
            advance,
        };
    }
    let (Ok(left), Ok(top)) = (i32::try_from(left64), i32::try_from(top64)) else {
        return CachedGlyph {
            mask: GlyphMask::default(),
            advance,
        };
    };
    let (width, height) = (width64 as usize, height64 as usize);
    let to_mask = |p: [f32; 2]| [p[0] * scale - left as f32, -p[1] * scale - top as f32];
    let mut rasterizer = Rasterizer::new(width, height);
    for segment in &outline.segments {
        match *segment {
            crate::ttf::Segment::Line(a, b) => rasterizer.line(to_mask(a), to_mask(b)),
            crate::ttf::Segment::Quad(a, c, b) => {
                rasterizer.quad(to_mask(a), to_mask(c), to_mask(b));
            }
        }
    }
    CachedGlyph {
        mask: GlyphMask {
            width: width as u32,
            height: height as u32,
            left,
            top,
            coverage: rasterizer.coverage(),
        },
        advance,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style(size: f32) -> TextStyle {
        TextStyle::new(size, Weight::Medium, Color::WHITE)
    }

    #[test]
    fn measure_scales_with_size_and_cache_is_reused() {
        let mut fonts = Fonts::embedded().unwrap();
        let small = fonts.measure(style(20.0), "SnailXR");
        let large = fonts.measure(style(40.0), "SnailXR");
        assert!(small > 50.0 && small < 110.0, "{small}");
        assert!((large - 2.0 * small).abs() <= 4.0, "{small} {large}");
        let cached = fonts.cached_glyphs();
        fonts.measure(style(20.0), "SnailXR");
        assert_eq!(fonts.cached_glyphs(), cached);
    }

    #[test]
    fn drawing_puts_ink_between_cap_height_and_baseline() {
        let mut fonts = Fonts::embedded().unwrap();
        let mut canvas = Canvas::new(120, 40);
        let end = fonts.draw(&mut canvas, style(24.0), 4.0, 30.0, "Hola");
        assert!(end > 40.0);
        let ink = |y0: u32, y1: u32| -> u32 {
            (y0..y1)
                .flat_map(|y| (0..120).map(move |x| (x, y)))
                .map(|(x, y)| u32::from(canvas.pixel(x, y)[3]))
                .sum()
        };
        let cap = fonts.line_metrics(style(24.0)).cap_height;
        assert!(ink((30.0 - cap) as u32 + 1, 30) > 255 * 40);
        assert_eq!(ink(31, 40), 0, "no descenders in 'Hola'");
        assert_eq!(ink(0, (30.0 - cap - 2.0) as u32), 0);
    }

    #[test]
    fn accents_and_inverted_marks_render() {
        let mut fonts = Fonts::embedded().unwrap();
        assert!(fonts.covers(Weight::Medium, "¿Señal? ¡Sí! Configuración…"));
        assert!(fonts.covers(Weight::Bold, "Ñandú"));
        assert!(!fonts.covers(Weight::Medium, "✓"));
        let mut canvas = Canvas::new(60, 40);
        fonts.draw(&mut canvas, style(24.0), 4.0, 30.0, "é");
        let above_x_height: u32 = (0..12)
            .flat_map(|y| (0..60).map(move |x| (x, y)))
            .map(|(x, y)| u32::from(canvas.pixel(x, y)[3]))
            .sum();
        assert!(above_x_height > 0, "acute accent drawn above the e");
    }

    #[test]
    fn wrap_breaks_at_words_and_keeps_explicit_newlines() {
        let mut fonts = Fonts::embedded().unwrap();
        let text =
            "The PC does not answer. Check its IP and that both devices are on the same network.";
        let lines = fonts.wrap(style(20.0), text, 300.0);
        assert!(lines.len() >= 3, "{lines:?}");
        for line in &lines {
            assert!(fonts.measure(style(20.0), line) <= 300.0, "{line}");
            assert_eq!(line, line.trim());
        }
        assert_eq!(lines.join(" "), text);
        assert_eq!(fonts.wrap(style(20.0), "a\nb", 300.0), ["a", "b"]);
        assert_eq!(fonts.wrap(style(20.0), "", 300.0), [""]);
        let long = fonts.wrap(style(20.0), "Supercalifragilistic", 20.0);
        assert_eq!(long, ["Supercalifragilistic"]);
    }

    #[test]
    fn every_family_parses_covers_the_ui_and_matches_noto_cap_height() {
        use crate::i18n::{Language, TextId};
        let reference = Fonts::embedded().unwrap();
        let reference_cap = reference.line_metrics(style(24.0)).cap_height;
        for family in Family::ALL {
            let set = FontSet {
                display: family,
                text: family,
            };
            let fonts = Fonts::with_set(set).unwrap();
            for typeface in [Typeface::Text, Typeface::Display] {
                for weight in [Weight::Medium, Weight::Bold] {
                    for id in TextId::ALL {
                        for language in Language::ALL {
                            let text = id.text(language);
                            assert!(
                                fonts.covers_in(typeface, weight, text),
                                "{} {weight:?} {id:?} {language:?}: {text}",
                                family.name()
                            );
                        }
                    }
                    let cap = fonts
                        .line_metrics(TextStyle {
                            weight,
                            typeface,
                            ..style(24.0)
                        })
                        .cap_height;
                    assert!(
                        (cap - reference_cap).abs() < 0.05,
                        "{} cap {cap} vs {reference_cap}",
                        family.name()
                    );
                }
            }
        }
    }

    #[test]
    fn categories_pick_the_planned_pairs_and_titles_use_display() {
        assert_eq!(FontCategory::Plain.set(), FontSet::default());
        assert_eq!(
            FontCategory::Bubblegum.set(),
            FontSet {
                display: Family::Baloo2,
                text: Family::Nunito
            }
        );
        let mut fonts = Fonts::with_set(FontCategory::SoftRounded.set()).unwrap();
        let text = fonts.measure(style(30.0), "SnailXR");
        let title = fonts.measure(style(30.0).display(), "SnailXR");
        assert_ne!(text, title, "Lexend and Fredoka differ");
        // Noto everywhere: the display face draws exactly like the text face.
        let mut plain = Fonts::embedded().unwrap();
        let mut a = Canvas::new(200, 50);
        let mut b = Canvas::new(200, 50);
        plain.draw(&mut a, style(30.0), 2.0, 40.0, "Hola");
        plain.draw(&mut b, style(30.0).display(), 2.0, 40.0, "Hola");
        assert_eq!(a.pixels(), b.pixels());
        assert_eq!(
            FontCategory::GeometricTech.name(crate::i18n::Language::Spanish),
            "Técnica geométrica"
        );
    }

    #[test]
    fn tabular_digits_share_one_width_in_every_face() {
        for family in Family::ALL {
            let mut fonts = Fonts::with_set(FontSet {
                display: family,
                text: family,
            })
            .unwrap();
            for weight in [Weight::Medium, Weight::Bold] {
                for size in [18.0, 30.0, 64.0] {
                    let plain = TextStyle::new(size, weight, Color::WHITE);
                    let tabular = plain.tabular();
                    let widths: Vec<f32> = ["111.1", "888.8", "404.0", "737.7"]
                        .iter()
                        .map(|text| fonts.measure(tabular, text))
                        .collect();
                    assert!(
                        widths.iter().all(|w| *w == widths[0]),
                        "{} {weight:?} {size}: {widths:?}",
                        family.name()
                    );
                    // Letters keep their own width; only digits change.
                    assert_eq!(fonts.measure(plain, "ms"), fonts.measure(tabular, "ms"));
                    assert!(fonts.measure(tabular, "1") >= fonts.measure(plain, "1"));
                }
            }
        }
    }

    #[test]
    fn tabular_digits_are_centered_in_their_cell() {
        let ink_left = |canvas: &Canvas| {
            (0..canvas.width())
                .find(|x| (0..canvas.height()).any(|y| canvas.pixel(*x, y)[3] > 0))
                .unwrap() as f32
        };
        let mut shifted = 0;
        for family in Family::ALL {
            let mut fonts = Fonts::with_set(FontSet {
                display: family,
                text: family,
            })
            .unwrap();
            let plain = style(40.0);
            let own = fonts.measure(plain, "1");
            let cell = fonts.measure(plain.tabular(), "1");
            let mut a = Canvas::new(120, 50);
            let mut b = Canvas::new(120, 50);
            fonts.draw(&mut a, plain, 10.0, 44.0, "1");
            fonts.draw(&mut b, plain.tabular(), 10.0, 44.0, "1");
            let shift = ink_left(&b) - ink_left(&a);
            let expected = (cell - own) * 0.5;
            assert!(
                (shift - expected).abs() <= 1.0,
                "{}: {shift} vs {expected}",
                family.name()
            );
            if cell > own {
                shifted += 1;
            }
        }
        assert!(shifted > 0, "some family has proportional digits");
    }

    #[test]
    fn tracking_adds_space_between_glyphs_only() {
        let mut fonts = Fonts::embedded().unwrap();
        let plain = style(20.0);
        let tracked = plain.tracked(0.1);
        assert_eq!(fonts.measure(tracked, ""), 0.0);
        assert_eq!(fonts.measure(tracked, "A"), fonts.measure(plain, "A"));
        let gap = fonts.measure(tracked, "AUDIO") - fonts.measure(plain, "AUDIO");
        assert!((gap - 4.0 * 2.0).abs() <= 1.0, "{gap}");
        let mut canvas = Canvas::new(200, 40);
        let end = fonts.draw(&mut canvas, tracked, 0.0, 30.0, "AUDIO");
        assert!(
            (end - fonts.measure(tracked, "AUDIO")).abs() <= 1.0,
            "{end}"
        );
        // Wrapping and ellipsizing measure with the tracking too.
        let text = "RED LOCAL DEL PC Y DEL VISOR";
        for line in fonts.wrap(tracked, text, 150.0) {
            assert!(fonts.measure(tracked, &line) <= 150.0, "{line}");
        }
        let short = fonts.ellipsize(tracked, text, 150.0);
        assert!(fonts.measure(tracked, &short) <= 150.0, "{short}");
    }

    #[test]
    fn caps_draw_capitals_and_keep_letters_without_one() {
        let mut fonts = Fonts::embedded().unwrap();
        let caps = style(24.0).caps();
        assert_eq!(
            fonts.measure(caps, "Señal"),
            fonts.measure(style(24.0), "SEÑAL")
        );
        let mut a = Canvas::new(200, 40);
        let mut b = Canvas::new(200, 40);
        fonts.draw(&mut a, caps, 2.0, 30.0, "Ajustes");
        fonts.draw(&mut b, style(24.0), 2.0, 30.0, "AJUSTES");
        assert_eq!(a.pixels(), b.pixels());
        // No single Latin-1 capital: drawn as is instead of a .notdef box.
        assert_eq!(fonts.measure(caps, "ß"), fonts.measure(style(24.0), "ß"));
        assert_eq!(fonts.measure(caps, "ÿ"), fonts.measure(style(24.0), "ÿ"));
    }

    #[test]
    fn every_family_covers_figures_and_capitals_of_the_ui() {
        use crate::i18n::{Language, TextId};
        let figures = "0123456789 .,:%×/-+ ms Mbps Hz px";
        for family in Family::ALL {
            let fonts = Fonts::with_set(FontSet {
                display: family,
                text: family,
            })
            .unwrap();
            for typeface in [Typeface::Text, Typeface::Display] {
                for weight in [Weight::Medium, Weight::Bold] {
                    assert!(
                        fonts.covers_in(typeface, weight, figures),
                        "{}",
                        family.name()
                    );
                    for id in TextId::ALL {
                        for language in Language::ALL {
                            let upper = id.text(language).to_uppercase();
                            assert!(
                                fonts.covers_in(typeface, weight, &upper),
                                "{} {weight:?} {id:?} {language:?}: {upper}",
                                family.name()
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn ellipsize_fits_width() {
        let mut fonts = Fonts::embedded().unwrap();
        let text = "Very long server name that will not fit";
        let short = fonts.ellipsize(style(20.0), text, 120.0);
        assert!(short.ends_with('…'));
        assert!(fonts.measure(style(20.0), &short) <= 120.0);
        assert_eq!(fonts.ellipsize(style(20.0), "PC", 120.0), "PC");
    }
}
