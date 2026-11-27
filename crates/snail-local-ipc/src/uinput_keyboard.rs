//! Virtual keyboard injection via Linux `/dev/uinput` (`KEYBOARD_V1`, RFC-0009).
//!
//! Creates a separate `SnailXR Virtual Keyboard` device lazily on the first
//! key event, registering only the keys allowed by
//! [`snail_protocol::keyboard_v1_key_allowed`]. Autorepeat is left to the
//! desktop (compositor or X server) so a held key repeats exactly like a
//! physical one. If `/dev/uinput` is unavailable it logs once and degrades to
//! a no-op without affecting streaming.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

use snail_protocol::{keyboard_v1_key_allowed, MAX_KEY_CODE};

use crate::uinput_pointer::{
    ioctl_int, make_event, write_events, InputId, UinputUserDev, ABS_CNT, BUS_VIRTUAL, EV_KEY,
    EV_SYN, SYN_REPORT, UINPUT_MAX_NAME_SIZE, UI_DEV_CREATE, UI_DEV_DESTROY, UI_SET_EVBIT,
    UI_SET_KEYBIT,
};

const HELD_WORDS: usize = (MAX_KEY_CODE as usize + 1).div_ceil(64);

enum Backend {
    Unopened,
    Active(File),
    Disabled,
}

/// Session-scoped Linux `uinput` keyboard device.
pub struct VirtualKeyboard {
    backend: Backend,
    held: [u64; HELD_WORDS],
}

impl Default for VirtualKeyboard {
    fn default() -> Self {
        Self::lazy()
    }
}

impl VirtualKeyboard {
    /// Creates a handle that opens `/dev/uinput` lazily on the first key press.
    pub const fn lazy() -> Self {
        Self {
            backend: Backend::Unopened,
            held: [0; HELD_WORDS],
        }
    }

    /// Presses or releases evdev key `code`. Keys outside the `KEYBOARD_V1`
    /// allow-list and repeated edges are ignored; returns whether an event
    /// was written.
    pub fn key(&mut self, code: u16, pressed: bool) -> bool {
        if !keyboard_v1_key_allowed(code) || self.is_held(code) == pressed {
            return false;
        }
        // A release for a key never pressed needs no device.
        let Some(file) = self.ensure_open() else {
            return false;
        };
        let events = [
            make_event(EV_KEY, code, i32::from(pressed)),
            make_event(EV_SYN, SYN_REPORT, 0),
        ];
        if write_events(file, &events).is_ok() {
            self.set_held(code, pressed);
            true
        } else {
            self.backend = Backend::Disabled;
            self.held = [0; HELD_WORDS];
            false
        }
    }

    /// Whether `code` is currently held down by this device.
    pub fn is_held(&self, code: u16) -> bool {
        let index = usize::from(code);
        index <= usize::from(MAX_KEY_CODE) && self.held[index / 64] & (1 << (index % 64)) != 0
    }

    /// Number of keys currently held.
    pub fn held_count(&self) -> u32 {
        self.held.iter().map(|word| word.count_ones()).sum()
    }

    /// Releases every held key (leaving desktop input or ending the session).
    pub fn release_all(&mut self) {
        if self.held_count() == 0 {
            return;
        }
        for code in 1..=MAX_KEY_CODE {
            if self.is_held(code) {
                self.key(code, false);
            }
        }
    }

    fn set_held(&mut self, code: u16, pressed: bool) {
        let index = usize::from(code);
        let bit = 1 << (index % 64);
        if pressed {
            self.held[index / 64] |= bit;
        } else {
            self.held[index / 64] &= !bit;
        }
    }

    fn ensure_open(&mut self) -> Option<&mut File> {
        if matches!(self.backend, Backend::Unopened) {
            match open_uinput_keyboard() {
                Ok(file) => {
                    eprintln!("snail-server: virtual keyboard ready (/dev/uinput)");
                    self.backend = Backend::Active(file);
                }
                Err(error) => {
                    eprintln!("snail-server: virtual keyboard disabled (/dev/uinput: {error})");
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

impl Drop for VirtualKeyboard {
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

fn open_uinput_keyboard() -> io::Result<File> {
    let mut file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open("/dev/uinput")?;
    let fd = file.as_raw_fd();

    ioctl_int(fd, UI_SET_EVBIT, i32::from(EV_KEY))?;
    for code in 1..=MAX_KEY_CODE {
        if keyboard_v1_key_allowed(code) {
            ioctl_int(fd, UI_SET_KEYBIT, i32::from(code))?;
        }
    }

    let mut udev = UinputUserDev {
        name: [0; UINPUT_MAX_NAME_SIZE],
        id: InputId {
            bustype: BUS_VIRTUAL,
            vendor: 0x1209,
            product: 0x5359,
            version: 1,
        },
        ff_effects_max: 0,
        absmax: [0; ABS_CNT],
        absmin: [0; ABS_CNT],
        absfuzz: [0; ABS_CNT],
        absflat: [0; ABS_CNT],
    };
    let name = b"SnailXR Virtual Keyboard";
    udev.name[..name.len()].copy_from_slice(name);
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
    fn disallowed_and_redundant_edges_never_open_the_device() {
        let mut keyboard = VirtualKeyboard::lazy();
        // KEY_POWER is not on the allow-list; a release of an unheld key is redundant.
        assert!(!keyboard.key(116, true));
        assert!(!keyboard.key(30, false));
        assert!(matches!(keyboard.backend, Backend::Unopened));
        assert_eq!(keyboard.held_count(), 0);
    }

    #[test]
    fn held_bitset_tracks_codes_up_to_key_max() {
        let mut keyboard = VirtualKeyboard::lazy();
        keyboard.backend = Backend::Disabled;
        keyboard.set_held(30, true);
        keyboard.set_held(125, true);
        assert!(keyboard.is_held(30) && keyboard.is_held(125));
        assert!(!keyboard.is_held(MAX_KEY_CODE) && !keyboard.is_held(u16::MAX));
        assert_eq!(keyboard.held_count(), 2);
        keyboard.set_held(30, false);
        assert_eq!(keyboard.held_count(), 1);
    }
}
