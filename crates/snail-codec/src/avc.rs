//! Allocation-free framing for explicitly AUD-delimited AVC and HEVC Annex B streams.

use crate::VideoCodec;

/// One byte range containing a complete AVC access unit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AccessUnitRange {
    /// Offset of the Annex B start code for the access-unit delimiter.
    pub offset: usize,
    /// Total bytes through the byte before the next delimiter.
    pub length: usize,
}

/// Fixed-capacity parsed access-unit table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AnnexBTable<const CAPACITY: usize> {
    ranges: [AccessUnitRange; CAPACITY],
    length: usize,
}

impl<const CAPACITY: usize> AnnexBTable<CAPACITY> {
    /// Number of parsed access units.
    pub const fn len(&self) -> usize {
        self.length
    }

    /// Whether no access units were parsed.
    pub const fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// Returns one validated access-unit range.
    pub const fn get(&self, index: usize) -> Option<AccessUnitRange> {
        if index < self.length {
            Some(self.ranges[index])
        } else {
            None
        }
    }

    /// Borrows one access unit from the original byte slice.
    pub fn bytes<'a>(&self, source: &'a [u8], index: usize) -> Option<&'a [u8]> {
        let range = self.get(index)?;
        source.get(range.offset..range.offset.checked_add(range.length)?)
    }
}

/// Rejected AVC Annex B framing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnnexBError {
    /// The stream was empty or did not begin with an Annex B start code.
    MissingInitialStartCode,
    /// A start code had no following NAL header byte.
    TruncatedNalUnit,
    /// Codec data appeared before the first access-unit delimiter NAL.
    MissingInitialAccessUnitDelimiter,
    /// One delimited access unit contained no VCL NAL (types 1 through 5).
    MissingVclNal,
    /// More access units were present than the caller-provided table capacity.
    CapacityExceeded,
}

impl core::fmt::Display for AnnexBError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(match self {
            Self::MissingInitialStartCode => "AVC Annex B stream must begin with a start code",
            Self::TruncatedNalUnit => "AVC Annex B start code has no NAL header",
            Self::MissingInitialAccessUnitDelimiter => {
                "AVC probe stream must begin with an access-unit delimiter"
            }
            Self::MissingVclNal => "AVC access unit contains no VCL NAL",
            Self::CapacityExceeded => "AVC access-unit table capacity exceeded",
        })
    }
}

impl std::error::Error for AnnexBError {}

/// Parses an explicitly AUD-delimited AVC Annex B stream without allocation.
///
/// This intentionally narrow helper is for finite M8 assets and access-unit
/// framing. It does not inspect slice dependencies, replace a general AVC
/// parser, or authorize transport to interpret codec syntax.
pub fn parse_annex_b_access_units<const CAPACITY: usize>(
    bytes: &[u8],
) -> Result<AnnexBTable<CAPACITY>, AnnexBError> {
    parse_annex_b_access_units_for_codec(VideoCodec::Avc, bytes)
}

/// Parses an explicitly AUD-delimited AVC or HEVC Annex B stream without allocation.
pub fn parse_annex_b_access_units_for_codec<const CAPACITY: usize>(
    codec: VideoCodec,
    bytes: &[u8],
) -> Result<AnnexBTable<CAPACITY>, AnnexBError> {
    if start_code_length(bytes, 0).is_none() {
        return Err(AnnexBError::MissingInitialStartCode);
    }

    let mut table = AnnexBTable {
        ranges: [AccessUnitRange::default(); CAPACITY],
        length: 0,
    };
    let mut position = 0_usize;
    let mut access_unit_start = None;
    let mut access_unit_has_vcl = false;

    while position < bytes.len() {
        let start_length =
            start_code_length(bytes, position).ok_or(AnnexBError::MissingInitialStartCode)?;
        let header_position = position + start_length;
        let header = *bytes
            .get(header_position)
            .ok_or(AnnexBError::TruncatedNalUnit)?;

        let (is_aud, is_vcl, skip_after) = match codec {
            VideoCodec::Avc => {
                let nal_type = header & 0x1f;
                (nal_type == 9, (1..=5).contains(&nal_type), header_position + 1)
            }
            VideoCodec::Hevc => {
                let _header2 = *bytes
                    .get(header_position + 1)
                    .ok_or(AnnexBError::TruncatedNalUnit)?;
                let nal_type = (header >> 1) & 0x3f;
                (
                    nal_type == 35,
                    nal_type <= 9 || (16..=21).contains(&nal_type),
                    header_position + 2,
                )
            }
        };

        if is_aud {
            if let Some(start) = access_unit_start {
                if !access_unit_has_vcl {
                    return Err(AnnexBError::MissingVclNal);
                }
                push_range(&mut table, start, position - start)?;
            }
            access_unit_start = Some(position);
            access_unit_has_vcl = false;
        } else if access_unit_start.is_none() {
            return Err(AnnexBError::MissingInitialAccessUnitDelimiter);
        } else if is_vcl {
            access_unit_has_vcl = true;
        }

        position = find_start_code(bytes, skip_after).unwrap_or(bytes.len());
    }

    let start = access_unit_start.ok_or(AnnexBError::MissingInitialAccessUnitDelimiter)?;
    if !access_unit_has_vcl {
        return Err(AnnexBError::MissingVclNal);
    }
    push_range(&mut table, start, bytes.len() - start)?;
    Ok(table)
}

fn push_range<const CAPACITY: usize>(
    table: &mut AnnexBTable<CAPACITY>,
    offset: usize,
    length: usize,
) -> Result<(), AnnexBError> {
    let destination = table
        .ranges
        .get_mut(table.length)
        .ok_or(AnnexBError::CapacityExceeded)?;
    *destination = AccessUnitRange { offset, length };
    table.length += 1;
    Ok(())
}

fn find_start_code(bytes: &[u8], from: usize) -> Option<usize> {
    (from..bytes.len()).find(|position| start_code_length(bytes, *position).is_some())
}

fn start_code_length(bytes: &[u8], position: usize) -> Option<usize> {
    if bytes.get(position..position + 4) == Some(&[0, 0, 0, 1]) {
        Some(4)
    } else if bytes.get(position..position + 3) == Some(&[0, 0, 1]) {
        Some(3)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_UNITS: &[u8] = &[
        0, 0, 0, 1, 9, 0xf0, 0, 0, 1, 5, 1, 2, 3, 0, 0, 0, 1, 9, 0xf0, 0, 0, 1, 1, 4, 5,
    ];

    #[test]
    fn aud_delimited_units_are_borrowed_without_copying() {
        let table = parse_annex_b_access_units::<2>(TWO_UNITS).unwrap();
        assert_eq!(table.len(), 2);
        assert_eq!(table.bytes(TWO_UNITS, 0), Some(&TWO_UNITS[..13]));
        assert_eq!(table.bytes(TWO_UNITS, 1), Some(&TWO_UNITS[13..]));
    }

    #[test]
    fn malformed_and_over_capacity_streams_are_rejected() {
        assert_eq!(
            parse_annex_b_access_units::<2>(&[0, 0, 1]),
            Err(AnnexBError::TruncatedNalUnit)
        );
        assert_eq!(
            parse_annex_b_access_units::<1>(TWO_UNITS),
            Err(AnnexBError::CapacityExceeded)
        );
        assert_eq!(
            parse_annex_b_access_units::<1>(&[0, 0, 1, 9, 0xf0]),
            Err(AnnexBError::MissingVclNal)
        );
    }

    #[test]
    fn hevc_aud_delimited_idr_and_p_units_parse_cleanly() {
        // AUD(35): 0x46,0x01; VPS(32): 0x40,0x01; SPS(33): 0x42,0x01; PPS(34): 0x44,0x01;
        // IDR_W_RADL(19): 0x26,0x01; TRAIL_R(1): 0x02,0x01
        let hevc: &[u8] = &[
            0, 0, 0, 1, 0x46, 0x01, 0x50, // AUD
            0, 0, 0, 1, 0x40, 0x01, 0x0c, // VPS
            0, 0, 0, 1, 0x42, 0x01, 0x01, // SPS
            0, 0, 0, 1, 0x44, 0x01, 0xc0, // PPS
            0, 0, 0, 1, 0x26, 0x01, 0xaf, // IDR
            0, 0, 0, 1, 0x46, 0x01, 0x50, // AUD 2
            0, 0, 0, 1, 0x02, 0x01, 0xd0, // TRAIL_R
        ];
        let table = parse_annex_b_access_units_for_codec::<2>(VideoCodec::Hevc, hevc).unwrap();
        assert_eq!(table.len(), 2);
        assert_eq!(table.bytes(hevc, 0), Some(&hevc[..35]));
        assert_eq!(table.bytes(hevc, 1), Some(&hevc[35..]));
    }
}
