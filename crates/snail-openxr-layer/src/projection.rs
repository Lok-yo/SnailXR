//! Bounded projection metadata observation, NOT GPU image capture.
//!
//! Records contain values/diagnostic handle IDs only. In particular, a saved
//! swapchain ID does not grant ownership or allow reading a released image.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use openxr_sys::{self as xr, Handle};

use crate::pose_math::is_valid_xr_pose;

const MAX_LAYERS: u32 = 16;

#[derive(Clone, Copy, Debug, PartialEq)]
struct EyeMetadata {
    pose: xr::Posef,
    fov: xr::Fovf,
    swapchain_id: u64,
    image_rect: xr::Rect2Di,
    image_array_index: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ProjectionSubmission {
    /// Diagnostic submission sequence, deliberately not a captured FrameId.
    submission_id: u64,
    session_id: u64,
    display_time_ns: i64,
    space_id: u64,
    layer_flags: xr::CompositionLayerFlags,
    eyes: [EyeMetadata; 2],
}

pub(crate) struct ProjectionObserver {
    latest: Mutex<Option<ProjectionSubmission>>,
    submitted: AtomicU64,
    accepted: AtomicU64,
    no_projection: AtomicU64,
    rejected: AtomicU64,
    busy: AtomicU64,
}

impl Default for ProjectionObserver {
    fn default() -> Self {
        Self {
            latest: Mutex::new(None),
            submitted: AtomicU64::new(0),
            accepted: AtomicU64::new(0),
            no_projection: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            busy: AtomicU64::new(0),
        }
    }
}

impl ProjectionObserver {
    /// Called only after exact downstream success. Never retains input pointers,
    /// allocates, waits for a lock, traverses extension chains or accesses images.
    ///
    /// # Safety
    /// Input pointers must satisfy the OpenXR xrEndFrame input lifetime and size
    /// contract, including each layer's tagged header and its view array.
    pub unsafe fn observe(&self, session: xr::Session, info: *const xr::FrameEndInfo) {
        let id = self
            .submitted
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        // SAFETY: caller guarantees readable OpenXR input for this call only.
        let candidate = unsafe { inspect(session, info, id) };
        match &candidate {
            Ok(Some(_)) => {
                self.accepted.fetch_add(1, Ordering::Relaxed);
            }
            Ok(None) => {
                self.no_projection.fetch_add(1, Ordering::Relaxed);
            }
            Err(()) => {
                self.rejected.fetch_add(1, Ordering::Relaxed);
            }
        }
        let Ok(mut latest) = self.latest.try_lock() else {
            self.busy.fetch_add(1, Ordering::Relaxed);
            return;
        };
        // A rejected or projection-free submission clears prior metadata.
        *latest = candidate.ok().flatten();
    }

    pub fn report(&self) -> ProjectionReport {
        ProjectionReport {
            accepted: self.accepted.load(Ordering::Relaxed),
            no_projection: self.no_projection.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
            busy: self.busy.load(Ordering::Relaxed),
            latest: self.latest.try_lock().ok().and_then(|slot| *slot),
        }
    }
}

pub(crate) struct ProjectionReport {
    accepted: u64,
    no_projection: u64,
    rejected: u64,
    busy: u64,
    latest: Option<ProjectionSubmission>,
}

impl std::fmt::Display for ProjectionReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "accepted={} no_projection={} rejected={} busy={}",
            self.accepted, self.no_projection, self.rejected, self.busy
        )?;
        if let Some(value) = self.latest {
            write!(
                f,
                " latest_submission={} session={} display_time_ns={} space={} flags={:?}",
                value.submission_id,
                value.session_id,
                value.display_time_ns,
                value.space_id,
                value.layer_flags
            )?;
            for (index, eye) in value.eyes.iter().enumerate() {
                write!(
                    f,
                    " eye{index}=[swapchain={} array={} rect={:?} pose={:?} fov={:?}]",
                    eye.swapchain_id, eye.image_array_index, eye.image_rect, eye.pose, eye.fov
                )?;
            }
        }
        write!(f, "; metadata_only=true")
    }
}

unsafe fn inspect(
    session: xr::Session,
    info: *const xr::FrameEndInfo,
    id: u64,
) -> Result<Option<ProjectionSubmission>, ()> {
    if info.is_null() || session == xr::Session::NULL || id == 0 {
        return Err(());
    }
    // SAFETY: the caller supplies a valid readable FrameEndInfo.
    let info = unsafe { &*info };
    if info.ty != xr::FrameEndInfo::TYPE || !info.next.is_null() || info.layer_count > MAX_LAYERS {
        return Err(());
    }
    if info.layer_count == 0 {
        return Ok(None);
    }
    if info.layers.is_null() || info.display_time.as_nanos() <= 0 {
        return Err(());
    }
    let mut candidate = None;
    for index in 0..info.layer_count as usize {
        // SAFETY: layer_count describes readable pointers, capped at MAX_LAYERS.
        let layer = unsafe { *info.layers.add(index) };
        if layer.is_null() {
            return Err(());
        }
        // SAFETY: each layer provides its common tagged OpenXR header.
        if unsafe { (*layer).ty } != xr::CompositionLayerProjection::TYPE {
            continue;
        }
        if candidate.is_some() {
            return Err(());
        }
        // SAFETY: the verified tag selects the matching projection layout.
        let projection = unsafe { &*layer.cast::<xr::CompositionLayerProjection>() };
        if !projection.next.is_null()
            || projection.space == xr::Space::NULL
            || projection.view_count != 2
            || projection.views.is_null()
        {
            return Err(());
        }
        // SAFETY: view_count is exactly two and points to readable view inputs.
        let left = unsafe { &*projection.views };
        // SAFETY: as above, the second element exists during this synchronous call.
        let right = unsafe { &*projection.views.add(1) };
        candidate = Some(ProjectionSubmission {
            submission_id: id,
            session_id: session.into_raw(),
            display_time_ns: info.display_time.as_nanos(),
            space_id: projection.space.into_raw(),
            layer_flags: projection.layer_flags,
            eyes: [copy_eye(left)?, copy_eye(right)?],
        });
    }
    Ok(candidate)
}

fn copy_eye(view: &xr::CompositionLayerProjectionView) -> Result<EyeMetadata, ()> {
    let rect = view.sub_image.image_rect;
    let fov = view.fov;
    // Conservative initial profile: ordinary non-mirrored stereo, no depth or
    // other extension chains. Actual swapchain dimension validation is future work.
    if view.ty != xr::CompositionLayerProjectionView::TYPE
        || !view.next.is_null()
        || !is_valid_xr_pose(view.pose)
        || view.sub_image.swapchain == xr::Swapchain::NULL
        || rect.offset.x < 0
        || rect.offset.y < 0
        || rect.extent.width <= 0
        || rect.extent.height <= 0
        || rect.offset.x.checked_add(rect.extent.width).is_none()
        || rect.offset.y.checked_add(rect.extent.height).is_none()
        || ![
            fov.angle_left,
            fov.angle_right,
            fov.angle_up,
            fov.angle_down,
        ]
        .iter()
        .all(|angle| angle.is_finite() && angle.abs() < std::f32::consts::FRAC_PI_2)
        || fov.angle_left >= fov.angle_right
        || fov.angle_down >= fov.angle_up
    {
        return Err(());
    }
    Ok(EyeMetadata {
        pose: view.pose,
        fov,
        swapchain_id: view.sub_image.swapchain.into_raw(),
        image_rect: rect,
        image_array_index: view.sub_image.image_array_index,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;

    fn eye(index: u32) -> xr::CompositionLayerProjectionView {
        xr::CompositionLayerProjectionView {
            ty: xr::CompositionLayerProjectionView::TYPE,
            next: ptr::null(),
            pose: xr::Posef {
                orientation: xr::Quaternionf {
                    w: 1.0,
                    ..Default::default()
                },
                position: xr::Vector3f {
                    x: index as f32 * 0.064,
                    ..Default::default()
                },
            },
            fov: xr::Fovf {
                angle_left: -0.7,
                angle_right: 0.7,
                angle_down: -0.7,
                angle_up: 0.7,
            },
            sub_image: xr::SwapchainSubImage {
                swapchain: xr::Swapchain::from_raw(40),
                image_array_index: index,
                image_rect: xr::Rect2Di {
                    offset: xr::Offset2Di { x: 0, y: 0 },
                    extent: xr::Extent2Di {
                        width: 1280,
                        height: 1280,
                    },
                },
            },
        }
    }

    fn projection(
        eyes: &[xr::CompositionLayerProjectionView; 2],
    ) -> xr::CompositionLayerProjection {
        xr::CompositionLayerProjection {
            ty: xr::CompositionLayerProjection::TYPE,
            next: ptr::null(),
            layer_flags: xr::CompositionLayerFlags::EMPTY,
            space: xr::Space::from_raw(9),
            view_count: 2,
            views: eyes.as_ptr(),
        }
    }

    fn info(layers: &[*const xr::CompositionLayerBaseHeader]) -> xr::FrameEndInfo {
        xr::FrameEndInfo {
            ty: xr::FrameEndInfo::TYPE,
            next: ptr::null(),
            display_time: xr::Time::from_nanos(123),
            environment_blend_mode: xr::EnvironmentBlendMode::OPAQUE,
            layer_count: layers.len() as u32,
            layers: layers.as_ptr(),
        }
    }

    #[test]
    fn copies_stereo_metadata_without_retaining_pointer_chains() {
        let eyes = [eye(0), eye(1)];
        let projection = projection(&eyes);
        let layers = [(&projection as *const xr::CompositionLayerProjection).cast()];
        let input = info(&layers);
        let observer = ProjectionObserver::default();
        // SAFETY: input, layers, projection and eyes all live through observation.
        unsafe {
            observer.observe(xr::Session::from_raw(7), &input);
        }
        let value = observer.latest.lock().unwrap().unwrap();
        assert_eq!(value.submission_id, 1);
        assert_eq!(value.session_id, 7);
        assert_eq!(value.space_id, 9);
        assert_eq!(value.display_time_ns, 123);
        assert_eq!(value.eyes[1].image_array_index, 1);
        assert_eq!(value.eyes[0].image_rect.extent.width, 1280);
        assert_eq!(value.eyes[1].pose, eyes[1].pose);
        assert_eq!(value.eyes[0].fov, eyes[0].fov);
        // SAFETY: same live initialized structures, newer diagnostic submission.
        unsafe {
            observer.observe(xr::Session::from_raw(7), &input);
        }
        assert_eq!(observer.latest.lock().unwrap().unwrap().submission_id, 2);
        let empty = info(&[]);
        // SAFETY: layer_count is zero so the empty slice's pointer is not followed.
        unsafe {
            observer.observe(xr::Session::from_raw(7), &empty);
        }
        assert!(observer.latest.lock().unwrap().is_none());
        assert_eq!(observer.accepted.load(Ordering::Relaxed), 2);
        assert_eq!(observer.no_projection.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn rejects_ambiguous_extended_or_invalid_inputs() {
        let mut eyes = [eye(0), eye(1)];
        for case in 0..6 {
            match case {
                2 => eyes[0].sub_image.image_rect.extent.width = 0,
                3 => eyes[0].fov.angle_up = f32::NAN,
                4 => eyes[0].next = ptr::dangling(),
                _ => {}
            }
            let mut projection = projection(&eyes);
            match case {
                0 => projection.view_count = 1,
                1 => projection.next = ptr::dangling(),
                5 => projection.space = xr::Space::NULL,
                _ => {}
            }
            let layers = [(&projection as *const xr::CompositionLayerProjection).cast()];
            let input = info(&layers);
            // SAFETY: all followed pointers are live; the nonnull chain is rejected unread.
            assert!(unsafe { inspect(xr::Session::from_raw(7), &input, 1) }.is_err());
            eyes = [eye(0), eye(1)];
        }
        let projection = projection(&eyes);
        let ptr = (&projection as *const xr::CompositionLayerProjection).cast();
        for layers in [vec![ptr, ptr], vec![ptr; MAX_LAYERS as usize + 1]] {
            let input = info(&layers);
            // SAFETY: every followed layer pointer and its view array remain live.
            assert!(unsafe { inspect(xr::Session::from_raw(7), &input, 1) }.is_err());
        }
    }

    #[test]
    fn contended_slot_drops_observation_instead_of_waiting() {
        let observer = ProjectionObserver::default();
        let guard = observer.latest.lock().unwrap();
        let empty = info(&[]);
        // SAFETY: empty initialized frame input, no layer dereferences.
        unsafe {
            observer.observe(xr::Session::from_raw(7), &empty);
        }
        assert_eq!(observer.busy.load(Ordering::Relaxed), 1);
        drop(guard);
    }
}
