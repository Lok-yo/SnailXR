//! Straight-alpha colors and premultiplied source-over blending.

/// An sRGB color with straight (non-premultiplied) alpha.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const TRANSPARENT: Self = Self::rgba(0, 0, 0, 0);
    pub const BLACK: Self = Self::rgb(0, 0, 0);
    pub const WHITE: Self = Self::rgb(255, 255, 255);

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// `0xRRGGBB`, opaque.
    pub const fn hex(value: u32) -> Self {
        Self::rgb((value >> 16) as u8, (value >> 8) as u8, value as u8)
    }

    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    /// Premultiplied RGBA bytes.
    pub const fn premultiplied(self) -> [u8; 4] {
        [
            mul255(self.r, self.a),
            mul255(self.g, self.a),
            mul255(self.b, self.a),
            self.a,
        ]
    }
}

/// `round(a * b / 255)` exactly, for bytes.
#[inline]
pub(crate) const fn mul255(a: u8, b: u8) -> u8 {
    let product = a as u32 * b as u32 + 128;
    ((product + (product >> 8)) >> 8) as u8
}

/// Source-over of `color` scaled by `coverage` onto a premultiplied pixel.
#[inline]
pub(crate) fn blend(dst: &mut [u8; 4], color: Color, coverage: u8) {
    let alpha = mul255(color.a, coverage);
    if alpha == 0 {
        return;
    }
    let inverse = 255 - alpha;
    dst[0] = mul255(color.r, alpha) + mul255(dst[0], inverse);
    dst[1] = mul255(color.g, alpha) + mul255(dst[1], inverse);
    dst[2] = mul255(color.b, alpha) + mul255(dst[2], inverse);
    dst[3] = alpha + mul255(dst[3], inverse);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mul255_is_exact_rounding() {
        for a in 0..=255_u32 {
            for b in 0..=255_u32 {
                let expected = ((a * b) as f64 / 255.0).round() as u8;
                assert_eq!(mul255(a as u8, b as u8), expected, "{a}*{b}");
            }
        }
    }

    #[test]
    fn blending_never_overflows_and_opaque_replaces() {
        let mut pixel = Color::rgb(10, 20, 30).premultiplied();
        blend(&mut pixel, Color::WHITE, 255);
        assert_eq!(pixel, [255, 255, 255, 255]);
        let mut pixel = [255, 255, 255, 255];
        blend(&mut pixel, Color::rgba(255, 255, 255, 200), 255);
        assert_eq!(pixel, [255, 255, 255, 255]);
        let mut pixel = [0, 0, 0, 0];
        blend(&mut pixel, Color::rgba(200, 100, 0, 128), 128);
        assert_eq!(pixel[3], 64);
        assert!(pixel[0] <= pixel[3]);
    }
}
