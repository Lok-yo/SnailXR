//! Platform-independent math: only IEEE add/mul/div and `sqrt`, which are
//! correctly rounded everywhere, so rendering is bit-identical across hosts
//! (libm `sin`/`atan2` are not).

pub(crate) fn length(x: f32, y: f32) -> f32 {
    (x * x + y * y).sqrt()
}

/// `(sin, cos)` of an angle in turns (1.0 = 2π). Max error ≈ 1e-6.
pub(crate) fn sin_cos_turns(turns: f32) -> (f32, f32) {
    let t = turns - turns.floor();
    // For tiny negative values in [-2^-25, 0), `turns - (-1.0)` rounds to 1.0
    // in f32, which would map quadrant 4 -> 0 and evaluate the [0, pi/2]
    // polynomial at 2*pi.
    let t = if t >= 1.0 { 0.0 } else { t };
    // Reduce to an octant-free quarter: angle in [0, 0.25) turns.
    let quadrant = (t * 4.0) as u32 % 4;
    let x = (t - quadrant as f32 * 0.25) * core::f32::consts::TAU;
    let (s, c) = (sin_poly(x), cos_poly(x));
    match quadrant {
        0 => (s, c),
        1 => (c, -s),
        2 => (-s, -c),
        _ => (-c, s),
    }
}

/// Taylor series on [0, π/2]; error < 1e-6 there.
fn sin_poly(x: f32) -> f32 {
    let x2 = x * x;
    x * (1.0
        - x2 / 6.0 * (1.0 - x2 / 20.0 * (1.0 - x2 / 42.0 * (1.0 - x2 / 72.0 * (1.0 - x2 / 110.0)))))
}

fn cos_poly(x: f32) -> f32 {
    let x2 = x * x;
    1.0 - x2 / 2.0
        * (1.0
            - x2 / 12.0
                * (1.0 - x2 / 30.0 * (1.0 - x2 / 56.0 * (1.0 - x2 / 90.0 * (1.0 - x2 / 132.0)))))
}

/// `e^x` with relative error below 1e-6 on `[-87, 88]`; 0 below that range,
/// infinity above. Range reduction `x = k·ln 2 + r` with a two-part `ln 2`
/// (Cephes) and a Taylor series for `e^r`, `|r| ≤ ln 2 / 2`.
pub(crate) fn exp(x: f32) -> f32 {
    if x.is_nan() {
        return x;
    }
    if x < -87.0 {
        return 0.0;
    }
    if x > 88.0 {
        return f32::INFINITY;
    }
    // ln 2 = LN2_HI + LN2_LO; LN2_HI has few mantissa bits, so k·LN2_HI is exact.
    const LN2_HI: f32 = 0.693_359_4;
    const LN2_LO: f32 = -2.121_944_4e-4;
    let k = (x * core::f32::consts::LOG2_E + 0.5).floor();
    let r = (x - k * LN2_HI) - k * LN2_LO;
    let series = 1.0
        + r * (1.0
            + r / 2.0
                * (1.0
                    + r / 3.0
                        * (1.0 + r / 4.0 * (1.0 + r / 5.0 * (1.0 + r / 6.0 * (1.0 + r / 7.0))))));
    // k is in [-125, 127]: 2^k is a normal float built from its exponent bits.
    series * f32::from_bits(((k as i32 + 127) as u32) << 23)
}

/// Angle of `(dx, dy)` (y down) in turns, clockwise from 12 o'clock, in [0, 1).
pub(crate) fn turns_clockwise_from_top(dx: f32, dy: f32) -> f32 {
    // Clockwise from top in y-down space is atan2(dx, -dy).
    let angle = atan2(dx, -dy) / core::f32::consts::TAU;
    let wrapped = if angle < 0.0 { angle + 1.0 } else { angle };
    if wrapped >= 1.0 { 0.0 } else { wrapped }
}

/// `atan2(y, x)` in radians, max error ≈ 1e-5.
pub(crate) fn atan2(y: f32, x: f32) -> f32 {
    use core::f32::consts::{FRAC_PI_2, PI};
    if x == 0.0 && y == 0.0 {
        return 0.0;
    }
    let (ax, ay) = (x.abs(), y.abs());
    let (ratio, swapped) = if ay > ax {
        (ax / ay, true)
    } else {
        (ay / ax, false)
    };
    let mut angle = atan_unit(ratio);
    if swapped {
        angle = FRAC_PI_2 - angle;
    }
    if x < 0.0 {
        angle = PI - angle;
    }
    if y < 0.0 {
        -angle
    } else {
        angle
    }
}

/// `atan(z)` for z in [0, 1], via one argument halving and an odd series.
fn atan_unit(z: f32) -> f32 {
    // atan(z) = 2·atan(z / (1 + sqrt(1 + z²))) keeps the series argument ≤ 0.415.
    let h = z / (1.0 + (1.0 + z * z).sqrt());
    let h2 = h * h;
    2.0 * h
        * (1.0
            - h2 * (1.0 / 3.0
                - h2 * (1.0 / 5.0
                    - h2 * (1.0 / 7.0 - h2 * (1.0 / 9.0 - h2 * (1.0 / 11.0 - h2 / 13.0))))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigonometry_matches_libm_closely() {
        for i in 0..=720 {
            let turns = i as f32 / 360.0 - 0.5;
            let (s, c) = sin_cos_turns(turns);
            let radians = turns * core::f32::consts::TAU;
            assert!((s - radians.sin()).abs() < 2e-6, "sin {turns}");
            assert!((c - radians.cos()).abs() < 2e-6, "cos {turns}");
        }
        for i in -50..=50 {
            for j in -50..=50 {
                let (y, x) = (i as f32 * 0.37, j as f32 * 0.41);
                assert!((atan2(y, x) - y.atan2(x)).abs() < 2e-5, "atan2({y}, {x})");
            }
        }
    }

    #[test]
    fn exp_matches_libm_closely() {
        for i in -8700..=8800 {
            let x = i as f32 * 0.01;
            let (ours, libm) = (exp(x), x.exp());
            assert!(
                (ours - libm).abs() <= libm * 1e-6,
                "exp({x}) = {ours}, libm {libm}"
            );
        }
        assert_eq!(exp(0.0), 1.0);
        assert_eq!(exp(-200.0), 0.0);
        assert_eq!(exp(200.0), f32::INFINITY);
        assert!(exp(f32::NAN).is_nan());
    }

    #[test]
    fn clockwise_turns_start_at_top() {
        assert_eq!(turns_clockwise_from_top(0.0, -1.0), 0.0);
        assert!((turns_clockwise_from_top(1.0, 0.0) - 0.25).abs() < 1e-6);
        assert!((turns_clockwise_from_top(0.0, 1.0) - 0.5).abs() < 1e-6);
        assert!((turns_clockwise_from_top(-1.0, 0.0) - 0.75).abs() < 1e-6);
        assert_eq!(turns_clockwise_from_top(-1e-20, -1.0), 0.0);
    }

    #[test]
    fn tiny_negative_turns_do_not_diverge() {
        for turns in [-1e-8_f32, -1e-12, -1e-20, -f32::MIN_POSITIVE] {
            let (s, c) = sin_cos_turns(turns);
            assert!(s.abs() < 1e-6, "sin({turns}) = {s}");
            assert!((c - 1.0).abs() < 1e-6, "cos({turns}) = {c}");
        }
    }
}
