use std::io;

use snail_core::{ClockDomain, TimestampNs};

/// Reads Linux `CLOCK_MONOTONIC`, the same system clock used by OpenXR's
/// `XR_KHR_convert_timespec_time` interoperability conversion.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemMonotonicClock;

impl SystemMonotonicClock {
    /// Returns the absolute host monotonic timestamp in nanoseconds.
    pub fn now(&self) -> io::Result<TimestampNs> {
        // SAFETY: `timespec` is a C-compatible, writable output value and
        // `clock_gettime` initializes it on success. The clock id is valid.
        let mut value: libc::timespec = unsafe { std::mem::zeroed() };
        // SAFETY: `value` points to valid writable storage for `timespec`.
        let result = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut value) };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        if value.tv_sec < 0 || !(0..1_000_000_000).contains(&value.tv_nsec) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "CLOCK_MONOTONIC returned an invalid timespec",
            ));
        }
        let seconds = u64::try_from(value.tv_sec)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative monotonic time"))?;
        let nanos = u64::try_from(value.tv_nsec)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative nanoseconds"))?;
        let total = seconds
            .checked_mul(1_000_000_000)
            .and_then(|base| base.checked_add(nanos))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "monotonic timestamp overflow")
            })?;
        Ok(TimestampNs::new(ClockDomain::Pc, total))
    }
}

#[cfg(test)]
mod tests {
    use snail_core::ClockDomain;

    use super::SystemMonotonicClock;

    #[test]
    fn reports_absolute_pc_domain_monotonic_time() {
        let clock = SystemMonotonicClock;
        let first = clock.now().expect("CLOCK_MONOTONIC is available");
        let second = clock.now().expect("CLOCK_MONOTONIC is available");

        assert_eq!(first.domain(), ClockDomain::Pc);
        assert!(second >= first);
        assert!(first.as_nanos() > 0);
    }
}

/// Broken-down local wall-clock time (for file names).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocalDateTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

/// The current local time from `localtime_r` (follows `TZ` and
/// `/etc/localtime`), or `None` if the C library cannot tell.
///
/// Note: POSIX `localtime_r` reads `TZ` via libc state (callers must not
/// concurrently mutate environment variables).
pub fn local_date_time() -> Option<LocalDateTime> {
    // SAFETY: `time(NULL)` only reads the clock.
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    if now == (-1_i64) as libc::time_t {
        return None;
    }
    // SAFETY: `tm` is plain C data; `localtime_r` fills it on success and both
    // pointers are valid for the call.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: see above.
    let result = unsafe { libc::localtime_r(&now, &mut tm) };
    if result.is_null() {
        return None;
    }
    Some(LocalDateTime {
        year: tm.tm_year.checked_add(1_900)?,
        month: u8::try_from(tm.tm_mon + 1).ok()?,
        day: u8::try_from(tm.tm_mday).ok()?,
        hour: u8::try_from(tm.tm_hour).ok()?,
        minute: u8::try_from(tm.tm_min).ok()?,
        second: u8::try_from(tm.tm_sec.min(59)).ok()?,
    })
}

#[cfg(test)]
mod local_time_tests {
    use super::local_date_time;

    #[test]
    fn reports_plausible_local_date_time() {
        let now = local_date_time().expect("local_date_time available");
        assert!((2020..=2100).contains(&now.year));
        assert!((1..=12).contains(&now.month));
        assert!((1..=31).contains(&now.day));
        assert!(now.hour < 24 && now.minute < 60 && now.second < 60);
    }
}
