//! iPhone-identity USB gadget, role switch, host-side iAP2 transport and
//! userspace CDC-NCM bridge (spec 01, and the USB/NCM parts of specs 03-05).
//!
//! The crate has two layers:
//!
//! * Pure, platform-neutral modules, unit-tested with `cargo test -p carlink-usb`
//!   on any machine: [`descriptors`] (FunctionFS blobs, HID report descriptor),
//!   [`ep0`] (control-request table), [`ncm`] (NTB-16/32 framing), [`identity`]
//!   (serial), [`car`] (recognising the car from descriptor bytes), [`boot`]
//!   (boot-loop guard, status strings), [`reclaim`] (the host-phase supervisor
//!   and the re-attach signal), [`probe_log`] (the probe's verdicts).
//! * Linux code behind `#[cfg(target_os = "linux")]`: configfs and FunctionFS
//!   gadget ([`gadget`], [`ffs`]), the role switch ([`role`]), car discovery and
//!   the nusb transport ([`host`]), the TAP device ([`tap`]) and the driver loop
//!   [`UsbLink::run`]. On other targets `run` returns [`UsbError::Unsupported`].
//!
//! The public contract is `docs/ARCHITECTURE.md` section 5.2.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

pub mod boot;
pub mod car;
pub mod descriptors;
mod dwc2;
pub mod ep0;
pub mod identity;
pub mod ncm;
pub mod probe_log;
pub mod probe_types;
pub mod reclaim;

#[cfg(target_os = "linux")]
pub mod probe;

#[cfg(target_os = "linux")]
mod driver;
#[cfg(target_os = "linux")]
mod ffs;
#[cfg(target_os = "linux")]
mod gadget;
#[cfg(target_os = "linux")]
mod host;
#[cfg(target_os = "linux")]
mod role;
#[cfg(target_os = "linux")]
mod sysfs;
#[cfg(target_os = "linux")]
mod tap;

use std::sync::Arc;

use carlink_core::config::Config;
use carlink_core::event::EventBus;
use carlink_core::shutdown::Shutdown;
use carlink_core::transport::{BytePipe, HostReattach, NetLink};
use tokio::sync::{mpsc, watch};

pub use boot::UsbPhase;
pub use car::{CarShape, Endpoint, Iap2Pair, Interface, NcmFunction};

/// Errors of this crate. Library errors are `thiserror`; the probe binary
/// wraps them in `anyhow`.
#[derive(Debug, thiserror::Error)]
pub enum UsbError {
    /// A file or sysfs/configfs node could not be read or written.
    #[error("{what}: {source}")]
    Io {
        /// What was being done, e.g. `write /sys/.../role`.
        what: String,
        /// The OS error.
        #[source]
        source: std::io::Error,
    },
    /// A configuration value cannot work.
    #[error("configuration: {0}")]
    Config(String),
    /// Error from carlink-core (file helpers).
    #[error("core: {0}")]
    Core(String),
    /// The gadget or host transport is not available on this platform.
    #[error("USB gadget and host transport need Linux")]
    Unsupported,
    /// An NTB could not be decoded.
    #[error("NCM: {0}")]
    Ncm(#[from] ncm::NcmError),
    /// A step did not finish in time.
    #[error("timed out: {0}")]
    Timeout(String),
    /// The role switch did not produce a host (includes read-back mismatches).
    #[error("role switch: {0}")]
    RoleSwitch(String),
    /// The car's device was not found or is not the expected shape.
    #[error("car device: {0}")]
    Car(String),
    /// A kernel interface reported an error we cannot continue from.
    #[error("kernel: {0}")]
    Kernel(String),
}

/// How the host phase ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostEnd {
    /// The car's device disappeared (cable, ignition, car reset).
    Disconnected,
    /// Bulk transfers failed repeatedly.
    TransferError,
    /// The daemon is shutting down.
    Shutdown,
}

/// What the first-contact log needs about the car's device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarUsbInfo {
    /// idVendor (read from sysfs, never a string request).
    pub vid: u16,
    /// idProduct.
    pub pid: u16,
    /// Every interface and alternate setting of the active configuration.
    pub interfaces: Vec<Interface>,
    /// Negotiated speed as sysfs reports it (`high-speed`, ...), when known.
    pub speed: Option<String>,
    /// The recognised shape (iAP2 pair, NCM function).
    pub shape: CarShape,
    /// The sysfs path of the car's device.
    pub sysfs_path: String,
}

/// One host phase: the car's iAP2 pipe, its IP link, the re-attach and the end
/// signal. Dropping it releases the interfaces and the driver reverts the role,
/// so keep it alive for the whole phase. `iap2` and `net` belong to the first
/// attachment only.
#[derive(Debug)]
pub struct HostSession {
    /// iAP2 bytes to and from the car's bulk endpoints.
    pub iap2: BytePipe,
    /// The TAP interface carrying the car's CDC-NCM frames.
    pub net: NetLink,
    /// What the car is, for the first-contact log.
    pub car: CarUsbInfo,
    /// `Some` once the car's device is gone or the phase must end.
    pub ended: watch::Receiver<Option<HostEnd>>,
    /// The car fell off the bus and was claimed again. The previous pipe was
    /// closed first; each message carries a new one. `ended` is already set
    /// when this channel closes.
    pub reattached: mpsc::Receiver<HostReattach>,
}

/// The USB link driver. Runs attempts forever: present, wait for the role
/// switch, become host, hand the session out, wait for it to end, revert,
/// wait, repeat.
#[derive(Debug)]
pub struct UsbLink {
    cfg: Arc<Config>,
    events: EventBus,
}

impl UsbLink {
    /// A driver that publishes `CoreEvent::Link` on `events`.
    pub fn new(cfg: Arc<Config>, events: EventBus) -> Self {
        Self { cfg, events }
    }

    /// Runs attempts until shutdown. Hands every host phase to `sessions`
    /// (bounded, depth 1). Returns `Ok` on shutdown.
    pub async fn run(
        self,
        sessions: mpsc::Sender<HostSession>,
        shutdown: Shutdown,
    ) -> Result<(), UsbError> {
        #[cfg(target_os = "linux")]
        {
            driver::run(self.cfg, self.events, sessions, shutdown).await
        }
        #[cfg(not(target_os = "linux"))]
        {
            use carlink_core::CoreEvent;
            use carlink_core::event::{LinkPhase, LinkStatus, ToastLevel};
            let _ = (&self.cfg, &sessions, shutdown);
            self.events.publish(CoreEvent::Link(LinkStatus {
                phase: LinkPhase::Idle,
                detail: Some("USB gadget needs Linux (this build is for development)".into()),
                attempt: 0,
            }));
            self.events.toast(
                ToastLevel::Warning,
                "USB link is not available on this platform",
            );
            Err(UsbError::Unsupported)
        }
    }
}

/// The NCM link identity we give the TAP interface: a locally administered,
/// unicast address. The car's own MAC is not read (no string requests on the
/// car, spec 01 section 5.3).
pub const TAP_MAC: [u8; 6] = [0x02, 0x43, 0x4C, 0x00, 0x00, 0x02];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_have_readable_messages() {
        let e = UsbError::RoleSwitch("read-back was device".into());
        assert_eq!(e.to_string(), "role switch: read-back was device");
    }

    /// The non-comment lines of a file under `deploy/`.
    fn deploy_lines(name: &str) -> Vec<String> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../deploy")
            .join(name);
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| l.trim().to_owned())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect()
    }

    #[test]
    fn deploy_files_keep_cdc_ncm_out_and_load_what_the_link_needs() {
        assert_eq!(
            deploy_lines("modprobe.d/carlink-cdc-ncm.conf"),
            ["blacklist cdc_ncm", "install cdc_ncm /bin/false"]
        );
        assert_eq!(
            deploy_lines("modules-load.d/carlink.conf"),
            ["libcomposite", "usb_f_fs", "usb_f_uac1", "tun"]
        );
    }

    #[test]
    fn tap_mac_is_locally_administered_unicast() {
        assert_eq!(TAP_MAC[0] & 0x03, 0x02);
    }
}
