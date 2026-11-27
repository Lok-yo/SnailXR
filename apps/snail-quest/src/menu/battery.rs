//! Headset battery for the watch (plan `BUBBLE_MENU_ROCIO_PLAN.md`, §5.3,
//! BUB-7).
//!
//! Android's `BatteryManager` answers through JNI (`jni-sys` types, already
//! in the build through `ndk-sys`; no `jni` crate). It is read every 30 s on
//! the watch thread, never on the XR thread. The thread attaches itself to
//! the VM on the first read and detaches when the probe is dropped.
//!
//! Elsewhere there is no battery: the watch then draws no battery drop.

/// Level and charging state of the headset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HeadsetBattery {
    /// 0–1.
    pub level: f32,
    pub charging: bool,
}

impl HeadsetBattery {
    /// Whole percent shown in the drop.
    pub(crate) fn percent(self) -> u32 {
        (self.level.clamp(0.0, 1.0) * 100.0).round() as u32
    }
}

#[cfg(target_os = "android")]
pub(crate) use android::{BatteryReader, BatterySource};

#[cfg(not(target_os = "android"))]
/// No battery outside the headset.
pub(crate) struct BatterySource(());

#[cfg(not(target_os = "android"))]
pub(crate) struct BatteryReader(());

#[cfg(not(target_os = "android"))]
impl BatterySource {
    pub(crate) fn open(self) -> BatteryReader {
        BatteryReader(())
    }
}

#[cfg(not(target_os = "android"))]
impl BatteryReader {
    pub(crate) fn read(&mut self) -> Option<HeadsetBattery> {
        None
    }
}

#[cfg(target_os = "android")]
mod android {
    use std::ffi::{c_void, CStr};
    use std::marker::PhantomData;
    use std::ptr;

    use jni_sys::{jobject, jvalue, JNIEnv, JavaVM, JNI_EDETACHED, JNI_OK, JNI_VERSION_1_6};

    use super::HeadsetBattery;

    /// `BatteryManager.BATTERY_PROPERTY_CAPACITY` (percent).
    const BATTERY_PROPERTY_CAPACITY: i32 = 4;
    /// Local references one read creates, at most.
    const LOCAL_FRAME: i32 = 8;

    /// Thread-safe handle carrying the process VM and activity global ref into
    /// the watch thread. Call [`Self::open`] on the watch thread to obtain a
    /// `!Send` [`BatteryReader`] whose JNI attachment stays pinned to that
    /// thread.
    pub(crate) struct BatterySource {
        vm: *mut JavaVM,
        activity: jobject,
    }

    // SAFETY: `vm` is the process-wide `JavaVM*` and `activity` is a JNI global
    // reference; neither has thread-local state until `open()` creates a
    // `!Send` `BatteryReader` on the watch thread.
    unsafe impl Send for BatterySource {}

    impl BatterySource {
        /// # Safety
        ///
        /// `vm` must be the process `JavaVM*` and `activity` a global
        /// reference to the running activity (`AndroidApp::vm_as_ptr` and
        /// `AndroidApp::activity_as_ptr`).
        pub(crate) unsafe fn new(vm: *mut c_void, activity: *mut c_void) -> Self {
            Self {
                vm: vm.cast(),
                activity: activity.cast(),
            }
        }

        /// Opens a `!Send` reader bound to the calling thread.
        pub(crate) fn open(self) -> BatteryReader {
            BatteryReader {
                vm: self.vm,
                activity: self.activity,
                context: ptr::null_mut(),
                attached: false,
                warned: false,
                seen_valid: false,
                _not_send: PhantomData,
            }
        }
    }

    /// Thread-affine JNI battery reader. `!Send` so the thread that attaches
    /// via `AttachCurrentThreadAsDaemon` is always the one that detaches on
    /// drop.
    pub(crate) struct BatteryReader {
        vm: *mut JavaVM,
        activity: jobject,
        /// Global reference to the application context, taken on the first
        /// read: unlike the activity it lives as long as the process.
        context: jobject,
        /// This thread attached itself and must detach on drop.
        attached: bool,
        warned: bool,
        seen_valid: bool,
        _not_send: PhantomData<*mut ()>,
    }

    impl BatteryReader {
        /// The headset battery now, or `None` when Android does not say.
        pub(crate) fn read(&mut self) -> Option<HeadsetBattery> {
            let result = self.env().and_then(|env| {
                // SAFETY: `env` belongs to this thread; every reference used
                // below is local to the frame or a global one.
                unsafe { self.query(env) }
            });
            match result {
                Ok(battery) => {
                    self.seen_valid = true;
                    Some(battery)
                }
                Err(error) => {
                    if !self.warned {
                        self.warned = true;
                        log::warn!("SnailXR watch: headset battery unavailable: {error}");
                    }
                    None
                }
            }
        }

        fn env(&mut self) -> Result<*mut JNIEnv, &'static str> {
            if self.vm.is_null() {
                return Err("no JavaVM");
            }
            let mut env: *mut c_void = ptr::null_mut();
            // SAFETY: `vm` is the process VM (see `new`); out pointers are valid.
            unsafe {
                let invoke = &**self.vm;
                let get_env = invoke.GetEnv.ok_or("GetEnv missing")?;
                match get_env(self.vm, &mut env, JNI_VERSION_1_6) {
                    JNI_OK if !env.is_null() => return Ok(env.cast()),
                    JNI_EDETACHED => {}
                    _ => return Err("GetEnv failed"),
                }
                let attach = invoke
                    .AttachCurrentThreadAsDaemon
                    .ok_or("AttachCurrentThreadAsDaemon missing")?;
                if attach(self.vm, &mut env, ptr::null_mut()) != JNI_OK || env.is_null() {
                    return Err("AttachCurrentThreadAsDaemon failed");
                }
            }
            self.attached = true;
            Ok(env.cast())
        }

        /// # Safety
        ///
        /// `env` must be the JNI environment of the calling thread.
        unsafe fn query(&mut self, env: *mut JNIEnv) -> Result<HeadsetBattery, &'static str> {
            let jni = unsafe { &**env };
            let push = jni.PushLocalFrame.ok_or("PushLocalFrame missing")?;
            let pop = jni.PopLocalFrame.ok_or("PopLocalFrame missing")?;
            if unsafe { push(env, LOCAL_FRAME) } != JNI_OK {
                // `PushLocalFrame` throws OutOfMemoryError on failure; clear it
                // so the next JNI call does not abort under CheckJNI.
                let _ = unsafe { check(env) };
                return Err("PushLocalFrame failed");
            }
            let result = unsafe { self.query_in_frame(env) };
            let _ = unsafe { check(env) };
            unsafe { pop(env, ptr::null_mut()) };
            result
        }

        unsafe fn query_in_frame(
            &mut self,
            env: *mut JNIEnv,
        ) -> Result<HeadsetBattery, &'static str> {
            let jni = unsafe { &**env };
            let get_class = jni.GetObjectClass.ok_or("GetObjectClass missing")?;
            let get_method = jni.GetMethodID.ok_or("GetMethodID missing")?;
            let call_object = jni.CallObjectMethodA.ok_or("CallObjectMethodA missing")?;
            let call_int = jni.CallIntMethodA.ok_or("CallIntMethodA missing")?;
            let call_bool = jni.CallBooleanMethodA.ok_or("CallBooleanMethodA missing")?;
            let new_string = jni.NewStringUTF.ok_or("NewStringUTF missing")?;
            let new_global = jni.NewGlobalRef.ok_or("NewGlobalRef missing")?;

            let method_on = |class: jni_sys::jclass, name: &CStr, signature: &CStr| {
                let id = unsafe { get_method(env, class, name.as_ptr(), signature.as_ptr()) };
                unsafe { check(env)? };
                if id.is_null() {
                    return Err("method not found");
                }
                Ok(id)
            };
            // Calls `method` on `object`; an exception becomes an error.
            let method = |object: jobject, name: &CStr, signature: &CStr| {
                if object.is_null() {
                    return Err("null JNI object");
                }
                let class = unsafe { get_class(env, object) };
                unsafe { check(env)? };
                if class.is_null() {
                    return Err("GetObjectClass returned null");
                }
                method_on(class, name, signature)
            };

            if self.context.is_null() {
                if self.activity.is_null() {
                    return Err("no activity");
                }
                let id = method(
                    self.activity,
                    c"getApplicationContext",
                    c"()Landroid/content/Context;",
                )?;
                let context = unsafe { call_object(env, self.activity, id, ptr::null()) };
                unsafe { check(env)? };
                if context.is_null() {
                    return Err("no application context");
                }
                self.context = unsafe { new_global(env, context) };
                unsafe { check(env)? };
                if self.context.is_null() {
                    return Err("NewGlobalRef failed");
                }
            }

            let id = method(
                self.context,
                c"getSystemService",
                c"(Ljava/lang/String;)Ljava/lang/Object;",
            )?;
            let name = unsafe { new_string(env, c"batterymanager".as_ptr()) };
            unsafe { check(env)? };
            if name.is_null() {
                return Err("NewStringUTF returned null");
            }
            let args = [jvalue { l: name }];
            let manager = unsafe { call_object(env, self.context, id, args.as_ptr()) };
            unsafe { check(env)? };
            if manager.is_null() {
                return Err("no BatteryManager");
            }

            let manager_class = unsafe { get_class(env, manager) };
            unsafe { check(env)? };
            if manager_class.is_null() {
                return Err("GetObjectClass returned null");
            }
            let id = method_on(manager_class, c"getIntProperty", c"(I)I")?;
            let args = [jvalue {
                i: BATTERY_PROPERTY_CAPACITY,
            }];
            let capacity = unsafe { call_int(env, manager, id, args.as_ptr()) };
            unsafe { check(env)? };
            let id = method_on(manager_class, c"isCharging", c"()Z")?;
            let charging = unsafe { call_bool(env, manager, id, ptr::null()) };
            unsafe { check(env)? };

            // `Integer.MIN_VALUE` means unsupported; on battery-less emulators
            // `(0, false)` is reported before any real reading was ever seen.
            if capacity == i32::MIN
                || !(0..=100).contains(&capacity)
                || (capacity == 0 && charging == 0 && !self.seen_valid)
            {
                return Err("capacity not reported");
            }
            Ok(HeadsetBattery {
                level: capacity as f32 / 100.0,
                charging: charging != 0,
            })
        }
    }

    /// Clears a pending Java exception and reports it.
    ///
    /// # Safety
    ///
    /// `env` must be the JNI environment of the calling thread.
    unsafe fn check(env: *mut JNIEnv) -> Result<(), &'static str> {
        let jni = unsafe { &**env };
        let (Some(pending), Some(clear)) = (jni.ExceptionCheck, jni.ExceptionClear) else {
            return Err("ExceptionCheck missing");
        };
        if unsafe { pending(env) } != 0 {
            unsafe { clear(env) };
            return Err("Java exception");
        }
        Ok(())
    }

    impl Drop for BatteryReader {
        fn drop(&mut self) {
            if self.vm.is_null() {
                return;
            }
            // SAFETY: the VM is valid for the process; the global reference
            // was created by this reader, and `BatteryReader` is `!Send` so
            // drop runs on the exact thread that attached.
            unsafe {
                if !self.context.is_null() {
                    if let Ok(env) = self.env() {
                        if let Some(delete) = (**env).DeleteGlobalRef {
                            delete(env, self.context);
                        }
                    }
                }
                if self.attached {
                    if let Some(detach) = (**self.vm).DetachCurrentThread {
                        detach(self.vm);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_is_rounded_and_clamped() {
        let battery = |level| HeadsetBattery {
            level,
            charging: false,
        };
        assert_eq!(battery(0.824).percent(), 82);
        assert_eq!(battery(0.825).percent(), 83);
        assert_eq!(battery(1.4).percent(), 100);
        assert_eq!(battery(-0.2).percent(), 0);
        #[cfg(not(target_os = "android"))]
        assert!(BatterySource(()).open().read().is_none());
    }
}
