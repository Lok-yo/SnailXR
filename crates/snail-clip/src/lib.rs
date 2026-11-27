//! Streamers clips (RFC-0010, plan STR-3): the replay buffer and the clip
//! file writer.
//!
//! - [`ClipRing`]: RAM-only ring of whole keyframe intervals of encoded video
//!   plus up to two PCM16 audio tracks, bounded by a time window and a byte
//!   budget.
//! - [`write_clip`]: own MP4/QuickTime muxer (`avc1`/`hvc1` + `sowt` PCM).
//! - [`remux_to_mp4`]: optional `ffmpeg` pass to a shareable `.mp4` with AAC.
//!
//! No dependencies; everything is safe Rust.

mod audio;
mod ffmpeg;
mod mp4;
mod nal;
mod ring;

pub use audio::assemble as assemble_audio;
pub use ffmpeg::{find_ffmpeg, remux_to_mp4};
pub use mp4::{part_path, write_clip, ClipFileConfig, ClipInfo, Container};
pub use nal::{
    annexb_nals, append_length_prefixed, av1_obus, is_keyframe, nal_type,
    remove_emulation_prevention, Av1Obu, ConfigError, ParameterSets, VideoCodec,
};
pub use ring::{
    AudioChunk, AudioFormat, ClipRing, ClipSnapshot, RingLimits, VideoSample, AUDIO_TRACKS,
};
