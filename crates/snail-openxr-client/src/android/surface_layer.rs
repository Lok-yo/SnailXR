//! Video layer fed by an Android decoder (`XR_KHR_android_surface_swapchain`).
//!
//! The runtime creates the swapchain together with an `android.view.Surface`.
//! A `MediaCodec` configured with that surface renders decoded frames
//! straight into the compositor's buffer queue: the application never
//! touches the pixels, converts nothing and copies nothing. The compositor
//! samples the newest frame once per display refresh, with its own filtering,
//! so a desktop shown this way keeps its native resolution.

use std::ffi::c_void;
use std::ptr;

use openxr as xr;
use xr::sys::Handle as _;

use super::BootstrapError;
use crate::NativeWindow;

unsafe extern "C" {
    fn ANativeWindow_fromSurface(env: *mut c_void, surface: *mut c_void) -> *mut c_void;
}

/// `JNI_VERSION_1_6`.
const JNI_VERSION_1_6: i32 = 0x0001_0006;
/// `JNI_OK`.
const JNI_OK: i32 = 0;

/// The leading entries of the JNI invocation interface (`JNIInvokeInterface`),
/// enough to reach `GetEnv`.
#[repr(C)]
struct JniInvokeInterface {
    reserved0: *mut c_void,
    reserved1: *mut c_void,
    reserved2: *mut c_void,
    destroy_java_vm: *mut c_void,
    attach_current_thread: unsafe extern "system" fn(
        vm: *mut *const JniInvokeInterface,
        env: *mut *mut c_void,
        args: *mut c_void,
    ) -> i32,
    detach_current_thread: *mut c_void,
    get_env: unsafe extern "system" fn(
        vm: *mut *const JniInvokeInterface,
        env: *mut *mut c_void,
        version: i32,
    ) -> i32,
}

/// The JNI environment of the calling thread, attaching it if needed (the
/// `android_main` thread already is).
///
/// # Safety
///
/// `vm` must be the process `JavaVM*`.
unsafe fn current_jni_env(vm: *mut c_void) -> Result<*mut c_void, BootstrapError> {
    let vm = vm.cast::<*const JniInvokeInterface>();
    if vm.is_null() {
        return Err(BootstrapError::new("find JNI environment", "no JavaVM"));
    }
    let mut env = ptr::null_mut();
    // SAFETY: `vm` points at the JavaVM function table pointer.
    let table = unsafe { &**vm };
    // SAFETY: standard JNI invocation calls with valid out pointers.
    let status = unsafe { (table.get_env)(vm, &mut env, JNI_VERSION_1_6) };
    if status == JNI_OK && !env.is_null() {
        return Ok(env);
    }
    // SAFETY: as above.
    let status = unsafe { (table.attach_current_thread)(vm, &mut env, ptr::null_mut()) };
    if status == JNI_OK && !env.is_null() {
        Ok(env)
    } else {
        Err(BootstrapError::new(
            "find JNI environment",
            format!("AttachCurrentThread returned {status}"),
        ))
    }
}

/// One surface swapchain and the native window decoders render into.
pub(super) struct SurfaceLayer {
    swapchain: xr::Swapchain<xr::Vulkan>,
    window: NativeWindow,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl SurfaceLayer {
    /// Creates a `width × height` surface swapchain on `session`.
    pub(super) fn create(
        instance: &xr::Instance,
        session: &xr::Session<xr::Vulkan>,
        vm: *mut c_void,
        width: u32,
        height: u32,
    ) -> Result<Self, BootstrapError> {
        let Some(ext) = instance.exts().khr_android_surface_swapchain else {
            return Err(BootstrapError::new(
                "create surface swapchain",
                "XR_KHR_android_surface_swapchain is not enabled",
            ));
        };
        let info = xr::sys::SwapchainCreateInfo {
            ty: xr::sys::SwapchainCreateInfo::TYPE,
            next: ptr::null(),
            create_flags: xr::sys::SwapchainCreateFlags::EMPTY,
            usage_flags: xr::sys::SwapchainUsageFlags::SAMPLED
                | xr::sys::SwapchainUsageFlags::COLOR_ATTACHMENT,
            // XR_KHR_android_surface_swapchain requires format, sample,
            // face, array and mip counts to be zero (the producer decides).
            format: 0,
            sample_count: 0,
            width,
            height,
            face_count: 0,
            array_size: 0,
            mip_count: 0,
        };
        let mut handle = xr::sys::Swapchain::NULL;
        let mut surface: xr::sys::platform::jobject = ptr::null_mut();
        // SAFETY: valid session handle, info and out pointers; the extension
        // was enabled at instance creation.
        let result = unsafe {
            (ext.create_swapchain_android_surface)(
                session.as_raw(),
                &info,
                &mut handle,
                &mut surface,
            )
        };
        if result.into_raw() < 0 {
            return Err(BootstrapError::new(
                "create surface swapchain",
                format!("{result:?}"),
            ));
        }
        // SAFETY: the runtime just created `handle` on `session`; the
        // wrapper destroys it on drop.
        let swapchain = unsafe { xr::Swapchain::from_raw(session.clone(), handle) };
        if surface.is_null() {
            return Err(BootstrapError::new(
                "create surface swapchain",
                "the runtime returned no Surface",
            ));
        }
        // SAFETY: `vm` is the process JavaVM; `surface` is the live Surface
        // of the swapchain, valid while it exists.
        let window = unsafe {
            let env = current_jni_env(vm)?;
            ANativeWindow_fromSurface(env, surface.cast())
        };
        if window.is_null() {
            return Err(BootstrapError::new(
                "create surface swapchain",
                "ANativeWindow_fromSurface returned null",
            ));
        }
        Ok(Self {
            swapchain,
            // SAFETY: `ANativeWindow_fromSurface` returned an acquired
            // reference, now owned by `NativeWindow`.
            window: unsafe { NativeWindow::from_owned(window) },
            width,
            height,
        })
    }

    pub(super) fn swapchain(&self) -> &xr::Swapchain<xr::Vulkan> {
        &self.swapchain
    }

    /// Another reference to the window decoders render into.
    pub(super) fn window(&self) -> NativeWindow {
        self.window.clone()
    }
}
