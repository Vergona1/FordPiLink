//! Controller role switch, usbcore quirks, autoprobe and the sysfs knobs of
//! the host phase (spec 01 sections 4.2 to 4.4 and 5.2 step 6).
//!
//! Every write is followed by a read-back. The sysfs write "succeeding" is not
//! proof; the car's device appearing is (spec 01 section 8.2).

use std::path::{Path, PathBuf};
use std::time::Duration;

use carlink_core::config::{NcmMode, RoleSwitchMethod, UsbConfig};

use crate::UsbError;
use crate::car;
use crate::dwc2::{self, Outcome};
use crate::sysfs::{list_names, read_trim, write_attr};

const USB_ROLE_CLASS: &str = "/sys/class/usb_role";
const USBCORE_QUIRKS: &str = "/sys/module/usbcore/parameters/quirks";
const DRIVERS_AUTOPROBE: &str = "/sys/bus/usb/drivers_autoprobe";
const CDC_NCM_MODULE: &str = "/sys/module/cdc_ncm";
/// Settle time after a role write when the mode cannot be read (spec 01
/// section 4.1 step 8).
const ROLE_SETTLE_MS: u64 = 300;

/// Picks the role knob for `udc` among the entries of `/sys/class/usb_role`:
/// `<udc>-role-switch` first, then anything starting with the UDC name, then
/// the only `-role-switch` entry.
pub fn pick_role_knob(entries: &[String], udc: &str) -> Option<String> {
    let exact = format!("{udc}-role-switch");
    if let Some(e) = entries.iter().find(|e| **e == exact) {
        return Some(e.clone());
    }
    if let Some(e) = entries.iter().find(|e| e.starts_with(udc)) {
        return Some(e.clone());
    }
    let switches: Vec<&String> = entries
        .iter()
        .filter(|e| e.ends_with("-role-switch"))
        .collect();
    if switches.len() == 1 {
        return Some(switches[0].clone());
    }
    None
}

/// The role knob to write, from configuration or discovery.
pub fn find_role_knob(usb: &UsbConfig, udc: &str) -> Result<PathBuf, UsbError> {
    if let Some(p) = &usb.role_switch_path {
        return Ok(p.clone());
    }
    match usb.role_switch {
        RoleSwitchMethod::Path => Err(UsbError::Config(
            "usb.role_switch = \"path\" needs usb.role_switch_path".into(),
        )),
        RoleSwitchMethod::Auto | RoleSwitchMethod::UsbRoleClass => {
            let entries = list_names(Path::new(USB_ROLE_CLASS));
            pick_role_knob(&entries, udc)
                .map(|name| Path::new(USB_ROLE_CLASS).join(name).join("role"))
                .ok_or_else(|| {
                    UsbError::RoleSwitch(format!(
                        "no usb_role entry for {udc} in {USB_ROLE_CLASS} (entries: {entries:?}); \
                         the custom dwc2 overlay with usb-role-switch is missing"
                    ))
                })
        }
    }
}

/// The controller a knob belongs to (`<udc>-role-switch/role`).
pub fn controller_of(knob: &Path) -> Option<&str> {
    knob.parent()?
        .file_name()?
        .to_str()?
        .strip_suffix("-role-switch")
}

/// Whether the controller is host; `false` when that cannot be read.
pub fn is_host_now(knob: &Path) -> bool {
    controller_of(knob).is_some_and(|udc| dwc2::is_host(udc).unwrap_or(false))
}

/// Makes the controller follow the knob, which alone does nothing while the
/// car feeds the port (see [`dwc2`]). A controller whose registers cannot be
/// reached is left to the knob, after a settle time.
fn enforce_mode(knob: &Path, host: bool, was_host: bool) -> Result<(), UsbError> {
    let Some(udc) = controller_of(knob) else {
        return Ok(());
    };
    let name = if host { "host" } else { "device" };
    match dwc2::enforce(udc, host, was_host) {
        Ok(Outcome::Already) => Ok(()),
        Ok(Outcome::Changed { forced, took }) => {
            tracing::info!(
                "usb: {udc} is {name} after {} ms ({})",
                took.as_millis(),
                if forced {
                    "forced, the kernel had left it"
                } else {
                    "by the kernel"
                }
            );
            Ok(())
        }
        Err(e @ UsbError::RoleSwitch(_)) => Err(e),
        Err(e) => {
            tracing::warn!("usb: cannot check that {udc} is really {name}: {e}");
            if host {
                std::thread::sleep(Duration::from_millis(ROLE_SETTLE_MS));
            }
            Ok(())
        }
    }
}

/// Makes the controller host and checks it. Blocking, about 100 ms.
pub fn become_host(knob: &Path) -> Result<(), UsbError> {
    let was_host = is_host_now(knob);
    write_attr(knob, "host")?;
    let back = read_trim(knob)?;
    if back != "host" {
        return Err(UsbError::RoleSwitch(format!(
            "{} reads {back:?}, expected \"host\"",
            knob.display()
        )));
    }
    enforce_mode(knob, true, was_host)
}

/// [`become_host`] on a blocking thread.
pub async fn become_host_async(knob: &Path) -> Result<(), UsbError> {
    let path = knob.to_path_buf();
    tokio::task::spawn_blocking(move || become_host(&path))
        .await
        .map_err(|e| UsbError::Kernel(format!("role knob thread: {e}")))?
}

/// The state of the controller's port, for the log.
pub fn port_line(knob: &Path) -> String {
    controller_of(knob).map_or_else(|| "unknown controller".into(), dwc2::port_line)
}

/// Writes `device` to the knob and reads it back, so the controller is a
/// device before the gadget is bound. Returns the value read back.
pub fn ensure_device(knob: &Path) -> Result<String, UsbError> {
    let was_host = is_host_now(knob);
    write_attr(knob, "device")?;
    let back = read_trim(knob)?;
    tracing::info!(
        "usb: role knob {} set to device, reads back {back:?}",
        knob.display()
    );
    if back != "device" {
        return Err(UsbError::RoleSwitch(format!(
            "{} reads {back:?} after writing device",
            knob.display()
        )));
    }
    enforce_mode(knob, false, was_host)?;
    Ok(back)
}

/// Writes `device` back to the knob and reads it back. Errors are logged by
/// the caller.
pub fn revert_to_device(knob: &Path) -> Result<(), UsbError> {
    let was_host = is_host_now(knob);
    write_attr(knob, "device")?;
    let back = read_trim(knob)?;
    if back != "device" {
        return Err(UsbError::RoleSwitch(format!(
            "{} reads {back:?} after the revert to device",
            knob.display()
        )));
    }
    enforce_mode(knob, false, was_host)
}

/// Start-up and shutdown reset: puts the knob back to `device` when the
/// controller and its knob exist. Missing hardware is not an error.
pub fn revert_to_device_if_present(usb: &UsbConfig) -> Result<(), UsbError> {
    let Ok(udc) = crate::gadget::discover_udc(usb) else {
        return Ok(());
    };
    match find_role_knob(usb, &udc) {
        Ok(knob) if knob.exists() => revert_to_device(&knob),
        _ => Ok(()),
    }
}

/// Ensures `usbcore` quirks contain `ak` for the seed car and every car in
/// `extra` (spec 01 section 4.4). The kernel parameter replaces the whole list
/// on every write, so the merged string is written exactly once. Returns the
/// merged string.
pub fn apply_car_quirks(extra: &[(u16, u16)]) -> Result<String, UsbError> {
    let path = Path::new(USBCORE_QUIRKS);
    let existing = read_trim(path).unwrap_or_default();
    let merged = car::quirks_for_cars(&existing, extra);
    if merged != existing {
        write_attr(path, &merged)?;
    }
    let back = read_trim(path).unwrap_or_default();
    if back != merged {
        tracing::warn!(
            "usb: usbcore quirks read back {back:?}, expected {merged:?}; the kernel may have rejected an entry"
        );
    }
    Ok(merged)
}

/// Forces `drivers_autoprobe` back to 1 (a crashed run may have left it 0).
pub fn ensure_autoprobe() -> Result<(), UsbError> {
    if read_trim(Path::new(DRIVERS_AUTOPROBE)).ok().as_deref() != Some("1") {
        write_attr(Path::new(DRIVERS_AUTOPROBE), "1")?;
    }
    Ok(())
}

/// Keeps the car's device awake (`power/control = on`, spec 01 section 4.3).
pub fn pin_awake(device_sysfs: &Path) -> Result<(), UsbError> {
    write_attr(&device_sysfs.join("power/control"), "on")
}

/// `true` when the kernel `cdc_ncm` module is loaded.
pub fn cdc_ncm_loaded() -> bool {
    Path::new(CDC_NCM_MODULE).exists()
}

/// The warning to log before a role switch: userspace NCM needs the kernel
/// driver out of the way, or it binds the car's data interface first.
pub fn ncm_module_warning(mode: NcmMode, module_loaded: bool) -> Option<&'static str> {
    match (mode, module_loaded) {
        (NcmMode::Userspace, true) => Some(
            "usb: cdc_ncm is loaded but usb.ncm = \"userspace\": the kernel driver can take the car's NCM interfaces; install deploy/modprobe.d/carlink-cdc-ncm.conf in /etc/modprobe.d and reboot",
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_knob_prefers_exact_udc_name() {
        let entries = vec![
            "other-role-switch".to_owned(),
            "1000480000.usb-role-switch".to_owned(),
        ];
        assert_eq!(
            pick_role_knob(&entries, "1000480000.usb").as_deref(),
            Some("1000480000.usb-role-switch")
        );
    }

    #[test]
    fn the_knob_names_its_controller() {
        let knob = Path::new("/sys/class/usb_role/1000480000.usb-role-switch/role");
        assert_eq!(controller_of(knob), Some("1000480000.usb"));
        assert_eq!(controller_of(Path::new("/tmp/role")), None);
    }

    #[test]
    fn role_knob_falls_back_to_single_switch() {
        let entries = vec!["fusb-role-switch".to_owned()];
        assert_eq!(
            pick_role_knob(&entries, "1000480000.usb").as_deref(),
            Some("fusb-role-switch")
        );
        let two = vec!["a-role-switch".to_owned(), "b-role-switch".to_owned()];
        assert_eq!(pick_role_knob(&two, "1000480000.usb"), None);
        assert_eq!(pick_role_knob(&[], "x"), None);
    }

    #[test]
    fn ncm_module_warning_only_for_userspace_with_the_module_loaded() {
        let warning = ncm_module_warning(NcmMode::Userspace, true).unwrap();
        assert!(warning.contains("deploy/modprobe.d/carlink-cdc-ncm.conf"));
        assert!(ncm_module_warning(NcmMode::Userspace, false).is_none());
        assert!(ncm_module_warning(NcmMode::Kernel, true).is_none());
    }
}
