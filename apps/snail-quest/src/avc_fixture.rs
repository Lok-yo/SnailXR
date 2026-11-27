//! Reproducible finite AVC fixture and validated access-unit framing.

use snail_codec::{parse_annex_b_access_units, AnnexBError, AnnexBTable};

pub(crate) const ACCESS_UNIT_COUNT: usize = 8;
pub(crate) const BYTES: &[u8] = include_bytes!("../assets/m8_avc_baseline.h264");
// The old fixture's unspecified primaries/transfer made MediaCodec choose
// BT601 on this Quest despite its matrix tag. Prepare the immutable conversion
// from a fully declared BT709 fixture, matching the controlled PC source.
pub(crate) const STEREO_BYTES: &[u8] = include_bytes!("../assets/cal5_avc_sbs_bt709.h264");

pub(crate) fn startup_bytes(stereo: bool) -> &'static [u8] {
    if stereo {
        STEREO_BYTES
    } else {
        BYTES
    }
}

pub(crate) fn access_units() -> Result<AnnexBTable<ACCESS_UNIT_COUNT>, AnnexBError> {
    parse_annex_b_access_units(BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_has_eight_bounded_independent_access_units() {
        for bytes in [startup_bytes(false), startup_bytes(true)] {
            let table = parse_annex_b_access_units::<ACCESS_UNIT_COUNT>(bytes).unwrap();
            assert_eq!(table.len(), ACCESS_UNIT_COUNT);
            for index in 0..table.len() {
                let unit = table.bytes(bytes, index).unwrap();
                assert!(unit.len() <= 64 * 1_024);
                assert!(unit.windows(5).any(|window| {
                    (window[..4] == [0, 0, 0, 1] && window[4] & 0x1f == 5)
                        || (window[1..4] == [0, 0, 1] && window[4] & 0x1f == 5)
                }));
            }
        }
    }
}
