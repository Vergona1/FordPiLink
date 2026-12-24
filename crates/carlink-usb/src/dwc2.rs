//! Makes the dwc2 controller really change its role.
//!
//! The kernel's role knob is not enough while the car feeds the port. On
//! `host`, `dwc2_drd_role_sw_set` (drivers/usb/dwc2/drd.c) first looks whether
//! the A-session is valid, and that bit follows the 5 V on the cable. With the
//! car's 5 V there it answers "already" and never forces the mode, yet the
//! write succeeds and the knob reads `host`. The session override bits that
//! should prevent this are not implemented in the Pi 5's core: they read back
//! as zero. Measured on a Pi 5 with kernel 6.18.65.
//!
//! So after the knob this writes the one bit `dwc2_force_mode` would have
//! written (`GUSBCFG`). The core then raises the connector-ID interrupt, and
//! the kernel's own handler does the rest: it starts the host side and turns
//! the port on.

#![cfg_attr(target_os = "linux", allow(unsafe_code))]

const GUSBCFG_FORCE_HOST: u32 = 1 << 29;
const GUSBCFG_FORCE_DEVICE: u32 = 1 << 30;
const GINTSTS_HOST_MODE: u32 = 1;

/// The physical address in a controller name such as `1000480000.usb`.
pub fn base_address(udc: &str) -> Option<u64> {
    let (address, _) = udc.split_once('.')?;
    let base = u64::from_str_radix(address, 16).ok()?;
    // The registers are mapped from here, so it must be the start of a page of
    // any size the kernel may use.
    (base != 0 && base.is_multiple_of(0x1_0000)).then_some(base)
}

/// `GUSBCFG` with the mode forced to host or device.
pub fn forced(gusbcfg: u32, host: bool) -> u32 {
    if host {
        (gusbcfg & !GUSBCFG_FORCE_DEVICE) | GUSBCFG_FORCE_HOST
    } else {
        (gusbcfg & !GUSBCFG_FORCE_HOST) | GUSBCFG_FORCE_DEVICE
    }
}

/// Whether the controller is in the wanted mode (`GINTSTS`).
pub fn in_mode(gintsts: u32, host: bool) -> bool {
    (gintsts & GINTSTS_HOST_MODE != 0) == host
}

#[cfg(target_os = "linux")]
pub use linux::{Outcome, enforce, is_host, port_line};

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::{base_address, forced, in_mode};
    use crate::UsbError;

    const GOTGCTL: usize = 0x000;
    const GUSBCFG: usize = 0x00C;
    const GINTSTS: usize = 0x014;
    const GSNPSID: usize = 0x040;
    const HPRT0: usize = 0x440;
    const DCTL: usize = 0x804;
    const DCTL_SOFT_DISCONNECT: u32 = 1 << 1;
    const MAP_LEN: usize = 0x1000;
    /// The mode follows the bit after about 100 ms (measured).
    const MODE_BUDGET: Duration = Duration::from_millis(500);
    /// The kernel's handler is done well within this after the mode changed.
    const DISCONNECT_HOLD: Duration = Duration::from_millis(150);
    const POLL: Duration = Duration::from_millis(2);

    /// What [`enforce`] found and did.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Outcome {
        /// The controller was in the wanted mode already.
        Already,
        /// The mode changed; the kernel had not forced it (`forced`), or had.
        Changed {
            /// We wrote the bit ourselves.
            forced: bool,
            /// Time until the controller reported the mode.
            took: Duration,
        },
    }

    struct Regs {
        base: *mut u32,
    }

    impl Regs {
        /// Maps the registers of `udc` when it is a dwc2 controller.
        fn open(udc: &str) -> Result<Self, UsbError> {
            let unavailable = |why: String| UsbError::Kernel(format!("dwc2 registers: {why}"));
            let base = base_address(udc)
                .ok_or_else(|| unavailable(format!("no register address in {udc:?}")))?;
            if !Path::new("/sys/bus/platform/drivers/dwc2")
                .join(udc)
                .exists()
            {
                return Err(unavailable(format!("{udc} is not driven by dwc2")));
            }
            let offset = libc::off_t::try_from(base)
                .map_err(|_| unavailable(format!("address of {udc} out of range")))?;
            let mem = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_SYNC | libc::O_CLOEXEC)
                .open("/dev/mem")
                .map_err(|e| unavailable(format!("/dev/mem: {e}")))?;
            // SAFETY: a fresh shared mapping at an address the kernel picks; the
            // result is checked, and the mapping outlives the descriptor.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    MAP_LEN,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    mem.as_raw_fd(),
                    offset,
                )
            };
            if p == libc::MAP_FAILED {
                let e = std::io::Error::last_os_error();
                return Err(unavailable(format!("mmap: {e}")));
            }
            let regs = Self { base: p.cast() };
            // "OT2", "OT3" or "OT4": really a DesignWare OTG core.
            let id = regs.read(GSNPSID);
            if id >> 20 != 0x4F5 {
                return Err(unavailable(format!("unexpected core id {id:08x}")));
            }
            Ok(regs)
        }

        fn read(&self, offset: usize) -> u32 {
            debug_assert!(offset < MAP_LEN && offset.is_multiple_of(4));
            // SAFETY: the offset is one of the constants above, aligned and
            // inside the mapping, which lives as long as `self`.
            unsafe { self.base.add(offset / 4).read_volatile() }
        }

        fn write(&self, offset: usize, value: u32) {
            debug_assert!(offset < MAP_LEN && offset.is_multiple_of(4));
            // SAFETY: as in `read`; the mapping is writable.
            unsafe { self.base.add(offset / 4).write_volatile(value) }
        }

        fn wait(&self, budget: Duration, done: impl Fn(&Self) -> bool) -> bool {
            let started = Instant::now();
            loop {
                if done(self) {
                    return true;
                }
                if started.elapsed() >= budget {
                    return false;
                }
                std::thread::sleep(POLL);
            }
        }
    }

    impl Drop for Regs {
        fn drop(&mut self) {
            // SAFETY: `base` and the length are those of the mapping of `open`,
            // which is unmapped once, here.
            unsafe {
                libc::munmap(self.base.cast(), MAP_LEN);
            }
        }
    }

    /// Brings the controller into the mode the role knob was set to. Call it
    /// after the knob, on a thread that may block. `Kernel` errors mean that
    /// the registers cannot be reached, `RoleSwitch` that the mode did not
    /// change.
    ///
    /// `was_host` is [`is_host`] from before the knob was written: the kernel
    /// may do the change inside that write.
    ///
    /// Call it for `device` only while no gadget is bound: after a change to
    /// device it keeps the pull-up off, which the kernel's handler sets even
    /// without a gadget. The car would see a phone that never answers. Binding
    /// a gadget turns it on.
    pub fn enforce(udc: &str, host: bool, was_host: bool) -> Result<Outcome, UsbError> {
        let regs = Regs::open(udc)?;
        let started = Instant::now();
        let config = regs.read(GUSBCFG);
        let wanted = forced(config, host);
        let force = config != wanted;
        if !force && was_host == host && in_mode(regs.read(GINTSTS), host) {
            return Ok(Outcome::Already);
        }
        if force {
            regs.write(GUSBCFG, wanted);
        }
        if !regs.wait(MODE_BUDGET, |r| in_mode(r.read(GINTSTS), host)) {
            return Err(UsbError::RoleSwitch(format!(
                "{udc} did not become {} within {MODE_BUDGET:?} ({})",
                if host { "host" } else { "device" },
                describe(&regs)
            )));
        }
        let took = started.elapsed();
        if !host {
            // The handler ends with the pull-up on, some time after the mode
            // changed; there is no sign that it is done.
            regs.wait(DISCONNECT_HOLD, |r| {
                let control = r.read(DCTL);
                if control & DCTL_SOFT_DISCONNECT == 0 {
                    r.write(DCTL, control | DCTL_SOFT_DISCONNECT);
                }
                false
            });
        }
        Ok(Outcome::Changed {
            forced: force,
            took,
        })
    }

    /// Whether the controller is host now.
    pub fn is_host(udc: &str) -> Result<bool, UsbError> {
        Ok(in_mode(Regs::open(udc)?.read(GINTSTS), true))
    }

    fn describe(regs: &Regs) -> String {
        let port = regs.read(HPRT0);
        format!(
            "host mode {}, port power {}, connected {}, GOTGCTL {:08x}, GUSBCFG {:08x}, HPRT0 {port:08x}, DCTL {:08x}",
            regs.read(GINTSTS) & 1,
            port >> 12 & 1,
            port & 1,
            regs.read(GOTGCTL),
            regs.read(GUSBCFG),
            regs.read(DCTL),
        )
    }

    /// The port state for the log, e.g. to tell "the car never attached" from
    /// "it attached, but was not enumerated".
    pub fn port_line(udc: &str) -> String {
        Regs::open(udc).map_or_else(|e| e.to_string(), |r| describe(&r))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_comes_from_the_controller_name() {
        assert_eq!(base_address("1000480000.usb"), Some(0x10_0048_0000));
        assert_eq!(base_address("fe980000.usb"), Some(0xfe98_0000));
        assert_eq!(base_address("dummy_udc.0"), None);
        assert_eq!(base_address("1000480010.usb"), None);
        assert_eq!(base_address("0.usb"), None);
        assert_eq!(base_address("usb"), None);
    }

    #[test]
    fn forcing_changes_only_the_two_mode_bits() {
        // The values seen on the Pi 5.
        assert_eq!(forced(0x4000_2407, true), 0x2000_2407);
        assert_eq!(forced(0x2000_1707, false), 0x4000_1707);
        assert_eq!(forced(0x2000_1707, true), 0x2000_1707);
    }

    #[test]
    fn the_mode_is_bit_zero() {
        assert!(in_mode(0x0400_8020, false));
        assert!(!in_mode(0x0400_8020, true));
        assert!(in_mode(0x0400_8021, true));
    }
}
