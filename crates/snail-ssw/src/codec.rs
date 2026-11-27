//! Payload codec of RFC-0007 §2.1: the decoded layout plus `encoding = 1`
//! (horizontal delta + zero-run). The chunk header itself belongs to
//! `snail-protocol`; this module only turns a [`MotionField`] into the
//! concatenated payload bytes and back.

use crate::field::{FieldShape, MotionField, MAX_CONFIDENCE};

/// Payload encoding byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Encoding {
    /// Decoded layout as is.
    Raw = 0,
    /// Horizontal delta over the vector section, then zero-run tokens.
    DeltaZeroRun = 1,
}

impl Encoding {
    /// Parses the wire byte.
    pub const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Raw),
            1 => Some(Self::DeltaZeroRun),
            _ => None,
        }
    }
}

/// Why a payload could not be decoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodecError {
    /// Raw payload or decoded result is not exactly `2B + ceil(B/4)` bytes.
    WrongSize,
    /// A literal token runs past the end of the input.
    TruncatedLiteral,
    /// Tokens produce more bytes than the shape allows.
    Overflow,
    /// Padding bits after the last confidence value are not zero.
    NonZeroPadding,
}

/// Encodes `field` as payload bytes.
pub fn encode_payload(field: &MotionField, encoding: Encoding) -> Vec<u8> {
    let mut decoded = layout(field);
    match encoding {
        Encoding::Raw => decoded,
        Encoding::DeltaZeroRun => {
            delta_forward(field.shape(), &mut decoded);
            zero_run_encode(&decoded)
        }
    }
}

/// Decodes payload bytes for a known `shape` (taken from the chunk header).
pub fn decode_payload(
    shape: FieldShape,
    encoding: Encoding,
    payload: &[u8],
) -> Result<MotionField, CodecError> {
    let expected = shape.decoded_len();
    let mut decoded = match encoding {
        Encoding::Raw => {
            if payload.len() != expected {
                return Err(CodecError::WrongSize);
            }
            payload.to_vec()
        }
        Encoding::DeltaZeroRun => {
            let mut out = zero_run_decode(payload, expected)?;
            delta_inverse(shape, &mut out);
            std::mem::take(&mut out)
        }
    };
    let blocks = shape.blocks();
    let mut vectors = Vec::with_capacity(blocks);
    for i in 0..blocks {
        vectors.push([decoded[2 * i] as i8, decoded[2 * i + 1] as i8]);
    }
    let packed = &decoded[2 * blocks..];
    let mut confidence = Vec::with_capacity(blocks);
    for i in 0..blocks {
        confidence.push((packed[i / 4] >> ((i % 4) * 2)) & MAX_CONFIDENCE);
    }
    let used_bits = (blocks % 4) * 2;
    if used_bits != 0 && packed[packed.len() - 1] >> used_bits != 0 {
        return Err(CodecError::NonZeroPadding);
    }
    decoded.clear();
    // `from_parts` cannot fail: lengths come from `shape` and values are masked.
    Ok(MotionField::from_parts(shape, vectors, confidence).expect("shape-derived field"))
}

/// Decoded layout: `B` (dx, dy) pairs, then confidence packed 4 per byte, low bits first.
fn layout(field: &MotionField) -> Vec<u8> {
    let shape = field.shape();
    let blocks = shape.blocks();
    let mut out = Vec::with_capacity(shape.decoded_len());
    for v in field.vectors() {
        out.push(v[0] as u8);
        out.push(v[1] as u8);
    }
    let mut packed = vec![0u8; blocks.div_ceil(4)];
    for (i, &c) in field.confidence().iter().enumerate() {
        packed[i / 4] |= (c & MAX_CONFIDENCE) << ((i % 4) * 2);
    }
    out.extend_from_slice(&packed);
    out
}

/// Replaces each vector component by its wrapping difference with the block
/// to its left (the first block of every row stays literal), and each packed
/// confidence byte by its wrapping difference with the previous one (the first
/// stays literal).
fn delta_forward(shape: FieldShape, bytes: &mut [u8]) {
    let w = usize::from(shape.grid_w());
    let rows = usize::from(shape.eyes()) * usize::from(shape.grid_h());
    let confidence_start = 2 * shape.blocks();
    for i in (confidence_start + 1..bytes.len()).rev() {
        bytes[i] = bytes[i].wrapping_sub(bytes[i - 1]);
    }
    for row in 0..rows {
        let base = row * w * 2;
        for bx in (1..w).rev() {
            for c in 0..2 {
                let i = base + bx * 2 + c;
                bytes[i] = bytes[i].wrapping_sub(bytes[i - 2]);
            }
        }
    }
}

fn delta_inverse(shape: FieldShape, bytes: &mut [u8]) {
    let w = usize::from(shape.grid_w());
    let rows = usize::from(shape.eyes()) * usize::from(shape.grid_h());
    let confidence_start = 2 * shape.blocks();
    for i in confidence_start + 1..bytes.len() {
        bytes[i] = bytes[i].wrapping_add(bytes[i - 1]);
    }
    for row in 0..rows {
        let base = row * w * 2;
        for bx in 1..w {
            for c in 0..2 {
                let i = base + bx * 2 + c;
                bytes[i] = bytes[i].wrapping_add(bytes[i - 2]);
            }
        }
    }
}

/// Token `0x00..=0x7F`: `t + 1` literal bytes follow. Token `0x80..=0xFF`:
/// `(t & 0x7F) + 1` zero bytes. Runs of two or more zeros become zero tokens;
/// a lone zero stays inside the literal run.
fn zero_run_encode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() / 4 + 8);
    let mut literal_start: Option<usize> = None;
    let mut i = 0;
    let flush = |out: &mut Vec<u8>, start: usize, end: usize| {
        let mut s = start;
        while s < end {
            let n = (end - s).min(128);
            out.push((n - 1) as u8);
            out.extend_from_slice(&input[s..s + n]);
            s += n;
        }
    };
    while i < input.len() {
        let zeros = input[i..].iter().take_while(|&&b| b == 0).count();
        if zeros >= 2 {
            if let Some(start) = literal_start.take() {
                flush(&mut out, start, i);
            }
            let mut left = zeros;
            while left > 0 {
                let n = left.min(128);
                out.push(0x80 | (n - 1) as u8);
                left -= n;
            }
            i += zeros;
        } else {
            literal_start.get_or_insert(i);
            i += 1;
        }
    }
    if let Some(start) = literal_start {
        flush(&mut out, start, input.len());
    }
    out
}

fn zero_run_decode(input: &[u8], expected: usize) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::with_capacity(expected);
    let mut i = 0;
    while i < input.len() {
        let token = input[i];
        i += 1;
        if token & 0x80 != 0 {
            let n = usize::from(token & 0x7F) + 1;
            if out.len() + n > expected {
                return Err(CodecError::Overflow);
            }
            out.resize(out.len() + n, 0);
        } else {
            let n = usize::from(token) + 1;
            if i + n > input.len() {
                return Err(CodecError::TruncatedLiteral);
            }
            if out.len() + n > expected {
                return Err(CodecError::Overflow);
            }
            out.extend_from_slice(&input[i..i + n]);
            i += n;
        }
    }
    if out.len() != expected {
        return Err(CodecError::WrongSize);
    }
    Ok(out)
}

/// Bytes per field allowed by a bitrate budget at a given source interval.
pub fn budget_bytes_per_field(budget_kbps: u32, source_interval_ns: u32) -> usize {
    let bits = u64::from(budget_kbps) * 1_000 * u64::from(source_interval_ns) / 1_000_000_000;
    (bits / 8) as usize
}

/// Payload bytes of one chunk except the last (RFC-0007 §2.1).
pub const MOTION_CHUNK_BYTES: usize = 1_352;
/// Most chunks a sender may use for one field.
pub const MAX_MOTION_CHUNKS: usize = 48;
/// Largest compressed payload a sender may emit: 48 × 1 352 bytes.
pub const MAX_FIELD_PAYLOAD: usize = MOTION_CHUNK_BYTES * MAX_MOTION_CHUNKS;

/// A field ready for the wire.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FittedField {
    /// The field that was encoded (coarser than the input if it was halved).
    pub field: MotionField,
    /// `encoding = 1` payload.
    pub payload: Vec<u8>,
    /// Times the grid was halved to fit (0 or 1 with 16-px blocks).
    pub coarsened: u8,
}

/// RFC-0007 budget rule: `encoding = 1`; if the payload exceeds `budget`
/// bytes (or [`MAX_FIELD_PAYLOAD`]), halve the grid up to 32-px blocks;
/// if it still does not fit, `None` (send no field for this frame).
pub fn fit_to_budget(field: &MotionField, budget: usize) -> Option<FittedField> {
    let budget = budget.min(MAX_FIELD_PAYLOAD);
    let mut current = field.clone();
    let mut coarsened = 0;
    loop {
        let payload = encode_payload(&current, Encoding::DeltaZeroRun);
        if !payload.is_empty() && payload.len() <= budget {
            return Some(FittedField {
                field: current,
                payload,
                coarsened,
            });
        }
        current = current.coarsen()?;
        coarsened += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::FieldShape;

    struct XorShift(u64);
    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn random_field(shape: FieldShape, rng: &mut XorShift, sparsity: u64) -> MotionField {
        let mut field = MotionField::zeroed(shape);
        for eye in 0..usize::from(shape.eyes()) {
            for by in 0..usize::from(shape.grid_h()) {
                for bx in 0..usize::from(shape.grid_w()) {
                    if rng.next().is_multiple_of(sparsity) {
                        let r = rng.next();
                        field.set(eye, bx, by, [r as i8, (r >> 8) as i8], (r >> 16) as u8 & 3);
                    }
                }
            }
        }
        field
    }

    #[test]
    fn raw_layout_is_bit_exact() {
        let shape = FieldShape::new(1, 5, 1, 16, 2).unwrap();
        let field = MotionField::from_parts(
            shape,
            vec![[1, -1], [0, 0], [-128, 127], [2, 3], [0, 5]],
            vec![3, 0, 1, 2, 1],
        )
        .unwrap();
        let raw = encode_payload(&field, Encoding::Raw);
        assert_eq!(
            raw,
            vec![
                1,
                0xFF,
                0,
                0,
                0x80,
                0x7F,
                2,
                3,
                0,
                5,
                0b1001_0011,
                0b0000_0001
            ]
        );
        assert_eq!(decode_payload(shape, Encoding::Raw, &raw).unwrap(), field);
        let delta = encode_payload(&field, Encoding::DeltaZeroRun);
        // Vector deltas: (1,-1) (-1,1) (-128,127) (130→-126,-124) (-2,2);
        // confidence bytes 0x93, 0x01-0x93 = 0x6E.
        assert_eq!(
            delta,
            vec![11, 1, 0xFF, 0xFF, 1, 0x80, 0x7F, 0x82, 0x84, 0xFE, 2, 0x93, 0x6E]
        );
        assert_eq!(
            decode_payload(shape, Encoding::DeltaZeroRun, &delta).unwrap(),
            field
        );
    }

    #[test]
    fn random_fields_roundtrip_in_both_encodings() {
        let mut rng = XorShift(0x5EED_1234_ABCD_0001);
        for (eyes, w, h) in [
            (2, 80, 90),
            (2, 115, 120),
            (1, 1, 1),
            (2, 3, 7),
            (1, 160, 100),
        ] {
            let shape = FieldShape::new(eyes, w, h, 16, 2).unwrap();
            for sparsity in [1, 3, 50] {
                let field = random_field(shape, &mut rng, sparsity);
                for encoding in [Encoding::Raw, Encoding::DeltaZeroRun] {
                    let bytes = encode_payload(&field, encoding);
                    assert_eq!(decode_payload(shape, encoding, &bytes).unwrap(), field);
                }
            }
        }
    }

    #[test]
    fn static_and_uniform_scenes_compress_to_a_few_bytes() {
        let shape = FieldShape::covering(2, 1280, 1440, 16, 2).unwrap();
        let zero = MotionField::zeroed(shape);
        let bytes = encode_payload(&zero, Encoding::DeltaZeroRun);
        assert!(bytes.len() <= 260, "{}", bytes.len());
        let mut pan = MotionField::zeroed(shape);
        for eye in 0..2 {
            for by in 0..90 {
                for bx in 0..80 {
                    pan.set(eye, bx, by, [-12, 3], 3);
                }
            }
        }
        let bytes = encode_payload(&pan, Encoding::DeltaZeroRun);
        // 180 rows × (literal pair + zero tokens) plus a few confidence tokens.
        assert!(bytes.len() <= 1_000, "{}", bytes.len());
        assert_eq!(
            decode_payload(shape, Encoding::DeltaZeroRun, &bytes).unwrap(),
            pan
        );
    }

    #[test]
    fn malformed_payloads_are_rejected() {
        let shape = FieldShape::new(1, 2, 1, 16, 2).unwrap(); // 4 + 1 bytes
        assert_eq!(
            decode_payload(shape, Encoding::Raw, &[0; 4]),
            Err(CodecError::WrongSize)
        );
        assert_eq!(
            decode_payload(shape, Encoding::Raw, &[0; 6]),
            Err(CodecError::WrongSize)
        );
        assert_eq!(
            decode_payload(shape, Encoding::Raw, &[0, 0, 0, 0, 0b0001_0000]),
            Err(CodecError::NonZeroPadding)
        );
        assert_eq!(
            decode_payload(shape, Encoding::DeltaZeroRun, &[0x05, 1, 2]),
            Err(CodecError::TruncatedLiteral)
        );
        assert_eq!(
            decode_payload(shape, Encoding::DeltaZeroRun, &[0x85]),
            Err(CodecError::Overflow)
        );
        assert_eq!(
            decode_payload(shape, Encoding::DeltaZeroRun, &[0x82]),
            Err(CodecError::WrongSize)
        );
        assert_eq!(
            decode_payload(shape, Encoding::DeltaZeroRun, &[]),
            Err(CodecError::WrongSize)
        );
        assert!(decode_payload(shape, Encoding::DeltaZeroRun, &[0x84]).is_ok());
        assert_eq!(Encoding::from_wire(2), None);
    }

    #[test]
    fn budget_matches_rfc_example() {
        // 2 000 kbps at 36 Hz real frames ≈ 6.9 KB per field.
        assert_eq!(budget_bytes_per_field(2_000, 27_777_778), 6_944);
        assert_eq!(budget_bytes_per_field(0, 27_777_778), 0);
    }

    #[test]
    fn budget_rule_coarsens_then_gives_up() {
        let shape = FieldShape::new(2, 40, 30, 16, 2).unwrap();
        let mut rng = XorShift(7);
        let mut field = MotionField::zeroed(shape);
        for eye in 0..2 {
            for by in 0..30 {
                for bx in 0..40 {
                    let v = [(rng.next() % 64) as i8 - 32, (rng.next() % 64) as i8 - 32];
                    field.set(eye, bx, by, v, 3);
                }
            }
        }
        let full = encode_payload(&field, Encoding::DeltaZeroRun).len();
        let fitted = fit_to_budget(&field, full).unwrap();
        assert_eq!((fitted.coarsened, fitted.payload.len()), (0, full));
        let fitted = fit_to_budget(&field, full - 1).unwrap();
        assert_eq!(fitted.coarsened, 1);
        assert_eq!(fitted.field.shape().block_px(), 32);
        assert_eq!(
            decode_payload(
                fitted.field.shape(),
                Encoding::DeltaZeroRun,
                &fitted.payload
            )
            .unwrap(),
            fitted.field
        );
        assert!(fit_to_budget(&field, 10).is_none());
        assert_eq!(MAX_FIELD_PAYLOAD, 64_896);
    }
}
