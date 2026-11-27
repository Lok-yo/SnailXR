//! Local wall-clock time for the controller watch (plan
//! `BUBBLE_MENU_ROCIO_PLAN.md`, §5.3, BUB-7).
//!
//! On the headset the time comes from bionic's `localtime_r`, which follows
//! the system time zone. Elsewhere (tests, previews on the PC) it is UTC: the
//! host build has no time zone database and needs none.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::settings::ClockFormat;

/// A broken-down local time, to the minute.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LocalTime {
    pub year: i32,
    /// 1–12.
    pub month: u32,
    /// 1–31.
    pub day: u32,
    /// 0–23.
    pub hour: u32,
    /// 0–59.
    pub minute: u32,
    /// 0–60 (a leap second can show up as 60).
    pub second: u32,
}

impl LocalTime {
    /// Now, in the system time zone on Android and in UTC elsewhere.
    pub(crate) fn now() -> Self {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs() as i64);
        local(seconds).unwrap_or_else(|| Self::utc(seconds))
    }

    /// `unix_seconds` as UTC civil time (proleptic Gregorian calendar).
    pub(crate) fn utc(unix_seconds: i64) -> Self {
        let days = unix_seconds.div_euclid(86_400);
        let of_day = unix_seconds.rem_euclid(86_400) as u32;
        // Howard Hinnant's days-to-civil algorithm.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = (yoe + era * 400 + i64::from(month <= 2)) as i32;
        Self {
            year,
            month,
            day,
            hour: of_day / 3_600,
            minute: of_day / 60 % 60,
            second: of_day % 60,
        }
    }

    /// Big digits of the watch: `14:05` in 24 h, `2:05` in 12 h.
    pub(crate) fn time_text(self, format: ClockFormat) -> String {
        match format {
            ClockFormat::H24 => format!("{:02}:{:02}", self.hour, self.minute),
            ClockFormat::H12 => {
                let hour = match self.hour % 12 {
                    0 => 12,
                    hour => hour,
                };
                format!("{hour}:{:02}", self.minute)
            }
        }
    }

    /// `AM`/`PM` next to the digits in 12 h, nothing in 24 h.
    pub(crate) fn meridiem(self, format: ClockFormat) -> Option<&'static str> {
        match format {
            ClockFormat::H24 => None,
            ClockFormat::H12 if self.hour < 12 => Some("AM"),
            ClockFormat::H12 => Some("PM"),
        }
    }

    /// Tiny date under the digits: `DD/MM/YYYY` (plan R6).
    pub(crate) fn date_text(self) -> String {
        format!("{:02}/{:02}/{:04}", self.day, self.month, self.year)
    }

    /// The same minute (what the watch face shows).
    pub(crate) fn same_minute(self, other: Self) -> bool {
        (self.year, self.month, self.day, self.hour, self.minute)
            == (other.year, other.month, other.day, other.hour, other.minute)
    }
}

#[cfg(target_os = "android")]
fn local(unix_seconds: i64) -> Option<LocalTime> {
    let time = unix_seconds as ndk_sys::time_t;
    // SAFETY: `tm` is plain old data; zeroed is a valid value for it.
    let mut tm: ndk_sys::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call; `localtime_r` is the
    // thread-safe variant and writes only into `tm`.
    let result = unsafe { ndk_sys::localtime_r(&time, &mut tm) };
    if result.is_null() {
        return None;
    }
    Some(LocalTime {
        year: tm.tm_year + 1_900,
        month: u32::try_from(tm.tm_mon + 1).ok()?,
        day: u32::try_from(tm.tm_mday).ok()?,
        hour: u32::try_from(tm.tm_hour).ok()?,
        minute: u32::try_from(tm.tm_min).ok()?,
        second: u32::try_from(tm.tm_sec).ok()?,
    })
}

#[cfg(not(target_os = "android"))]
fn local(_unix_seconds: i64) -> Option<LocalTime> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_civil_dates_match_known_instants() {
        let epoch = LocalTime::utc(0);
        assert_eq!((epoch.year, epoch.month, epoch.day), (1970, 1, 1));
        // 2026-11-24 14:32:07 UTC.
        let now = LocalTime::utc(1_795_530_727);
        assert_eq!(
            (now.year, now.month, now.day, now.hour, now.minute, now.second),
            (2026, 11, 24, 14, 32, 7)
        );
        // Leap day, and the day before the epoch.
        let leap = LocalTime::utc(951_782_400);
        assert_eq!((leap.year, leap.month, leap.day), (2000, 2, 29));
        let before = LocalTime::utc(-1);
        assert_eq!(
            (
                before.year,
                before.month,
                before.day,
                before.hour,
                before.minute
            ),
            (1969, 12, 31, 23, 59)
        );
    }

    #[test]
    fn watch_texts_follow_the_hour_format() {
        let afternoon = LocalTime::utc(1_795_530_727);
        assert_eq!(afternoon.time_text(ClockFormat::H24), "14:32");
        assert_eq!(afternoon.time_text(ClockFormat::H12), "2:32");
        assert_eq!(afternoon.meridiem(ClockFormat::H12), Some("PM"));
        assert_eq!(afternoon.meridiem(ClockFormat::H24), None);
        assert_eq!(afternoon.date_text(), "24/11/2026");

        let midnight = LocalTime {
            hour: 0,
            minute: 5,
            ..afternoon
        };
        assert_eq!(midnight.time_text(ClockFormat::H24), "00:05");
        assert_eq!(midnight.time_text(ClockFormat::H12), "12:05");
        assert_eq!(midnight.meridiem(ClockFormat::H12), Some("AM"));
        let noon = LocalTime {
            hour: 12,
            ..midnight
        };
        assert_eq!(noon.time_text(ClockFormat::H12), "12:05");
        assert_eq!(noon.meridiem(ClockFormat::H12), Some("PM"));
    }

    #[test]
    fn minutes_compare_without_seconds() {
        let a = LocalTime::utc(1_795_530_727);
        assert!(a.same_minute(LocalTime { second: 59, ..a }));
        assert!(!a.same_minute(LocalTime::utc(1_795_530_727 + 60)));
    }
}
