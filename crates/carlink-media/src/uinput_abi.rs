//! The uinput uapi definitions: ioctl request numbers and the `repr(C)` structs passed to
//! them, written against `/usr/include/linux/uinput.h` (the `UI_DEV_SETUP` /
//! `UI_ABS_SETUP` interface, kernel 4.x and later).
//!
//! This module is platform neutral on purpose: the numbers and struct sizes are checked
//! by the unit tests on every host. Only `uinput.rs` calls into the kernel.

use crate::input::TOUCH_RANGE;
use crate::input::code;

/// Kernel device node.
pub const UINPUT_PATH: &str = "/dev/uinput";
/// `BUS_VIRTUAL`.
pub const BUS_VIRTUAL: u16 = 0x06;
/// `INPUT_PROP_DIRECT`: the device is a direct pointing device (a touchscreen).
pub const INPUT_PROP_DIRECT: i32 = 0x01;

const IOC_WRITE: u32 = 1;
const UINPUT_MAGIC: u32 = b'U' as u32;

const fn ioc(dir: u32, nr: u32, size: u32) -> u32 {
    (dir << 30) | (size << 16) | (UINPUT_MAGIC << 8) | nr
}

const fn io(nr: u32) -> u32 {
    ioc(0, nr, 0)
}

const fn iow(nr: u32, size: usize) -> u32 {
    ioc(IOC_WRITE, nr, size as u32)
}

/// `UI_DEV_CREATE`.
pub const UI_DEV_CREATE: u32 = io(1);
/// `UI_DEV_DESTROY`.
pub const UI_DEV_DESTROY: u32 = io(2);
/// `UI_DEV_SETUP`, takes a [`UinputSetup`].
pub const UI_DEV_SETUP: u32 = iow(3, std::mem::size_of::<UinputSetup>());
/// `UI_ABS_SETUP`, takes a [`UinputAbsSetup`].
pub const UI_ABS_SETUP: u32 = iow(4, std::mem::size_of::<UinputAbsSetup>());
/// `UI_SET_EVBIT`, takes an event type as `int`.
pub const UI_SET_EVBIT: u32 = iow(100, 4);
/// `UI_SET_KEYBIT`, takes a key code as `int`.
pub const UI_SET_KEYBIT: u32 = iow(101, 4);
/// `UI_SET_ABSBIT`, takes an absolute axis code as `int`.
pub const UI_SET_ABSBIT: u32 = iow(103, 4);
/// `UI_SET_PROPBIT`, takes a property as `int`.
pub const UI_SET_PROPBIT: u32 = iow(110, 4);

/// `struct input_id`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct InputId {
    /// Bus type.
    pub bustype: u16,
    /// Vendor id.
    pub vendor: u16,
    /// Product id.
    pub product: u16,
    /// Version.
    pub version: u16,
}

/// `struct uinput_setup`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct UinputSetup {
    /// Device identity.
    pub id: InputId,
    /// NUL-terminated device name.
    pub name: [u8; 80],
    /// Force-feedback effects (none).
    pub ff_effects_max: u32,
}

/// `struct input_absinfo`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct AbsInfo {
    /// Current value.
    pub value: i32,
    /// Minimum.
    pub minimum: i32,
    /// Maximum.
    pub maximum: i32,
    /// Noise filter.
    pub fuzz: i32,
    /// Dead zone.
    pub flat: i32,
    /// Units per millimetre.
    pub resolution: i32,
}

/// `struct uinput_abs_setup`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct UinputAbsSetup {
    /// Axis code.
    pub code: u16,
    /// Range of the axis.
    pub absinfo: AbsInfo,
}

/// `struct input_event` on a 64-bit kernel: a 16-byte timeval, type, code, value.
pub const EVENT_SIZE: usize = 24;

/// Absolute axes advertised by the device, with their maxima.
pub const ABS_AXES: &[(u16, i32)] = &[
    (code::ABS_X, TOUCH_RANGE),
    (code::ABS_Y, TOUCH_RANGE),
    (code::ABS_MT_POSITION_X, TOUCH_RANGE),
    (code::ABS_MT_POSITION_Y, TOUCH_RANGE),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_match_the_linux_encoding() {
        // _IO('U', 1) and _IOW('U', 100, int) on every Linux architecture using the
        // generic ioctl encoding (direction bits 30.., size 16.., type 8.., number 0..).
        assert_eq!(UI_DEV_CREATE, 0x5501);
        assert_eq!(UI_SET_EVBIT, 0x4004_5564);
        assert_eq!(UI_SET_KEYBIT, 0x4004_5565);
        assert_eq!(UI_SET_ABSBIT, 0x4004_5567);
    }

    #[test]
    fn setup_ioctls_carry_the_struct_sizes() {
        assert_eq!(UI_DEV_SETUP, 0x405c_5503);
        assert_eq!(UI_ABS_SETUP, 0x401c_5504);
        assert_eq!(UI_SET_PROPBIT, 0x4004_556e);
    }

    #[test]
    fn struct_sizes_match_the_kernel_abi() {
        assert_eq!(std::mem::size_of::<InputId>(), 8);
        assert_eq!(std::mem::size_of::<UinputSetup>(), 92);
        assert_eq!(std::mem::size_of::<AbsInfo>(), 24);
        assert_eq!(std::mem::size_of::<UinputAbsSetup>(), 28);
    }
}
