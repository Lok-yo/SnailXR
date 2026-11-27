//! `debug=goo`: the «Rocío» demo scene on a «Gota» layer (plan
//! `BUBBLE_MENU_ROCIO_PLAN.md`, BUB-5), to check the GPU liquid in the headset
//! and measure its GPU time (logged by the frame loop as `BUB-5 goo layer`).
//!
//! The scene floats 1.1 m in front of where the user looked when the session
//! became focused, animates every frame and switches appearance every
//! [`APPEARANCE_SECONDS`]. The four atlases are drawn once, at startup; the
//! XR thread only builds the uniforms. When the GPU path is unavailable the
//! demo logs it once and shows nothing (the real menu will use image quads).

use std::sync::Arc;

use snail_openxr_client::{
    GooLayerSpec, GooQuad, OverlayFrameInput, OverlayFrameOutput, OverlayImage, RigidPose,
};
use snail_ui::{demo, Appearance};

use super::geometry;

/// Seconds each appearance is shown.
pub(super) const APPEARANCE_SECONDS: f32 = 8.0;
/// Layer width in metres; the height follows the 800×500 aspect.
const WIDTH_M: f32 = 0.8;
const DISTANCE_M: f32 = 1.1;
const DROP_M: f32 = 0.1;

pub(super) struct GooDemo {
    atlases: [Arc<OverlayImage>; 4],
    pose: Option<RigidPose>,
    start_ns: Option<u64>,
    shown: usize,
    warned_unavailable: bool,
}

impl GooDemo {
    pub(super) fn new() -> Self {
        let (width, height) = demo::ROCIO_ATLAS_SIZE;
        let atlases = Appearance::ALL.map(|appearance| {
            Arc::new(OverlayImage {
                width,
                height,
                revision: 0,
                rgba: demo::rocio_atlas(appearance).as_bytes().to_vec(),
            })
        });
        Self {
            atlases,
            pose: None,
            start_ns: None,
            shown: 0,
            warned_unavailable: false,
        }
    }

    pub(super) fn spec() -> GooLayerSpec {
        let (width, height) = demo::ROCIO_SIZE;
        let (atlas_width, atlas_height) = demo::ROCIO_ATLAS_SIZE;
        GooLayerSpec {
            width,
            height,
            atlas_width,
            atlas_height,
        }
    }

    /// Index of the appearance shown `seconds` after the start.
    fn appearance_at(seconds: f32) -> usize {
        (seconds / APPEARANCE_SECONDS) as usize % Appearance::ALL.len()
    }

    pub(super) fn frame(
        &mut self,
        input: &OverlayFrameInput,
        layer: usize,
        output: &mut OverlayFrameOutput,
    ) {
        if !input.goo_available {
            if !self.warned_unavailable {
                self.warned_unavailable = true;
                log::warn!("BUB-5 goo demo: the «Gota» layer is unavailable; nothing to show");
            }
            return;
        }
        if self.pose.is_none() {
            let Some(head) = input.head.filter(|_| input.focused) else {
                return;
            };
            self.pose = Some(geometry::place_in_front(head, DISTANCE_M, DROP_M));
            log::info!("BUB-5 goo demo placed in front of the user");
        }
        let now = input.display_time.as_nanos();
        let start = *self.start_ns.get_or_insert(now);
        let seconds = now.saturating_sub(start) as f32 * 1e-9;
        self.shown = Self::appearance_at(seconds);
        let (width, height) = demo::ROCIO_SIZE;
        output.goo.push(GooQuad {
            layer,
            pose: self.pose.unwrap_or(RigidPose::IDENTITY),
            size: [WIDTH_M, WIDTH_M * height as f32 / width as f32],
            uniforms: demo::rocio_goo(Appearance::ALL[self.shown], seconds).uniforms(),
        });
    }

    /// The atlas of the appearance on show, as a new revision whenever the
    /// appearance changes.
    pub(super) fn latest_atlas(&mut self, uploaded_revision: u64) -> Option<Arc<OverlayImage>> {
        // Revisions 1, 2, 3, 4, 5…: the appearance is `(revision - 1) % 4`.
        let current = uploaded_revision
            .checked_sub(1)
            .map(|revision| (revision % Appearance::ALL.len() as u64) as usize);
        if current == Some(self.shown) {
            return None;
        }
        let steps = match current {
            None => self.shown as u64 + 1,
            Some(current) => {
                ((self.shown + Appearance::ALL.len() - current) % Appearance::ALL.len()) as u64
            }
        };
        let atlas = &self.atlases[self.shown];
        Some(Arc::new(OverlayImage {
            revision: uploaded_revision + steps,
            ..(**atlas).clone()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_core::{ClockDomain, ReferenceSpaceGeneration, TimestampNs};
    use snail_openxr_client::DisplayRefresh;

    fn input(seconds: f64, goo_available: bool) -> OverlayFrameInput {
        OverlayFrameInput {
            display_time: TimestampNs::new(ClockDomain::Headset, (seconds * 1e9) as u64),
            reference_space_generation: ReferenceSpaceGeneration::INITIAL,
            focused: true,
            head: Some(RigidPose::IDENTITY),
            aim: [None; 2],
            grip: [None; 2],
            inputs: [None; 2],
            display_refresh: DisplayRefresh::default(),
            desktop_shape: None,
            goo_available,
            opacity_available: true,
        }
    }

    #[test]
    fn demo_cycles_appearances_and_atlases() {
        let mut demo = GooDemo::new();
        assert!(GooDemo::spec().is_valid());
        let mut output = OverlayFrameOutput::default();
        demo.frame(&input(10.0, true), 0, &mut output);
        assert_eq!(output.goo.len(), 1);
        let quad = output.goo[0];
        assert!(snail_openxr_client::goo_quad_is_submittable(&quad, 1));
        assert!(quad.pose.position[2] < -1.0, "in front of the head");

        let first = demo.latest_atlas(0).expect("first atlas");
        assert_eq!(first.revision, 1);
        assert!(demo.latest_atlas(first.revision).is_none(), "unchanged");

        // Two appearances later the atlas moves on by two revisions.
        output.goo.clear();
        demo.frame(
            &input(10.0 + 2.0 * f64::from(APPEARANCE_SECONDS), true),
            0,
            &mut output,
        );
        let third = demo.latest_atlas(first.revision).expect("new appearance");
        assert_eq!(third.revision, 3);
        assert_eq!(third.rgba, demo.atlases[2].rgba);
        assert_ne!(output.goo[0].uniforms, quad.uniforms);

        // Wrapping around keeps revisions increasing.
        output.goo.clear();
        demo.frame(
            &input(10.0 + 4.0 * f64::from(APPEARANCE_SECONDS), true),
            0,
            &mut output,
        );
        assert_eq!(demo.latest_atlas(third.revision).unwrap().revision, 5);
    }

    #[test]
    fn nothing_is_shown_without_the_gpu_layer() {
        let mut demo = GooDemo::new();
        let mut output = OverlayFrameOutput::default();
        demo.frame(&input(1.0, false), 0, &mut output);
        assert!(output.goo.is_empty());
    }
}
