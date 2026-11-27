//! Native desktop layer on the headset (`DESKTOP_LAYER_V1`, protocol v0.10).
//!
//! While the in-VR desktop is open, a PC that negotiated `DESKTOP_LAYER_V1`
//! sends the desktop as its own video stream. Its frames are decoded by a
//! second `MediaCodec` straight into an OpenXR surface swapchain, which the
//! compositor shows as a quad at the overlay pose: one sampling step from the
//! desktop to the display instead of three.
//!
//! [`DesktopLayerLink`] connects the three parties:
//! - the network worker sets the stream, pushes complete frames and sends the
//!   keyframe requests the decoder raises;
//! - the menu (XR thread) asks for the surface, hands over its window and
//!   shows the quad once a frame was rendered;
//! - the decoder thread (`snailxr-layer-dec`) feeds the codec.

#![cfg_attr(not(target_os = "android"), allow(dead_code))]

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use snail_codec::VideoCodec;
use snail_openxr_client::NativeWindow;

/// Complete frames waiting for the decoder. More means it fell behind: the
/// queue is dropped and decoding resumes at the next keyframe.
pub(crate) const MAX_QUEUED_LAYER_FRAMES: usize = 6;

/// The layer stream the PC announced.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LayerStream {
    pub stream_id: u32,
    pub config_revision: u32,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
}

/// One complete encoded layer frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LayerFrame {
    pub config_revision: u32,
    pub frame_id: u64,
    pub keyframe: bool,
    pub bytes: Box<[u8]>,
}

/// Counters for the logs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct LayerReport {
    pub frames_received: u64,
    pub frames_dropped: u64,
    pub frames_decoded: u64,
    pub frames_rendered: u64,
    pub keyframe_requests: u64,
    pub decoder_restarts: u64,
    pub decoder_errors: u64,
}

/// What the decoder thread should run.
#[derive(Clone, Debug)]
pub(crate) struct DecoderTarget {
    pub stream: LayerStream,
    pub window: NativeWindow,
    pub window_generation: u64,
}

#[derive(Debug, Default)]
struct State {
    /// The session negotiated `DESKTOP_LAYER_V1`.
    available: bool,
    stream: Option<LayerStream>,
    frames: VecDeque<LayerFrame>,
    /// The surface the XR thread created for the layer, and its size.
    window: Option<(NativeWindow, u32, u32)>,
    window_generation: u64,
    /// Window generation currently held by an open `AMediaCodec` in the
    /// decoder thread (`None` once the codec has stopped and been deleted).
    active_window_generation: Option<u64>,
    /// The decoder needs a keyframe the network worker has not asked for yet.
    keyframe_wanted: bool,
    /// Revision whose frames reached the surface, if any.
    rendered_revision: Option<u32>,
    stopping: bool,
    report: LayerReport,
}

#[derive(Debug, Default)]
struct Inner {
    state: Mutex<State>,
    wake: Condvar,
}

/// Shared by the network worker, the menu and the decoder thread.
#[derive(Clone, Debug, Default)]
pub(crate) struct DesktopLayerLink(Arc<Inner>);

impl DesktopLayerLink {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn changed(&self, state: MutexGuard<'_, State>) {
        drop(state);
        self.0.wake.notify_all();
    }

    // Network worker -----------------------------------------------------

    /// A session started; `available` when it negotiated `DESKTOP_LAYER_V1`.
    pub(crate) fn begin_session(&self, available: bool) {
        let mut state = self.lock();
        state.available = available;
        state.stream = None;
        state.frames.clear();
        state.keyframe_wanted = false;
        state.rendered_revision = None;
        self.changed(state);
    }

    pub(crate) fn available(&self) -> bool {
        self.lock().available
    }

    /// The PC started, changed or stopped the layer stream.
    pub(crate) fn set_stream(&self, stream: Option<LayerStream>) {
        let mut state = self.lock();
        if state.stream == stream {
            return;
        }
        state.stream = stream;
        state.frames.clear();
        state.keyframe_wanted = false;
        state.rendered_revision = None;
        self.changed(state);
    }

    /// Queues a complete frame of the current stream. Returns false when it
    /// was dropped (stale revision, or the queue overflowed).
    pub(crate) fn push_frame(&self, frame: LayerFrame) -> bool {
        let mut state = self.lock();
        let current = state
            .stream
            .is_some_and(|stream| stream.config_revision == frame.config_revision);
        if !current {
            state.report.frames_dropped = state.report.frames_dropped.saturating_add(1);
            return false;
        }
        state.report.frames_received = state.report.frames_received.saturating_add(1);
        if state.frames.len() >= MAX_QUEUED_LAYER_FRAMES {
            let dropped = state.frames.len() as u64;
            state.frames.clear();
            state.report.frames_dropped = state.report.frames_dropped.saturating_add(dropped);
            if !frame.keyframe {
                // The dropped frames were references of this one.
                state.report.frames_dropped = state.report.frames_dropped.saturating_add(1);
                state.keyframe_wanted = true;
                self.changed(state);
                return false;
            }
        }
        state.frames.push_back(frame);
        self.changed(state);
        true
    }

    /// True once per decoder (or queue) request for a keyframe.
    pub(crate) fn take_keyframe_request(&self) -> bool {
        let mut state = self.lock();
        let wanted = std::mem::take(&mut state.keyframe_wanted);
        if wanted {
            state.report.keyframe_requests = state.report.keyframe_requests.saturating_add(1);
        }
        wanted
    }

    // XR thread (menu) ----------------------------------------------------

    /// Size of the surface the layer stream needs, while one runs.
    pub(crate) fn wanted_surface(&self) -> Option<(u32, u32)> {
        let state = self.lock();
        state.stream.map(|stream| (stream.width, stream.height))
    }

    /// The XR thread created (or destroyed) the layer surface.
    pub(crate) fn set_window(&self, window: Option<(NativeWindow, u32, u32)>) {
        let mut state = self.lock();
        state.window = window;
        state.window_generation = state.window_generation.wrapping_add(1);
        state.rendered_revision = None;
        self.changed(state);
    }

    /// Clears the layer window and waits up to `timeout` for the decoder
    /// thread to stop and delete its `AMediaCodec` before the caller destroys
    /// the backing `XrSwapchain`. Returns true if the decoder became idle.
    pub(crate) fn clear_window_and_wait(&self, timeout: Duration) -> bool {
        let mut state = self.lock();
        state.window = None;
        state.window_generation = state.window_generation.wrapping_add(1);
        state.rendered_revision = None;
        self.0.wake.notify_all();
        let deadline = Instant::now() + timeout;
        while state.active_window_generation.is_some() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, result) = self
                .0
                .wake
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poison| poison.into_inner());
            state = next;
            if result.timed_out() {
                return state.active_window_generation.is_none();
            }
        }
        true
    }

    /// Called by the decoder thread before opening a codec on `generation`
    /// (`Some`) and after dropping it (`None`).
    pub(crate) fn mark_decoder_active(&self, generation: Option<u64>) {
        let mut state = self.lock();
        state.active_window_generation = generation;
        self.changed(state);
    }

    /// A frame of the current stream reached the surface: the quad can be
    /// shown.
    pub(crate) fn showing(&self) -> bool {
        let state = self.lock();
        match (state.stream, state.rendered_revision) {
            (Some(stream), Some(revision)) => stream.config_revision == revision,
            _ => false,
        }
    }

    pub(crate) fn report(&self) -> LayerReport {
        self.lock().report
    }

    // Decoder thread -----------------------------------------------------

    /// What to decode into: the stream and a surface of its size.
    #[cfg(test)]
    pub(crate) fn target(&self) -> Option<DecoderTarget> {
        let state = self.lock();
        target_of(&state)
    }

    /// Waits up to `timeout` for a frame of `revision`. `None` when the
    /// target changed or the link is stopping.
    pub(crate) fn next_frame(
        &self,
        revision: u32,
        window_generation: u64,
        timeout: Duration,
    ) -> NextFrame {
        let mut state = self.lock();
        loop {
            if state.stopping {
                return NextFrame::Stop;
            }
            let same = target_of(&state).is_some_and(|target| {
                target.stream.config_revision == revision
                    && target.window_generation == window_generation
            });
            if !same {
                return NextFrame::Retarget;
            }
            if let Some(frame) = state.frames.pop_front() {
                return NextFrame::Frame(frame);
            }
            let (next, result) = self
                .0
                .wake
                .wait_timeout(state, timeout)
                .unwrap_or_else(|poison| poison.into_inner());
            state = next;
            if result.timed_out() {
                return NextFrame::Idle;
            }
        }
    }

    /// Waits until there is a target (or `timeout`).
    pub(crate) fn wait_for_target(&self, timeout: Duration) -> Option<DecoderTarget> {
        let state = self.lock();
        if state.stopping {
            return None;
        }
        if let Some(target) = target_of(&state) {
            return Some(target);
        }
        let (state, _) = self
            .0
            .wake
            .wait_timeout(state, timeout)
            .unwrap_or_else(|poison| poison.into_inner());
        if state.stopping {
            None
        } else {
            target_of(&state)
        }
    }

    /// Prepares the frame queue for a freshly opened decoder: if a keyframe is
    /// already queued, drops only the frames before it (preserving subsequent
    /// P-frames and avoiding a redundant keyframe request); otherwise clears
    /// stale P-frames and requests a keyframe from the PC.
    pub(crate) fn prepare_for_decoder_start(&self) {
        let mut state = self.lock();
        if let Some(first_kf) = state.frames.iter().position(|frame| frame.keyframe) {
            state.frames.drain(..first_kf);
            return;
        }
        state.frames.clear();
        state.keyframe_wanted = true;
        self.changed(state);
    }

    /// The decoder needs a keyframe (new codec, or it lost one).
    pub(crate) fn want_keyframe(&self) {
        let mut state = self.lock();
        state.keyframe_wanted = true;
        state.frames.retain(|frame| frame.keyframe);
        self.changed(state);
    }

    /// Waits up to `duration` for a backoff interval, returning early if the
    /// link is stopping.
    pub(crate) fn wait_backoff(&self, duration: Duration) {
        let mut state = self.lock();
        let deadline = Instant::now() + duration;
        while !state.stopping {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next, result) = self
                .0
                .wake
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poison| poison.into_inner());
            state = next;
            if result.timed_out() {
                break;
            }
        }
    }

    /// The decoder rendered `count` frames of `revision`.
    pub(crate) fn rendered_batch(&self, revision: u32, count: u64) {
        if count == 0 {
            return;
        }
        let mut state = self.lock();
        state.report.frames_rendered = state.report.frames_rendered.saturating_add(count);
        state.report.frames_decoded = state.report.frames_decoded.saturating_add(count);
        if state
            .stream
            .is_some_and(|stream| stream.config_revision == revision)
        {
            state.rendered_revision = Some(revision);
        }
    }

    /// The decoder rendered a frame of `revision`.
    #[cfg(test)]
    pub(crate) fn rendered(&self, revision: u32) {
        self.rendered_batch(revision, 1);
    }

    pub(crate) fn count(&self, apply: impl FnOnce(&mut LayerReport)) {
        apply(&mut self.lock().report);
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.lock().stopping
    }

    /// Ends the decoder thread.
    pub(crate) fn stop(&self) {
        let mut state = self.lock();
        state.stopping = true;
        self.changed(state);
    }
}

fn target_of(state: &State) -> Option<DecoderTarget> {
    let stream = state.stream?;
    let (window, width, height) = state.window.as_ref()?;
    (stream.width == *width && stream.height == *height).then(|| DecoderTarget {
        stream,
        window: window.clone(),
        window_generation: state.window_generation,
    })
}

/// Result of [`DesktopLayerLink::next_frame`].
#[derive(Debug)]
pub(crate) enum NextFrame {
    Frame(LayerFrame),
    /// Nothing arrived in time.
    Idle,
    /// The stream or the surface changed: reconfigure.
    Retarget,
    Stop,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(revision: u32) -> LayerStream {
        LayerStream {
            stream_id: 7,
            config_revision: revision,
            codec: VideoCodec::Hevc,
            width: 1920,
            height: 1080,
        }
    }

    fn frame(revision: u32, id: u64, keyframe: bool) -> LayerFrame {
        LayerFrame {
            config_revision: revision,
            frame_id: id,
            keyframe,
            bytes: vec![1, 2, 3].into_boxed_slice(),
        }
    }

    #[test]
    fn frames_of_other_revisions_are_dropped() {
        let link = DesktopLayerLink::default();
        link.begin_session(true);
        assert!(!link.push_frame(frame(1, 1, true)), "no stream yet");
        link.set_stream(Some(stream(2)));
        assert!(!link.push_frame(frame(1, 2, true)));
        assert!(link.push_frame(frame(2, 3, true)));
        let report = link.report();
        assert_eq!((report.frames_received, report.frames_dropped), (1, 2));
    }

    #[test]
    fn overflow_drops_the_queue_and_asks_for_a_keyframe() {
        let link = DesktopLayerLink::default();
        link.set_stream(Some(stream(1)));
        for id in 0..MAX_QUEUED_LAYER_FRAMES as u64 {
            assert!(link.push_frame(frame(1, id, id == 0)));
        }
        assert!(!link.push_frame(frame(1, 99, false)));
        assert!(link.take_keyframe_request());
        assert!(!link.take_keyframe_request(), "asked once");
        // A keyframe after an overflow is kept.
        for id in 0..MAX_QUEUED_LAYER_FRAMES as u64 {
            link.push_frame(frame(1, 100 + id, false));
        }
        assert!(link.push_frame(frame(1, 200, true)));
    }

    #[test]
    fn decoder_target_needs_a_surface_of_the_stream_size() {
        let link = DesktopLayerLink::default();
        link.set_stream(Some(stream(1)));
        assert_eq!(link.wanted_surface(), Some((1920, 1080)));
        assert!(link.target().is_none(), "no surface yet");
        assert!(!link.showing());
    }

    #[test]
    fn showing_follows_the_rendered_revision() {
        let link = DesktopLayerLink::default();
        link.set_stream(Some(stream(1)));
        link.rendered(1);
        assert!(link.showing());
        link.set_stream(Some(stream(2)));
        assert!(!link.showing(), "a new stream waits for its first frame");
        link.set_stream(None);
        assert!(!link.showing());
        assert_eq!(link.wanted_surface(), None);
    }

    #[test]
    fn want_keyframe_keeps_only_queued_keyframes() {
        let link = DesktopLayerLink::default();
        link.set_stream(Some(stream(1)));
        link.push_frame(frame(1, 1, false));
        link.push_frame(frame(1, 2, true));
        link.push_frame(frame(1, 3, false));
        link.want_keyframe();
        assert!(link.take_keyframe_request());
        let state = link.lock();
        assert_eq!(state.frames.len(), 1);
        assert!(state.frames[0].keyframe);
    }

    #[test]
    fn stop_wakes_the_decoder() {
        let link = DesktopLayerLink::default();
        let waiter = link.clone();
        let thread = std::thread::spawn(move || waiter.wait_for_target(Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(20));
        link.stop();
        assert!(thread.join().unwrap().is_none());
        assert!(link.is_stopping());
    }

    #[test]
    fn prepare_for_decoder_start_keeps_queued_idr_and_following_p_frames() {
        let link = DesktopLayerLink::default();
        link.set_stream(Some(stream(1)));
        link.push_frame(frame(1, 1, false));
        link.push_frame(frame(1, 2, true));
        link.push_frame(frame(1, 3, false));
        link.prepare_for_decoder_start();
        assert!(!link.take_keyframe_request(), "queued IDR already present");
        let ids: Vec<u64> = link.lock().frames.iter().map(|f| f.frame_id).collect();
        assert_eq!(ids, vec![2, 3]);

        // Without any queued keyframe, stale P-frames are cleared and an IDR is requested.
        let link2 = DesktopLayerLink::default();
        link2.set_stream(Some(stream(1)));
        link2.push_frame(frame(1, 1, false));
        link2.prepare_for_decoder_start();
        assert!(link2.take_keyframe_request());
        assert!(link2.lock().frames.is_empty());
    }

    #[test]
    fn clear_window_and_wait_waits_for_decoder_release() {
        let link = DesktopLayerLink::default();
        link.mark_decoder_active(Some(1));
        let decoder = link.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            decoder.mark_decoder_active(None);
        });
        assert!(link.clear_window_and_wait(Duration::from_millis(500)));
        handle.join().unwrap();
    }
}
