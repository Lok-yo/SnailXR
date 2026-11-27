//! Finite MediaCodec Surface to AImageReader/AHardwareBuffer ownership probe.

use std::ffi::CStr;
use std::os::fd::{FromRawFd, OwnedFd};
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::avc_fixture::{startup_bytes, ACCESS_UNIT_COUNT};

const AVC_MIME: &CStr = c"video/avc";
const KEY_MIME: &CStr = c"mime";
const KEY_WIDTH: &CStr = c"width";
const KEY_HEIGHT: &CStr = c"height";
/// AImageReader queue depth. The sink may retain `native_handoff::CAPACITY`
/// images for the GPU at once; the codec needs its own buffers on top of that
/// or it starves (Qualcomm reported "only 3 buffers allocated" and ~100 ms
/// decode latency with a depth of exactly 3).
const MAX_IMAGES: i32 = 6;
const _: () = assert!(MAX_IMAGES as usize >= crate::native_handoff::CAPACITY + 3);
const _: () = assert!(MAX_IMAGES as usize + 1 <= ACCESS_UNIT_COUNT);
const TIMEOUT: Duration = Duration::from_secs(3);
const POLL_PAUSE: Duration = Duration::from_micros(100);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NativeImageProbeError {
    ReaderCreationFailed(i32),
    ReaderWindowFailed(i32),
    FormatCreationFailed,
    CodecCreationFailed,
    ConfigureFailed(i32),
    StartFailed(i32),
    FixtureInvalid,
    InvalidDimensions,
    InputStatus(isize),
    InputUnavailable,
    InputTooSmall,
    QueueFailed(i32),
    OutputStatus(isize),
    OutputReleaseFailed(i32),
    ImageAcquireFailed(i32),
    ImagePropertyFailed(i32),
    HardwareBufferFailed(i32),
    FenceDuplicateFailed(i32),
    ImageCapacityViolated,
    MaxImagesNotObserved,
    TimedOut,
    StopFailed(i32),
}

impl core::fmt::Display for NativeImageProbeError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(formatter, "native-image probe error: {self:?}")
    }
}

struct NativeReader(NonNull<ndk_sys::AImageReader>);

impl NativeReader {
    fn as_ptr(&self) -> *mut ndk_sys::AImageReader {
        self.0.as_ptr()
    }
}

/// Thread-local shared ownership keeps the reader alive through every image.
#[derive(Clone)]
pub(crate) struct Reader(Rc<NativeReader>);

impl Reader {
    pub(crate) fn new(width: u32, height: u32) -> Result<Self, NativeImageProbeError> {
        if !crate::image_layout::supported_native_extent(width, height) {
            return Err(NativeImageProbeError::InvalidDimensions);
        }
        let mut pointer = std::ptr::null_mut();
        // SAFETY: writable output; PRIVATE plus GPU sampling is supported from
        // API 26 and the Quest target is API 34.
        let status = unsafe {
            ndk_sys::AImageReader_newWithUsage(
                width as i32,
                height as i32,
                ndk_sys::AIMAGE_FORMATS::AIMAGE_FORMAT_PRIVATE.0 as i32,
                ndk_sys::AHardwareBuffer_UsageFlags::AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE.0,
                MAX_IMAGES,
                &mut pointer,
            )
        };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(NativeImageProbeError::ReaderCreationFailed(status.0));
        }
        NonNull::new(pointer)
            .map(|pointer| Self(Rc::new(NativeReader(pointer))))
            .ok_or(NativeImageProbeError::ReaderCreationFailed(status.0))
    }

    pub(crate) fn window(&self) -> Result<NonNull<ndk_sys::ANativeWindow>, NativeImageProbeError> {
        let mut pointer = std::ptr::null_mut();
        // SAFETY: reader and writable output are valid; reader owns the window.
        let status = unsafe { ndk_sys::AImageReader_getWindow(self.0.as_ptr(), &mut pointer) };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(NativeImageProbeError::ReaderWindowFailed(status.0));
        }
        NonNull::new(pointer).ok_or(NativeImageProbeError::ReaderWindowFailed(status.0))
    }
}

impl Drop for NativeReader {
    fn drop(&mut self) {
        // SAFETY: the uniquely owned reader is deleted after codecs/images.
        unsafe { ndk_sys::AImageReader_delete(self.0.as_ptr()) };
    }
}

struct Format(NonNull<ndk_sys::AMediaFormat>);

impl Format {
    fn new(width: u32, height: u32) -> Result<Self, NativeImageProbeError> {
        // SAFETY: allocation has no inputs and is checked.
        let pointer = unsafe { ndk_sys::AMediaFormat_new() };
        let format =
            Self(NonNull::new(pointer).ok_or(NativeImageProbeError::FormatCreationFailed)?);
        // SAFETY: format and static keys are live.
        unsafe {
            ndk_sys::AMediaFormat_setString(
                format.0.as_ptr(),
                KEY_MIME.as_ptr(),
                AVC_MIME.as_ptr(),
            );
            ndk_sys::AMediaFormat_setInt32(format.0.as_ptr(), KEY_WIDTH.as_ptr(), width as i32);
            ndk_sys::AMediaFormat_setInt32(format.0.as_ptr(), KEY_HEIGHT.as_ptr(), height as i32);
        }
        Ok(format)
    }
}

impl Drop for Format {
    fn drop(&mut self) {
        // SAFETY: unique format ownership.
        unsafe { ndk_sys::AMediaFormat_delete(self.0.as_ptr()) };
    }
}

struct Codec {
    pointer: NonNull<ndk_sys::AMediaCodec>,
    started: bool,
}

impl Codec {
    fn new() -> Result<Self, NativeImageProbeError> {
        // SAFETY: static MIME C string; pointer is checked.
        let pointer = unsafe { ndk_sys::AMediaCodec_createDecoderByType(AVC_MIME.as_ptr()) };
        Ok(Self {
            pointer: NonNull::new(pointer).ok_or(NativeImageProbeError::CodecCreationFailed)?,
            started: false,
        })
    }

    fn configure_start(
        &mut self,
        format: &Format,
        window: NonNull<ndk_sys::ANativeWindow>,
    ) -> Result<(), NativeImageProbeError> {
        // SAFETY: all handles are live; surface output is clear/non-secure.
        let status = unsafe {
            ndk_sys::AMediaCodec_configure(
                self.pointer.as_ptr(),
                format.0.as_ptr(),
                window.as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(NativeImageProbeError::ConfigureFailed(status.0));
        }
        // SAFETY: configured codec is started once.
        let status = unsafe { ndk_sys::AMediaCodec_start(self.pointer.as_ptr()) };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            return Err(NativeImageProbeError::StartFailed(status.0));
        }
        self.started = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), NativeImageProbeError> {
        if !self.started {
            return Ok(());
        }
        // SAFETY: started codec is stopped once.
        let status = unsafe { ndk_sys::AMediaCodec_stop(self.pointer.as_ptr()) };
        self.started = false;
        if status == ndk_sys::media_status_t::AMEDIA_OK {
            Ok(())
        } else {
            Err(NativeImageProbeError::StopFailed(status.0))
        }
    }
}

impl Drop for Codec {
    fn drop(&mut self) {
        let _ = self.stop();
        // SAFETY: unique codec ownership is released once.
        let status = unsafe { ndk_sys::AMediaCodec_delete(self.pointer.as_ptr()) };
        if status != ndk_sys::media_status_t::AMEDIA_OK {
            log::error!("M8 native-image codec delete failed: {}", status.0);
        }
    }
}

struct Image {
    pointer: NonNull<ndk_sys::AImage>,
    release_fence: i32,
}

impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: transfers the uniquely owned image and its current release
        // dependency back to Android exactly once.
        unsafe { ndk_sys::AImage_deleteAsync(self.pointer.as_ptr(), self.release_fence) };
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NativeImageProbeReport {
    pub reader_max_images: i32,
    pub image_width: i32,
    pub image_height: i32,
    pub image_format: i32,
    pub image_timestamp_ns: i64,
    pub image_dataspace: i32,
    pub acquire_fence_present: bool,
    pub ahb_width: u32,
    pub ahb_height: u32,
    pub ahb_layers: u32,
    pub ahb_format: u32,
    pub ahb_usage: u64,
    pub ahb_stride: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NativeImageBatchReport {
    pub reader_max_images: i32,
    pub frames_submitted: usize,
    pub frames_rendered: usize,
    pub images_acquired: usize,
    pub queued_unacquired_at_reader_teardown: usize,
    pub acquire_fences_present: usize,
    pub max_images_acquired_observed: bool,
    pub image_timestamps_ns: [i64; MAX_IMAGES as usize],
}

/// One acquired image retained only until the Vulkan startup hook completes.
pub(crate) struct PendingNativeImage {
    image: Image,
    hardware_buffer: NonNull<ndk_sys::AHardwareBuffer>,
    report: NativeImageProbeReport,
    _reader: Reader,
}

impl PendingNativeImage {
    pub(crate) fn report(&self) -> NativeImageProbeReport {
        self.report
    }

    pub(crate) fn hardware_buffer(&self) -> NonNull<std::ffi::c_void> {
        self.hardware_buffer.cast()
    }

    pub(crate) fn duplicate_acquire_fence(&self) -> Result<i32, NativeImageProbeError> {
        if self.image.release_fence < 0 {
            return Ok(-1);
        }
        // SAFETY: the image owns a live acquire fence; `dup` creates an
        // independent descriptor for Vulkan to consume.
        let duplicate = unsafe { ndk_sys::dup(self.image.release_fence) };
        if duplicate < 0 {
            return Err(NativeImageProbeError::FenceDuplicateFailed(
                std::io::Error::last_os_error().raw_os_error().unwrap_or(-1),
            ));
        }
        Ok(duplicate)
    }

    pub(crate) fn set_release_fence(&mut self, release_fence: i32) {
        let acquire_fence = std::mem::replace(&mut self.image.release_fence, release_fence);
        if acquire_fence >= 0 {
            // SAFETY: successful GPU sampling supersedes the original
            // producer fence; close this still-owned descriptor once.
            drop(unsafe { OwnedFd::from_raw_fd(acquire_fence) });
        }
    }
}

/// Three delayed decoded images plus their reader ownership.
///
/// Field order returns every image before deleting the reader, including on
/// early error or panic.
pub(crate) struct PendingNativeImageBatch {
    images: Vec<PendingNativeImage>,
    _reader: Reader,
    report: NativeImageBatchReport,
}

impl PendingNativeImageBatch {
    pub(crate) fn report(&self) -> NativeImageBatchReport {
        self.report
    }

    pub(crate) fn retained_images(&self) -> usize {
        self.images.len()
    }

    pub(crate) fn first_image_report(&self) -> Option<NativeImageProbeReport> {
        self.images.first().map(PendingNativeImage::report)
    }

    pub(crate) fn pop_image(&mut self) -> Option<PendingNativeImage> {
        self.images.pop()
    }
}

fn image_i32(
    image: NonNull<ndk_sys::AImage>,
    getter: unsafe extern "C" fn(*const ndk_sys::AImage, *mut i32) -> ndk_sys::media_status_t,
) -> Result<i32, NativeImageProbeError> {
    let mut value = 0;
    // SAFETY: image and writable output are valid for the selected getter.
    let status = unsafe { getter(image.as_ptr(), &mut value) };
    if status == ndk_sys::media_status_t::AMEDIA_OK {
        Ok(value)
    } else {
        Err(NativeImageProbeError::ImagePropertyFailed(status.0))
    }
}

pub(crate) fn acquire_native_images(
    stereo: bool,
) -> Result<PendingNativeImageBatch, NativeImageProbeError> {
    let (width, height) = if stereo { (640, 360) } else { (320, 180) };
    let reader = Reader::new(width, height)?;
    let window = reader.window()?;
    let format = Format::new(width, height)?;
    let mut codec = Codec::new()?;
    codec.configure_start(&format, window)?;
    let bytes = startup_bytes(stereo);
    let units = snail_codec::parse_annex_b_access_units::<ACCESS_UNIT_COUNT>(bytes)
        .map_err(|_| NativeImageProbeError::FixtureInvalid)?;
    let deadline = Instant::now() + TIMEOUT;
    let target_frames = MAX_IMAGES as usize + 1;
    let mut submitted = 0_usize;
    let mut rendered = 0_usize;
    let mut images = Vec::with_capacity(MAX_IMAGES as usize);
    let mut max_images_acquired_observed = false;

    while Instant::now() < deadline && (rendered < target_frames || !max_images_acquired_observed) {
        if submitted < target_frames {
            // SAFETY: zero-timeout input poll on the live codec.
            let index =
                unsafe { ndk_sys::AMediaCodec_dequeueInputBuffer(codec.pointer.as_ptr(), 0) };
            if index >= 0 {
                let unit = units
                    .bytes(bytes, submitted)
                    .ok_or(NativeImageProbeError::FixtureInvalid)?;
                let mut capacity = 0;
                // SAFETY: the index is leased from this codec.
                let pointer = unsafe {
                    ndk_sys::AMediaCodec_getInputBuffer(
                        codec.pointer.as_ptr(),
                        index as usize,
                        &mut capacity,
                    )
                };
                let pointer =
                    NonNull::new(pointer).ok_or(NativeImageProbeError::InputUnavailable)?;
                if unit.len() > capacity {
                    return Err(NativeImageProbeError::InputTooSmall);
                }
                // SAFETY: validated capacity and non-overlapping source.
                unsafe {
                    std::ptr::copy_nonoverlapping(unit.as_ptr(), pointer.as_ptr(), unit.len());
                }
                // SAFETY: transfers the leased input index back once.
                let status = unsafe {
                    ndk_sys::AMediaCodec_queueInputBuffer(
                        codec.pointer.as_ptr(),
                        index as usize,
                        0,
                        unit.len(),
                        u64::try_from(submitted + 1)
                            .map_err(|_| NativeImageProbeError::FixtureInvalid)?,
                        0,
                    )
                };
                if status != ndk_sys::media_status_t::AMEDIA_OK {
                    return Err(NativeImageProbeError::QueueFailed(status.0));
                }
                submitted += 1;
            } else if index != ndk_sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
                return Err(NativeImageProbeError::InputStatus(index));
            }
        }

        let mut info = ndk_sys::AMediaCodecBufferInfo {
            offset: 0,
            size: 0,
            presentationTimeUs: 0,
            flags: 0,
        };
        // SAFETY: zero-timeout output poll and writable info.
        let index = unsafe {
            ndk_sys::AMediaCodec_dequeueOutputBuffer(codec.pointer.as_ptr(), &mut info, 0)
        };
        if index >= 0 {
            // SAFETY: releasing with render=true queues this output to reader.
            let status = unsafe {
                ndk_sys::AMediaCodec_releaseOutputBuffer(
                    codec.pointer.as_ptr(),
                    index as usize,
                    true,
                )
            };
            if status != ndk_sys::media_status_t::AMEDIA_OK {
                return Err(NativeImageProbeError::OutputReleaseFailed(status.0));
            }
            rendered += 1;
            if images.len() < MAX_IMAGES as usize {
                images.push(acquire_pending_image(&reader, deadline)?);
            } else {
                max_images_acquired_observed = observe_max_images(&reader, deadline)?;
            }
        } else if index != ndk_sys::AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize
            && index != ndk_sys::AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED as isize
            && index != ndk_sys::AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED as isize
        {
            return Err(NativeImageProbeError::OutputStatus(index));
        }
        std::thread::sleep(POLL_PAUSE);
    }
    if submitted != target_frames || rendered != target_frames {
        return Err(NativeImageProbeError::TimedOut);
    }
    if images.len() != MAX_IMAGES as usize {
        return Err(NativeImageProbeError::ImageCapacityViolated);
    }
    if !max_images_acquired_observed {
        return Err(NativeImageProbeError::MaxImagesNotObserved);
    }
    let mut image_timestamps_ns = [0_i64; MAX_IMAGES as usize];
    let mut acquire_fences_present = 0_usize;
    for (index, image) in images.iter().enumerate() {
        image_timestamps_ns[index] = image.report.image_timestamp_ns;
        acquire_fences_present += usize::from(image.report.acquire_fence_present);
    }
    let report = NativeImageBatchReport {
        reader_max_images: MAX_IMAGES,
        frames_submitted: submitted,
        frames_rendered: rendered,
        images_acquired: images.len(),
        queued_unacquired_at_reader_teardown: rendered.saturating_sub(images.len()),
        acquire_fences_present,
        max_images_acquired_observed,
        image_timestamps_ns,
    };
    codec.stop()?;
    drop(codec);
    drop(format);
    Ok(PendingNativeImageBatch {
        images,
        _reader: reader,
        report,
    })
}

fn acquire_pending_image(
    reader: &Reader,
    deadline: Instant,
) -> Result<PendingNativeImage, NativeImageProbeError> {
    let image = loop {
        if Instant::now() >= deadline {
            return Err(NativeImageProbeError::TimedOut);
        }
        let mut image = std::ptr::null_mut();
        let mut fence = -1;
        // SAFETY: reader and writable outputs are valid; ownership transfers
        // only on AMEDIA_OK.
        let status = unsafe {
            ndk_sys::AImageReader_acquireLatestImageAsync(reader.0.as_ptr(), &mut image, &mut fence)
        };
        if status == ndk_sys::media_status_t::AMEDIA_OK {
            break Image {
                pointer: NonNull::new(image)
                    .ok_or(NativeImageProbeError::ImageAcquireFailed(status.0))?,
                release_fence: fence,
            };
        }
        if status != ndk_sys::media_status_t::AMEDIA_IMGREADER_NO_BUFFER_AVAILABLE {
            return Err(NativeImageProbeError::ImageAcquireFailed(status.0));
        }
        std::thread::sleep(POLL_PAUSE);
    };
    inspect_image(reader, image)
}

/// One zero-wait FIFO acquisition for finite identity/ownership qualification.
/// Live presentation will select newest-ready output separately.
pub(crate) fn try_acquire_next_image(
    reader: &Reader,
) -> Result<Option<PendingNativeImage>, NativeImageProbeError> {
    let mut pointer = std::ptr::null_mut();
    let mut fence = -1;
    // SAFETY: live reader and writable outputs; ownership transfers on success.
    let status = unsafe {
        ndk_sys::AImageReader_acquireNextImageAsync(reader.0.as_ptr(), &mut pointer, &mut fence)
    };
    if status == ndk_sys::media_status_t::AMEDIA_IMGREADER_NO_BUFFER_AVAILABLE {
        return Ok(None);
    }
    if status != ndk_sys::media_status_t::AMEDIA_OK {
        return Err(NativeImageProbeError::ImageAcquireFailed(status.0));
    }
    let image = Image {
        pointer: NonNull::new(pointer)
            .ok_or(NativeImageProbeError::ImageAcquireFailed(status.0))?,
        release_fence: fence,
    };
    inspect_image(reader, image).map(Some)
}

fn inspect_image(
    reader: &Reader,
    image: Image,
) -> Result<PendingNativeImage, NativeImageProbeError> {
    let image_width = image_i32(image.pointer, ndk_sys::AImage_getWidth)?;
    let image_height = image_i32(image.pointer, ndk_sys::AImage_getHeight)?;
    let image_format = image_i32(image.pointer, ndk_sys::AImage_getFormat)?;
    let image_dataspace = image_i32(image.pointer, ndk_sys::AImage_getDataSpace)?;
    let mut image_timestamp_ns = 0;
    // SAFETY: image and timestamp output are valid.
    let status =
        unsafe { ndk_sys::AImage_getTimestamp(image.pointer.as_ptr(), &mut image_timestamp_ns) };
    if status != ndk_sys::media_status_t::AMEDIA_OK {
        return Err(NativeImageProbeError::ImagePropertyFailed(status.0));
    }
    let mut hardware_buffer = std::ptr::null_mut();
    // SAFETY: image and writable borrowed-buffer output are valid.
    let status =
        unsafe { ndk_sys::AImage_getHardwareBuffer(image.pointer.as_ptr(), &mut hardware_buffer) };
    if status != ndk_sys::media_status_t::AMEDIA_OK {
        return Err(NativeImageProbeError::HardwareBufferFailed(status.0));
    }
    let hardware_buffer = NonNull::new(hardware_buffer)
        .ok_or(NativeImageProbeError::HardwareBufferFailed(status.0))?;
    let mut description = ndk_sys::AHardwareBuffer_Desc {
        width: 0,
        height: 0,
        layers: 0,
        format: 0,
        usage: 0,
        stride: 0,
        rfu0: 0,
        rfu1: 0,
    };
    // SAFETY: borrowed buffer stays valid until image deletion below.
    unsafe { ndk_sys::AHardwareBuffer_describe(hardware_buffer.as_ptr(), &mut description) };
    let report = NativeImageProbeReport {
        reader_max_images: MAX_IMAGES,
        image_width,
        image_height,
        image_format,
        image_timestamp_ns,
        image_dataspace,
        acquire_fence_present: image.release_fence >= 0,
        ahb_width: description.width,
        ahb_height: description.height,
        ahb_layers: description.layers,
        ahb_format: description.format,
        ahb_usage: description.usage,
        ahb_stride: description.stride,
    };
    Ok(PendingNativeImage {
        image,
        hardware_buffer,
        report,
        _reader: reader.clone(),
    })
}

fn observe_max_images(reader: &Reader, deadline: Instant) -> Result<bool, NativeImageProbeError> {
    while Instant::now() < deadline {
        let mut image = std::ptr::null_mut();
        let mut fence = -1;
        // SAFETY: reader and writable outputs are valid. With three images
        // retained, ownership must not transfer for the fourth acquisition.
        let status = unsafe {
            ndk_sys::AImageReader_acquireLatestImageAsync(reader.0.as_ptr(), &mut image, &mut fence)
        };
        if status == ndk_sys::media_status_t::AMEDIA_IMGREADER_MAX_IMAGES_ACQUIRED {
            return Ok(true);
        }
        if status == ndk_sys::media_status_t::AMEDIA_OK {
            if let Some(pointer) = NonNull::new(image) {
                // SAFETY: capacity violation still transferred an image; return
                // it immediately before failing the probe.
                unsafe { ndk_sys::AImage_deleteAsync(pointer.as_ptr(), fence) };
            }
            return Err(NativeImageProbeError::ImageCapacityViolated);
        }
        if status != ndk_sys::media_status_t::AMEDIA_IMGREADER_NO_BUFFER_AVAILABLE {
            return Err(NativeImageProbeError::ImageAcquireFailed(status.0));
        }
        std::thread::sleep(POLL_PAUSE);
    }
    Err(NativeImageProbeError::MaxImagesNotObserved)
}
