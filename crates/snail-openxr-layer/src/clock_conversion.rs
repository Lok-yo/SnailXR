//! Capability-gated standard OpenXR time conversion, with no guessed epoch.

use std::ffi::CStr;
use std::ptr;

use openxr_sys as xr;

use crate::query_proc;

pub(crate) struct TimeConverter {
    instance: xr::Instance,
    convert: xr::pfn::ConvertTimeToTimespecTimeKHR,
}

impl TimeConverter {
    /// Called only with loader-owned, valid creation structures and a live
    /// downstream instance. This never changes the application's extension list.
    pub unsafe fn discover(
        next_gipa: xr::pfn::GetInstanceProcAddr,
        instance: xr::Instance,
        info: &xr::InstanceCreateInfo,
    ) -> Option<Self> {
        if info.enabled_extension_count == 0 || info.enabled_extension_names.is_null() {
            return None;
        }
        // SAFETY: OpenXR valid usage guarantees the enabled count entries and
        // each pointed-to NUL-terminated name remain valid through creation.
        let enabled = unsafe {
            std::slice::from_raw_parts(
                info.enabled_extension_names,
                info.enabled_extension_count as usize,
            )
        };
        let requested = enabled.iter().any(|name| !name.is_null()
            // SAFETY: each nonnull name is a valid creation-time C string.
            && unsafe { CStr::from_ptr(*name) }.to_bytes_with_nul() == xr::KHR_CONVERT_TIMESPEC_TIME_EXTENSION_NAME);
        if !requested {
            return None;
        }
        // SAFETY: this queries a Khronos core global command through the live chain.
        let enumerate = unsafe {
            query_proc::<xr::pfn::EnumerateInstanceExtensionProperties>(
                next_gipa,
                instance,
                b"xrEnumerateInstanceExtensionProperties\0",
            )?
        };
        let mut count = 0;
        // SAFETY: count is writable; a zero-capacity enumeration needs no array.
        if unsafe { enumerate(ptr::null(), 0, &mut count, ptr::null_mut()) } != xr::Result::SUCCESS
            || count == 0
            || count > 256
        {
            return None;
        }
        let mut properties = vec![
            xr::ExtensionProperties {
                ty: xr::ExtensionProperties::TYPE,
                next: ptr::null_mut(),
                extension_name: [0; xr::MAX_EXTENSION_NAME_SIZE],
                extension_version: 0
            };
            count as usize
        ];
        // SAFETY: every array element has a valid header and the allocated
        // capacity equals the passed input count. Runtime owns the writes.
        let result = unsafe { enumerate(ptr::null(), count, &mut count, properties.as_mut_ptr()) };
        if result != xr::Result::SUCCESS || count as usize > properties.len() {
            return None;
        }
        let advertised = properties[..count as usize].iter().any(|property| {
            let wanted = xr::KHR_CONVERT_TIMESPEC_TIME_EXTENSION_NAME;
            property
                .extension_name
                .iter()
                .take(wanted.len())
                .map(|value| *value as u8)
                .eq(wanted.iter().copied())
        });
        if !advertised {
            return None;
        }
        // SAFETY: the extension is explicitly enabled and advertised downstream;
        // the typed name is paired with the Khronos-generated function ABI.
        let convert =
            unsafe { query_proc(next_gipa, instance, b"xrConvertTimeToTimespecTimeKHR\0")? };
        Some(Self { instance, convert })
    }

    pub fn to_monotonic_ns(&self, time: xr::Time) -> Option<u64> {
        let mut value = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: discovery enabled this exact downstream command for our live
        // instance. The dispatch cannot outlive it; output points to timespec.
        if unsafe { (self.convert)(self.instance, time, &mut value) } != xr::Result::SUCCESS {
            return None;
        }
        timespec_ns(value)
    }
}

fn timespec_ns(value: libc::timespec) -> Option<u64> {
    if value.tv_sec < 0 || !(0..1_000_000_000).contains(&value.tv_nsec) {
        return None;
    }
    u64::try_from(value.tv_sec)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(u64::try_from(value.tv_nsec).ok()?)
}

#[cfg(test)]
mod tests {
    #[test]
    fn malformed_or_overflowing_timespecs_are_rejected() {
        for value in [
            libc::timespec {
                tv_sec: -1,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: 1,
                tv_nsec: 1_000_000_000,
            },
            libc::timespec {
                tv_sec: i64::MAX,
                tv_nsec: 0,
            },
        ] {
            assert_eq!(super::timespec_ns(value), None);
        }
        assert_eq!(
            super::timespec_ns(libc::timespec {
                tv_sec: 5,
                tv_nsec: 7
            }),
            Some(5_000_000_007)
        );
    }
}
