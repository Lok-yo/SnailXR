//! Bounded native-buffer leases and GPU-completion return commands. `AImage`
//! and its thread-local reader never cross this boundary; an opaque borrowed
//! AHardwareBuffer address and an independently owned acquire FD may cross.
//!
//! The producer retains at most three native images until their unique tokens
//! return. Generation invalidation removes eligibility, never owner retention.
use std::num::NonZeroUsize;
use std::os::fd::OwnedFd;
use std::sync::{mpsc, Arc, Mutex};

pub(crate) const CAPACITY: usize = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Identity {
    pub generation: u64,
    pub serial: u64,
    pub frame_id: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DescriptorInfo {
    pub visible_width: u32,
    pub visible_height: u32,
    pub physical_width: u32,
    pub physical_height: u32,
    pub layers: u32,
    pub acquire_fence_present: bool,
}

/// Borrowed native buffer capability coupled to one retained owner image.
/// The duplicate acquire FD is independently owned by this descriptor.
pub(crate) struct NativeDescriptor {
    buffer: NonZeroUsize,
    visible_width: u32,
    visible_height: u32,
    physical_width: u32,
    physical_height: u32,
    layers: u32,
    acquire_fence: Option<OwnedFd>,
}

impl NativeDescriptor {
    /// # Safety
    /// `buffer` must belong to the exact native image retained by the producer
    /// for this token. The producer must not release it until the token return.
    #[allow(clippy::too_many_arguments)]
    pub(crate) unsafe fn new(
        buffer: NonZeroUsize,
        visible_width: u32,
        visible_height: u32,
        physical_width: u32,
        physical_height: u32,
        layers: u32,
        acquire_fence: Option<OwnedFd>,
    ) -> Result<Self, &'static str> {
        if visible_width == 0
            || visible_height == 0
            || physical_width == 0
            || physical_height == 0
            || layers == 0
            || visible_width > physical_width
            || visible_height > physical_height
        {
            return Err("invalid native descriptor dimensions");
        }
        Ok(Self {
            buffer,
            visible_width,
            visible_height,
            physical_width,
            physical_height,
            layers,
            acquire_fence,
        })
    }

    pub(crate) fn info(&self) -> DescriptorInfo {
        DescriptorInfo {
            visible_width: self.visible_width,
            visible_height: self.visible_height,
            physical_width: self.physical_width,
            physical_height: self.physical_height,
            layers: self.layers,
            acquire_fence_present: self.acquire_fence.is_some(),
        }
    }
}

pub(crate) struct Token {
    identity: Identity,
    descriptor: NativeDescriptor,
    /// Exact protocol metadata correlated through codec PTS and AImage PTS.
    /// Local startup probes have None; a stereo network image must have Some.
    render_metadata: Option<snail_protocol::FrameMetadata>,
    returns: mpsc::SyncSender<Returned>,
    disposition: ReturnDisposition,
}

#[derive(Debug)]
pub(crate) enum ReturnDisposition {
    Unread,
    /// GPU completion was proven by the caller; this is its owned release FD,
    /// never the producer acquire FD. None is valid after confirmed quiescence.
    GpuComplete(Option<OwnedFd>),
}

#[derive(Debug)]
pub(crate) struct Returned {
    pub identity: Identity,
    pub disposition: ReturnDisposition,
}

/// A submitted GPU read cannot use the ordinary unread-token Drop path.
#[must_use = "retain through GPU completion and explicitly complete after quiescence"]
pub(crate) struct InFlight {
    token: Option<Token>,
}

impl Token {
    pub(crate) fn identity(&self) -> Identity {
        self.identity
    }

    pub(crate) fn descriptor_info(&self) -> DescriptorInfo {
        self.descriptor.info()
    }

    pub(crate) fn render_metadata(&self) -> Option<snail_protocol::FrameMetadata> {
        self.render_metadata
    }

    /// # Safety
    /// The returned pointer is borrowed from this token and may be used only
    /// while its GPU guard remains outstanding. It must not be retained or
    /// released independently from the producer-owned native image.
    pub(crate) unsafe fn hardware_buffer(&self) -> std::ptr::NonNull<std::ffi::c_void> {
        // SAFETY: NonZeroUsize guarantees a non-null address; provenance and
        // lifetime are the constructor/caller contract above.
        unsafe { std::ptr::NonNull::new_unchecked(self.descriptor.buffer.get() as *mut _) }
    }

    pub(crate) fn take_acquire_fence(&mut self) -> Option<OwnedFd> {
        self.descriptor.acquire_fence.take()
    }

    pub(crate) fn begin_gpu(self) -> InFlight {
        InFlight { token: Some(self) }
    }
}

impl InFlight {
    /// Return ownership after the GPU read is known to have completed.
    ///
    /// # Safety
    /// All GPU access to this image must have completed or been quiesced before
    /// this call. If supplied, fence must be an owned release SYNC_FD for this
    /// exact read, not its producer acquire fence or an unrelated descriptor.
    pub(crate) unsafe fn complete_quiesced(mut self, fence: Option<OwnedFd>) {
        let mut token = self.token.take().expect("GPU token completes once");
        token.disposition = ReturnDisposition::GpuComplete(fence);
        drop(token);
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            #[cfg(target_os = "android")]
            log::error!("M8 abandoned in-flight GPU token: {:?}; retaining owner image until process teardown", token.identity);
            // Fail closed: forgetting the token never emits an unread return
            // while GPU work might still read the source. Owner retention is
            // bounded to three images but can persist until process teardown.
            std::mem::forget(token);
        }
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        // One token per retained image; a slot cannot be reused before its
        // return is consumed. Thus three outstanding tokens fit three returns.
        // A broken invariant fails closed: the producer still retains the image.
        self.returns
            .try_send(Returned {
                identity: self.identity,
                disposition: std::mem::replace(&mut self.disposition, ReturnDisposition::Unread),
            })
            .expect("native token return capacity/lifetime invariant violated");
    }
}

#[derive(Clone)]
pub(crate) struct Handoff(Arc<Mutex<Option<Token>>>);

impl Handoff {
    pub fn new() -> (Self, mpsc::SyncSender<Returned>, mpsc::Receiver<Returned>) {
        let (tx, rx) = mpsc::sync_channel(CAPACITY);
        (Self(Arc::new(Mutex::new(None))), tx, rx)
    }

    /// Called only after the producer stores the image in its owner slot.
    pub fn publish(
        &self,
        identity: Identity,
        descriptor: NativeDescriptor,
        render_metadata: Option<snail_protocol::FrameMetadata>,
        returns: mpsc::SyncSender<Returned>,
    ) {
        let token = Token {
            identity,
            descriptor,
            render_metadata,
            returns,
            disposition: ReturnDisposition::Unread,
        };
        if render_metadata.is_some_and(|metadata| metadata.frame_id.get() != identity.frame_id) {
            // The still-unread token returns its exact retained owner image.
            return;
        }
        if let Ok(mut slot) = self.0.try_lock() {
            *slot = Some(token); // Replacement returns the previous token once.
        } // Contention drops this token, without waiting on the XR thread.
    }

    /// No buffer handle is exposed. Any separately authorized GPU work must
    /// first move the token into InFlight, then prove quiescence before return.
    pub fn take(&self, generation: u64, active: bool) -> Option<Token> {
        let mut slot = self.0.try_lock().ok()?;
        let token = slot.take()?;
        (active && token.identity.generation == generation).then_some(token)
    }

    pub fn invalidate(&self) {
        if let Ok(mut slot) = self.0.try_lock() {
            slot.take();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn id(serial: u64, generation: u64) -> Identity {
        Identity {
            generation,
            serial,
            frame_id: serial,
        }
    }
    fn descriptor() -> NativeDescriptor {
        // SAFETY: model tests never dereference the nonzero sentinel address.
        unsafe { NativeDescriptor::new(NonZeroUsize::new(1).unwrap(), 320, 180, 320, 192, 1, None) }
            .unwrap()
    }
    fn publish(handoff: &Handoff, identity: Identity, tx: mpsc::SyncSender<Returned>) {
        handoff.publish(identity, descriptor(), None, tx);
    }

    #[test]
    fn render_metadata_stays_with_its_image_and_wrong_frame_identity_returns_unread() {
        let (handoff, tx, rx) = Handoff::new();
        let mut metadata = snail_protocol::FrameMetadata {
            frame_id: snail_core::FrameId::new(1),
            config_revision: 7,
            source_time: snail_core::TimestampNs::new(snail_core::ClockDomain::Pc, 80),
            target_display_time: snail_core::TimestampNs::new(
                snail_core::ClockDomain::Headset,
                100,
            ),
            render_pose_time: snail_core::TimestampNs::new(snail_core::ClockDomain::Headset, 100),
            render_pose: snail_core::Pose {
                position: [1.0, 2.0, 3.0],
                ..snail_core::Pose::IDENTITY
            },
            reference_space_generation: 42,
            flags: snail_protocol::FrameFlags::KEYFRAME,
        };
        let original = metadata;
        handoff.publish(id(1, 7), descriptor(), Some(metadata), tx.clone());
        metadata.render_pose.position = [9.0; 3];
        let token = handoff.take(7, true).unwrap();
        assert_eq!(token.render_metadata(), Some(original));
        drop(token);
        assert!(matches!(
            rx.try_recv().unwrap().disposition,
            ReturnDisposition::Unread
        ));
        handoff.publish(id(2, 7), descriptor(), Some(metadata), tx);
        assert!(handoff.take(7, true).is_none());
        let returned = rx.try_recv().unwrap();
        assert_eq!(returned.identity, id(2, 7));
        assert!(matches!(returned.disposition, ReturnDisposition::Unread));
    }

    #[test]
    fn newest_replaces_and_each_token_returns_once() {
        let (handoff, tx, rx) = Handoff::new();
        publish(&handoff, id(1, 7), tx.clone());
        publish(&handoff, id(2, 7), tx.clone());
        assert_eq!(rx.try_recv().unwrap().identity, id(1, 7));
        let selected = handoff.take(7, true).unwrap();
        assert_eq!(selected.identity(), id(2, 7));
        assert!(handoff.take(7, true).is_none());
        drop(selected);
        assert_eq!(rx.try_recv().unwrap().identity, id(2, 7));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn descriptor_access_is_scoped_to_the_live_token() {
        let (handoff, tx, _rx) = Handoff::new();
        publish(&handoff, id(1, 1), tx);
        let mut token = handoff.take(1, true).unwrap();
        assert_eq!(
            token.descriptor_info(),
            DescriptorInfo {
                visible_width: 320,
                visible_height: 180,
                physical_width: 320,
                physical_height: 192,
                layers: 1,
                acquire_fence_present: false,
            }
        );
        // SAFETY: model pointer is inspected, never dereferenced or retained.
        assert_eq!(unsafe { token.hardware_buffer() }.as_ptr() as usize, 1);
        assert!(token.take_acquire_fence().is_none());
    }

    #[test]
    fn acquire_descriptor_owns_and_transfers_its_duplicate_fd() {
        use std::os::fd::AsRawFd;
        let file = std::fs::File::open("/dev/null").unwrap();
        let raw = file.as_raw_fd();
        let descriptor = unsafe {
            NativeDescriptor::new(
                NonZeroUsize::new(1).unwrap(),
                320,
                180,
                320,
                192,
                1,
                Some(file.into()),
            )
        }
        .unwrap();
        let (handoff, tx, _rx) = Handoff::new();
        handoff.publish(id(1, 1), descriptor, None, tx);
        let mut token = handoff.take(1, true).unwrap();
        assert!(token.descriptor_info().acquire_fence_present);
        let fence = token.take_acquire_fence().unwrap();
        assert_eq!(fence.as_raw_fd(), raw);
        assert!(fence.try_clone().is_ok());
    }

    #[test]
    fn descriptor_rejects_invalid_visible_extent() {
        // SAFETY: validation fails before the model sentinel can be exposed.
        let result = unsafe {
            NativeDescriptor::new(NonZeroUsize::new(1).unwrap(), 321, 180, 320, 192, 1, None)
        };
        assert!(matches!(
            result,
            Err("invalid native descriptor dimensions")
        ));
    }

    #[test]
    fn invalidation_does_not_retire_selected_token() {
        let (handoff, tx, rx) = Handoff::new();
        publish(&handoff, id(1, 1), tx.clone());
        let selected = handoff.take(1, true).unwrap();
        publish(&handoff, id(2, 1), tx);
        handoff.invalidate();
        assert_eq!(rx.try_recv().unwrap().identity, id(2, 1));
        assert!(rx.try_recv().is_err());
        drop(selected);
        assert_eq!(rx.try_recv().unwrap().identity, id(1, 1));
    }

    #[test]
    fn stale_or_inactive_selection_returns_instead_of_exposing() {
        let (handoff, tx, rx) = Handoff::new();
        publish(&handoff, id(1, 1), tx.clone());
        assert!(handoff.take(2, true).is_none());
        publish(&handoff, id(2, 2), tx);
        assert!(handoff.take(2, false).is_none());
        assert_eq!(rx.try_recv().unwrap().identity, id(1, 1));
        assert_eq!(rx.try_recv().unwrap().identity, id(2, 2));
    }

    #[test]
    fn three_cross_thread_returns_fit_without_owner_draining() {
        let (handoff, tx, rx) = Handoff::new();
        let tokens = (1..=3)
            .map(|serial| {
                publish(&handoff, id(serial, 1), tx.clone());
                handoff.take(1, true).unwrap()
            })
            .collect::<Vec<_>>();
        std::thread::spawn(move || drop(tokens)).join().unwrap();
        for serial in 1..=3 {
            assert_eq!(rx.try_recv().unwrap().identity, id(serial, 1));
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn contention_never_waits_and_returns_unpublished_token() {
        let (handoff, tx, rx) = Handoff::new();
        let _guard = handoff.0.lock().unwrap();
        publish(&handoff, id(1, 1), tx);
        assert!(handoff.take(1, true).is_none());
        assert_eq!(rx.try_recv().unwrap().identity, id(1, 1));
    }

    #[test]
    fn unread_return_never_supersedes_producer_fence() {
        let (handoff, tx, rx) = Handoff::new();
        publish(&handoff, id(1, 1), tx);
        drop(handoff.take(1, true));
        assert!(matches!(
            rx.try_recv().unwrap().disposition,
            ReturnDisposition::Unread
        ));
    }

    #[test]
    fn pending_gpu_drop_cannot_return_image_as_unread() {
        let (handoff, tx, rx) = Handoff::new();
        publish(&handoff, id(1, 1), tx);
        let gpu = handoff.take(1, true).unwrap().begin_gpu();
        handoff.invalidate();
        drop(gpu);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn quiesced_gpu_return_without_fence_is_distinct_from_unread() {
        let (handoff, tx, rx) = Handoff::new();
        publish(&handoff, id(1, 1), tx);
        let gpu = handoff.take(1, true).unwrap().begin_gpu();
        // SAFETY: model test submits no GPU work, so it is already quiescent.
        unsafe { gpu.complete_quiesced(None) };
        let returned = rx.try_recv().unwrap();
        assert_eq!(returned.identity, id(1, 1));
        assert!(matches!(
            returned.disposition,
            ReturnDisposition::GpuComplete(None)
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn owned_release_descriptor_survives_cross_thread_return() {
        use std::os::fd::AsRawFd;
        let file = std::fs::File::open("/dev/null").unwrap();
        let raw = file.as_raw_fd();
        let fd: OwnedFd = file.into();
        let (_, tx, rx) = Handoff::new();
        std::thread::spawn(move || {
            // Only test the transport envelope; /dev/null is not a SYNC_FD and
            // must never be supplied to complete_quiesced for a native image.
            tx.try_send(Returned {
                identity: id(1, 1),
                disposition: ReturnDisposition::GpuComplete(Some(fd)),
            })
            .unwrap();
        })
        .join()
        .unwrap();
        let returned = rx.try_recv().unwrap();
        let ReturnDisposition::GpuComplete(Some(fd)) = returned.disposition else {
            panic!("release FD missing");
        };
        assert_eq!(fd.as_raw_fd(), raw);
        assert!(fd.try_clone().is_ok());
        // OwnedFd closes automatically if a returned command is discarded.
        drop(fd);
        assert!(rx.try_recv().is_err());
    }
}
