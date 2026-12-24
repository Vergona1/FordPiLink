//! configfs gadget: build the iPhone identity with four FunctionFS instances,
//! bind it to the UDC, and tear it down again (spec 01 sections 3.1, 3.5, 3.6).
//!
//! Teardown is path-based and idempotent, so the same code clears a crashed
//! run's leftovers at start-up.

#![allow(unsafe_code)]

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use carlink_core::config::UsbConfig;

use crate::UsbError;
use crate::descriptors::{self, CONFIG_ATTRIBUTES, CONFIG_LABELS, Instance};
use crate::sysfs::{io_err, mkdir_p, read_optional, write_attr};

/// The four FunctionFS instances, in configuration order.
pub const INSTANCES: [&str; 4] = ["c1", "c2", "c3", "c4"];

/// Directory of the gadget in configfs.
pub fn gadget_dir(usb: &UsbConfig) -> PathBuf {
    usb.configfs_root.join("usb_gadget").join(&usb.gadget_name)
}

/// Mount point of one FunctionFS instance.
pub fn ffs_mount(usb: &UsbConfig, instance: &str) -> PathBuf {
    usb.functionfs_root.join(instance)
}

/// Which variant of the gadget is built. The full layout is the iPhone's; the
/// reduced ones are the fallbacks of spec 01 sections 3.3 (rule 6) and 3.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// Configuration 2 audio comes from `f_uac1` (else the legacy bare c2).
    pub uac1: bool,
    /// The PTP interface of configurations 3 and 4 keeps its interrupt IN.
    pub ptp_interrupt: bool,
}

impl Layout {
    /// The FunctionFS descriptor set of instance `index` (0 to 3).
    pub fn instance(self, index: usize) -> Instance {
        match (index, self.uac1, self.ptp_interrupt) {
            (0, _, _) => Instance::C1,
            (1, true, _) => Instance::C2HidOnly,
            (1, false, _) => Instance::C2Legacy,
            (2, _, true) => Instance::C3,
            (2, _, false) => Instance::C3NoPtpInt,
            (_, _, true) => Instance::C4,
            (_, _, false) => Instance::C4NoPtpInt,
        }
    }
}

/// Why a build failed: at the UDC bind (the layout may be the reason) or before.
enum BuildFailure {
    Bind(UsbError),
    Other(UsbError),
}

impl From<UsbError> for BuildFailure {
    fn from(e: UsbError) -> Self {
        Self::Other(e)
    }
}

/// Set once the full layout failed to bind and the reduced one bound: later
/// builds in this process start with the reduced layout.
static PTP_INTERRUPT_DROPPED: AtomicBool = AtomicBool::new(false);

/// Creates the whole gadget and binds it to `udc`. Returns the four ep0 files
/// in instance order, which must stay open for as long as the gadget exists.
///
/// When the UDC refuses the bind, the gadget is torn down and rebuilt once
/// without the PTP interrupt endpoint in configurations 3 and 4 (the UDC may
/// be short of endpoints, spec 01 section 3.3 rule 6). When `f_uac1` is not
/// usable, configuration 2 falls back to the legacy bare descriptors.
pub fn build(usb: &UsbConfig, serial: &str, udc: &str) -> Result<Vec<File>, UsbError> {
    let full = Layout {
        uac1: usb.uac1_enabled,
        ptp_interrupt: !PTP_INTERRUPT_DROPPED.load(Ordering::Relaxed),
    };
    let first = match build_with(usb, serial, udc, full) {
        Ok(ep0s) => return Ok(ep0s),
        Err(BuildFailure::Other(e)) => return Err(e),
        Err(BuildFailure::Bind(e)) if !full.ptp_interrupt => return Err(e),
        Err(BuildFailure::Bind(e)) => e,
    };
    tracing::error!("usb: binding the gadget to {udc} failed: {first}");
    for err in teardown(usb) {
        tracing::warn!("usb: teardown after the failed bind: {err}");
    }
    tracing::warn!(
        "usb: FALLBACK: rebuilding the gadget WITHOUT the PTP interrupt endpoint in configurations 3 and 4 (the UDC may be short of endpoints, spec 01 section 3.3 rule 6); the car sees a layout that differs from a real iPhone"
    );
    let reduced = Layout {
        ptp_interrupt: false,
        ..full
    };
    match build_with(usb, serial, udc, reduced) {
        Ok(ep0s) => {
            PTP_INTERRUPT_DROPPED.store(true, Ordering::Relaxed);
            tracing::warn!("usb: the reduced layout bound to {udc}; it is used from now on");
            Ok(ep0s)
        }
        Err(BuildFailure::Bind(e)) => {
            tracing::error!(
                "usb: the reduced layout did not bind either ({e}); the first error was: {first}"
            );
            Err(e)
        }
        Err(BuildFailure::Other(e)) => Err(e),
    }
}

/// Creates `functions/uac1.aud` with the attributes of the configured
/// direction. On any failure the directory is removed again.
fn make_uac1(usb: &UsbConfig, audio: &Path) -> Result<(), UsbError> {
    let made = mkdir_p(audio).and_then(|()| {
        descriptors::uac1_attributes(usb.uac1_direction)
            .into_iter()
            .try_for_each(|(attr, value)| write_attr(&audio.join(attr), value))
    });
    if made.is_err()
        && let Err(e) = fs::remove_dir(audio)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("usb: could not remove {}: {e}", audio.display());
    }
    made
}

/// Builds the gadget in one `layout` and binds it.
fn build_with(
    usb: &UsbConfig,
    serial: &str,
    udc: &str,
    mut layout: Layout,
) -> Result<Vec<File>, BuildFailure> {
    let dir = gadget_dir(usb);
    let id = &usb.identity;
    mkdir_p(&dir)?;
    write_attr(&dir.join("idVendor"), &format!("0x{:04x}", id.vendor_id))?;
    write_attr(&dir.join("idProduct"), &format!("0x{:04x}", id.product_id))?;
    write_attr(&dir.join("bcdDevice"), &format!("0x{:04x}", id.bcd_device))?;
    write_attr(&dir.join("bcdUSB"), "0x0200")?;
    write_attr(&dir.join("bDeviceClass"), "0x00")?;
    write_attr(&dir.join("bDeviceSubClass"), "0x00")?;
    write_attr(&dir.join("bDeviceProtocol"), "0x00")?;
    write_attr(&dir.join("bMaxPacketSize0"), "0x40")?;

    let strings = dir.join("strings/0x409");
    mkdir_p(&strings)?;
    write_attr(&strings.join("manufacturer"), &id.manufacturer)?;
    write_attr(&strings.join("product"), &id.product)?;
    write_attr(&strings.join("serialnumber"), serial)?;
    // Best effort: the pad string group only shifts later string indices. Index 4
    // is the serial plus "-R" when configured (catplay), else the usual text.
    let pad = strings.join("pad");
    let pad_text = if id.publish_serial_r_string {
        format!("{serial}-R")
    } else {
        "Apple Mobile Device".to_owned()
    };
    if let Err(e) = mkdir_p(&pad).and_then(|()| write_attr(&pad.join("s"), &pad_text)) {
        tracing::warn!("usb: pad string group not available ({e}); continuing without it");
    }

    for name in INSTANCES {
        mkdir_p(&dir.join("functions").join(format!("ffs.{name}")))?;
    }
    if layout.uac1
        && let Err(e) = make_uac1(usb, &dir.join("functions/uac1.aud"))
    {
        tracing::warn!(
            "usb: f_uac1 is not usable ({e}; is usb_f_uac1 loaded?); FALLBACK: configuration 2 uses the legacy bare audio descriptors"
        );
        layout.uac1 = false;
    }

    for (i, label) in CONFIG_LABELS.iter().enumerate() {
        let conf = dir.join(format!("configs/c.{}", i + 1));
        mkdir_p(&conf)?;
        // configfs takes mA here (MaxPower=500 gives bMaxPower 250).
        write_attr(&conf.join("MaxPower"), &id.max_power_ma.to_string())?;
        write_attr(
            &conf.join("bmAttributes"),
            &format!("0x{CONFIG_ATTRIBUTES:02x}"),
        )?;
        mkdir_p(&conf.join("strings/0x409"))?;
        write_attr(&conf.join("strings/0x409/configuration"), label)?;
        if i == 1 && layout.uac1 {
            symlink(dir.join("functions/uac1.aud"), conf.join("uac1.aud"))
                .map_err(|e| io_err("link uac1.aud", e))?;
        }
        let name = INSTANCES[i];
        symlink(
            dir.join("functions").join(format!("ffs.{name}")),
            conf.join(format!("ffs.{name}")),
        )
        .map_err(|e| io_err(format!("link ffs.{name}"), e))?;
    }

    // Mount and feed the four ep0 files before the UDC is written.
    let mut ep0s = Vec::with_capacity(INSTANCES.len());
    for (i, name) in INSTANCES.iter().enumerate() {
        let mount = ffs_mount(usb, name);
        mkdir_p(&mount)?;
        mount_functionfs(name, &mount)?;
        let instance = layout.instance(i);
        let ep0_path = mount.join("ep0");
        let mut ep0 = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&ep0_path)
            .map_err(|e| io_err(format!("open {}", ep0_path.display()), e))?;
        std::io::Write::write_all(&mut ep0, &descriptors::ffs_descriptors(instance))
            .map_err(|e| io_err(format!("write descriptors to {name}"), e))?;
        std::io::Write::write_all(&mut ep0, &descriptors::ffs_strings())
            .map_err(|e| io_err(format!("write strings to {name}"), e))?;
        ep0s.push(ep0);
    }

    write_attr(&dir.join("UDC"), udc).map_err(BuildFailure::Bind)?;
    Ok(ep0s)
}

/// Mounts a FunctionFS instance. The source name must equal the configfs
/// instance suffix, which is how the kernel pairs them.
fn mount_functionfs(source: &str, target: &Path) -> Result<(), UsbError> {
    let src = CString::new(source).map_err(|_| UsbError::Config("mount source".into()))?;
    let tgt = CString::new(target.as_os_str().to_string_lossy().as_bytes())
        .map_err(|_| UsbError::Config("mount target".into()))?;
    let fs = CString::new("functionfs").map_err(|_| UsbError::Config("fstype".into()))?;
    // SAFETY: all pointers come from live `CString`s that outlive the call; the
    // data argument is null, which mount(2) accepts for functionfs.
    let rc = unsafe { libc::mount(src.as_ptr(), tgt.as_ptr(), fs.as_ptr(), 0, std::ptr::null()) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EBUSY) {
        // Already mounted by an earlier run: reuse it.
        return Ok(());
    }
    Err(io_err(
        format!("mount functionfs {source} on {}", target.display()),
        err,
    ))
}

/// Unmounts, plain first and lazily when busy.
fn unmount(target: &Path) -> Result<(), std::io::Error> {
    let tgt = CString::new(target.as_os_str().to_string_lossy().as_bytes())
        .map_err(|_| std::io::Error::other("mount point"))?;
    // SAFETY: `tgt` is a live NUL-terminated path for the duration of the calls.
    let rc = unsafe { libc::umount(tgt.as_ptr()) };
    if rc == 0 {
        return Ok(());
    }
    let first = std::io::Error::last_os_error();
    if first.raw_os_error() == Some(libc::EINVAL) {
        return Ok(()); // not a mount point
    }
    // SAFETY: as above; MNT_DETACH is a valid flag for umount2.
    let rc = unsafe { libc::umount2(tgt.as_ptr(), libc::MNT_DETACH) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Removes the gadget completely: unbinds the UDC, removes the links and
/// directories and unmounts the FunctionFS instances. Missing parts are not
/// errors; every other failure is collected and returned.
pub fn teardown(usb: &UsbConfig) -> Vec<String> {
    let dir = gadget_dir(usb);
    let mut errors = Vec::new();
    if dir.exists() {
        // An empty write does not reach the configfs store, so write a newline:
        // the kernel strips it and unbinds from the UDC.
        match fs::write(dir.join("UDC"), b"\n") {
            Ok(()) => {}
            // The gadget or the UDC is already gone (or not bound): nothing to undo.
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENODEV | libc::EBUSY)) => {}
            Err(e) => note(&mut errors, "unbind UDC", Err(e)),
        }
    }
    for i in 0..4usize {
        let conf = dir.join(format!("configs/c.{}", i + 1));
        if let Ok(entries) = fs::read_dir(&conf) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_symlink() {
                    note(&mut errors, "unlink function", fs::remove_file(&p));
                }
            }
        }
        note(
            &mut errors,
            "rmdir config strings",
            fs::remove_dir(conf.join("strings/0x409")),
        );
        note(&mut errors, "rmdir config", fs::remove_dir(&conf));
    }
    for name in INSTANCES {
        let mount = ffs_mount(usb, name);
        if mount.exists() {
            if let Err(e) = unmount(&mount) {
                errors.push(format!("umount {}: {e}", mount.display()));
            }
            note(&mut errors, "rmdir mount point", fs::remove_dir(&mount));
        }
    }
    if let Ok(entries) = fs::read_dir(dir.join("functions")) {
        for e in entries.flatten() {
            note(&mut errors, "rmdir function", fs::remove_dir(e.path()));
        }
    }
    note(
        &mut errors,
        "rmdir pad",
        fs::remove_dir(dir.join("strings/0x409/pad")),
    );
    note(
        &mut errors,
        "rmdir strings",
        fs::remove_dir(dir.join("strings/0x409")),
    );
    // `strings` itself is a configfs default group: it goes with the gadget.
    note(&mut errors, "rmdir gadget", fs::remove_dir(&dir));
    errors
}

/// Records a teardown step's failure; a missing path is not an error.
fn note(errors: &mut Vec<String>, what: &str, result: std::io::Result<()>) {
    if let Err(e) = result
        && e.kind() != std::io::ErrorKind::NotFound
    {
        errors.push(format!("{what}: {e}"));
    }
}

/// The UDC name: configured, or the first entry of `/sys/class/udc`.
pub fn discover_udc(usb: &UsbConfig) -> Result<String, UsbError> {
    if let Some(name) = &usb.udc {
        return Ok(name.clone());
    }
    let names = crate::sysfs::list_names(Path::new("/sys/class/udc"));
    match names.len() {
        0 => Err(UsbError::Kernel("no UDC in /sys/class/udc".into())),
        1 => Ok(names[0].clone()),
        _ => {
            tracing::warn!("usb: several UDCs {names:?}; using {}", names[0]);
            Ok(names[0].clone())
        }
    }
}

/// `true` once the kernel has the (configured) UDC.
pub fn udc_present(usb: &UsbConfig) -> bool {
    let all = Path::new("/sys/class/udc");
    match &usb.udc {
        Some(name) => all.join(name).exists(),
        None => !crate::sysfs::list_names(all).is_empty(),
    }
}

/// Writes `connect` or `disconnect` to the UDC's soft_connect (re-presenting).
pub fn set_soft_connect(udc: &str, connected: bool) -> Result<(), UsbError> {
    let p = Path::new("/sys/class/udc").join(udc).join("soft_connect");
    write_attr(&p, if connected { "connect" } else { "disconnect" })
}

/// The UDC state (`configured`, `not attached`, ...), if readable.
pub fn udc_state(udc: &str) -> Option<String> {
    read_optional(&Path::new("/sys/class/udc").join(udc).join("state"))
}

/// The UDC's current speed (`high-speed`, `full-speed`, ...), if readable.
pub fn udc_speed(udc: &str) -> Option<String> {
    read_optional(&Path::new("/sys/class/udc").join(udc).join("current_speed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teardown_of_missing_gadget_reports_nothing() {
        let usb = UsbConfig {
            configfs_root: PathBuf::from("/nonexistent-carlink-configfs"),
            functionfs_root: PathBuf::from("/nonexistent-carlink-ffs"),
            ..UsbConfig::default()
        };
        assert!(teardown(&usb).is_empty());
    }

    #[test]
    fn layouts_select_the_descriptor_sets() {
        let full = Layout {
            uac1: true,
            ptp_interrupt: true,
        };
        assert_eq!(
            [0, 1, 2, 3].map(|i| full.instance(i)),
            [
                Instance::C1,
                Instance::C2HidOnly,
                Instance::C3,
                Instance::C4
            ]
        );
        let reduced = Layout {
            uac1: false,
            ptp_interrupt: false,
        };
        assert_eq!(
            [0, 1, 2, 3].map(|i| reduced.instance(i)),
            [
                Instance::C1,
                Instance::C2Legacy,
                Instance::C3NoPtpInt,
                Instance::C4NoPtpInt
            ]
        );
    }

    #[test]
    fn paths_follow_configuration() {
        let usb = UsbConfig::default();
        assert_eq!(
            gadget_dir(&usb),
            PathBuf::from("/sys/kernel/config/usb_gadget/carlink")
        );
        assert_eq!(ffs_mount(&usb, "c2"), PathBuf::from("/run/carlink/ffs/c2"));
    }
}
