//! Native desktop layer stream (`DESKTOP_LAYER_V1`, protocol v0.10).
//!
//! While the headset shows the in-VR desktop and negotiated
//! `DESKTOP_LAYER_V1`, the frame host encodes the captured monitor into a
//! second, mono video stream instead of compositing it into the eyes. The
//! headset decodes it on its own and shows it on a composition layer, so the
//! desktop keeps its resolution and is only encoded when it changes.
//!
//! - [`LayerMailbox`]: one latest-frame slot from the frame host to the
//!   network thread, plus the headset's keyframe requests going back.
//! - [`layer_stream_size`]: encoded size for a monitor and the
//!   `desktop_resolution` setting.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use snail_codec::AccessUnitDependency;
use snail_core::{FrameId, TimestampNs};
use snail_gpu::{CompositorRenderParams, GpuDevice, VaapiCodec, ZeroCopyVideoSession};
use snail_local_ipc::{PoseUpdate, SystemMonotonicClock};
use snail_protocol::{CodecId, DesktopLayerConfig, FrameFlags, FrameMetadata, StreamId};
use snail_timing::SamplingFilter;

use crate::desktop::DesktopFrame;

/// How far after the newest pose's display time a layer frame may still be
/// shown. Layer frames carry no rendered pose: the headset places the layer
/// itself, so only the reassembly deadline uses this.
const LAYER_DISPLAY_SLACK_NS: u64 = 500_000_000;

/// Largest encoded layer frame accepted by the mailbox.
pub const MAX_LAYER_FRAME_BYTES: usize = 2 * 1_024 * 1_024;

/// One encoded desktop layer frame.
#[derive(Clone, Debug, PartialEq)]
pub struct LayerFrame {
    /// Layer stream the frame belongs to.
    pub stream_id: StreamId,
    pub metadata: FrameMetadata,
    pub bytes: Vec<u8>,
}

/// Mailbox counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LayerMailboxReport {
    pub published: u64,
    pub replaced: u64,
    pub taken: u64,
    pub idr_requests: u64,
}

#[derive(Debug, Default)]
struct Inner {
    latest: Mutex<Option<LayerFrame>>,
    force_idr: AtomicBool,
    published: AtomicU64,
    replaced: AtomicU64,
    taken: AtomicU64,
    idr_requests: AtomicU64,
}

/// Latest-frame slot shared by the frame host (producer) and the network
/// thread (consumer).
#[derive(Clone, Debug, Default)]
pub struct LayerMailbox(Arc<Inner>);

impl LayerMailbox {
    /// Publishes `frame`. Replacing an unsent frame breaks the reference
    /// chain, so the next frame becomes an IDR unless `frame` already is one.
    pub fn publish(&self, frame: LayerFrame) -> bool {
        if frame.bytes.is_empty() || frame.bytes.len() > MAX_LAYER_FRAME_BYTES {
            return false;
        }
        let keyframe = frame.metadata.flags.contains(FrameFlags::KEYFRAME);
        let mut latest = self
            .0
            .latest
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let replaced = latest.replace(frame).is_some();
        drop(latest);
        self.0.published.fetch_add(1, Ordering::Relaxed);
        if replaced {
            self.0.replaced.fetch_add(1, Ordering::Relaxed);
            if !keyframe {
                self.request_idr();
            }
        }
        true
    }

    /// Takes the frame waiting to be sent.
    pub fn take(&self) -> Option<LayerFrame> {
        let frame = self
            .0
            .latest
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        if frame.is_some() {
            self.0.taken.fetch_add(1, Ordering::Relaxed);
        }
        frame
    }

    /// Drops any unsent frame (the layer stream stopped or changed).
    pub fn clear(&self) {
        self.0
            .latest
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
    }

    /// The next layer frame must be an IDR (headset request or lost frame).
    pub fn request_idr(&self) {
        self.0.idr_requests.fetch_add(1, Ordering::Relaxed);
        self.0.force_idr.store(true, Ordering::Release);
    }

    pub fn take_idr_request(&self) -> bool {
        self.0.force_idr.swap(false, Ordering::AcqRel)
    }

    pub fn report(&self) -> LayerMailboxReport {
        LayerMailboxReport {
            published: self.0.published.load(Ordering::Relaxed),
            replaced: self.0.replaced.load(Ordering::Relaxed),
            taken: self.0.taken.load(Ordering::Relaxed),
            idr_requests: self.0.idr_requests.load(Ordering::Relaxed),
        }
    }
}

/// The second encoder of the frame host, sized for the desktop layer.
pub struct LayerEncoder {
    session: ZeroCopyVideoSession,
    config: DesktopLayerConfig,
    bitrate_kbps: u32,
    next_frame_id: u64,
    keyframe_sent: bool,
    pub encoded_frames: u64,
}

impl LayerEncoder {
    /// Opens an encoder for `config` (its size, codec and IDs).
    pub fn open(
        gpu: &GpuDevice,
        render_node: &Path,
        config: DesktopLayerConfig,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, String> {
        let codec = if config.codec == CodecId::HEVC {
            VaapiCodec::Hevc
        } else {
            VaapiCodec::H264
        };
        let mut session = ZeroCopyVideoSession::open_with_codec(
            gpu,
            render_node,
            codec,
            u32::from(config.width),
            u32::from(config.height),
            fps.max(1),
            bitrate_kbps.saturating_mul(1_000),
        )?;
        session.set_sampling(
            SamplingFilter::Bypass,
            snail_gpu::ResampleQuality::Bilinear,
            0,
        );
        Ok(Self {
            session,
            config,
            bitrate_kbps,
            next_frame_id: config.initial_frame_id.get(),
            keyframe_sent: false,
            encoded_frames: 0,
        })
    }

    pub fn config(&self) -> DesktopLayerConfig {
        self.config
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps
    }

    pub fn session_mut(&mut self) -> &mut ZeroCopyVideoSession {
        &mut self.session
    }

    /// Changes the bitrate without a new stream.
    pub fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<(), String> {
        self.session
            .set_bitrate_bps(bitrate_kbps.saturating_mul(1_000))?;
        self.bitrate_kbps = bitrate_kbps;
        Ok(())
    }

    /// Encodes `frame`. The first frame and every `force_idr` is an IDR.
    /// `pose` (the newest headset pose) only dates the frame in the headset
    /// clock for the receiver's reassembly deadline.
    pub fn encode(
        &mut self,
        frame: &DesktopFrame,
        pose: &PoseUpdate,
        force_idr: bool,
    ) -> Result<LayerFrame, String> {
        let source_time = SystemMonotonicClock
            .now()
            .map_err(|error| format!("clock: {error:?}"))?;
        let frame_id = FrameId::new(self.next_frame_id);
        let params = CompositorRenderParams {
            desktop: Some(frame.compose),
            ..CompositorRenderParams::default()
        };
        let idr = force_idr || !self.keyframe_sent;
        let (au, _) = self.session.compose_and_encode_composited_gop(
            None,
            None,
            None,
            None,
            frame_id,
            source_time,
            &params,
            true,
            idr,
        )?;
        self.next_frame_id = self.next_frame_id.saturating_add(1);
        let flags = match au.dependency {
            AccessUnitDependency::Independent => {
                self.keyframe_sent = true;
                FrameFlags::KEYFRAME.union(FrameFlags::REFERENCE_FRAME)
            }
            AccessUnitDependency::Reference | AccessUnitDependency::Discardable => {
                FrameFlags::REFERENCE_FRAME
            }
        };
        self.encoded_frames = self.encoded_frames.saturating_add(1);
        let target_display_time = TimestampNs::new(
            pose.target_display_time_headset.domain(),
            pose.target_display_time_headset
                .as_nanos()
                .saturating_add(LAYER_DISPLAY_SLACK_NS),
        );
        Ok(LayerFrame {
            stream_id: self.config.stream_id,
            metadata: FrameMetadata {
                frame_id: au.frame_id,
                config_revision: self.config.config_revision,
                source_time: au.source_time,
                target_display_time,
                render_pose_time: pose.pose_time_headset,
                render_pose: pose.head.pose,
                reference_space_generation: pose.reference_space_generation.get(),
                flags,
            },
            bytes: au.bytes,
        })
    }
}

/// Encoded layer size for a `width × height` monitor: scaled down to
/// `target_height` (never up), else capped by the encoder limits. Width is
/// a multiple of 4 and height of 2, as the encoder and the wire need.
pub fn layer_stream_size(width: u32, height: u32, target_height: Option<u32>) -> (u32, u32) {
    let (native_w, native_h) = crate::desktop::desktop_stream_size(width, height);
    let Some(target) = target_height.filter(|&target| target < native_h) else {
        return (native_w, native_h);
    };
    let scale = f64::from(target) / f64::from(native_h.max(1));
    let w = (f64::from(native_w) * scale).round() as u32 / 4 * 4;
    let h = target / 2 * 2;
    (w.max(64), h.max(64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::{ClockDomain, FrameId, Pose, TimestampNs};

    fn frame(id: u64, keyframe: bool) -> LayerFrame {
        LayerFrame {
            stream_id: StreamId::new(9).unwrap(),
            metadata: FrameMetadata {
                frame_id: FrameId::new(id),
                config_revision: 1,
                source_time: TimestampNs::new(ClockDomain::Pc, 1),
                target_display_time: TimestampNs::new(ClockDomain::Headset, 2),
                render_pose_time: TimestampNs::new(ClockDomain::Headset, 1),
                render_pose: Pose::IDENTITY,
                reference_space_generation: 1,
                flags: if keyframe {
                    FrameFlags::KEYFRAME
                } else {
                    FrameFlags::REFERENCE_FRAME
                },
            },
            bytes: vec![1, 2, 3],
        }
    }

    #[test]
    fn replacing_an_unsent_p_frame_asks_for_an_idr() {
        let mailbox = LayerMailbox::default();
        assert!(mailbox.publish(frame(1, true)));
        assert!(!mailbox.take_idr_request());
        assert!(mailbox.publish(frame(2, false)));
        assert!(mailbox.take_idr_request(), "frame 1 was never sent");
        assert_eq!(mailbox.take().unwrap().metadata.frame_id, FrameId::new(2));
        assert!(mailbox.take().is_none());
        assert!(mailbox.publish(frame(3, false)));
        assert!(mailbox.publish(frame(4, true)));
        assert!(!mailbox.take_idr_request(), "the replacement is an IDR");
        let report = mailbox.report();
        assert_eq!((report.published, report.replaced, report.taken), (4, 2, 1));
    }

    #[test]
    fn empty_or_huge_frames_are_refused_and_clear_drops() {
        let mailbox = LayerMailbox::default();
        let mut empty = frame(1, true);
        empty.bytes.clear();
        assert!(!mailbox.publish(empty));
        let mut huge = frame(1, true);
        huge.bytes = vec![0; MAX_LAYER_FRAME_BYTES + 1];
        assert!(!mailbox.publish(huge));
        assert!(mailbox.publish(frame(2, true)));
        mailbox.clear();
        assert!(mailbox.take().is_none());
    }

    #[test]
    fn layer_size_scales_down_only() {
        assert_eq!(layer_stream_size(1920, 1080, None), (1920, 1080));
        assert_eq!(layer_stream_size(1920, 1080, Some(1080)), (1920, 1080));
        assert_eq!(layer_stream_size(1920, 1080, Some(2160)), (1920, 1080));
        assert_eq!(layer_stream_size(1920, 1080, Some(900)), (1600, 900));
        assert_eq!(layer_stream_size(1920, 1080, Some(720)), (1280, 720));
        assert_eq!(layer_stream_size(1920, 1080, Some(540)), (960, 540));
        assert_eq!(layer_stream_size(2560, 1440, Some(720)), (1280, 720));
        // Ultrawide 3440x1440 at 540p keeps its aspect (1290 → 1288).
        assert_eq!(layer_stream_size(3440, 1440, Some(540)), (1288, 540));
        // 4K is first capped to the encoder limits.
        assert_eq!(layer_stream_size(3840, 2160, None), (3840, 2160));
        assert_eq!(layer_stream_size(3840, 2160, Some(720)), (1280, 720));
    }
}
