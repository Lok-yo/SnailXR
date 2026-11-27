//! Virtual desktop pointer injection via Linux `/dev/uinput` (`POINTER_V1`).
//!
//! Creates an absolute virtual mouse (`ABS_X`/`ABS_Y` in `0..=65535`,
//! `BTN_LEFT`/`BTN_RIGHT`/`BTN_MIDDLE`, and vertical/horizontal scroll wheels)
//! lazily on first pointer event. If `/dev/uinput` is unavailable (e.g.
//! headless CI or missing permissions), logs once and degrades cleanly to a
//! no-op without affecting video streaming.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

use snail_protocol::PointerButtonId;

pub(crate) const UINPUT_MAX_NAME_SIZE: usize = 80;
pub(crate) const ABS_CNT: usize = 64;
const ABS_MAX: i32 = 65_535;

pub(crate) const EV_SYN: u16 = 0x00;
pub(crate) const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

pub(crate) const SYN_REPORT: u16 = 0x00;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;

const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;

pub(crate) const BUS_VIRTUAL: u16 = 0x06;

pub(crate) const UI_DEV_CREATE: libc::c_ulong = 0x5501;
pub(crate) const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
pub(crate) const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
pub(crate) const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct InputId {
    pub(crate) bustype: u16,
    pub(crate) vendor: u16,
    pub(crate) product: u16,
    pub(crate) version: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct UinputUserDev {
    pub(crate) name: [u8; UINPUT_MAX_NAME_SIZE],
    pub(crate) id: InputId,
    pub(crate) ff_effects_max: u32,
    pub(crate) absmax: [i32; ABS_CNT],
    pub(crate) absmin: [i32; ABS_CNT],
    pub(crate) absfuzz: [i32; ABS_CNT],
    pub(crate) absflat: [i32; ABS_CNT],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct InputEvent {
    time: libc::timeval,
    type_: u16,
    code: u16,
    value: i32,
}

enum Backend {
    Unopened,
    Active(File),
    Disabled,
}

/// Session-scoped Linux `uinput` absolute pointer device.
pub struct VirtualPointer {
    backend: Backend,
    held: [bool; 3],
    scroll_accum_x: f32,
    scroll_accum_y: f32,
}

impl Default for VirtualPointer {
    fn default() -> Self {
        Self::lazy()
    }
}

impl VirtualPointer {
    /// Creates a handle that opens `/dev/uinput` lazily on the first pointer event.
    pub fn lazy() -> Self {
        Self {
            backend: Backend::Unopened,
            held: [false; 3],
            scroll_accum_x: 0.0,
            scroll_accum_y: 0.0,
        }
    }

    /// Moves the pointer to normalized screen coordinates `(u, v)` in `0.0..=1.0`.
    pub fn move_abs(&mut self, u: f32, v: f32) {
        if !u.is_finite() || !v.is_finite() {
            return;
        }
        let x = norm_to_abs(u);
        let y = norm_to_abs(v);
        let Some(file) = self.ensure_open() else {
            return;
        };
        let events = [
            make_event(EV_ABS, ABS_X, x),
            make_event(EV_ABS, ABS_Y, y),
            make_event(EV_SYN, SYN_REPORT, 0),
        ];
        if write_events(file, &events).is_err() {
            self.backend = Backend::Disabled;
        }
    }

    /// Presses or releases a mouse button.
    pub fn button(&mut self, button: PointerButtonId, pressed: bool) {
        let (idx, code) = button_index_and_code(button);
        if self.held[idx] == pressed {
            return;
        }
        let Some(file) = self.ensure_open() else {
            return;
        };
        let events = [
            make_event(EV_KEY, code, i32::from(pressed)),
            make_event(EV_SYN, SYN_REPORT, 0),
        ];
        if write_events(file, &events).is_ok() {
            self.held[idx] = pressed;
        } else {
            self.backend = Backend::Disabled;
        }
    }

    /// Scrolls by fractional wheel notches (`dx` positive right, `dy` positive down).
    pub fn scroll(&mut self, dx: f32, dy: f32) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let mut events = Vec::with_capacity(5);
        // Linux REL_WHEEL is positive UP; wire PointerScroll::dy is positive DOWN.
        let hi_y = (-dy * 120.0).round() as i32;
        if hi_y != 0 {
            events.push(make_event(EV_REL, REL_WHEEL_HI_RES, hi_y));
        }
        self.scroll_accum_y += -dy;
        let whole_y = self.scroll_accum_y.trunc() as i32;
        if whole_y != 0 {
            self.scroll_accum_y -= whole_y as f32;
            events.push(make_event(EV_REL, REL_WHEEL, whole_y));
        }

        let hi_x = (dx * 120.0).round() as i32;
        if hi_x != 0 {
            events.push(make_event(EV_REL, REL_HWHEEL_HI_RES, hi_x));
        }
        self.scroll_accum_x += dx;
        let whole_x = self.scroll_accum_x.trunc() as i32;
        if whole_x != 0 {
            self.scroll_accum_x -= whole_x as f32;
            events.push(make_event(EV_REL, REL_HWHEEL, whole_x));
        }

        if events.is_empty() {
            return;
        }
        events.push(make_event(EV_SYN, SYN_REPORT, 0));
        let Some(file) = self.ensure_open() else {
            return;
        };
        if write_events(file, &events).is_err() {
            self.backend = Backend::Disabled;
        }
    }

    /// Releases any held buttons (e.g. when leaving desktop mode or ending the session).
    pub fn release_all(&mut self) {
        for button in [
            PointerButtonId::Left,
            PointerButtonId::Right,
            PointerButtonId::Middle,
        ] {
            self.button(button, false);
        }
        self.scroll_accum_x = 0.0;
        self.scroll_accum_y = 0.0;
    }

    fn ensure_open(&mut self) -> Option<&mut File> {
        if matches!(self.backend, Backend::Unopened) {
            match open_uinput_device() {
                Ok(file) => {
                    eprintln!("snail-server: virtual desktop pointer ready (/dev/uinput)");
                    self.backend = Backend::Active(file);
                }
                Err(error) => {
                    eprintln!("snail-server: virtual desktop pointer disabled (/dev/uinput: {error})");
                    self.backend = Backend::Disabled;
                }
            }
        }
        match &mut self.backend {
            Backend::Active(file) => Some(file),
            Backend::Unopened | Backend::Disabled => None,
        }
    }
}

impl Drop for VirtualPointer {
    fn drop(&mut self) {
        self.release_all();
        if let Backend::Active(file) = &self.backend {
            // SAFETY: valid uinput fd created via UI_DEV_CREATE.
            unsafe {
                let _ = libc::ioctl(file.as_raw_fd(), UI_DEV_DESTROY);
            }
        }
    }
}

fn button_index_and_code(button: PointerButtonId) -> (usize, u16) {
    match button {
        PointerButtonId::Left => (0, BTN_LEFT),
        PointerButtonId::Right => (1, BTN_RIGHT),
        PointerButtonId::Middle => (2, BTN_MIDDLE),
    }
}

fn norm_to_abs(v: f32) -> i32 {
    (v.clamp(0.0, 1.0) * ABS_MAX as f32).round() as i32
}

pub(crate) fn make_event(type_: u16, code: u16, value: i32) -> InputEvent {
    InputEvent {
        time: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        type_,
        code,
        value,
    }
}

pub(crate) fn write_events(file: &mut File, events: &[InputEvent]) -> io::Result<()> {
    let bytes = unsafe {
        // SAFETY: `InputEvent` is a `#[repr(C)]` plain-old-data struct with no padding invariants.
        std::slice::from_raw_parts(
            events.as_ptr().cast::<u8>(),
            std::mem::size_of_val(events),
        )
    };
    file.write_all(bytes)
}

pub(crate) fn ioctl_int(fd: i32, req: libc::c_ulong, val: i32) -> io::Result<()> {
    // SAFETY: `req` expects an integer bit value per `<linux/uinput.h>`.
    let rc = unsafe { libc::ioctl(fd, req, val as libc::c_int) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn open_uinput_device() -> io::Result<File> {
    let mut file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open("/dev/uinput")?;
    let fd = file.as_raw_fd();

    ioctl_int(fd, UI_SET_EVBIT, i32::from(EV_KEY))?;
    ioctl_int(fd, UI_SET_KEYBIT, i32::from(BTN_LEFT))?;
    ioctl_int(fd, UI_SET_KEYBIT, i32::from(BTN_RIGHT))?;
    ioctl_int(fd, UI_SET_KEYBIT, i32::from(BTN_MIDDLE))?;

    ioctl_int(fd, UI_SET_EVBIT, i32::from(EV_ABS))?;
    ioctl_int(fd, UI_SET_ABSBIT, i32::from(ABS_X))?;
    ioctl_int(fd, UI_SET_ABSBIT, i32::from(ABS_Y))?;

    ioctl_int(fd, UI_SET_EVBIT, i32::from(EV_REL))?;
    ioctl_int(fd, UI_SET_RELBIT, i32::from(REL_WHEEL))?;
    ioctl_int(fd, UI_SET_RELBIT, i32::from(REL_HWHEEL))?;
    ioctl_int(fd, UI_SET_RELBIT, i32::from(REL_WHEEL_HI_RES))?;
    ioctl_int(fd, UI_SET_RELBIT, i32::from(REL_HWHEEL_HI_RES))?;

    let mut udev = UinputUserDev {
        name: [0; UINPUT_MAX_NAME_SIZE],
        id: InputId {
            bustype: BUS_VIRTUAL,
            vendor: 0x1209,
            product: 0x5358,
            version: 1,
        },
        ff_effects_max: 0,
        absmax: [0; ABS_CNT],
        absmin: [0; ABS_CNT],
        absfuzz: [0; ABS_CNT],
        absflat: [0; ABS_CNT],
    };
    let name = b"SnailXR Virtual Pointer";
    udev.name[..name.len()].copy_from_slice(name);
    udev.absmin[usize::from(ABS_X)] = 0;
    udev.absmax[usize::from(ABS_X)] = ABS_MAX;
    udev.absmin[usize::from(ABS_Y)] = 0;
    udev.absmax[usize::from(ABS_Y)] = ABS_MAX;

    let udev_bytes = unsafe {
        // SAFETY: `UinputUserDev` is `#[repr(C)]` plain-old-data matching kernel ABI.
        std::slice::from_raw_parts(
            (&udev as *const UinputUserDev).cast::<u8>(),
            std::mem::size_of::<UinputUserDev>(),
        )
    };
    file.write_all(udev_bytes)?;

    // SAFETY: `UI_DEV_CREATE` takes no argument.
    let rc = unsafe { libc::ioctl(fd, UI_DEV_CREATE) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_to_abs_clamps_endpoints() {
        assert_eq!(norm_to_abs(-0.5), 0);
        assert_eq!(norm_to_abs(0.0), 0);
        assert_eq!(norm_to_abs(0.5), 32_768);
        assert_eq!(norm_to_abs(1.0), ABS_MAX);
        assert_eq!(norm_to_abs(1.5), ABS_MAX);
    }

    #[test]
    fn uinput_structs_match_x86_64_abi_sizes() {
        assert_eq!(std::mem::size_of::<InputId>(), 8);
        assert_eq!(std::mem::size_of::<UinputUserDev>(), 1116);
    }
}
