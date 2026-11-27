//! Annex-B access units: NAL splitting, parameter sets and the decoder
//! configuration records of the MP4 sample entries (`avcC`, `hvcC`).

use std::fmt;

/// Video codec of a clip.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum VideoCodec {
    /// H.264 / AVC (`avc1` sample entry).
    H264,
    /// H.265 / HEVC (`hvc1` sample entry).
    Hevc,
    /// AV1, low-overhead OBU stream (`av01` sample entry).
    Av1,
}

/// Why a decoder configuration record could not be built.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConfigError {
    /// No SPS (or, for HEVC, no VPS) was found.
    MissingSps,
    /// No PPS was found.
    MissingPps,
    /// The VPS is missing (HEVC).
    MissingVps,
    /// A parameter set is too short or too long to describe.
    Malformed(&'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSps => write!(f, "no SPS in the clip's first keyframe"),
            Self::MissingPps => write!(f, "no PPS in the clip's first keyframe"),
            Self::MissingVps => write!(f, "no VPS in the clip's first keyframe"),
            Self::Malformed(what) => write!(f, "malformed {what}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Iterates over the NAL units of an Annex-B byte stream (start codes
/// removed, trailing zero bytes of the next 4-byte start code trimmed).
pub fn annexb_nals(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (n, &start) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(data.len(), |next| next - 3);
        while end > start && data[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            nals.push(&data[start..end]);
        }
    }
    nals.into_iter()
}

/// NAL unit type of `nal` for `codec`.
pub fn nal_type(codec: VideoCodec, nal: &[u8]) -> u8 {
    match (codec, nal.first()) {
        (VideoCodec::H264, Some(b)) => b & 0x1f,
        (VideoCodec::Hevc, Some(b)) => (b >> 1) & 0x3f,
        (VideoCodec::Av1, Some(b)) => (b >> 3) & 0x0f,
        (_, None) => 0,
    }
}

const H264_IDR: u8 = 5;
const H264_SPS: u8 = 7;
const H264_PPS: u8 = 8;
const H264_AUD: u8 = 9;
const HEVC_BLA_W_LP: u8 = 16;
const HEVC_CRA: u8 = 21;
const HEVC_VPS: u8 = 32;
const HEVC_SPS: u8 = 33;
const HEVC_PPS: u8 = 34;
const HEVC_AUD: u8 = 35;

/// Whether an access unit is a random access point (IDR, or HEVC IRAP).
pub fn is_keyframe(codec: VideoCodec, au: &[u8]) -> bool {
    if codec == VideoCodec::Av1 {
        return av1_obus(au).any(|obu| {
            matches!(obu.kind, AV1_OBU_FRAME_HEADER | AV1_OBU_FRAME)
                && obu.payload.first().is_some_and(|b| {
                    // show_existing_frame == 0, frame_type == KEY_FRAME (0), show_frame == 1
                    b & 0x80 == 0 && (b >> 5) & 0x03 == 0 && (b >> 4) & 0x01 == 1
                })
        });
    }
    annexb_nals(au).any(|nal| {
        let t = nal_type(codec, nal);
        match codec {
            VideoCodec::H264 => t == H264_IDR,
            VideoCodec::Hevc => (HEVC_BLA_W_LP..=HEVC_CRA).contains(&t),
            VideoCodec::Av1 => false,
        }
    })
}

/// Parameter sets found in an access unit.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ParameterSets {
    /// HEVC video parameter sets.
    pub vps: Vec<Vec<u8>>,
    /// Sequence parameter sets.
    pub sps: Vec<Vec<u8>>,
    /// Picture parameter sets.
    pub pps: Vec<Vec<u8>>,
}

impl ParameterSets {
    /// Collects the (distinct) parameter sets of `au`.
    pub fn from_access_unit(codec: VideoCodec, au: &[u8]) -> Self {
        let mut sets = Self::default();
        if codec == VideoCodec::Av1 {
            // The sequence header OBU, whole, goes in `sps`.
            if let Some(obu) = av1_obus(au).find(|obu| obu.kind == AV1_OBU_SEQUENCE_HEADER) {
                sets.sps.push(obu.bytes.to_vec());
            }
            return sets;
        }
        for nal in annexb_nals(au) {
            let list = match (codec, nal_type(codec, nal)) {
                (VideoCodec::H264, H264_SPS) | (VideoCodec::Hevc, HEVC_SPS) => &mut sets.sps,
                (VideoCodec::H264, H264_PPS) | (VideoCodec::Hevc, HEVC_PPS) => &mut sets.pps,
                (VideoCodec::Hevc, HEVC_VPS) => &mut sets.vps,
                _ => continue,
            };
            if !list.iter().any(|known| known == nal) {
                list.push(nal.to_vec());
            }
        }
        sets
    }

    /// Decoder configuration record of the sample entry (`avcC` or `hvcC`).
    pub fn decoder_config(&self, codec: VideoCodec) -> Result<Vec<u8>, ConfigError> {
        match codec {
            VideoCodec::H264 => self.avcc(),
            VideoCodec::Hevc => self.hvcc(),
            VideoCodec::Av1 => self.av1c(),
        }
    }

    fn avcc(&self) -> Result<Vec<u8>, ConfigError> {
        let sps = self.sps.first().ok_or(ConfigError::MissingSps)?;
        if self.pps.is_empty() {
            return Err(ConfigError::MissingPps);
        }
        if sps.len() < 4 || self.sps.len() > 31 {
            return Err(ConfigError::Malformed("SPS"));
        }
        if self.pps.len() > 255 {
            return Err(ConfigError::Malformed("PPS"));
        }
        let profile = sps[1];
        let mut out = vec![
            1,
            profile,
            sps[2],
            sps[3],
            0xfc | 3,
            0xe0 | self.sps.len() as u8,
        ];
        for set in &self.sps {
            push_u16_prefixed(&mut out, set)?;
        }
        out.push(self.pps.len() as u8);
        for set in &self.pps {
            push_u16_prefixed(&mut out, set)?;
        }
        // High profiles carry the chroma format and bit depths (8-bit 4:2:0).
        if matches!(profile, 100 | 110 | 122 | 144 | 244) {
            out.extend_from_slice(&[0xfc | 1, 0xf8, 0xf8, 0]);
        }
        Ok(out)
    }

    fn hvcc(&self) -> Result<Vec<u8>, ConfigError> {
        let vps = self.vps.first().ok_or(ConfigError::MissingVps)?;
        let sps = self.sps.first().ok_or(ConfigError::MissingSps)?;
        if self.pps.is_empty() {
            return Err(ConfigError::MissingPps);
        }
        let _ = vps;
        // SPS RBSP after the 2-byte NAL header: vps id (4), max sub layers
        // minus one (3), temporal id nesting (1), then the general
        // profile_tier_level (12 bytes).
        let rbsp = remove_emulation_prevention(sps.get(2..).unwrap_or_default());
        if rbsp.len() < 13 {
            return Err(ConfigError::Malformed("HEVC SPS"));
        }
        let max_sub_layers = ((rbsp[0] >> 1) & 0x07) + 1;
        if max_sub_layers > 7 {
            return Err(ConfigError::Malformed("HEVC SPS"));
        }
        let temporal_nesting = rbsp[0] & 0x01;
        let ptl = &rbsp[1..13];
        let mut out = Vec::with_capacity(64);
        out.push(1); // configurationVersion
        out.extend_from_slice(ptl); // profile space/tier/idc, compat (4), constraints (6), level
        out.extend_from_slice(&[0xf0, 0x00]); // min_spatial_segmentation_idc = 0
        out.push(0xfc); // parallelismType = 0
        out.push(0xfc | 1); // chroma_format_idc = 1 (4:2:0)
        out.push(0xf8); // bit_depth_luma_minus8 = 0
        out.push(0xf8); // bit_depth_chroma_minus8 = 0
        out.extend_from_slice(&[0, 0]); // avgFrameRate unknown
                                        // constantFrameRate 0, numTemporalLayers, temporalIdNested, lengthSizeMinusOne 3
        out.push((max_sub_layers << 3) | (temporal_nesting << 2) | 3);
        let arrays = [
            (HEVC_VPS, &self.vps),
            (HEVC_SPS, &self.sps),
            (HEVC_PPS, &self.pps),
        ];
        out.push(arrays.len() as u8);
        for (kind, sets) in arrays {
            out.push(0x80 | kind); // array_completeness = 1
            let count =
                u16::try_from(sets.len()).map_err(|_| ConfigError::Malformed("HEVC set count"))?;
            out.extend_from_slice(&count.to_be_bytes());
            for set in sets {
                push_u16_prefixed(&mut out, set)?;
            }
        }
        Ok(out)
    }
}

impl ParameterSets {
    /// `av1C` (AV1 ISOBMFF binding §2.3) from the sequence header OBU.
    fn av1c(&self) -> Result<Vec<u8>, ConfigError> {
        let obu = self.sps.first().ok_or(ConfigError::MissingSps)?;
        if obu.first().is_none_or(|b| b & 0x02 == 0) {
            return Err(ConfigError::Malformed("AV1 sequence header"));
        }
        let parsed = av1_obus(obu)
            .next()
            .filter(|p| p.kind == AV1_OBU_SEQUENCE_HEADER && p.bytes.len() == obu.len())
            .ok_or(ConfigError::Malformed("AV1 sequence header"))?;
        let seq = Av1SequenceInfo::parse(parsed.payload)
            .ok_or(ConfigError::Malformed("AV1 sequence header"))?;
        let mut out = vec![
            0x81,
            (seq.profile << 5) | (seq.level & 0x1f),
            (seq.tier << 7)
                | (seq.high_bitdepth << 6)
                | (seq.twelve_bit << 5)
                | (seq.mono << 4)
                | (seq.subsampling_x << 3)
                | (seq.subsampling_y << 2)
                | (seq.chroma_sample_position & 0x03),
            0,
        ];
        out.extend_from_slice(obu);
        Ok(out)
    }
}

const AV1_OBU_SEQUENCE_HEADER: u8 = 1;
const AV1_OBU_TEMPORAL_DELIMITER: u8 = 2;
const AV1_OBU_FRAME_HEADER: u8 = 3;
const AV1_OBU_FRAME: u8 = 6;
const AV1_OBU_PADDING: u8 = 15;

/// One OBU of a low-overhead AV1 stream.
#[derive(Clone, Copy, Debug)]
pub struct Av1Obu<'a> {
    /// `obu_type`.
    pub kind: u8,
    /// The whole OBU, header included.
    pub bytes: &'a [u8],
    /// `obu_payload`.
    pub payload: &'a [u8],
}

/// Iterates over the OBUs of a low-overhead stream (supports `obu_has_size_field = 1`,
/// and a final OBU with `obu_has_size_field = 0` per AV1 §5.3.1).
pub fn av1_obus(data: &[u8]) -> impl Iterator<Item = Av1Obu<'_>> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let header = *data.get(at)?;
        // obu_forbidden_bit must be 0.
        if header & 0x80 != 0 {
            return None;
        }
        let extension = header & 0x04 != 0;
        let pos = at + 1 + usize::from(extension);
        if pos > data.len() {
            return None;
        }
        if header & 0x02 == 0 {
            let obu = Av1Obu {
                kind: (header >> 3) & 0x0f,
                bytes: &data[at..],
                payload: &data[pos..],
            };
            at = data.len();
            return Some(obu);
        }
        let mut cur = pos;
        let mut size = 0_u64;
        let mut terminated = false;
        for i in 0..8 {
            let byte = *data.get(cur)?;
            cur += 1;
            size |= u64::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                terminated = true;
                break;
            }
        }
        if !terminated || size > u64::from(u32::MAX) {
            return None;
        }
        let size = usize::try_from(size).ok()?;
        let end = cur.checked_add(size).filter(|&end| end <= data.len())?;
        let obu = Av1Obu {
            kind: (header >> 3) & 0x0f,
            bytes: &data[at..end],
            payload: &data[cur..end],
        };
        at = end;
        Some(obu)
    })
}

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl BitReader<'_> {
    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..n {
            let byte = *self.data.get(self.bit / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - self.bit % 8)) & 1);
            self.bit += 1;
        }
        Some(value)
    }

    fn skip_uvlc(&mut self) -> Option<()> {
        let mut leading = 0_u32;
        while self.bits(1)? == 0 {
            leading += 1;
            if leading >= 32 {
                return Some(());
            }
        }
        if leading > 0 {
            self.bits(leading)?;
        }
        Some(())
    }
}

/// What `av1C` needs from a sequence header.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Av1SequenceInfo {
    profile: u8,
    level: u8,
    tier: u8,
    high_bitdepth: u8,
    twelve_bit: u8,
    mono: u8,
    subsampling_x: u8,
    subsampling_y: u8,
    chroma_sample_position: u8,
}

impl Av1SequenceInfo {
    /// Parses `sequence_header_obu()` up to `color_config()` (AV1 §5.5.1).
    fn parse(payload: &[u8]) -> Option<Self> {
        let mut r = BitReader {
            data: payload,
            bit: 0,
        };
        let mut info = Self {
            profile: r.bits(3)? as u8,
            ..Self::default()
        };
        if info.profile > 2 {
            return None;
        }
        let _still = r.bits(1)?;
        let reduced = r.bits(1)? == 1;
        if reduced {
            info.level = r.bits(5)? as u8;
        } else {
            let mut decoder_model_info_present = false;
            let mut buffer_delay_length = 0_u32;
            if r.bits(1)? == 1 {
                // timing_info() (§5.5.3)
                let _num_units = r.bits(32)?;
                let _time_scale = r.bits(32)?;
                if r.bits(1)? == 1 {
                    r.skip_uvlc()?;
                }
                decoder_model_info_present = r.bits(1)? == 1;
                if decoder_model_info_present {
                    buffer_delay_length = r.bits(5)? + 1;
                    let _num_units_dec = r.bits(32)?;
                    let _buf_removal_len = r.bits(5)?;
                    let _frame_pres_len = r.bits(5)?;
                }
            }
            let initial_display_delay = r.bits(1)? == 1;
            let points = r.bits(5)? + 1;
            for i in 0..points {
                let _idc = r.bits(12)?;
                let level = r.bits(5)? as u8;
                let tier = if level > 7 { r.bits(1)? as u8 } else { 0 };
                if decoder_model_info_present && r.bits(1)? == 1 {
                    let _dec_delay = r.bits(buffer_delay_length)?;
                    let _enc_delay = r.bits(buffer_delay_length)?;
                    let _low_delay = r.bits(1)?;
                }
                if initial_display_delay && r.bits(1)? == 1 {
                    let _delay = r.bits(4)?;
                }
                if i == 0 {
                    info.level = level;
                    info.tier = tier;
                }
            }
        }
        let width_bits = r.bits(4)? + 1;
        let height_bits = r.bits(4)? + 1;
        let _max_w = r.bits(width_bits)?;
        let _max_h = r.bits(height_bits)?;
        if !reduced && r.bits(1)? == 1 {
            let _ = r.bits(7)?; // frame id lengths
        }
        let _ = r.bits(3)?; // 128x128, filter intra, intra edge
        if !reduced {
            let _ = r.bits(4)?; // interintra, masked, warped, dual filter
            let order_hint = r.bits(1)? == 1;
            if order_hint {
                let _ = r.bits(2)?; // jnt comp, ref frame mvs
            }
            let screen_content = if r.bits(1)? == 1 { 2 } else { r.bits(1)? };
            if screen_content > 0 && r.bits(1)? == 0 {
                let _force_integer_mv = r.bits(1)?;
            }
            if order_hint {
                let _ = r.bits(3)?;
            }
        }
        let _ = r.bits(3)?; // superres, cdef, restoration
        info.high_bitdepth = r.bits(1)? as u8;
        if info.profile == 2 && info.high_bitdepth == 1 {
            info.twelve_bit = r.bits(1)? as u8;
        }
        info.mono = if info.profile == 1 {
            0
        } else {
            r.bits(1)? as u8
        };
        let (mut cp, mut tc, mut mc) = (2, 2, 2);
        if r.bits(1)? == 1 {
            cp = r.bits(8)?;
            tc = r.bits(8)?;
            mc = r.bits(8)?;
        }
        if info.mono == 1 {
            info.subsampling_x = 1;
            info.subsampling_y = 1;
            return Some(info);
        }
        if cp == 1 && tc == 13 && mc == 0 {
            return Some(info); // sRGB: 4:4:4
        }
        let _color_range = r.bits(1)?;
        match info.profile {
            0 => (info.subsampling_x, info.subsampling_y) = (1, 1),
            1 => {}
            _ => {
                if info.twelve_bit == 1 {
                    info.subsampling_x = r.bits(1)? as u8;
                    if info.subsampling_x == 1 {
                        info.subsampling_y = r.bits(1)? as u8;
                    }
                } else {
                    info.subsampling_x = 1;
                }
            }
        }
        if info.subsampling_x == 1 && info.subsampling_y == 1 {
            info.chroma_sample_position = r.bits(2)? as u8;
        }
        Some(info)
    }
}

fn push_u16_prefixed(out: &mut Vec<u8>, data: &[u8]) -> Result<(), ConfigError> {
    let len = u16::try_from(data.len()).map_err(|_| ConfigError::Malformed("parameter set"))?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(data);
    Ok(())
}

/// RBSP of a NAL payload: drops the `0x03` of every `00 00 03` sequence.
pub fn remove_emulation_prevention(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &byte in data {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

/// Appends `au` to `out` as 4-byte length-prefixed NAL units, leaving out
/// access unit delimiters and parameter sets (they live in the sample entry).
/// Returns the number of bytes appended.
pub fn append_length_prefixed(codec: VideoCodec, au: &[u8], out: &mut Vec<u8>) -> usize {
    let before = out.len();
    if codec == VideoCodec::Av1 {
        // AV1 samples are the OBUs themselves, without delimiters or padding.
        for obu in av1_obus(au) {
            if !matches!(obu.kind, AV1_OBU_TEMPORAL_DELIMITER | AV1_OBU_PADDING) {
                out.extend_from_slice(obu.bytes);
            }
        }
        return out.len() - before;
    }
    for nal in annexb_nals(au) {
        let skip = match codec {
            VideoCodec::H264 => matches!(nal_type(codec, nal), H264_AUD | H264_SPS | H264_PPS),
            VideoCodec::Hevc => matches!(
                nal_type(codec, nal),
                HEVC_AUD | HEVC_VPS | HEVC_SPS | HEVC_PPS
            ),
            VideoCodec::Av1 => false,
        };
        if skip {
            continue;
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out.len() - before
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5,
        ];
        let nals: Vec<&[u8]> = annexb_nals(&data).collect();
        assert_eq!(nals, vec![&[0x67, 1, 2][..], &[0x68, 3], &[0x65, 4, 5]]);
        assert!(is_keyframe(VideoCodec::H264, &data));
        let sets = ParameterSets::from_access_unit(VideoCodec::H264, &data);
        assert_eq!(sets.sps, vec![vec![0x67, 1, 2]]);
        assert_eq!(sets.pps, vec![vec![0x68, 3]]);
    }

    #[test]
    fn emulation_prevention_is_removed() {
        assert_eq!(
            remove_emulation_prevention(&[0, 0, 3, 1, 0, 0, 3, 0, 0, 0, 3]),
            vec![0, 0, 1, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn length_prefixed_samples_drop_aud_and_parameter_sets() {
        let au = [
            0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 7,
        ];
        let mut out = Vec::new();
        assert_eq!(append_length_prefixed(VideoCodec::H264, &au, &mut out), 6);
        assert_eq!(out, vec![0, 0, 0, 2, 0x65, 7]);
    }

    #[test]
    fn avcc_record_for_high_profile() {
        let sets = ParameterSets {
            vps: Vec::new(),
            sps: vec![vec![0x67, 100, 0, 40, 0xac]],
            pps: vec![vec![0x68, 0xee]],
        };
        let avcc = sets.decoder_config(VideoCodec::H264).unwrap();
        assert_eq!(
            avcc,
            vec![
                1, 100, 0, 40, 0xff, 0xe1, 0, 5, 0x67, 100, 0, 40, 0xac, 1, 0, 2, 0x68, 0xee, 0xfd,
                0xf8, 0xf8, 0
            ]
        );
        assert_eq!(
            ParameterSets::default().decoder_config(VideoCodec::H264),
            Err(ConfigError::MissingSps)
        );
    }

    #[test]
    fn av1_obus_and_av1c_handle_valid_and_malformed_inputs() {
        // Minimal Main profile sequence header OBU (level 5.0 = 12, BT.709 8-bit 4:2:0).
        // Payload from test vector: 000 0 0 0 0 00000 000000000000 01100 0 0000 0000 1 1 0 0 000000 00 0 0 0 0 1 00000001 00000001 00000001 0 00 0 0
        // Easier: build a real bit-packed sequence header payload with a helper.
        fn pack_bits(bits: &[(u32, u8)]) -> Vec<u8> {
            let mut out = Vec::new();
            let mut cur = 0_u8;
            let mut n = 0_u8;
            for &(val, count) in bits {
                for i in (0..count).rev() {
                    cur = (cur << 1) | (((val >> i) & 1) as u8);
                    n += 1;
                    if n == 8 {
                        out.push(cur);
                        cur = 0;
                        n = 0;
                    }
                }
            }
            if n > 0 {
                out.push(cur << (8 - n));
            }
            out
        }
        let seq_payload = pack_bits(&[
            (0, 3),  // profile 0
            (0, 1),  // still
            (0, 1),  // reduced
            (0, 1),  // timing_info_present = 0
            (0, 1),  // initial_display_delay = 0
            (0, 5),  // operating_points_cnt_minus_1 = 0
            (0, 12), // idc
            (12, 5), // level 5.0
            (0, 1),  // tier 0
            (3, 4),  // width_bits_minus_1 = 3
            (3, 4),  // height_bits_minus_1 = 3
            (15, 4), // max_w
            (15, 4), // max_h
            (0, 1),  // frame_id_numbers
            (0, 3),  // 128x128, filter_intra, intra_edge
            (0, 4),  // interintra..dual_filter
            (0, 1),  // order_hint = 0
            (1, 1),  // seq_choose_screen_content
            (1, 1),  // seq_choose_integer_mv
            (0, 3),  // superres, cdef, restoration
            (0, 1),  // high_bitdepth
            (0, 1),  // mono
            (0, 1),  // color_description_present = 0
            (0, 1),  // color_range
            (2, 2),  // chroma_sample_position = 2 (colocated)
        ]);
        let mut seq_obu = vec![(AV1_OBU_SEQUENCE_HEADER << 3) | 0x02, seq_payload.len() as u8];
        seq_obu.extend_from_slice(&seq_payload);

        // Wrap in TD + SequenceHeader + KeyFrame + Padding.
        let mut au = vec![0x12, 0x00]; // TD
        au.extend_from_slice(&seq_obu);
        au.extend_from_slice(&[(AV1_OBU_FRAME << 3) | 0x02, 0x02, 0x10, 0xaa]); // show_frame=1, key
        au.extend_from_slice(&[(AV1_OBU_PADDING << 3) | 0x02, 0x01, 0x00]);
        assert!(is_keyframe(VideoCodec::Av1, &au));

        // Hidden keyframe (show_frame = 0) is not a random-access keyframe.
        let hidden_key = [(AV1_OBU_FRAME << 3) | 0x02, 0x02, 0x00, 0xaa];
        assert!(!is_keyframe(VideoCodec::Av1, &hidden_key));

        let sets = ParameterSets::from_access_unit(VideoCodec::Av1, &au);
        let av1c = sets.decoder_config(VideoCodec::Av1).unwrap();
        assert_eq!(av1c[0], 0x81);
        assert_eq!(av1c[1], 12); // profile 0, level 12
        assert_eq!(av1c[2], (1 << 3) | (1 << 2) | 2); // 4:2:0 + chroma_sample_position 2
        assert_eq!(&av1c[4..], seq_obu.as_slice());

        let mut stripped = Vec::new();
        append_length_prefixed(VideoCodec::Av1, &au, &mut stripped);
        assert_eq!(
            stripped.len(),
            seq_obu.len() + 4
        );

        // Timing info present is skipped cleanly.
        let timed_payload = pack_bits(&[
            (0, 3),
            (0, 1),
            (0, 1),
            (1, 1),      // timing_info_present = 1
            (1, 32),     // num_units
            (60, 32),    // time_scale
            (1, 1),      // equal_picture_interval = 1
            (1, 1),      // uvlc(0) = 1
            (0, 1),      // decoder_model_info_present = 0
            (0, 1),      // initial_display_delay = 0
            (0, 5),      // ops
            (0, 12),
            (13, 5),     // level 5.1
            (0, 1),
            (3, 4),
            (3, 4),
            (15, 4),
            (15, 4),
            (0, 1),
            (0, 3),
            (0, 4),
            (0, 1),
            (1, 1),      // seq_choose_screen_content
            (1, 1),      // seq_choose_integer_mv
            (0, 3),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 2),
        ]);
        let parsed = Av1SequenceInfo::parse(&timed_payload).unwrap();
        assert_eq!(parsed.level, 13);

        // Forbidden bit & unterminated 8-byte LEB128 are rejected.
        assert_eq!(av1_obus(&[0x80 | (1 << 3) | 0x02, 0x01, 0x00]).count(), 0);
        let unterminated = [0x0a, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x00];
        assert_eq!(av1_obus(&unterminated).count(), 0);

        // Final OBU without size field is accepted by av1_obus, rejected by av1c.
        let nosize = [(AV1_OBU_FRAME << 3), 0x10, 0xaa];
        assert_eq!(av1_obus(&nosize).count(), 1);
    }
}
