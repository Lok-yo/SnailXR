//! Own ISO-BMFF / QuickTime writer for clips: one video track (H.264 or
//! HEVC, no B-frames) and up to two PCM16 audio tracks.
//!
//! The file is written to `<path>.part` and renamed when complete, so a
//! finished name never points at a partial file. Media data comes first,
//! interleaved per second, and the `moov` box last; 64-bit chunk offsets are
//! always used.

use std::fs::{self, File};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::audio::assemble;
use crate::nal::{append_length_prefixed, ParameterSets, VideoCodec};
use crate::ring::{AudioFormat, ClipSnapshot};

/// Container flavour.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Container {
    /// QuickTime `.mov`: video plus PCM audio (`sowt`).
    Mov,
    /// ISO `.mp4`: video only (PCM audio is not portable in MP4).
    Mp4,
}

/// What to write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClipFileConfig {
    /// Container flavour.
    pub container: Container,
    /// Video codec of the samples.
    pub codec: VideoCodec,
    /// Coded picture width.
    pub width: u16,
    /// Coded picture height.
    pub height: u16,
}

/// What was written.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClipInfo {
    /// Final file path.
    pub path: PathBuf,
    /// Clip length in milliseconds.
    pub duration_ms: u64,
    /// File size in bytes.
    pub bytes: u64,
    /// Video samples written.
    pub video_frames: usize,
}

const VIDEO_TIMESCALE: u32 = 90_000;
const MOVIE_TIMESCALE: u32 = 1_000;

struct VideoTrack {
    durations: Vec<u32>,
    sizes: Vec<u32>,
    offsets: Vec<u64>,
    sync: Vec<u32>,
}

struct AudioTrack {
    format: AudioFormat,
    frames: u64,
    /// `(offset, frames)` per chunk.
    chunks: Vec<(u64, u32)>,
}

/// Writes `clip` to `path` (through `<path>.part`).
pub fn write_clip(
    path: &Path,
    clip: &ClipSnapshot,
    config: ClipFileConfig,
) -> io::Result<ClipInfo> {
    let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidInput, what.to_owned());
    let first = clip
        .video
        .first()
        .ok_or_else(|| invalid("clip has no video"))?;
    if !first.keyframe {
        return Err(invalid("clip does not start with a keyframe"));
    }
    let sets = ParameterSets::from_access_unit(config.codec, &first.data);
    let decoder_config = sets
        .decoder_config(config.codec)
        .map_err(|e| invalid(&e.to_string()))?;
    let audio_tracks: Vec<(AudioFormat, Vec<i16>)> = match config.container {
        Container::Mp4 => Vec::new(),
        Container::Mov => {
            let mut tracks = Vec::new();
            for (format, chunks) in clip.audio_formats.iter().zip(&clip.audio) {
                let Some(format) = *format else {
                    continue;
                };
                if format.sample_rate == 0
                    || format.sample_rate > u32::from(u16::MAX)
                    || format.channels == 0
                    || format.channels > 2
                {
                    return Err(invalid("unsupported audio track format"));
                }
                tracks.push((format, assemble(chunks, format, clip.start_ns, clip.end_ns)));
            }
            tracks
        }
    };

    let part = part_path(path);
    let result = write_file(&part, clip, config, &decoder_config, &audio_tracks);
    match result {
        Ok((bytes, video_frames)) => {
            if let Err(err) = fs::rename(&part, path) {
                let _ = fs::remove_file(&part);
                return Err(err);
            }
            Ok(ClipInfo {
                path: path.to_path_buf(),
                duration_ms: clip.duration_ms(),
                bytes,
                video_frames,
            })
        }
        Err(err) => {
            if err.kind() != io::ErrorKind::AlreadyExists {
                let _ = fs::remove_file(&part);
            }
            Err(err)
        }
    }
}

/// `<path>.part`.
pub fn part_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

fn write_file(
    part: &Path,
    clip: &ClipSnapshot,
    config: ClipFileConfig,
    decoder_config: &[u8],
    audio_tracks: &[(AudioFormat, Vec<i16>)],
) -> io::Result<(u64, usize)> {
    let file = File::options().write(true).create_new(true).open(part)?;
    let mut out = BufWriter::with_capacity(1 << 20, file);

    let ftyp = ftyp(config.container, config.codec);
    out.write_all(&ftyp)?;
    let mdat_at = ftyp.len() as u64;
    // 64-bit mdat header, size patched at the end.
    out.write_all(&1_u32.to_be_bytes())?;
    out.write_all(b"mdat")?;
    out.write_all(&0_u64.to_be_bytes())?;
    let mut pos = mdat_at + 16;

    let mut video = VideoTrack {
        durations: Vec::with_capacity(clip.video.len()),
        sizes: Vec::with_capacity(clip.video.len()),
        offsets: Vec::with_capacity(clip.video.len()),
        sync: Vec::new(),
    };
    let mut audio: Vec<AudioTrack> = audio_tracks
        .iter()
        .map(|(format, pcm)| AudioTrack {
            format: *format,
            frames: (pcm.len() / usize::from(format.channels.max(1))) as u64,
            chunks: Vec::new(),
        })
        .collect();
    let mut audio_written = vec![0_usize; audio.len()];
    let mut sample = Vec::new();
    let to_ticks = |ns: u64| (u128::from(ns) * u128::from(VIDEO_TIMESCALE) / 1_000_000_000) as u64;

    // Interleave one second of video, then the audio of that second.
    let mut second_end = clip.start_ns.saturating_add(1_000_000_000);
    for (i, s) in clip.video.iter().enumerate() {
        while s.pts_ns >= second_end {
            pos = write_audio_until(
                &mut out,
                pos,
                audio_tracks,
                &mut audio,
                &mut audio_written,
                second_end.saturating_sub(clip.start_ns),
            )?;
            let next_second = second_end.saturating_add(1_000_000_000);
            if next_second == second_end {
                break;
            }
            second_end = next_second;
        }
        sample.clear();
        let len = append_length_prefixed(config.codec, &s.data, &mut sample);
        if len == 0 {
            continue;
        }
        out.write_all(&sample)?;
        video.offsets.push(pos);
        video
            .sizes
            .push(u32::try_from(len).map_err(|_| io::Error::other("sample too large"))?);
        pos += len as u64;
        if s.keyframe {
            video.sync.push(video.sizes.len() as u32);
        }
        let next = clip.video.get(i + 1).map_or(clip.end_ns, |n| n.pts_ns);
        let start = to_ticks(s.pts_ns.saturating_sub(clip.start_ns));
        let end = to_ticks(
            next.max(s.pts_ns.saturating_add(1))
                .saturating_sub(clip.start_ns),
        );
        video
            .durations
            .push(u32::try_from(end.saturating_sub(start).max(1)).unwrap_or(u32::MAX));
    }
    if video.sizes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "clip contains no non-empty video samples",
        ));
    }
    pos = write_audio_until(
        &mut out,
        pos,
        audio_tracks,
        &mut audio,
        &mut audio_written,
        u64::MAX,
    )?;

    let movie_ms = clip.duration_ms().max(1);
    let moov = moov(config, decoder_config, &video, &audio, movie_ms);
    out.write_all(&moov)?;
    let total = pos + moov.len() as u64;
    let mut file = out.into_inner().map_err(|e| e.into_error())?;
    file.seek(SeekFrom::Start(mdat_at + 8))?;
    file.write_all(&(pos - mdat_at).to_be_bytes())?;
    file.sync_all()?;
    Ok((total, video.sizes.len()))
}

/// Writes the audio of every track up to `until_ns` after the clip start in
/// chunks of at most one second.
fn write_audio_until(
    out: &mut impl Write,
    mut pos: u64,
    pcm: &[(AudioFormat, Vec<i16>)],
    tracks: &mut [AudioTrack],
    written: &mut [usize],
    until_ns: u64,
) -> io::Result<u64> {
    for ((track, (format, data)), done) in tracks.iter_mut().zip(pcm).zip(written.iter_mut()) {
        let channels = usize::from(format.channels.max(1));
        let rate = u64::from(format.sample_rate);
        let until_frames = if until_ns == u64::MAX {
            data.len() / channels
        } else {
            ((u128::from(until_ns) * u128::from(rate) / 1_000_000_000) as usize)
                .min(data.len() / channels)
        };
        while *done < until_frames {
            let frames = (until_frames - *done).min(format.sample_rate.max(1) as usize);
            let samples = &data[*done * channels..(*done + frames) * channels];
            let mut bytes = Vec::with_capacity(samples.len() * 2);
            for value in samples {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            out.write_all(&bytes)?;
            track.chunks.push((pos, frames as u32));
            pos += bytes.len() as u64;
            *done += frames;
        }
    }
    Ok(pos)
}

fn ftyp(container: Container, codec: VideoCodec) -> Vec<u8> {
    let mut b = Boxes::new();
    b.open(b"ftyp");
    match container {
        Container::Mov => {
            b.raw(b"qt  ");
            b.u32(0x200);
            b.raw(b"qt  ");
        }
        Container::Mp4 => {
            b.raw(b"isom");
            b.u32(0x200);
            let codec_brand = match codec {
                VideoCodec::H264 => b"avc1",
                VideoCodec::Hevc => b"hvc1",
                VideoCodec::Av1 => b"av01",
            };
            for brand in [b"isom", b"iso2", codec_brand, b"mp41"] {
                b.raw(brand);
            }
        }
    }
    b.close();
    b.buf
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn moov(
    config: ClipFileConfig,
    decoder_config: &[u8],
    video: &VideoTrack,
    audio: &[AudioTrack],
    movie_ms: u64,
) -> Vec<u8> {
    let mut b = Boxes::new();
    b.open(b"moov");
    b.full(b"mvhd", 0, 0);
    b.u32(0); // creation
    b.u32(0); // modification
    b.u32(MOVIE_TIMESCALE);
    b.u32(movie_ms as u32);
    b.u32(0x0001_0000); // rate 1.0
    b.u16(0x0100); // volume 1.0
    b.zeros(10);
    for m in MATRIX {
        b.u32(m);
    }
    b.zeros(24);
    b.u32(2 + audio.len() as u32); // next track id
    b.close();

    let video_ticks: u64 = video.durations.iter().map(|d| u64::from(*d)).sum();
    video_trak(&mut b, config, decoder_config, video, video_ticks, movie_ms);
    for (i, track) in audio.iter().enumerate() {
        audio_trak(&mut b, config.container, track, i as u32 + 2, movie_ms);
    }
    b.close();
    b.buf
}

fn tkhd(b: &mut Boxes, track_id: u32, duration_ms: u64, volume: u16, size: (u16, u16)) {
    b.full(b"tkhd", 0, 0x3);
    b.u32(0);
    b.u32(0);
    b.u32(track_id);
    b.u32(0);
    b.u32(duration_ms as u32);
    b.zeros(8);
    b.u16(0); // layer
    b.u16(0); // alternate group
    b.u16(volume);
    b.u16(0);
    for m in MATRIX {
        b.u32(m);
    }
    b.u32(u32::from(size.0) << 16);
    b.u32(u32::from(size.1) << 16);
    b.close();
}

fn mdhd_hdlr(
    b: &mut Boxes,
    container: Container,
    timescale: u32,
    duration: u64,
    handler: &[u8; 4],
) {
    b.full(b"mdhd", 0, 0);
    b.u32(0);
    b.u32(0);
    b.u32(timescale);
    b.u32(u32::try_from(duration).unwrap_or(u32::MAX));
    b.u16(0x55c4); // "und"
    b.u16(0);
    b.close();
    b.full(b"hdlr", 0, 0);
    match container {
        Container::Mov => b.raw(b"mhlr"),
        Container::Mp4 => b.u32(0),
    }
    b.raw(handler);
    b.zeros(12);
    b.u8(0); // empty name
    b.close();
}

fn dinf(b: &mut Boxes) {
    b.open(b"dinf");
    b.full(b"dref", 0, 0);
    b.u32(1);
    b.full(b"url ", 0, 1);
    b.close();
    b.close();
    b.close();
}

fn co64(b: &mut Boxes, offsets: impl ExactSizeIterator<Item = u64>) {
    b.full(b"co64", 0, 0);
    b.u32(offsets.len() as u32);
    for offset in offsets {
        b.u64(offset);
    }
    b.close();
}

fn video_trak(
    b: &mut Boxes,
    config: ClipFileConfig,
    decoder_config: &[u8],
    video: &VideoTrack,
    ticks: u64,
    movie_ms: u64,
) {
    b.open(b"trak");
    tkhd(b, 1, movie_ms, 0, (config.width, config.height));
    b.open(b"mdia");
    mdhd_hdlr(b, config.container, VIDEO_TIMESCALE, ticks, b"vide");
    b.open(b"minf");
    b.full(b"vmhd", 0, 1);
    b.zeros(8);
    b.close();
    dinf(b);
    b.open(b"stbl");

    b.full(b"stsd", 0, 0);
    b.u32(1);
    let (entry, config_box): (&[u8; 4], &[u8; 4]) = match config.codec {
        VideoCodec::H264 => (b"avc1", b"avcC"),
        VideoCodec::Hevc => (b"hvc1", b"hvcC"),
        VideoCodec::Av1 => (b"av01", b"av1C"),
    };
    b.open(entry);
    b.zeros(6);
    b.u16(1); // data reference index
    b.zeros(16);
    b.u16(config.width);
    b.u16(config.height);
    b.u32(0x0048_0000);
    b.u32(0x0048_0000);
    b.u32(0);
    b.u16(1); // frame count
    let mut name = [0_u8; 32];
    let label = b"SnailXR";
    name[0] = label.len() as u8;
    name[1..=label.len()].copy_from_slice(label);
    b.raw(&name);
    b.u16(0x0018);
    b.u16(0xffff);
    b.open(config_box);
    b.raw(decoder_config);
    b.close();
    b.close();
    b.close();

    // stts: run-length frame durations.
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in &video.durations {
        match runs.last_mut() {
            Some((count, delta)) if *delta == d => *count += 1,
            _ => runs.push((1, d)),
        }
    }
    b.full(b"stts", 0, 0);
    b.u32(runs.len() as u32);
    for (count, delta) in runs {
        b.u32(count);
        b.u32(delta);
    }
    b.close();
    b.full(b"stss", 0, 0);
    b.u32(video.sync.len() as u32);
    for &s in &video.sync {
        b.u32(s);
    }
    b.close();
    b.full(b"stsz", 0, 0);
    b.u32(0);
    b.u32(video.sizes.len() as u32);
    for &s in &video.sizes {
        b.u32(s);
    }
    b.close();
    // One sample per chunk.
    b.full(b"stsc", 0, 0);
    b.u32(1);
    b.u32(1);
    b.u32(1);
    b.u32(1);
    b.close();
    co64(b, video.offsets.iter().copied());
    b.close(); // stbl
    b.close(); // minf
    b.close(); // mdia
    b.close(); // trak
}

fn audio_trak(b: &mut Boxes, container: Container, track: &AudioTrack, id: u32, movie_ms: u64) {
    let format = track.format;
    b.open(b"trak");
    tkhd(b, id, movie_ms, 0x0100, (0, 0));
    b.open(b"mdia");
    mdhd_hdlr(b, container, format.sample_rate, track.frames, b"soun");
    b.open(b"minf");
    b.full(b"smhd", 0, 0);
    b.u32(0);
    b.close();
    dinf(b);
    b.open(b"stbl");
    b.full(b"stsd", 0, 0);
    b.u32(1);
    b.open(b"sowt");
    b.zeros(6);
    b.u16(1);
    b.u16(0); // version
    b.u16(0); // revision
    b.u32(0); // vendor
    b.u16(format.channels);
    b.u16(16);
    b.u16(0); // compression id
    b.u16(0); // packet size
    b.u32(format.sample_rate << 16);
    b.close();
    b.close();
    // One sample = one frame.
    b.full(b"stts", 0, 0);
    if track.frames == 0 {
        b.u32(0);
    } else {
        b.u32(1);
        b.u32(u32::try_from(track.frames).unwrap_or(u32::MAX));
        b.u32(1);
    }
    b.close();
    b.full(b"stsz", 0, 0);
    b.u32(u32::from(format.channels) * 2);
    b.u32(track.frames as u32);
    b.close();
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for (i, &(_, frames)) in track.chunks.iter().enumerate() {
        if runs.last().is_none_or(|&(_, f)| f != frames) {
            runs.push((i as u32 + 1, frames));
        }
    }
    b.full(b"stsc", 0, 0);
    b.u32(runs.len() as u32);
    for (first_chunk, frames) in runs {
        b.u32(first_chunk);
        b.u32(frames);
        b.u32(1);
    }
    b.close();
    co64(b, track.chunks.iter().map(|&(offset, _)| offset));
    b.close(); // stbl
    b.close(); // minf
    b.close(); // mdia
    b.close(); // trak
}

/// Box builder with nested size patching.
struct Boxes {
    buf: Vec<u8>,
    open: Vec<usize>,
}

impl Boxes {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(4_096),
            open: Vec::new(),
        }
    }
    fn open(&mut self, kind: &[u8; 4]) {
        self.open.push(self.buf.len());
        self.buf.extend_from_slice(&[0; 4]);
        self.buf.extend_from_slice(kind);
    }
    fn full(&mut self, kind: &[u8; 4], version: u8, flags: u32) {
        self.open(kind);
        self.u32((u32::from(version) << 24) | (flags & 0x00ff_ffff));
    }
    fn close(&mut self) {
        let start = self.open.pop().expect("balanced boxes");
        let size = (self.buf.len() - start) as u32;
        self.buf[start..start + 4].copy_from_slice(&size.to_be_bytes());
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn raw(&mut self, v: &[u8]) {
        self.buf.extend_from_slice(v);
    }
    fn zeros(&mut self, n: usize) {
        self.buf.resize(self.buf.len() + n, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boxes_patch_nested_sizes() {
        let mut b = Boxes::new();
        b.open(b"moov");
        b.full(b"mvhd", 0, 0);
        b.u32(7);
        b.close();
        b.close();
        assert_eq!(
            b.buf,
            vec![
                0, 0, 0, 24, b'm', b'o', b'o', b'v', 0, 0, 0, 16, b'm', b'v', b'h', b'd', 0, 0, 0,
                0, 0, 0, 0, 7
            ]
        );
    }

    #[test]
    fn part_path_appends_suffix() {
        assert_eq!(
            part_path(Path::new("/x/clip.mov")),
            PathBuf::from("/x/clip.mov.part")
        );
    }
}
