//! Motion field semantics (RFC-0007 §1): one vector and one confidence level
//! per block, per eye, of the encoded per-eye resolution.

/// Largest decoded payload (`2B + ceil(B/4)`) accepted anywhere.
pub const MAX_MOTION_FIELD_DECODED: usize = 65_536;
/// Largest grid dimension in blocks.
pub const MAX_GRID_DIM: u8 = 160;
/// Highest confidence level (2 bits).
pub const MAX_CONFIDENCE: u8 = 3;

/// Why a motion field shape or content is invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FieldError {
    /// `eyes` is not 1 or 2.
    Eyes,
    /// Grid dimension is zero or above [`MAX_GRID_DIM`].
    GridSize,
    /// `block_px` is not 8, 16 or 32.
    BlockSize,
    /// `quant` is not 1, 2 or 4.
    Quant,
    /// Decoded size would exceed [`MAX_MOTION_FIELD_DECODED`].
    TooLarge,
    /// Vector or confidence count does not match the grid.
    Length,
    /// A confidence value is above [`MAX_CONFIDENCE`].
    Confidence,
}

/// Grid geometry shared by the estimator, the wire codec and the warp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FieldShape {
    eyes: u8,
    grid_w: u8,
    grid_h: u8,
    block_px: u8,
    quant: u8,
}

impl FieldShape {
    /// Checked shape.
    pub fn new(
        eyes: u8,
        grid_w: u8,
        grid_h: u8,
        block_px: u8,
        quant: u8,
    ) -> Result<Self, FieldError> {
        if !(1..=2).contains(&eyes) {
            return Err(FieldError::Eyes);
        }
        if grid_w == 0 || grid_h == 0 || grid_w > MAX_GRID_DIM || grid_h > MAX_GRID_DIM {
            return Err(FieldError::GridSize);
        }
        if !matches!(block_px, 8 | 16 | 32) {
            return Err(FieldError::BlockSize);
        }
        if !matches!(quant, 1 | 2 | 4) {
            return Err(FieldError::Quant);
        }
        let shape = Self {
            eyes,
            grid_w,
            grid_h,
            block_px,
            quant,
        };
        if shape.decoded_len() > MAX_MOTION_FIELD_DECODED {
            return Err(FieldError::TooLarge);
        }
        Ok(shape)
    }

    /// Shape that covers an eye of `eye_width × eye_height` pixels with
    /// `block_px` blocks (`grid = ceil(size / block_px)`).
    pub fn covering(
        eyes: u8,
        eye_width: usize,
        eye_height: usize,
        block_px: u8,
        quant: u8,
    ) -> Result<Self, FieldError> {
        if block_px == 0 {
            return Err(FieldError::BlockSize);
        }
        let w = eye_width.div_ceil(usize::from(block_px));
        let h = eye_height.div_ceil(usize::from(block_px));
        let w = u8::try_from(w).map_err(|_| FieldError::GridSize)?;
        let h = u8::try_from(h).map_err(|_| FieldError::GridSize)?;
        Self::new(eyes, w, h, block_px, quant)
    }

    /// Eyes (1 or 2).
    pub const fn eyes(self) -> u8 {
        self.eyes
    }
    /// Blocks per row.
    pub const fn grid_w(self) -> u8 {
        self.grid_w
    }
    /// Block rows.
    pub const fn grid_h(self) -> u8 {
        self.grid_h
    }
    /// Block side in pixels.
    pub const fn block_px(self) -> u8 {
        self.block_px
    }
    /// Vector subdivisions per pixel.
    pub const fn quant(self) -> u8 {
        self.quant
    }

    /// Blocks per eye.
    pub const fn blocks_per_eye(self) -> usize {
        self.grid_w as usize * self.grid_h as usize
    }

    /// `B`: blocks over all eyes.
    pub const fn blocks(self) -> usize {
        self.eyes as usize * self.blocks_per_eye()
    }

    /// Exact decoded payload size `2B + ceil(B/4)`.
    pub const fn decoded_len(self) -> usize {
        2 * self.blocks() + self.blocks().div_ceil(4)
    }

    /// Flat index of block `(bx, by)` of `eye`.
    #[inline]
    pub const fn index(self, eye: usize, bx: usize, by: usize) -> usize {
        eye * self.blocks_per_eye() + by * self.grid_w as usize + bx
    }
}

/// One quantized vector and its confidence per block (RFC-0007 §1).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MotionField {
    shape: FieldShape,
    vectors: Vec<[i8; 2]>,
    confidence: Vec<u8>,
}

impl MotionField {
    /// All-zero field with confidence 0.
    pub fn zeroed(shape: FieldShape) -> Self {
        Self {
            shape,
            vectors: vec![[0; 2]; shape.blocks()],
            confidence: vec![0; shape.blocks()],
        }
    }

    /// Checked field from parts.
    pub fn from_parts(
        shape: FieldShape,
        vectors: Vec<[i8; 2]>,
        confidence: Vec<u8>,
    ) -> Result<Self, FieldError> {
        if vectors.len() != shape.blocks() || confidence.len() != shape.blocks() {
            return Err(FieldError::Length);
        }
        if confidence.iter().any(|&c| c > MAX_CONFIDENCE) {
            return Err(FieldError::Confidence);
        }
        Ok(Self {
            shape,
            vectors,
            confidence,
        })
    }

    /// Geometry.
    pub const fn shape(&self) -> FieldShape {
        self.shape
    }

    /// Quantized vectors in `1/quant` px, eye-major then row-major.
    pub fn vectors(&self) -> &[[i8; 2]] {
        &self.vectors
    }

    /// Confidence levels `0..=3`, same order as [`Self::vectors`].
    pub fn confidence(&self) -> &[u8] {
        &self.confidence
    }

    /// Sets one block. Confidence above 3 saturates to 3.
    pub fn set(&mut self, eye: usize, bx: usize, by: usize, vector: [i8; 2], confidence: u8) {
        let i = self.shape.index(eye, bx, by);
        self.vectors[i] = vector;
        self.confidence[i] = confidence.min(MAX_CONFIDENCE);
    }

    /// Vector in pixels as the headset uses it: confidence 0 means zero motion.
    #[inline]
    pub fn effective_px(&self, eye: usize, bx: usize, by: usize) -> [f32; 2] {
        let i = self.shape.index(eye, bx, by);
        if self.confidence[i] == 0 {
            return [0.0; 2];
        }
        let q = f32::from(self.shape.quant);
        [
            f32::from(self.vectors[i][0]) / q,
            f32::from(self.vectors[i][1]) / q,
        ]
    }

    /// Fraction of blocks with nonzero confidence.
    pub fn confident_fraction(&self) -> f32 {
        let n = self.confidence.iter().filter(|&&c| c > 0).count();
        n as f32 / self.confidence.len() as f32
    }

    /// Halves the grid resolution (doubling `block_px`) for the bitrate
    /// fallback of RFC-0007 §2.1. Each 2×2 group takes the component-wise
    /// median-of-confident vectors (or zero) and the minimum confidence among
    /// confident members. Returns `None` when `block_px` is already 32.
    pub fn coarsen(&self) -> Option<Self> {
        let s = self.shape;
        if s.block_px >= 32 {
            return None;
        }
        let w = s.grid_w.div_ceil(2);
        let h = s.grid_h.div_ceil(2);
        let shape = FieldShape::new(s.eyes, w, h, s.block_px * 2, s.quant).ok()?;
        let mut out = Self::zeroed(shape);
        for eye in 0..usize::from(s.eyes) {
            for by in 0..usize::from(h) {
                for bx in 0..usize::from(w) {
                    let mut xs = [0i8; 4];
                    let mut ys = [0i8; 4];
                    let mut n = 0;
                    let mut conf = MAX_CONFIDENCE;
                    for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                        let (sx, sy) = (2 * bx + dx, 2 * by + dy);
                        if sx >= usize::from(s.grid_w) || sy >= usize::from(s.grid_h) {
                            continue;
                        }
                        let i = s.index(eye, sx, sy);
                        if self.confidence[i] == 0 {
                            continue;
                        }
                        xs[n] = self.vectors[i][0];
                        ys[n] = self.vectors[i][1];
                        conf = conf.min(self.confidence[i]);
                        n += 1;
                    }
                    if n == 0 {
                        continue;
                    }
                    out.set(
                        eye,
                        bx,
                        by,
                        [median(&mut xs[..n]), median(&mut ys[..n])],
                        conf,
                    );
                }
            }
        }
        Some(out)
    }
}

/// Lower median of a small slice (sorted in place).
fn median(values: &mut [i8]) -> i8 {
    values.sort_unstable();
    values[(values.len() - 1) / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_limits_follow_rfc_0007() {
        assert_eq!(FieldShape::new(0, 1, 1, 16, 2), Err(FieldError::Eyes));
        assert_eq!(FieldShape::new(3, 1, 1, 16, 2), Err(FieldError::Eyes));
        assert_eq!(FieldShape::new(2, 0, 1, 16, 2), Err(FieldError::GridSize));
        assert_eq!(FieldShape::new(2, 161, 1, 16, 2), Err(FieldError::GridSize));
        assert_eq!(FieldShape::new(2, 1, 1, 12, 2), Err(FieldError::BlockSize));
        assert_eq!(FieldShape::new(2, 1, 1, 16, 3), Err(FieldError::Quant));
        assert_eq!(
            FieldShape::new(2, 160, 160, 8, 2),
            Err(FieldError::TooLarge)
        );
        // The two sizes worked through in RFC-0007.
        let quest_default = FieldShape::covering(2, 1280, 1440, 16, 2).unwrap();
        assert_eq!((quest_default.grid_w(), quest_default.grid_h()), (80, 90));
        assert_eq!(quest_default.decoded_len(), 32_400);
        let native = FieldShape::covering(2, 1832, 1920, 16, 2).unwrap();
        assert_eq!((native.grid_w(), native.grid_h()), (115, 120));
        assert_eq!(native.decoded_len(), 62_100);
    }

    #[test]
    fn effective_vector_ignores_unconfident_blocks() {
        let shape = FieldShape::new(2, 2, 1, 16, 2).unwrap();
        let mut field = MotionField::zeroed(shape);
        field.set(1, 1, 0, [5, -4], 9);
        field.set(0, 0, 0, [7, 7], 0);
        assert_eq!(field.confidence()[3], 3);
        assert_eq!(field.effective_px(1, 1, 0), [2.5, -2.0]);
        assert_eq!(field.effective_px(0, 0, 0), [0.0, 0.0]);
        assert_eq!(field.confident_fraction(), 0.25);
        assert_eq!(
            MotionField::from_parts(shape, vec![[0; 2]; 3], vec![0; 4]),
            Err(FieldError::Length)
        );
        assert_eq!(
            MotionField::from_parts(shape, vec![[0; 2]; 4], vec![0, 0, 4, 0]),
            Err(FieldError::Confidence)
        );
    }

    #[test]
    fn coarsen_takes_confident_median() {
        let shape = FieldShape::new(1, 3, 2, 16, 2).unwrap();
        let mut field = MotionField::zeroed(shape);
        field.set(0, 0, 0, [4, 0], 3);
        field.set(0, 1, 0, [6, 2], 2);
        field.set(0, 0, 1, [100, 100], 0);
        field.set(0, 1, 1, [8, 4], 3);
        field.set(0, 2, 1, [-2, 1], 1);
        let coarse = field.coarsen().unwrap();
        assert_eq!(coarse.shape().block_px(), 32);
        assert_eq!((coarse.shape().grid_w(), coarse.shape().grid_h()), (2, 1));
        assert_eq!(coarse.vectors()[0], [6, 2]);
        assert_eq!(coarse.confidence()[0], 2);
        assert_eq!(coarse.vectors()[1], [-2, 1]);
        assert_eq!(coarse.confidence()[1], 1);
        assert!(coarse.coarsen().is_none());
    }
}
