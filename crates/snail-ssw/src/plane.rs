//! Single-channel 8-bit image planes (luma) and the small amount of image math
//! the reference estimator, warp and quality metrics need.

/// Borrowed view of an 8-bit plane. `stride >= width`, so one eye of a
/// side-by-side frame is a view without copying.
#[derive(Clone, Copy, Debug)]
pub struct PlaneRef<'a> {
    width: usize,
    height: usize,
    stride: usize,
    data: &'a [u8],
}

/// Why a plane view could not be built.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlaneError {
    /// Width or height is zero.
    Empty,
    /// `stride < width`.
    StrideTooSmall,
    /// The buffer is shorter than `stride * (height - 1) + width`.
    BufferTooShort,
    /// Side-by-side split needs an even, nonzero width.
    OddSideBySideWidth,
}

impl<'a> PlaneRef<'a> {
    /// Checked view over `data`.
    pub fn new(
        width: usize,
        height: usize,
        stride: usize,
        data: &'a [u8],
    ) -> Result<Self, PlaneError> {
        if width == 0 || height == 0 {
            return Err(PlaneError::Empty);
        }
        if stride < width {
            return Err(PlaneError::StrideTooSmall);
        }
        let needed = stride
            .checked_mul(height - 1)
            .and_then(|v| v.checked_add(width))
            .ok_or(PlaneError::BufferTooShort)?;
        if data.len() < needed {
            return Err(PlaneError::BufferTooShort);
        }
        Ok(Self {
            width,
            height,
            stride,
            data,
        })
    }

    /// Splits a side-by-side plane into its left (`0`) and right (`1`) eye views.
    pub fn side_by_side_eye(self, eye: usize) -> Result<Self, PlaneError> {
        if self.width < 2 || !self.width.is_multiple_of(2) || eye > 1 {
            return Err(PlaneError::OddSideBySideWidth);
        }
        let half = self.width / 2;
        Ok(Self {
            width: half,
            height: self.height,
            stride: self.stride,
            data: &self.data[eye * half..],
        })
    }

    /// Width in pixels.
    pub const fn width(&self) -> usize {
        self.width
    }

    /// Height in pixels.
    pub const fn height(&self) -> usize {
        self.height
    }

    /// Pixel at `(x, y)`; the caller guarantees bounds.
    #[inline]
    pub fn at(&self, x: usize, y: usize) -> u8 {
        self.data[y * self.stride + x]
    }

    /// Bilinear sample at continuous pixel coordinates where pixel centers are
    /// at `i + 0.5`. Coordinates are clamped to the edge.
    #[inline]
    pub fn sample(&self, x: f32, y: f32) -> f32 {
        let fx = (x - 0.5).clamp(0.0, (self.width - 1) as f32);
        let fy = (y - 0.5).clamp(0.0, (self.height - 1) as f32);
        let x0 = fx.floor() as usize;
        let y0 = fy.floor() as usize;
        let x1 = (x0 + 1).min(self.width - 1);
        let y1 = (y0 + 1).min(self.height - 1);
        let tx = fx - x0 as f32;
        let ty = fy - y0 as f32;
        let a = f32::from(self.at(x0, y0));
        let b = f32::from(self.at(x1, y0));
        let c = f32::from(self.at(x0, y1));
        let d = f32::from(self.at(x1, y1));
        let top = a + (b - a) * tx;
        let bottom = c + (d - c) * tx;
        top + (bottom - top) * ty
    }

    /// Copies the view into an owned, tightly packed plane.
    pub fn to_owned(&self) -> Plane {
        let mut data = Vec::with_capacity(self.width * self.height);
        for y in 0..self.height {
            let row = y * self.stride;
            data.extend_from_slice(&self.data[row..row + self.width]);
        }
        Plane {
            width: self.width,
            height: self.height,
            data,
        }
    }
}

/// Owned, tightly packed 8-bit plane.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Plane {
    width: usize,
    height: usize,
    data: Vec<u8>,
}

impl Plane {
    /// Plane filled with `value`.
    pub fn filled(width: usize, height: usize, value: u8) -> Result<Self, PlaneError> {
        if width == 0 || height == 0 {
            return Err(PlaneError::Empty);
        }
        Ok(Self {
            width,
            height,
            data: vec![value; width * height],
        })
    }

    /// Plane from a tightly packed buffer of exactly `width * height` bytes.
    pub fn from_vec(width: usize, height: usize, data: Vec<u8>) -> Result<Self, PlaneError> {
        if width == 0 || height == 0 {
            return Err(PlaneError::Empty);
        }
        if data.len() != width * height {
            return Err(PlaneError::BufferTooShort);
        }
        Ok(Self {
            width,
            height,
            data,
        })
    }

    /// Plane where each pixel is `f(x, y)`.
    pub fn from_fn(
        width: usize,
        height: usize,
        mut f: impl FnMut(usize, usize) -> u8,
    ) -> Result<Self, PlaneError> {
        if width == 0 || height == 0 {
            return Err(PlaneError::Empty);
        }
        let mut data = Vec::with_capacity(width * height);
        for y in 0..height {
            for x in 0..width {
                data.push(f(x, y));
            }
        }
        Ok(Self {
            width,
            height,
            data,
        })
    }

    /// Borrowed view.
    pub fn view(&self) -> PlaneRef<'_> {
        PlaneRef {
            width: self.width,
            height: self.height,
            stride: self.width,
            data: &self.data,
        }
    }

    /// Width in pixels.
    pub const fn width(&self) -> usize {
        self.width
    }

    /// Height in pixels.
    pub const fn height(&self) -> usize {
        self.height
    }

    /// Raw bytes, row-major.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Mutable pixel reference.
    #[inline]
    pub fn at_mut(&mut self, x: usize, y: usize) -> &mut u8 {
        &mut self.data[y * self.width + x]
    }

    /// 2×2 box downsample (odd edges are clamped). Never smaller than 1×1.
    pub fn downsample(view: PlaneRef<'_>) -> Self {
        let width = view.width.div_ceil(2);
        let height = view.height.div_ceil(2);
        let mut data = Vec::with_capacity(width * height);
        for y in 0..height {
            for x in 0..width {
                let x0 = (2 * x).min(view.width - 1);
                let x1 = (2 * x + 1).min(view.width - 1);
                let y0 = (2 * y).min(view.height - 1);
                let y1 = (2 * y + 1).min(view.height - 1);
                let sum = u32::from(view.at(x0, y0))
                    + u32::from(view.at(x1, y0))
                    + u32::from(view.at(x0, y1))
                    + u32::from(view.at(x1, y1));
                data.push(((sum + 2) / 4) as u8);
            }
        }
        Self {
            width,
            height,
            data,
        }
    }
}

/// Mean absolute difference over the common area of two planes.
pub fn mean_abs_diff(a: PlaneRef<'_>, b: PlaneRef<'_>) -> f64 {
    let width = a.width.min(b.width);
    let height = a.height.min(b.height);
    let mut sum = 0u64;
    for y in 0..height {
        for x in 0..width {
            sum += u64::from(a.at(x, y).abs_diff(b.at(x, y)));
        }
    }
    sum as f64 / (width * height) as f64
}

/// Peak signal-to-noise ratio in dB over the common area, ignoring a border of
/// `margin` pixels. Identical planes return `f64::INFINITY`.
pub fn psnr(a: PlaneRef<'_>, b: PlaneRef<'_>, margin: usize) -> f64 {
    let width = a.width.min(b.width);
    let height = a.height.min(b.height);
    let (x0, x1) = (margin.min(width), width.saturating_sub(margin));
    let (y0, y1) = (margin.min(height), height.saturating_sub(margin));
    let mut sum = 0f64;
    let mut count = 0u64;
    for y in y0..y1 {
        for x in x0..x1 {
            let d = f64::from(a.at(x, y)) - f64::from(b.at(x, y));
            sum += d * d;
            count += 1;
        }
    }
    if count == 0 || sum == 0.0 {
        return f64::INFINITY;
    }
    let mse = sum / count as f64;
    10.0 * (255.0 * 255.0 / mse).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_are_checked_and_split_side_by_side() {
        let data: Vec<u8> = (0..24).collect();
        assert_eq!(
            PlaneRef::new(0, 2, 4, &data).unwrap_err(),
            PlaneError::Empty
        );
        assert_eq!(
            PlaneRef::new(5, 2, 4, &data).unwrap_err(),
            PlaneError::StrideTooSmall
        );
        assert_eq!(
            PlaneRef::new(6, 5, 6, &data).unwrap_err(),
            PlaneError::BufferTooShort
        );
        let sbs = PlaneRef::new(6, 4, 6, &data).unwrap();
        let right = sbs.side_by_side_eye(1).unwrap();
        assert_eq!((right.width(), right.height()), (3, 4));
        assert_eq!(right.at(0, 0), 3);
        assert_eq!(right.at(2, 3), 23);
        assert!(sbs.side_by_side_eye(2).is_err());
        assert_eq!(
            right.to_owned().data(),
            &[3, 4, 5, 9, 10, 11, 15, 16, 17, 21, 22, 23]
        );
    }

    #[test]
    fn bilinear_hits_pixel_centers_and_interpolates() {
        let plane = Plane::from_vec(2, 1, vec![0, 100]).unwrap();
        let view = plane.view();
        assert_eq!(view.sample(0.5, 0.5), 0.0);
        assert_eq!(view.sample(1.5, 0.5), 100.0);
        assert_eq!(view.sample(1.0, 0.5), 50.0);
        assert_eq!(view.sample(-9.0, 0.5), 0.0);
        assert_eq!(view.sample(9.0, 0.5), 100.0);
    }

    #[test]
    fn downsample_and_metrics() {
        let plane = Plane::from_vec(3, 2, vec![0, 4, 8, 4, 8, 12]).unwrap();
        let half = Plane::downsample(plane.view());
        assert_eq!((half.width(), half.height()), (2, 1));
        assert_eq!(half.data(), &[4, 10]);
        assert!(psnr(plane.view(), plane.view(), 0).is_infinite());
        let other = Plane::from_vec(3, 2, vec![1, 4, 8, 4, 8, 12]).unwrap();
        assert!((mean_abs_diff(plane.view(), other.view()) - 1.0 / 6.0).abs() < 1e-9);
        let p = psnr(plane.view(), other.view(), 0);
        assert!((p - 10.0 * (255.0f64 * 255.0 * 6.0).log10()).abs() < 1e-9);
    }
}
