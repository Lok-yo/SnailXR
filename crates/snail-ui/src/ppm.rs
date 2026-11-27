//! Reference-image helpers: binary PPM (P6) encoder and image hashes.

use crate::canvas::Canvas;
use crate::color::{mul255, Color};

/// Composites the premultiplied canvas over an opaque `background` and
/// encodes it as binary PPM (P6), viewable with most image tools.
pub fn encode_ppm(canvas: &Canvas, background: Color) -> Vec<u8> {
    let header = format!("P6\n{} {}\n255\n", canvas.width(), canvas.height());
    let mut out = Vec::with_capacity(header.len() + canvas.pixels().len() * 3);
    out.extend_from_slice(header.as_bytes());
    for pixel in canvas.pixels() {
        let inverse = 255 - pixel[3];
        out.push(pixel[0] + mul255(background.r, inverse));
        out.push(pixel[1] + mul255(background.g, inverse));
        out.push(pixel[2] + mul255(background.b, inverse));
    }
    out
}

/// FNV-1a 64 of the raw premultiplied pixels plus dimensions: the golden
/// value CI compares, independent of the PPM background.
pub fn canvas_hash(canvas: &Canvas) -> u64 {
    let mut bytes = Vec::with_capacity(8 + canvas.as_bytes().len());
    bytes.extend_from_slice(&canvas.width().to_le_bytes());
    bytes.extend_from_slice(&canvas.height().to_le_bytes());
    bytes.extend_from_slice(canvas.as_bytes());
    crate::ui::fnv1a64(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::Rect;

    #[test]
    fn ppm_has_header_and_composited_pixels() {
        let mut canvas = Canvas::new(2, 1);
        canvas.fill_rect(Rect::new(0.0, 0.0, 1.0, 1.0), Color::rgb(255, 0, 0));
        let ppm = encode_ppm(&canvas, Color::rgb(0, 0, 255));
        assert_eq!(&ppm[..11], b"P6\n2 1\n255\n");
        assert_eq!(&ppm[11..], &[255, 0, 0, 0, 0, 255]);
    }

    #[test]
    fn hash_depends_on_pixels_and_size() {
        let a = Canvas::new(2, 2);
        let b = Canvas::new(4, 1);
        assert_ne!(canvas_hash(&a), canvas_hash(&b));
        let mut c = Canvas::new(2, 2);
        assert_eq!(canvas_hash(&a), canvas_hash(&c));
        c.fill_rect(Rect::new(0.0, 0.0, 1.0, 1.0), Color::WHITE);
        assert_ne!(canvas_hash(&a), canvas_hash(&c));
    }
}
