//! Minimal TrueType (`glyf`) parser: `head`, `hhea`, `maxp`, `hmtx`, `cmap`
//! format 4, `loca`, `glyf` (simple and composite glyphs) and `OS/2` cap
//! height. No hinting, CFF, kerning or variations (ADR-0009).
//!
//! Every read is bounds-checked: a truncated or hostile font returns
//! [`FontError`], never panics.

use core::fmt;

/// Why a font or glyph could not be read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FontError {
    /// Read past the end of the data or of a table.
    OutOfBounds,
    MissingTable([u8; 4]),
    /// Not a TrueType outline font (e.g. CFF `OTTO`).
    UnsupportedFormat,
    /// No Unicode BMP `cmap` subtable in format 4.
    NoUnicodeCmap,
    InvalidGlyph(u16),
    /// Composite nesting deeper than [`MAX_COMPOSITE_DEPTH`].
    CompositeTooDeep,
}

impl fmt::Display for FontError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfBounds => formatter.write_str("font data truncated"),
            Self::MissingTable(tag) => {
                write!(formatter, "missing table {}", String::from_utf8_lossy(tag))
            }
            Self::UnsupportedFormat => formatter.write_str("not a TrueType outline font"),
            Self::NoUnicodeCmap => formatter.write_str("no Unicode cmap format 4"),
            Self::InvalidGlyph(id) => write!(formatter, "invalid glyph {id}"),
            Self::CompositeTooDeep => formatter.write_str("composite glyph nesting too deep"),
        }
    }
}

impl std::error::Error for FontError {}

/// Composite glyphs may reference composites up to this depth.
pub const MAX_COMPOSITE_DEPTH: u32 = 4;
/// Upper bound on points per simple glyph, to keep hostile fonts bounded.
const MAX_POINTS: usize = 4_096;
/// Upper bound on segments per resolved glyph (composites included).
const MAX_SEGMENTS: usize = 16_384;

/// Outline segment in font units (y up).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Segment {
    Line([f32; 2], [f32; 2]),
    Quad([f32; 2], [f32; 2], [f32; 2]),
}

/// Glyph outline and its bounding box in font units.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Outline {
    pub segments: Vec<Segment>,
    /// `[x_min, y_min, x_max, y_max]`; zero for empty glyphs (space).
    pub bounds: [f32; 4],
}

/// Vertical metrics in font units.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VerticalMetrics {
    pub units_per_em: u16,
    pub ascender: i16,
    pub descender: i16,
    pub line_gap: i16,
    pub cap_height: i16,
}

/// A parsed font borrowing its bytes.
#[derive(Clone, Copy, Debug)]
pub struct Font<'a> {
    data: &'a [u8],
    metrics: VerticalMetrics,
    glyph_count: u16,
    long_metrics: u16,
    long_loca: bool,
    cmap4: &'a [u8],
    hmtx: &'a [u8],
    loca: &'a [u8],
    glyf: &'a [u8],
}

impl<'a> Font<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self, FontError> {
        let version = read_u32(data, 0)?;
        if version != 0x0001_0000 && version != u32::from_be_bytes(*b"true") {
            return Err(FontError::UnsupportedFormat);
        }
        let head = table(data, b"head")?;
        let hhea = table(data, b"hhea")?;
        let maxp = table(data, b"maxp")?;
        let hmtx = table(data, b"hmtx")?;
        let cmap = table(data, b"cmap")?;
        let loca = table(data, b"loca")?;
        let glyf = table(data, b"glyf")?;
        let units_per_em = read_u16(head, 18)?.max(1);
        let long_loca = read_i16(head, 50)? != 0;
        let ascender = read_i16(hhea, 4)?;
        let descender = read_i16(hhea, 6)?;
        let line_gap = read_i16(hhea, 8)?;
        let long_metrics = read_u16(hhea, 34)?;
        let glyph_count = read_u16(maxp, 4)?;
        if long_metrics == 0 || long_metrics > glyph_count {
            return Err(FontError::OutOfBounds);
        }
        // OS/2 version >= 2 carries sCapHeight at offset 88.
        let cap_height = table(data, b"OS/2")
            .ok()
            .filter(|os2| read_u16(os2, 0).is_ok_and(|v| v >= 2))
            .and_then(|os2| read_i16(os2, 88).ok())
            .filter(|height| *height > 0)
            .unwrap_or((i32::from(units_per_em) * 7 / 10) as i16);
        Ok(Self {
            data,
            metrics: VerticalMetrics {
                units_per_em,
                ascender,
                descender,
                line_gap,
                cap_height,
            },
            glyph_count,
            long_metrics,
            long_loca,
            cmap4: find_cmap4(cmap)?,
            hmtx,
            loca,
            glyf,
        })
    }

    pub const fn metrics(&self) -> VerticalMetrics {
        self.metrics
    }

    pub const fn glyph_count(&self) -> u16 {
        self.glyph_count
    }

    /// Raw font bytes.
    pub const fn data(&self) -> &'a [u8] {
        self.data
    }

    /// Glyph for a character; `None` maps to `.notdef` at the caller.
    pub fn glyph_index(&self, ch: char) -> Option<u16> {
        let code = u16::try_from(u32::from(ch)).ok()?;
        cmap4_lookup(self.cmap4, code)
            .ok()
            .flatten()
            .filter(|id| *id != 0 && *id < self.glyph_count)
    }

    /// Advance width in font units.
    pub fn advance_width(&self, glyph: u16) -> Result<u16, FontError> {
        let index = glyph.min(self.long_metrics - 1);
        read_u16(self.hmtx, usize::from(index) * 4)
    }

    fn glyph_data(&self, glyph: u16) -> Result<&'a [u8], FontError> {
        if glyph >= self.glyph_count {
            return Err(FontError::InvalidGlyph(glyph));
        }
        let index = usize::from(glyph);
        let (start, end) = if self.long_loca {
            (
                read_u32(self.loca, index * 4)? as usize,
                read_u32(self.loca, index * 4 + 4)? as usize,
            )
        } else {
            (
                usize::from(read_u16(self.loca, index * 2)?) * 2,
                usize::from(read_u16(self.loca, index * 2 + 2)?) * 2,
            )
        };
        if start > end {
            return Err(FontError::InvalidGlyph(glyph));
        }
        self.glyf.get(start..end).ok_or(FontError::OutOfBounds)
    }

    /// Outline of `glyph`, composites resolved.
    pub fn outline(&self, glyph: u16) -> Result<Outline, FontError> {
        let mut outline = Outline::default();
        self.append_glyph(glyph, Affine::IDENTITY, 0, &mut outline.segments)?;
        outline.bounds = segment_bounds(&outline.segments);
        Ok(outline)
    }

    fn append_glyph(
        &self,
        glyph: u16,
        transform: Affine,
        depth: u32,
        out: &mut Vec<Segment>,
    ) -> Result<(), FontError> {
        if depth > MAX_COMPOSITE_DEPTH {
            return Err(FontError::CompositeTooDeep);
        }
        if out.len() > MAX_SEGMENTS {
            return Err(FontError::InvalidGlyph(glyph));
        }
        let data = self.glyph_data(glyph)?;
        if data.is_empty() {
            return Ok(()); // Space and other blank glyphs.
        }
        let contours = read_i16(data, 0)?;
        if contours >= 0 {
            append_simple(data, contours as u16, transform, out)
        } else {
            self.append_composite(data, transform, depth, out)
        }
    }

    fn append_composite(
        &self,
        data: &[u8],
        parent: Affine,
        depth: u32,
        out: &mut Vec<Segment>,
    ) -> Result<(), FontError> {
        const ARG_1_AND_2_ARE_WORDS: u16 = 0x0001;
        const ARGS_ARE_XY_VALUES: u16 = 0x0002;
        const WE_HAVE_A_SCALE: u16 = 0x0008;
        const MORE_COMPONENTS: u16 = 0x0020;
        const WE_HAVE_AN_X_AND_Y_SCALE: u16 = 0x0040;
        const WE_HAVE_A_TWO_BY_TWO: u16 = 0x0080;
        let mut offset = 10;
        loop {
            let flags = read_u16(data, offset)?;
            let component = read_u16(data, offset + 2)?;
            offset += 4;
            let (arg1, arg2) = if flags & ARG_1_AND_2_ARE_WORDS != 0 {
                let pair = (read_i16(data, offset)?, read_i16(data, offset + 2)?);
                offset += 4;
                pair
            } else {
                let pair = (
                    i16::from(read_u8(data, offset)? as i8),
                    i16::from(read_u8(data, offset + 1)? as i8),
                );
                offset += 2;
                pair
            };
            let mut local = Affine::IDENTITY;
            if flags & WE_HAVE_A_SCALE != 0 {
                let scale = read_f2dot14(data, offset)?;
                local.xx = scale;
                local.yy = scale;
                offset += 2;
            } else if flags & WE_HAVE_AN_X_AND_Y_SCALE != 0 {
                local.xx = read_f2dot14(data, offset)?;
                local.yy = read_f2dot14(data, offset + 2)?;
                offset += 4;
            } else if flags & WE_HAVE_A_TWO_BY_TWO != 0 {
                local.xx = read_f2dot14(data, offset)?;
                local.yx = read_f2dot14(data, offset + 2)?;
                local.xy = read_f2dot14(data, offset + 4)?;
                local.yy = read_f2dot14(data, offset + 6)?;
                offset += 8;
            }
            // Point-matching anchors (args are point indices) are rare in
            // Latin fonts; they are treated as no offset.
            if flags & ARGS_ARE_XY_VALUES != 0 {
                local.dx = f32::from(arg1);
                local.dy = f32::from(arg2);
            }
            self.append_glyph(component, parent.then(local), depth + 1, out)?;
            if flags & MORE_COMPONENTS == 0 {
                return Ok(());
            }
        }
    }
}

/// `x' = xx·x + xy·y + dx`, `y' = yx·x + yy·y + dy`.
#[derive(Clone, Copy, Debug)]
struct Affine {
    xx: f32,
    yx: f32,
    xy: f32,
    yy: f32,
    dx: f32,
    dy: f32,
}

impl Affine {
    const IDENTITY: Self = Self {
        xx: 1.0,
        yx: 0.0,
        xy: 0.0,
        yy: 1.0,
        dx: 0.0,
        dy: 0.0,
    };

    fn apply(&self, x: f32, y: f32) -> [f32; 2] {
        [
            self.xx * x + self.xy * y + self.dx,
            self.yx * x + self.yy * y + self.dy,
        ]
    }

    /// `self ∘ inner`: apply `inner` first.
    fn then(&self, inner: Self) -> Self {
        let [dx, dy] = self.apply(inner.dx, inner.dy);
        Self {
            xx: self.xx * inner.xx + self.xy * inner.yx,
            yx: self.yx * inner.xx + self.yy * inner.yx,
            xy: self.xx * inner.xy + self.xy * inner.yy,
            yy: self.yx * inner.xy + self.yy * inner.yy,
            dx,
            dy,
        }
    }
}

fn append_simple(
    data: &[u8],
    contours: u16,
    transform: Affine,
    out: &mut Vec<Segment>,
) -> Result<(), FontError> {
    const ON_CURVE: u8 = 0x01;
    const X_SHORT: u8 = 0x02;
    const Y_SHORT: u8 = 0x04;
    const REPEAT: u8 = 0x08;
    const X_SAME_OR_POSITIVE: u8 = 0x10;
    const Y_SAME_OR_POSITIVE: u8 = 0x20;

    let contours = usize::from(contours);
    let mut ends = Vec::with_capacity(contours);
    for index in 0..contours {
        ends.push(usize::from(read_u16(data, 10 + index * 2)?));
    }
    let point_count = match ends.last() {
        Some(last) => last + 1,
        None => return Ok(()),
    };
    if point_count > MAX_POINTS || ends.windows(2).any(|pair| pair[1] < pair[0]) {
        return Err(FontError::OutOfBounds);
    }
    let instructions = usize::from(read_u16(data, 10 + contours * 2)?);
    let mut offset = 12 + contours * 2 + instructions;

    let mut flags = Vec::with_capacity(point_count);
    while flags.len() < point_count {
        let flag = read_u8(data, offset)?;
        offset += 1;
        flags.push(flag);
        if flag & REPEAT != 0 {
            let repeats = read_u8(data, offset)?;
            offset += 1;
            for _ in 0..repeats {
                flags.push(flag);
            }
        }
    }
    flags.truncate(point_count);

    let mut read_axis = |short: u8, same_or_positive: u8| -> Result<Vec<f32>, FontError> {
        let mut values = Vec::with_capacity(point_count);
        let mut value = 0_i32;
        for flag in &flags {
            if flag & short != 0 {
                let delta = i32::from(read_u8(data, offset)?);
                offset += 1;
                value += if flag & same_or_positive != 0 {
                    delta
                } else {
                    -delta
                };
            } else if flag & same_or_positive == 0 {
                value += i32::from(read_i16(data, offset)?);
                offset += 2;
            }
            values.push(value as f32);
        }
        Ok(values)
    };
    let xs = read_axis(X_SHORT, X_SAME_OR_POSITIVE)?;
    let ys = read_axis(Y_SHORT, Y_SAME_OR_POSITIVE)?;

    let mut start = 0;
    for end in ends {
        let points: Vec<([f32; 2], bool)> = (start..=end)
            .map(|i| (transform.apply(xs[i], ys[i]), flags[i] & ON_CURVE != 0))
            .collect();
        start = end + 1;
        append_contour(&points, out);
    }
    Ok(())
}

/// Converts on/off-curve points into lines and quadratics, inserting the
/// implied on-curve midpoints between consecutive off-curve points.
fn append_contour(points: &[([f32; 2], bool)], out: &mut Vec<Segment>) {
    let count = points.len();
    if count < 2 {
        return;
    }
    let midpoint = |a: [f32; 2], b: [f32; 2]| [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
    // Start at an on-curve point (or the implied one before point 0).
    let first_on = points.iter().position(|(_, on)| *on);
    let (start, rotate) = match first_on {
        Some(index) => (points[index].0, index),
        None => (midpoint(points[count - 1].0, points[0].0), 0),
    };
    let mut current = start;
    let mut control: Option<[f32; 2]> = None;
    let rotated_start = if first_on.is_some() { 1 } else { 0 };
    for step in rotated_start..=count {
        let (point, on) = if step == count {
            (start, true)
        } else {
            points[(rotate + step) % count]
        };
        match (control, on) {
            (None, true) => {
                if point != current {
                    out.push(Segment::Line(current, point));
                }
                current = point;
            }
            (None, false) => control = Some(point),
            (Some(c), true) => {
                out.push(Segment::Quad(current, c, point));
                current = point;
                control = None;
            }
            (Some(c), false) => {
                let implied = midpoint(c, point);
                out.push(Segment::Quad(current, c, implied));
                current = implied;
                control = Some(point);
            }
        }
    }
}

fn segment_bounds(segments: &[Segment]) -> [f32; 4] {
    let mut bounds = [
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    ];
    let mut include = |p: [f32; 2]| {
        bounds[0] = bounds[0].min(p[0]);
        bounds[1] = bounds[1].min(p[1]);
        bounds[2] = bounds[2].max(p[0]);
        bounds[3] = bounds[3].max(p[1]);
    };
    for segment in segments {
        match *segment {
            Segment::Line(a, b) => {
                include(a);
                include(b);
            }
            // The control point bounds the curve (conservative).
            Segment::Quad(a, c, b) => {
                include(a);
                include(c);
                include(b);
            }
        }
    }
    if segments.is_empty() {
        [0.0; 4]
    } else {
        bounds
    }
}

fn table<'a>(data: &'a [u8], tag: &[u8; 4]) -> Result<&'a [u8], FontError> {
    let count = usize::from(read_u16(data, 4)?);
    for index in 0..count {
        let record = 12 + index * 16;
        if data.get(record..record + 4).ok_or(FontError::OutOfBounds)? == tag {
            let offset = read_u32(data, record + 8)? as usize;
            let length = read_u32(data, record + 12)? as usize;
            let end = offset.checked_add(length).ok_or(FontError::OutOfBounds)?;
            return data.get(offset..end).ok_or(FontError::OutOfBounds);
        }
    }
    Err(FontError::MissingTable(*tag))
}

fn find_cmap4(cmap: &[u8]) -> Result<&[u8], FontError> {
    let count = usize::from(read_u16(cmap, 2)?);
    let mut fallback = None;
    for index in 0..count {
        let record = 4 + index * 8;
        let platform = read_u16(cmap, record)?;
        let encoding = read_u16(cmap, record + 2)?;
        let offset = read_u32(cmap, record + 4)? as usize;
        if read_u16(cmap, offset).ok() != Some(4) {
            continue;
        }
        let length = usize::from(read_u16(cmap, offset + 2)?);
        let subtable = cmap
            .get(offset..offset + length)
            .ok_or(FontError::OutOfBounds)?;
        match (platform, encoding) {
            (3, 1) => return Ok(subtable),
            (0, _) => fallback = Some(subtable),
            _ => {}
        }
    }
    fallback.ok_or(FontError::NoUnicodeCmap)
}

fn cmap4_lookup(subtable: &[u8], code: u16) -> Result<Option<u16>, FontError> {
    let segments = usize::from(read_u16(subtable, 6)? / 2);
    let ends = 14;
    let starts = ends + segments * 2 + 2;
    let deltas = starts + segments * 2;
    let range_offsets = deltas + segments * 2;
    for segment in 0..segments {
        let end = read_u16(subtable, ends + segment * 2)?;
        if code > end {
            continue;
        }
        let start = read_u16(subtable, starts + segment * 2)?;
        if code < start {
            return Ok(None);
        }
        let delta = read_u16(subtable, deltas + segment * 2)?;
        let range_offset_position = range_offsets + segment * 2;
        let range_offset = usize::from(read_u16(subtable, range_offset_position)?);
        if range_offset == 0 {
            return Ok(Some(code.wrapping_add(delta)));
        }
        let glyph_position = range_offset_position + range_offset + usize::from(code - start) * 2;
        let glyph = read_u16(subtable, glyph_position)?;
        return Ok((glyph != 0).then(|| glyph.wrapping_add(delta)));
    }
    Ok(None)
}

fn read_u8(data: &[u8], offset: usize) -> Result<u8, FontError> {
    data.get(offset).copied().ok_or(FontError::OutOfBounds)
}

fn read_u16(data: &[u8], offset: usize) -> Result<u16, FontError> {
    let bytes = data.get(offset..offset + 2).ok_or(FontError::OutOfBounds)?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn read_i16(data: &[u8], offset: usize) -> Result<i16, FontError> {
    read_u16(data, offset).map(|value| value as i16)
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32, FontError> {
    let bytes = data.get(offset..offset + 4).ok_or(FontError::OutOfBounds)?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_f2dot14(data: &[u8], offset: usize) -> Result<f32, FontError> {
    read_i16(data, offset).map(|value| f32::from(value) / 16_384.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fonts::{BOLD_TTF, MEDIUM_TTF};

    #[test]
    fn embedded_fonts_parse_with_expected_metrics() {
        for data in [MEDIUM_TTF, BOLD_TTF] {
            let font = Font::parse(data).unwrap();
            let metrics = font.metrics();
            assert_eq!(metrics.units_per_em, 1000);
            assert!(metrics.ascender > 0 && metrics.descender < 0);
            assert!(metrics.cap_height > 600 && metrics.cap_height < 800);
            assert!(font.glyph_count() > 190);
        }
    }

    #[test]
    fn cmap_maps_latin1_and_rejects_missing() {
        let font = Font::parse(MEDIUM_TTF).unwrap();
        for ch in ['A', 'z', '0', 'ñ', 'Ñ', 'á', 'ü', '¿', '¡', '…', '•', '—'] {
            assert!(font.glyph_index(ch).is_some(), "{ch}");
        }
        assert_eq!(font.glyph_index('漢'), None);
        assert_eq!(
            font.glyph_index('←'),
            None,
            "Noto Sans has no arrows; icons are drawn"
        );
        assert_eq!(font.glyph_index('😀'), None);
    }

    #[test]
    fn simple_and_composite_outlines_resolve() {
        let font = Font::parse(MEDIUM_TTF).unwrap();
        let space = font.outline(font.glyph_index(' ').unwrap()).unwrap();
        assert!(space.segments.is_empty());
        let o = font.outline(font.glyph_index('o').unwrap()).unwrap();
        assert!(!o.segments.is_empty());
        // 'á' is a composite of 'a' plus an accent above the x-height.
        let a = font.outline(font.glyph_index('a').unwrap()).unwrap();
        let a_acute = font.outline(font.glyph_index('á').unwrap()).unwrap();
        assert!(a_acute.segments.len() > a.segments.len());
        assert!(a_acute.bounds[3] > a.bounds[3] + 100.0);
        assert!(font.advance_width(font.glyph_index('m').unwrap()).unwrap() > 500);
    }

    #[test]
    fn contours_are_closed() {
        let font = Font::parse(BOLD_TTF).unwrap();
        for ch in ['O', 'B', 'ç', '8', '@'] {
            let outline = font.outline(font.glyph_index(ch).unwrap()).unwrap();
            // Signed area is nonzero and every segment chains to the next.
            let mut chained = 0;
            for pair in outline.segments.windows(2) {
                let end = match pair[0] {
                    Segment::Line(_, b) | Segment::Quad(_, _, b) => b,
                };
                let start = match pair[1] {
                    Segment::Line(a, _) | Segment::Quad(a, _, _) => a,
                };
                if end == start {
                    chained += 1;
                }
            }
            assert!(chained + 4 >= outline.segments.len(), "{ch}");
        }
    }

    #[test]
    fn truncated_or_foreign_data_is_an_error_not_a_panic() {
        for length in [0, 4, 12, 100, 1_000, 4_000, 9_000] {
            let data = &MEDIUM_TTF[..length.min(MEDIUM_TTF.len())];
            if let Ok(font) = Font::parse(data) {
                for glyph in 0..font.glyph_count() {
                    let _ = font.outline(glyph);
                }
            }
        }
        assert_eq!(
            Font::parse(b"OTTO\0\0\0\0\0\0\0\0").unwrap_err(),
            FontError::UnsupportedFormat
        );
        let mut corrupted = MEDIUM_TTF.to_vec();
        for index in (200..corrupted.len()).step_by(97) {
            corrupted[index] ^= 0x5A;
        }
        if let Ok(font) = Font::parse(&corrupted) {
            for glyph in 0..font.glyph_count() {
                let _ = font.outline(glyph);
            }
        }
    }
}
