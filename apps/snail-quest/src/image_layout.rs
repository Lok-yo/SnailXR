//! Android format crop validation; no vendor allocation-layout inference.

pub(crate) const MAX_NATIVE_EXTENT_WIDTH: u32 = 4_096;
pub(crate) const MAX_NATIVE_EXTENT_HEIGHT: u32 = 2_160;

/// Only even nonzero extents within hardware decoder bounds may create native readers.
pub(crate) const fn supported_native_extent(width: u32, height: u32) -> bool {
    width >= 2
        && height >= 2
        && width <= MAX_NATIVE_EXTENT_WIDTH
        && height <= MAX_NATIVE_EXTENT_HEIGHT
        && width.is_multiple_of(2)
        && height.is_multiple_of(2)
}

/// MediaFormat crop right/bottom coordinates are inclusive.
pub(crate) fn visible_dimensions(
    width: u32,
    height: u32,
    crop: Option<[i32; 4]>,
) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let Some([left, top, right, bottom]) = crop else {
        return Some((width, height));
    };
    let (left, top, right, bottom) = (
        u32::try_from(left).ok()?,
        u32::try_from(top).ok()?,
        u32::try_from(right).ok()?,
        u32::try_from(bottom).ok()?,
    );
    if right >= width || bottom >= height {
        return None;
    }
    Some((
        right.checked_sub(left)?.checked_add(1)?,
        bottom.checked_sub(top)?.checked_add(1)?,
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_even_bounded_extents_are_supported() {
        for (w, h) in [
            (320, 180),
            (640, 360),
            (1_280, 720),
            (1_920, 1_080),
            (2_560, 720),
            (2_560, 1_440),
        ] {
            assert!(supported_native_extent(w, h));
        }
        for (w, h) in [(0, 360), (640, 0), (321, 180), (640, 361), (4_098, 2_160)] {
            assert!(!supported_native_extent(w, h));
        }
        assert_eq!(
            visible_dimensions(640, 368, Some([0, 0, 639, 359])),
            Some((640, 360))
        );
    }
    #[test]
    fn padded_height_uses_reported_inclusive_crop_not_guessing() {
        assert_eq!(
            visible_dimensions(320, 192, Some([0, 0, 319, 179])),
            Some((320, 180))
        );
        assert_eq!(visible_dimensions(320, 192, None), Some((320, 192)));
        assert_eq!(
            visible_dimensions(320, 192, Some([10, 10, 19, 19])),
            Some((10, 10))
        );
    }
    #[test]
    fn invalid_crop_and_zero_extent_are_rejected() {
        for crop in [
            [-1, 0, 319, 179],
            [0, 0, 320, 179],
            [0, 0, 319, 192],
            [10, 0, 9, 179],
            [0, 10, 319, 9],
        ] {
            assert_eq!(visible_dimensions(320, 192, Some(crop)), None);
        }
        assert_eq!(visible_dimensions(0, 192, None), None);
        assert_eq!(visible_dimensions(320, 0, None), None);
    }
}
