//! Spatial resampling and Contrast Adaptive Sharpening (CAS) helpers + offline filter benchmark.

use core::fmt;

use snail_core::TimestampNs;
use snail_timing::SamplingFilter;

/// Spatial upscaling and sharpening quality preset.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ResampleQuality {
    /// Fast bilinear scaling without sharpening.
    Bilinear,
    /// Bilinear scaling followed by luma Contrast Adaptive Sharpening (CAS).
    BilinearCas,
    /// Separable 4-tap Lanczos-2 (or edge-adaptive) resample plus luma CAS.
    #[default]
    Lanczos2Cas,
    /// Snapdragon Game Super Resolution 1 (edge direction) in the GPU shader.
    /// It has its own fixed sharpening; the offline CPU resampler lacks it.
    Sgsr,
}

impl ResampleQuality {
    /// Stable lowercase identifier for CLI arguments and telemetry logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bilinear => "bilinear",
            Self::BilinearCas => "bilinear-cas",
            Self::Lanczos2Cas => "lanczos",
            Self::Sgsr => "sgsr",
        }
    }
}

/// Maps Auto-DRS sampling recommendations and quality preference to GPU shader parameters.
pub(crate) fn resolve_shader_sampling(
    filter: SamplingFilter,
    quality: ResampleQuality,
    sharpness_mille: u16,
) -> (u32, f32) {
    if filter == SamplingFilter::Bypass || quality == ResampleQuality::Bilinear {
        return (0, 0.0);
    }
    if quality == ResampleQuality::Sgsr {
        return (4, 0.0);
    }
    let clamped = sharpness_mille.min(1_000);
    if clamped == 0 {
        return (0, 0.0);
    }
    let sharpness = f32::from(clamped) / 1_000.0;
    let mode = match (quality, filter) {
        (ResampleQuality::BilinearCas, _)
        | (ResampleQuality::Lanczos2Cas, SamplingFilter::BilinearCas) => 1,
        (ResampleQuality::Lanczos2Cas, SamplingFilter::Lanczos2Cas) => 2,
        (ResampleQuality::Lanczos2Cas, SamplingFilter::EdgeAdaptiveCas) => 3,
        (_, SamplingFilter::Bypass)
        | (ResampleQuality::Bilinear | ResampleQuality::Sgsr, _) => 0,
    };
    (mode, sharpness)
}

/// Bounded counters describing spatial sampling & CAS sharpening activity.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SamplingStats {
    pub frames_processed: u64,
    pub upscaled_frames: u64,
    pub cas_applied_frames: u64,
    pub last_src_width: u32,
    pub last_src_height: u32,
    pub last_dst_width: u32,
    pub last_dst_height: u32,
    pub last_sharpness_mille: u16,
}

/// Validated even-dimension YUV 4:2:0 (I420) frame geometry for offline filter checks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct I420Geometry {
    width: u32,
    height: u32,
}

impl I420Geometry {
    /// Validates even nonzero dimensions (`2..=8192`).
    pub const fn new(width: u32, height: u32) -> Result<Self, SamplingError> {
        if width < 2 || height < 2 || width > 8_192 || height > 8_192 {
            return Err(SamplingError::InvalidDimensions);
        }
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(SamplingError::OddDimensions);
        }
        Ok(Self { width, height })
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub const fn i420_bytes(self) -> usize {
        let w = self.width as usize;
        let h = self.height as usize;
        let y = w * h;
        let uv = (w / 2) * (h / 2);
        y + uv + uv
    }
}

/// CPU-accessible planar I420 frame used by `snail-server sampling-tool` and filter tests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct I420Frame {
    geometry: I420Geometry,
    yuv: Vec<u8>,
    captured_at: Option<TimestampNs>,
}

impl I420Frame {
    /// Builds a validated planar I420 frame.
    pub fn new(
        width: u32,
        height: u32,
        yuv: Vec<u8>,
        captured_at: Option<TimestampNs>,
    ) -> Result<Self, SamplingError> {
        let geometry = I420Geometry::new(width, height)?;
        let expected = geometry.i420_bytes();
        if yuv.len() != expected {
            return Err(SamplingError::BufferLength {
                expected,
                actual: yuv.len(),
            });
        }
        Ok(Self {
            geometry,
            yuv,
            captured_at,
        })
    }

    pub const fn width(&self) -> u32 {
        self.geometry.width
    }

    pub const fn height(&self) -> u32 {
        self.geometry.height
    }

    pub fn yuv(&self) -> &[u8] {
        &self.yuv
    }

    pub const fn captured_at(&self) -> Option<TimestampNs> {
        self.captured_at
    }
}

/// Rejection from [`I420Geometry`] or [`I420Resampler`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SamplingError {
    InvalidDimensions,
    OddDimensions,
    BufferLength {
        expected: usize,
        actual: usize,
    },
    /// The filter has no CPU implementation.
    GpuOnly,
}

impl fmt::Display for SamplingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDimensions => write!(f, "sampling dimensions must be within 2..=8192"),
            Self::OddDimensions => write!(f, "I420 sampling dimensions must be even"),
            Self::BufferLength { expected, actual } => {
                write!(f, "expected {expected} I420 bytes, got {actual}")
            }
            Self::GpuOnly => write!(f, "this filter only runs in the GPU shader"),
        }
    }
}

impl std::error::Error for SamplingError {}

/// Safe-Rust CPU spatial resampler + luma Contrast Adaptive Sharpening (CAS).
#[derive(Clone, Debug, Default)]
pub struct I420Resampler {
    stats: SamplingStats,
}

impl I420Resampler {
    /// Creates a new resampler with zeroed counters.
    pub const fn new() -> Self {
        Self {
            stats: SamplingStats {
                frames_processed: 0,
                upscaled_frames: 0,
                cas_applied_frames: 0,
                last_src_width: 0,
                last_src_height: 0,
                last_dst_width: 0,
                last_dst_height: 0,
                last_sharpness_mille: 0,
            },
        }
    }

    /// Resets bounded counters for a fresh session.
    pub fn reset_stats(&mut self) {
        self.stats = SamplingStats::default();
    }

    /// Returns bounded resampling and CAS statistics.
    pub const fn stats(&self) -> SamplingStats {
        self.stats
    }

    /// Resamples `src` to `dst` and applies luma CAS when `sharpness_mille > 0`.
    pub fn resample_and_sharpen(
        &mut self,
        src: &I420Frame,
        dst: I420Geometry,
        quality: ResampleQuality,
        sharpness_mille: u16,
    ) -> Result<I420Frame, SamplingError> {
        if quality == ResampleQuality::Sgsr {
            return Err(SamplingError::GpuOnly);
        }
        let src_cfg = I420Geometry::new(src.width(), src.height())?;
        if src.yuv().len() != src_cfg.i420_bytes() {
            return Err(SamplingError::BufferLength {
                expected: src_cfg.i420_bytes(),
                actual: src.yuv().len(),
            });
        }

        let sw = src.width() as usize;
        let sh = src.height() as usize;
        let dw = dst.width() as usize;
        let dh = dst.height() as usize;
        let sharpness = sharpness_mille.min(1_000);
        let apply_cas = sharpness > 0 && quality != ResampleQuality::Bilinear;
        let same_geometry = sw == dw && sh == dh;

        self.stats.frames_processed = self.stats.frames_processed.saturating_add(1);
        self.stats.last_src_width = src.width();
        self.stats.last_src_height = src.height();
        self.stats.last_dst_width = dst.width();
        self.stats.last_dst_height = dst.height();
        self.stats.last_sharpness_mille = if apply_cas { sharpness } else { 0 };

        if same_geometry && !apply_cas {
            return I420Frame::new(
                dst.width(),
                dst.height(),
                src.yuv().to_vec(),
                src.captured_at(),
            );
        }

        let s_luma_len = sw * sh;
        let s_chroma_len = (sw / 2) * (sh / 2);
        let s_y = &src.yuv()[..s_luma_len];
        let s_u = &src.yuv()[s_luma_len..s_luma_len + s_chroma_len];
        let s_v = &src.yuv()[s_luma_len + s_chroma_len..];

        let mut out = vec![0_u8; dst.i420_bytes()];
        let d_luma_len = dw * dh;
        let d_chroma_len = (dw / 2) * (dh / 2);

        if same_geometry {
            out.copy_from_slice(src.yuv());
        } else {
            self.stats.upscaled_frames = self.stats.upscaled_frames.saturating_add(1);
            let (d_y, d_chroma) = out.split_at_mut(d_luma_len);
            let (d_u, d_v) = d_chroma.split_at_mut(d_chroma_len);

            match quality {
                ResampleQuality::Lanczos2Cas => resize_plane_lanczos2(s_y, sw, sh, d_y, dw, dh),
                ResampleQuality::Bilinear | ResampleQuality::BilinearCas => {
                    resize_plane_bilinear(s_y, sw, sh, d_y, dw, dh);
                }
                ResampleQuality::Sgsr => unreachable!("rejected above"),
            }
            resize_plane_bilinear(s_u, sw / 2, sh / 2, d_u, dw / 2, dh / 2);
            resize_plane_bilinear(s_v, sw / 2, sh / 2, d_v, dw / 2, dh / 2);
        }

        if apply_cas {
            self.stats.cas_applied_frames = self.stats.cas_applied_frames.saturating_add(1);
            let mut sharpened = vec![0_u8; d_luma_len];
            apply_cas_luma(&out[..d_luma_len], &mut sharpened, dw, dh, sharpness);
            out[..d_luma_len].copy_from_slice(&sharpened);
        }

        I420Frame::new(dst.width(), dst.height(), out, src.captured_at())
    }
}

/// Computes the mean horizontal+vertical luma edge gradient for quality checks.
pub fn luma_edge_contrast_score(frame: &I420Frame) -> u64 {
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    if width < 2 || height < 2 {
        return 0;
    }
    let y_plane = &frame.yuv()[..width * height];
    let mut sum = 0_u64;
    let mut count = 0_u64;
    for y in 0..(height - 1) {
        let row = &y_plane[y * width..(y + 1) * width];
        let next_row = &y_plane[(y + 1) * width..(y + 2) * width];
        for x in 0..(width - 1) {
            let dx = u64::from(row[x].abs_diff(row[x + 1]));
            let dy = u64::from(row[x].abs_diff(next_row[x]));
            sum = sum.saturating_add(dx + dy);
            count = count.saturating_add(1);
        }
    }
    sum.saturating_mul(1_000).checked_div(count).unwrap_or(0)
}

struct Tap4 {
    idx: [usize; 4],
    w: [f32; 4],
}

fn build_lanczos2_taps(src_len: usize, dst_len: usize) -> Vec<Tap4> {
    let mut taps = Vec::with_capacity(dst_len);
    for d in 0..dst_len {
        let center = (d as f32 + 0.5) * (src_len as f32) / (dst_len as f32) - 0.5;
        let base = center.floor() as isize;
        let mut idx = [0_usize; 4];
        let mut w = [0.0_f32; 4];
        let mut wsum = 0.0_f32;
        for (k, tap) in (-1_isize..=2_isize).enumerate() {
            idx[k] = (base + tap).clamp(0, (src_len - 1) as isize) as usize;
            let weight = lanczos2(center - (base + tap) as f32);
            w[k] = weight;
            wsum += weight;
        }
        if wsum > 0.0 {
            let inv = 1.0 / wsum;
            for item in &mut w {
                *item *= inv;
            }
        }
        taps.push(Tap4 { idx, w });
    }
    taps
}

fn resize_plane_lanczos2(src: &[u8], sw: usize, sh: usize, dst: &mut [u8], dw: usize, dh: usize) {
    let x_taps = build_lanczos2_taps(sw, dw);
    let y_taps = build_lanczos2_taps(sh, dh);
    let mut horiz = vec![0.0_f32; dw * sh];

    for sy in 0..sh {
        let s_row = &src[sy * sw..(sy + 1) * sw];
        let h_row = &mut horiz[sy * dw..(sy + 1) * dw];
        for (out_px, tap) in h_row.iter_mut().zip(x_taps.iter()) {
            *out_px = f32::from(s_row[tap.idx[0]]) * tap.w[0]
                + f32::from(s_row[tap.idx[1]]) * tap.w[1]
                + f32::from(s_row[tap.idx[2]]) * tap.w[2]
                + f32::from(s_row[tap.idx[3]]) * tap.w[3];
        }
    }

    for (dy, tap) in y_taps.iter().enumerate() {
        let r0 = &horiz[tap.idx[0] * dw..(tap.idx[0] + 1) * dw];
        let r1 = &horiz[tap.idx[1] * dw..(tap.idx[1] + 1) * dw];
        let r2 = &horiz[tap.idx[2] * dw..(tap.idx[2] + 1) * dw];
        let r3 = &horiz[tap.idx[3] * dw..(tap.idx[3] + 1) * dw];
        let d_row = &mut dst[dy * dw..(dy + 1) * dw];
        for dx in 0..dw {
            let acc = r0[dx] * tap.w[0] + r1[dx] * tap.w[1] + r2[dx] * tap.w[2] + r3[dx] * tap.w[3];
            d_row[dx] = acc.round().clamp(0.0, 255.0) as u8;
        }
    }
}

struct Tap2 {
    i0: usize,
    i1: usize,
    w1: f32,
}

fn build_bilinear_taps(src_len: usize, dst_len: usize) -> Vec<Tap2> {
    let mut taps = Vec::with_capacity(dst_len);
    for d in 0..dst_len {
        let sf = ((d as f32 + 0.5) * (src_len as f32) / (dst_len as f32) - 0.5)
            .clamp(0.0, (src_len - 1) as f32);
        let i0 = sf.floor() as usize;
        let i1 = (i0 + 1).min(src_len - 1);
        let w1 = sf - (i0 as f32);
        taps.push(Tap2 { i0, i1, w1 });
    }
    taps
}

fn resize_plane_bilinear(src: &[u8], sw: usize, sh: usize, dst: &mut [u8], dw: usize, dh: usize) {
    let x_taps = build_bilinear_taps(sw, dw);
    let y_taps = build_bilinear_taps(sh, dh);
    for (dy, yt) in y_taps.iter().enumerate() {
        let row0 = &src[yt.i0 * sw..(yt.i0 + 1) * sw];
        let row1 = &src[yt.i1 * sw..(yt.i1 + 1) * sw];
        let d_row = &mut dst[dy * dw..(dy + 1) * dw];
        for (out_px, xt) in d_row.iter_mut().zip(x_taps.iter()) {
            let p00 = f32::from(row0[xt.i0]);
            let p10 = f32::from(row0[xt.i1]);
            let p01 = f32::from(row1[xt.i0]);
            let p11 = f32::from(row1[xt.i1]);
            let top = p00 + (p10 - p00) * xt.w1;
            let bot = p01 + (p11 - p01) * xt.w1;
            *out_px = (top + (bot - top) * yt.w1).round().clamp(0.0, 255.0) as u8;
        }
    }
}

fn lanczos2(x: f32) -> f32 {
    let ax = x.abs();
    if ax < 1.0e-5 {
        1.0
    } else if ax >= 2.0 {
        0.0
    } else {
        let pix = core::f32::consts::PI * ax;
        (pix.sin() / pix) * ((pix * 0.5).sin() / (pix * 0.5))
    }
}

/// Applies Contrast Adaptive Sharpening (CAS) across the luma plane.
fn apply_cas_luma(src: &[u8], dst: &mut [u8], width: usize, height: usize, sharpness_mille: u16) {
    if width < 3 || height < 3 || sharpness_mille == 0 {
        dst.copy_from_slice(src);
        return;
    }
    let peak = -1.0_f32 / (8.0_f32 - 3.0_f32 * (f32::from(sharpness_mille) / 1_000.0_f32));

    for y in 0..height {
        let ym = y.saturating_sub(1);
        let yp = (y + 1).min(height - 1);
        for x in 0..width {
            let xm = x.saturating_sub(1);
            let xp = (x + 1).min(width - 1);

            let c = f32::from(src[y * width + x]) / 255.0;
            let n = f32::from(src[ym * width + x]) / 255.0;
            let s = f32::from(src[yp * width + x]) / 255.0;
            let w = f32::from(src[y * width + xm]) / 255.0;
            let e = f32::from(src[y * width + xp]) / 255.0;

            let min_l = c.min(n).min(s).min(w).min(e);
            let max_l = c.max(n).max(s).max(w).max(e);
            let dist = min_l.min(1.0 - max_l);
            let amp = if max_l > 1.0e-5 {
                (dist / max_l).clamp(0.0, 1.0).sqrt()
            } else {
                0.0
            };
            let weight = amp * peak;
            let out = ((n + s + w + e) * weight + c) / (1.0 + 4.0 * weight);
            dst[y * width + x] = (out.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use snail_core::{ClockDomain, TimestampNs};

    use super::*;

    #[test]
    fn identity_without_cas_preserves_frame_and_timestamp() {
        let cfg = I420Geometry::new(64, 64).unwrap();
        let ts = Some(TimestampNs::new(ClockDomain::Pc, 42_000_000));
        let src = I420Frame::new(64, 64, vec![120_u8; cfg.i420_bytes()], ts).unwrap();
        let mut resampler = I420Resampler::new();
        let out = resampler
            .resample_and_sharpen(&src, cfg, ResampleQuality::Lanczos2Cas, 0)
            .unwrap();
        assert_eq!(out, src);
        assert_eq!(resampler.stats().frames_processed, 1);
        assert_eq!(resampler.stats().upscaled_frames, 0);
        assert_eq!(resampler.stats().cas_applied_frames, 0);
    }

    #[test]
    fn lanczos2_cas_upscale_improves_edge_contrast_over_bilinear() {
        let src_cfg = I420Geometry::new(224, 126).unwrap();
        let dst_cfg = I420Geometry::new(320, 180).unwrap();
        let mut yuv = vec![128_u8; src_cfg.i420_bytes()];
        for row in 0..126_usize {
            for col in 0..224_usize {
                let checker = ((row / 8) ^ (col / 8)) & 1;
                yuv[row * 224 + col] = if checker == 0 { 45 } else { 205 };
            }
        }
        let src = I420Frame::new(224, 126, yuv, None).unwrap();

        let mut bilin = I420Resampler::new();
        let out_bilin = bilin
            .resample_and_sharpen(&src, dst_cfg, ResampleQuality::Bilinear, 0)
            .unwrap();

        let mut cas = I420Resampler::new();
        let out_cas = cas
            .resample_and_sharpen(&src, dst_cfg, ResampleQuality::Lanczos2Cas, 500)
            .unwrap();

        assert_eq!(out_cas.yuv().len(), dst_cfg.i420_bytes());
        assert!(
            luma_edge_contrast_score(&out_cas) > luma_edge_contrast_score(&out_bilin),
            "Lanczos2+CAS should produce sharper edges than plain bilinear"
        );
        assert_eq!(cas.stats().upscaled_frames, 1);
        assert_eq!(cas.stats().cas_applied_frames, 1);
    }

    #[test]
    fn resolve_shader_sampling_maps_quality_and_bypass() {
        assert_eq!(
            resolve_shader_sampling(SamplingFilter::Bypass, ResampleQuality::Lanczos2Cas, 0),
            (0, 0.0)
        );
        assert_eq!(
            resolve_shader_sampling(SamplingFilter::Lanczos2Cas, ResampleQuality::Bilinear, 450),
            (0, 0.0)
        );
        assert_eq!(
            resolve_shader_sampling(
                SamplingFilter::Lanczos2Cas,
                ResampleQuality::BilinearCas,
                450
            ),
            (1, 0.45)
        );
        assert_eq!(
            resolve_shader_sampling(
                SamplingFilter::Lanczos2Cas,
                ResampleQuality::Lanczos2Cas,
                450
            ),
            (2, 0.45)
        );
        assert_eq!(
            resolve_shader_sampling(
                SamplingFilter::EdgeAdaptiveCas,
                ResampleQuality::Lanczos2Cas,
                750
            ),
            (3, 0.75)
        );
        for filter in [
            SamplingFilter::BilinearCas,
            SamplingFilter::Lanczos2Cas,
            SamplingFilter::EdgeAdaptiveCas,
        ] {
            for sharpness in [0, 450] {
                assert_eq!(
                    resolve_shader_sampling(filter, ResampleQuality::Sgsr, sharpness),
                    (4, 0.0)
                );
            }
        }
        assert_eq!(
            resolve_shader_sampling(SamplingFilter::Bypass, ResampleQuality::Sgsr, 450),
            (0, 0.0)
        );
    }

    #[test]
    fn sgsr_cpu_resampler_returns_gpu_only() {
        let cfg = I420Geometry::new(64, 64).unwrap();
        let src = I420Frame::new(64, 64, vec![120_u8; cfg.i420_bytes()], None).unwrap();
        let mut resampler = I420Resampler::new();
        assert_eq!(
            resampler.resample_and_sharpen(&src, cfg, ResampleQuality::Sgsr, 450),
            Err(SamplingError::GpuOnly)
        );
        assert_eq!(resampler.stats().frames_processed, 0);
    }
}
