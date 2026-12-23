//! The uinput virtual device: a direct multi-touch screen with the car's keys.
//!
//! The device is created before the compositor is started, so labwc can match it by name
//! (`<touch deviceName=...>`). The ABI constants and structs live in `uinput_abi`, where
//! they are checked on every host; this file only makes the kernel calls.

#![allow(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;

use crate::error::MediaError;
use crate::input::{DEVICE_KEYS, RawEvent, code, ev};
use crate::uinput_abi::{
    ABS_AXES, AbsInfo, BUS_VIRTUAL, EVENT_SIZE, INPUT_PROP_DIRECT, InputId, UI_ABS_SETUP,
    UI_DEV_CREATE, UI_DEV_DESTROY, UI_DEV_SETUP, UI_SET_ABSBIT, UI_SET_EVBIT, UI_SET_KEYBIT,
    UI_SET_PROPBIT, UINPUT_PATH, UinputAbsSetup, UinputSetup,
};

/// Largest tracking id the device advertises (`ABS_MT_TRACKING_ID` maximum).
const MAX_TRACKING_ID: i32 = 65_535;

/// An open uinput device. Destroyed on drop.
#[derive(Debug)]
pub struct UinputDevice {
    file: File,
    slots: i32,
}

impl UinputDevice {
    /// Creates the device named `name` with `slots` multi-touch slots.
    pub fn create(name: &str, slots: usize) -> Result<Self, MediaError> {
        let file = OpenOptions::new()
            .write(true)
            .open(UINPUT_PATH)
            .map_err(|e| MediaError::Io {
                what: "opening /dev/uinput (needs the input group or root)",
                source: e,
            })?;
        let fd = file.as_raw_fd();
        let slots = i32::try_from(slots.clamp(1, 10)).unwrap_or(1);

        ioctl_int(fd, UI_SET_EVBIT, i32::from(ev::KEY))?;
        ioctl_int(fd, UI_SET_EVBIT, i32::from(ev::ABS))?;
        ioctl_int(fd, UI_SET_PROPBIT, INPUT_PROP_DIRECT)?;
        for key in DEVICE_KEYS {
            ioctl_int(fd, UI_SET_KEYBIT, i32::from(*key))?;
        }
        for (axis, _) in ABS_AXES {
            ioctl_int(fd, UI_SET_ABSBIT, i32::from(*axis))?;
        }
        ioctl_int(fd, UI_SET_ABSBIT, i32::from(code::ABS_MT_SLOT))?;
        ioctl_int(fd, UI_SET_ABSBIT, i32::from(code::ABS_MT_TRACKING_ID))?;

        for (axis, max) in ABS_AXES {
            abs_setup(fd, *axis, 0, *max)?;
        }
        abs_setup(fd, code::ABS_MT_SLOT, 0, slots - 1)?;
        abs_setup(fd, code::ABS_MT_TRACKING_ID, 0, MAX_TRACKING_ID)?;

        let mut name_buf = [0u8; 80];
        for (dst, src) in name_buf.iter_mut().take(79).zip(name.bytes()) {
            *dst = src;
        }
        let setup = UinputSetup {
            id: InputId {
                bustype: BUS_VIRTUAL,
                vendor: 0x1209,
                product: 0x0c01,
                version: 1,
            },
            name: name_buf,
            ff_effects_max: 0,
        };
        // SAFETY: UI_DEV_SETUP reads one `uinput_setup` from the pointer; `setup` is a
        // live, fully initialised repr(C) value of exactly that size.
        if unsafe { libc::ioctl(fd, UI_DEV_SETUP as _, &setup as *const UinputSetup) } < 0 {
            return Err(os_error("UI_DEV_SETUP"));
        }
        ioctl_none(fd, UI_DEV_CREATE)?;
        Ok(Self { file, slots })
    }

    /// Writes events followed by nothing else; the caller ends each report with a
    /// `SYN_REPORT`. A batch is written with one `write`, so the kernel never sees half
    /// an event.
    pub fn write(&mut self, events: &[RawEvent]) -> Result<(), MediaError> {
        if events.is_empty() {
            return Ok(());
        }
        let mut buf = Vec::with_capacity(events.len() * EVENT_SIZE);
        for e in events {
            // timeval is left zero: the kernel stamps the event on arrival.
            buf.extend_from_slice(&[0u8; 16]);
            buf.extend_from_slice(&e.kind.to_ne_bytes());
            buf.extend_from_slice(&e.code.to_ne_bytes());
            buf.extend_from_slice(&e.value.to_ne_bytes());
        }
        self.file.write_all(&buf).map_err(|e| MediaError::Io {
            what: "writing input events",
            source: e,
        })
    }

    /// Number of multi-touch slots.
    pub const fn slots(&self) -> i32 {
        self.slots
    }
}

impl Drop for UinputDevice {
    fn drop(&mut self) {
        let _ = ioctl_none(self.file.as_raw_fd(), UI_DEV_DESTROY);
    }
}

fn os_error(what: &'static str) -> MediaError {
    MediaError::Io {
        what,
        source: std::io::Error::last_os_error(),
    }
}

fn ioctl_none(fd: i32, request: u32) -> Result<(), MediaError> {
    // SAFETY: the request takes no argument; `fd` is an open uinput descriptor.
    if unsafe { libc::ioctl(fd, request as _) } < 0 {
        return Err(os_error("uinput ioctl"));
    }
    Ok(())
}

fn ioctl_int(fd: i32, request: u32, value: i32) -> Result<(), MediaError> {
    // SAFETY: these requests take an int by value; `fd` is an open uinput descriptor.
    if unsafe { libc::ioctl(fd, request as _, value) } < 0 {
        return Err(os_error("uinput ioctl"));
    }
    Ok(())
}

fn abs_setup(fd: i32, axis: u16, minimum: i32, maximum: i32) -> Result<(), MediaError> {
    let setup = UinputAbsSetup {
        code: axis,
        absinfo: AbsInfo {
            minimum,
            maximum,
            ..AbsInfo::default()
        },
    };
    // SAFETY: UI_ABS_SETUP reads one `uinput_abs_setup` from the pointer; `setup` is a
    // live repr(C) value of exactly that size.
    if unsafe { libc::ioctl(fd, UI_ABS_SETUP as _, &setup as *const UinputAbsSetup) } < 0 {
        return Err(os_error("UI_ABS_SETUP"));
    }
    Ok(())
}

impl crate::input::Sink for UinputDevice {
    fn write(&mut self, events: &[RawEvent]) -> Result<(), MediaError> {
        UinputDevice::write(self, events)
    }
}
