//! Image quality over a validity mask: PSNR and SSIM (8×8 windows, stride 4,
//! the usual `C1 = (0.01·255)²`, `C2 = (0.03·255)²`).

use snail_ssw::PlaneRef;

/// PSNR reported for identical images, so means stay finite.
pub const PSNR_CAP: f64 = 60.0;

const WINDOW: usize = 8;
const STRIDE: usize = 4;

fn inside(margin: usize, width: usize, height: usize, x: usize, y: usize) -> bool {
    x >= margin && y >= margin && x + margin < width && y + margin < height
}

/// PSNR in dB over pixels where `valid` is true and that are at least
/// `margin` pixels from the border, capped at [`PSNR_CAP`]. `None` if no
/// pixel qualifies.
pub fn masked_psnr(a: PlaneRef<'_>, b: PlaneRef<'_>, valid: &[bool], margin: usize) -> Option<f64> {
    let (width, height) = (a.width(), a.height());
    let mut sum = 0f64;
    let mut count = 0u64;
    for y in 0..height {
        for x in 0..width {
            if !valid[y * width + x] || !inside(margin, width, height, x, y) {
                continue;
            }
            let d = f64::from(a.at(x, y)) - f64::from(b.at(x, y));
            sum += d * d;
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    if sum == 0.0 {
        return Some(PSNR_CAP);
    }
    let mse = sum / count as f64;
    Some((10.0 * (255.0 * 255.0 / mse).log10()).min(PSNR_CAP))
}

/// Mean SSIM over the 8×8 windows (stride 4) lying entirely on valid pixels
/// inside the margin. `None` if there are none.
pub fn masked_ssim(a: PlaneRef<'_>, b: PlaneRef<'_>, valid: &[bool], margin: usize) -> Option<f64> {
    const C1: f64 = (0.01 * 255.0) * (0.01 * 255.0);
    const C2: f64 = (0.03 * 255.0) * (0.03 * 255.0);
    let (width, height) = (a.width(), a.height());
    if width < WINDOW || height < WINDOW {
        return None;
    }
    let n = (WINDOW * WINDOW) as f64;
    let mut total = 0f64;
    let mut windows = 0u64;
    for y0 in (0..=height - WINDOW).step_by(STRIDE) {
        'window: for x0 in (0..=width - WINDOW).step_by(STRIDE) {
            let (mut sa, mut sb, mut saa, mut sbb, mut sab) = (0f64, 0f64, 0f64, 0f64, 0f64);
            for y in y0..y0 + WINDOW {
                for x in x0..x0 + WINDOW {
                    if !valid[y * width + x] || !inside(margin, width, height, x, y) {
                        continue 'window;
                    }
                    let (va, vb) = (f64::from(a.at(x, y)), f64::from(b.at(x, y)));
                    sa += va;
                    sb += vb;
                    saa += va * va;
                    sbb += vb * vb;
                    sab += va * vb;
                }
            }
            let (ma, mb) = (sa / n, sb / n);
            let var_a = saa / n - ma * ma;
            let var_b = sbb / n - mb * mb;
            let cov = sab / n - ma * mb;
            total += ((2.0 * ma * mb + C1) * (2.0 * cov + C2))
                / ((ma * ma + mb * mb + C1) * (var_a + var_b + C2));
            windows += 1;
        }
    }
    (windows > 0).then(|| total / windows as f64)
}

/// Value at quantile `q ∈ [0, 1]` (nearest rank) of unsorted values.
pub fn quantile(values: &[f64], q: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = ((q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64).round()) as usize;
    Some(sorted[rank])
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_ssw::testscene::textured;

    #[test]
    fn identical_planes_score_perfectly_and_masks_apply() {
        let a = textured(32, 24, [0.0, 0.0], 5);
        let valid = vec![true; 32 * 24];
        assert_eq!(masked_psnr(a.view(), a.view(), &valid, 0), Some(PSNR_CAP));
        assert!((masked_ssim(a.view(), a.view(), &valid, 0).unwrap() - 1.0).abs() < 1e-9);

        let b = textured(32, 24, [1.5, 0.0], 5);
        let p = masked_psnr(a.view(), b.view(), &valid, 2).unwrap();
        let s = masked_ssim(a.view(), b.view(), &valid, 2).unwrap();
        assert!(p < 30.0 && s < 0.95, "{p} {s}");

        // Only the left half is valid and identical there.
        let mut c = a.clone();
        for y in 0..24 {
            for x in 16..32 {
                *c.at_mut(x, y) = 0;
            }
        }
        let left: Vec<bool> = (0..32 * 24).map(|i| i % 32 < 16).collect();
        assert_eq!(masked_psnr(a.view(), c.view(), &left, 0), Some(PSNR_CAP));
        assert!(masked_psnr(a.view(), c.view(), &vec![false; 32 * 24], 0).is_none());
    }

    #[test]
    fn quantile_uses_nearest_rank() {
        assert_eq!(quantile(&[3.0, 1.0, 2.0], 0.0), Some(1.0));
        assert_eq!(quantile(&[3.0, 1.0, 2.0], 0.5), Some(2.0));
        assert_eq!(quantile(&[3.0, 1.0, 2.0], 1.0), Some(3.0));
        assert_eq!(quantile(&[], 0.5), None);
    }
}
