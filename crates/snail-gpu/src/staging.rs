use crate::device::rgba_bytes;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StagingError {
    Extent,
    Length,
}

impl std::fmt::Display for StagingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Extent => "unsupported or oversized NV12 extent",
            Self::Length => "RGBA staging length mismatch",
        })
    }
}
impl std::error::Error for StagingError {}

/// Explicit temporary CPU staging: two RGBA eyes become side-by-side NV12,
/// BT.709 limited range. This is NOT claimed as GPU conversion or zero-copy.
pub fn rgba_stereo_to_nv12(
    left: &[u8],
    right: &[u8],
    eye_width: u32,
    height: u32,
) -> Result<Vec<u8>, StagingError> {
    if eye_width == 0 || height == 0 || !eye_width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(StagingError::Extent);
    }
    let bytes = rgba_bytes(eye_width, height, 2).map_err(|_| StagingError::Extent)?;
    if left.len() != bytes / 2 || right.len() != bytes / 2 {
        return Err(StagingError::Length);
    }
    let width = eye_width as usize * 2;
    let height = height as usize;
    let plane = width * height;
    let mut output = vec![0; plane + plane / 2];
    let eye_width = eye_width as usize;
    // 16-bit fixed-point BT709 coefficients, rounded once. Each RGBA texel
    // is read once; a 2x2 block yields four Y samples and its averaged UV.
    // The maximum signed intermediate is below 2^26 for 8-bit input. This
    // safe scalar path differs from the prior f64 reference by at most one
    // quantization level, tested below; it adds no native SIMD or GPU claim.
    for (side, eye) in [left, right].into_iter().enumerate() {
        for y in (0..height).step_by(2) {
            for x in (0..eye_width).step_by(2) {
                let mut sum = [0_i32; 3];
                for dy in 0..2 {
                    for dx in 0..2 {
                        let offset = ((y + dy) * eye_width + x + dx) * 4;
                        let r = i32::from(eye[offset]);
                        let g = i32::from(eye[offset + 1]);
                        let b = i32::from(eye[offset + 2]);
                        let destination = (y + dy) * width + side * eye_width + x + dx;
                        output[destination] = fixed_quantize(
                            (16 << 16) + 11966 * r + 40254 * g + 4064 * b,
                            16,
                            16,
                            235,
                        );
                        sum[0] += r;
                        sum[1] += g;
                        sum[2] += b;
                    }
                }
                let [r, g, b] = sum;
                let destination = plane + (y / 2) * width + side * eye_width + x;
                output[destination] =
                    fixed_quantize((128 << 18) - 6596 * r - 22189 * g + 28784 * b, 18, 16, 240);
                output[destination + 1] =
                    fixed_quantize((128 << 18) + 28784 * r - 26145 * g - 2639 * b, 18, 16, 240);
            }
        }
    }
    Ok(output)
}
fn fixed_quantize(value: i32, shift: u32, minimum: i32, maximum: i32) -> u8 {
    ((value + (1 << (shift - 1))) >> shift).clamp(minimum, maximum) as u8
}

#[cfg(test)]
mod tests {
    #[test]
    fn single_pass_staging_stays_within_one_byte_of_float_reference() {
        let quantize = |value: f64, min: f64, max: f64| value.round().clamp(min, max) as u8;
        let mut state = 12345_u32;
        for _ in 0..10_000 {
            let mut eyes = [[0_u8; 16]; 2];
            for eye in &mut eyes {
                for byte in eye {
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    *byte = (state >> 24) as u8;
                }
            }
            let actual = super::rgba_stereo_to_nv12(&eyes[0], &eyes[1], 2, 2).unwrap();
            let mut reference = [0_u8; 12];
            for (side, eye) in eyes.iter().enumerate() {
                let mut sum = [0_f64; 3];
                for (pixel, rgba) in eye.as_chunks::<4>().0.iter().enumerate() {
                    let [r, g, b] = [f64::from(rgba[0]), f64::from(rgba[1]), f64::from(rgba[2])];
                    reference[(pixel / 2) * 4 + side * 2 + pixel % 2] = quantize(
                        16.0 + 0.182586 * r + 0.614231 * g + 0.062007 * b,
                        16.0,
                        235.0,
                    );
                    for (channel, value) in [r, g, b].into_iter().enumerate() {
                        sum[channel] += value / 4.0;
                    }
                }
                let [r, g, b] = sum;
                reference[8 + side * 2] = quantize(
                    128.0 - 0.100644 * r - 0.338572 * g + 0.439216 * b,
                    16.0,
                    240.0,
                );
                reference[9 + side * 2] = quantize(
                    128.0 + 0.439216 * r - 0.398942 * g - 0.040274 * b,
                    16.0,
                    240.0,
                );
            }
            assert!(actual
                .iter()
                .zip(reference)
                .all(|(a, b)| a.abs_diff(b) <= 1));
        }
    }

    #[test]
    fn limited_range_and_eye_order_are_explicit() {
        let black = [0, 0, 0, 255].repeat(4);
        let white = [255, 255, 255, 255].repeat(4);
        let frame = super::rgba_stereo_to_nv12(&black, &white, 2, 2).unwrap();
        assert_eq!(
            frame,
            [16, 16, 235, 235, 16, 16, 235, 235, 128, 128, 128, 128]
        );
        assert!(super::rgba_stereo_to_nv12(&black, &white, 1, 2).is_err());
        assert!(super::rgba_stereo_to_nv12(&[], &white, 2, 2).is_err());
    }
    #[test]
    fn red_and_blue_use_bt709_chroma_in_separate_eyes() {
        let red = [255, 0, 0, 255].repeat(4);
        let blue = [0, 0, 255, 255].repeat(4);
        let frame = super::rgba_stereo_to_nv12(&red, &blue, 2, 2).unwrap();
        assert_eq!(frame[..4], [63, 63, 32, 32]);
        assert_eq!(frame[8..], [102, 240, 240, 118]);
    }
}
