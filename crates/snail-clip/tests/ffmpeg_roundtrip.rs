//! End-to-end check of the muxer with real encoder output: libx264/libx265
//! streams made by ffmpeg go through the ring, are written as `.mov` with PCM
//! audio, probed and fully decoded by ffprobe/ffmpeg, and remuxed to `.mp4`.
//! Skipped when ffmpeg, ffprobe or the encoders are missing.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use snail_clip::{
    annexb_nals, find_ffmpeg, is_keyframe, nal_type, remux_to_mp4, write_clip, AudioChunk,
    AudioFormat, ClipFileConfig, ClipRing, Container, RingLimits, VideoCodec, VideoSample,
};

const FPS: u64 = 60;
const FRAME_NS: u64 = 1_000_000_000 / FPS;
const T0: u64 = 5_000_000_000;

fn tool(name: &str) -> bool {
    Command::new(name)
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn out_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Encodes 4 s of `testsrc2` at 320×240, 60 fps, 1 s keyframe interval,
/// no B-frames, with access unit delimiters. `None` without the encoder.
fn encode(codec: VideoCodec, dir: &Path) -> Option<Vec<u8>> {
    let (encoder, params, format, file) = match codec {
        VideoCodec::H264 => (
            "libx264",
            vec![
                "-bf",
                "0",
                "-g",
                "60",
                "-x264-params",
                "aud=1:keyint=60:min-keyint=60:scenecut=0",
            ],
            "h264",
            "in.h264",
        ),
        VideoCodec::Hevc => (
            "libx265",
            vec![
                "-x265-params",
                "aud=1:keyint=60:min-keyint=60:bframes=0:scenecut=0:log-level=error",
            ],
            "hevc",
            "in.hevc",
        ),
        VideoCodec::Av1 => (
            "libsvtav1",
            vec![
                "-g",
                "60",
                "-svtav1-params",
                "pred-struct=1:irefresh-type=2:scd=0",
                "-preset",
                "12",
            ],
            "obu",
            "in.obu",
        ),
    };
    let path = dir.join(file);
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("testsrc2=size=320x240:rate=60")
        .args(["-t", "4", "-pix_fmt", "yuv420p", "-c:v", encoder])
        .args(params)
        .args(["-f", format])
        .arg(&path)
        .status()
        .ok()?;
    status.success().then(|| std::fs::read(path).unwrap())
}

/// Splits an Annex-B stream into access units at each delimiter.
fn access_units(codec: VideoCodec, stream: &[u8]) -> Vec<Vec<u8>> {
    if codec == VideoCodec::Av1 {
        // Temporal units start at each temporal delimiter OBU (type 2).
        let mut units: Vec<Vec<u8>> = Vec::new();
        for obu in snail_clip::av1_obus(stream) {
            if obu.kind == 2 || units.is_empty() {
                units.push(Vec::new());
            }
            units.last_mut().unwrap().extend_from_slice(obu.bytes);
        }
        return units;
    }
    let aud = match codec {
        VideoCodec::H264 => 9,
        VideoCodec::Hevc => 35,
        VideoCodec::Av1 => unreachable!(),
    };
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 4 < stream.len() {
        if stream[i..i + 3] == [0, 0, 1] && nal_type(codec, &stream[i + 3..]) == aud {
            starts.push(if i > 0 && stream[i - 1] == 0 {
                i - 1
            } else {
                i
            });
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(n, &s)| stream[s..starts.get(n + 1).copied().unwrap_or(stream.len())].to_vec())
        .collect()
}

fn probe(path: &Path) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-show_entries"])
        .arg("stream=codec_name,width,height,channels,sample_rate,nb_read_frames:format=duration")
        .args(["-of", "default=nw=1"])
        .arg(path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn decodes_cleanly(path: &Path) {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn duration_s(probe: &str) -> f64 {
    probe
        .lines()
        .find_map(|l| l.strip_prefix("duration="))
        .and_then(|d| d.parse().ok())
        .unwrap()
}

fn roundtrip(codec: VideoCodec, name: &str, codec_name: &str) {
    if !tool("ffmpeg") || !tool("ffprobe") {
        return;
    }
    let dir = out_dir(name);
    let Some(stream) = encode(codec, &dir) else {
        return;
    };
    let units = access_units(codec, &stream);
    assert_eq!(units.len(), 240, "access units");

    // 2 s window over 4 s of video: the clip starts at the keyframe at 2 s.
    let mut ring = ClipRing::new(RingLimits {
        window_ns: 2_000_000_000,
        max_bytes: usize::MAX,
    });
    ring.set_audio_format(0, Some(AudioFormat::STEREO_48K));
    ring.set_audio_format(1, Some(AudioFormat::MONO_48K));
    for (i, au) in units.iter().enumerate() {
        let pts = T0 + i as u64 * FRAME_NS;
        assert!(
            ring.push_video(VideoSample {
                pts_ns: pts,
                keyframe: is_keyframe(codec, au),
                data: Arc::from(au.as_slice()),
            }) || i > 0
        );
        // 800 frames of 440 Hz per video frame (16.67 ms), stamps jittered.
        let game: Vec<i16> = (0..800)
            .flat_map(|f| {
                let t = (i * 800 + f) as f32 / 48_000.0;
                let v = ((t * 440.0 * std::f32::consts::TAU).sin() * 8_000.0) as i16;
                [v, v]
            })
            .collect();
        let jitter = if i % 3 == 0 { 2_000_000 } else { 0 };
        ring.push_audio(
            0,
            AudioChunk {
                pts_ns: pts + jitter,
                pcm: Arc::from(game),
            },
        );
        ring.push_audio(
            1,
            AudioChunk {
                pts_ns: pts,
                pcm: Arc::from(vec![100_i16; 800]),
            },
        );
    }
    let clip = ring.snapshot(2_000_000_000).unwrap();
    assert!(clip.video[0].keyframe);
    assert_eq!(clip.video.len(), 120);
    if codec != VideoCodec::Av1 {
        assert!(annexb_nals(&clip.video[0].data).count() >= 3);
    }

    let mov = dir.join("clip.mov");
    let info = write_clip(
        &mov,
        &clip,
        ClipFileConfig {
            container: Container::Mov,
            codec,
            width: 320,
            height: 240,
        },
    )
    .unwrap();
    assert_eq!(info.video_frames, 120);
    assert!(!snail_clip::part_path(&mov).exists());
    let probed = probe(&mov);
    assert!(
        probed.contains(&format!("codec_name={codec_name}")),
        "{probed}"
    );
    assert!(
        probed.contains("width=320") && probed.contains("height=240"),
        "{probed}"
    );
    assert!(probed.contains("nb_read_frames=120"), "{probed}");
    assert!(probed.contains("codec_name=pcm_s16le"), "{probed}");
    assert!(
        probed.contains("channels=2") && probed.contains("channels=1"),
        "{probed}"
    );
    assert!((duration_s(&probed) - 2.0).abs() < 0.05, "{probed}");
    decodes_cleanly(&mov);

    let mp4 = dir.join("clip.mp4");
    remux_to_mp4(&find_ffmpeg().unwrap(), &mov, &mp4, Duration::from_secs(30)).unwrap();
    let probed = probe(&mp4);
    assert!(
        probed.contains(&format!("codec_name={codec_name}")),
        "{probed}"
    );
    assert!(probed.contains("codec_name=aac"), "{probed}");
    assert!(probed.contains("nb_read_frames=120"), "{probed}");
    decodes_cleanly(&mp4);

    // Video-only MP4 straight from the muxer.
    let bare = dir.join("bare.mp4");
    write_clip(
        &bare,
        &clip,
        ClipFileConfig {
            container: Container::Mp4,
            codec,
            width: 320,
            height: 240,
        },
    )
    .unwrap();
    let probed = probe(&bare);
    assert!(
        probed.contains("nb_read_frames=120") && !probed.contains("pcm"),
        "{probed}"
    );
    decodes_cleanly(&bare);
}

#[test]
fn h264_clip_roundtrips_through_ffmpeg() {
    roundtrip(VideoCodec::H264, "h264", "h264");
}

#[test]
fn hevc_clip_roundtrips_through_ffmpeg() {
    roundtrip(VideoCodec::Hevc, "hevc", "hevc");
}

#[test]
fn av1_clip_roundtrips_through_ffmpeg() {
    roundtrip(VideoCodec::Av1, "av1", "av1");
}
