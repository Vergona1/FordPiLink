//! Host phase: find the car's device under the switched controller, claim its
//! iAP2 bulk pair and (in userspace NCM mode) its CDC-NCM interfaces, and pump
//! bytes and frames (spec 01 section 5).
//!
//! Discovery reads only sysfs (`idVendor`, `idProduct`, the binary
//! `descriptors`). No string descriptor is ever requested from the car: the
//! 255-byte string fetch wedges some cars (spec 01 section 4.4). The car is
//! recognised by interface class codes, never by its VID:PID.
//!
//! A stalled transfer is retried after `clear_halt`. When a pump gives up or
//! the car's device vanishes, [`crate::reclaim::supervise`] drops the
//! attachment and its byte pipe and asks for a new one: [`HostCar`] waits up to
//! `usb.reattach_wait_ms` for the car to re-present and claims it again (the
//! role is not touched), at most `usb.reattach_max` times per session.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use carlink_core::config::{NcmMode, UsbConfig};
use carlink_core::shutdown::Shutdown;
use carlink_core::transport::{BYTE_PIPE_DEPTH, BytePipe, NetLink};
use nusb::transfer::{
    Buffer, Bulk, ControlIn, ControlOut, ControlType, In, Interrupt, Out, Recipient, TransferError,
};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::car::{self, CarShape, Iap2Pair, Interface, NcmFunction, interface_dir};
pub use crate::ncm::rx_buffer_size;
use crate::ncm::{self, NcmDecoder, NcmEncoder, NtbFormat, NtbParameters, round_up};
use crate::reclaim::{Attacher, Generation, PumpEnd, PumpReport, ReattachSignal, supervise};
use crate::sysfs::{blocking, io_err, list_names, read_optional};
use crate::tap::{self, Tap};
use crate::{CarUsbInfo, HostEnd, HostSession, UsbError};

/// iAP2 IN transfer size.
const IN_BUF: usize = 16_384;
/// How long the first claim of the car is retried. The kernel shows the device
/// before all of its interface nodes exist.
const FIRST_CLAIM_WAIT: Duration = Duration::from_millis(1_000);
/// Timeout of each NCM class request on the control interface. iAP2 waits for
/// these, and the car waits only a few seconds for iAP2.
const NCM_CONTROL_TIMEOUT: Duration = Duration::from_millis(250);
/// Pause before a failed transfer is repeated (spec 02 section 1 rule 2).
const RETRY_PAUSE: Duration = Duration::from_millis(200);
/// Payloads up to this size are copied out of the transfer buffer, which is
/// then reused; larger ones are handed over and a new buffer is allocated.
const COPY_LIMIT: usize = 1024;
/// Shortest Ethernet frame the TAP takes from the car (header only).
const MIN_FRAME: usize = 14;
/// Longest frame from the car: 1514 bytes plus a VLAN tag and FCS.
const MAX_FRAME_IN: usize = 1518;
/// Poll interval while waiting for a kernel netdev to appear.
const NETDEV_POLL: Duration = Duration::from_millis(10);

/// Class request codes of CDC-NCM 1.0 used by the bridge.
const REQ_GET_NTB_PARAMETERS: u8 = 0x80;
const REQ_SET_ETHERNET_PACKET_FILTER: u8 = 0x43;
const REQ_SET_NTB_INPUT_SIZE: u8 = 0x86;
/// Packet filter: promiscuous | all multicast | directed | broadcast.
const PACKET_FILTER: u16 = 0x000F;

/// A device found under the controller, not yet claimed.
#[derive(Debug, Clone)]
pub struct CarCandidate {
    /// Sysfs directory of the device (`/sys/bus/usb/devices/<name>`).
    pub sysfs: PathBuf,
    /// idVendor.
    pub vid: u16,
    /// idProduct.
    pub pid: u16,
    /// `bConfigurationValue` of the active configuration.
    pub config_value: u8,
    /// Interfaces of the active configuration.
    pub interfaces: Vec<Interface>,
    /// Recognised shape.
    pub shape: CarShape,
    /// Speed string from sysfs.
    pub speed: Option<String>,
}

/// Remembers which devices were already reported, and collects the lines of
/// the new ones for the probe log.
#[derive(Debug, Default)]
pub struct Scanner {
    seen: HashSet<PathBuf>,
    sightings: Vec<String>,
}

impl Scanner {
    /// A scanner that has seen nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// The first-sighting lines collected since the last call.
    pub fn take_sightings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.sightings)
    }
}

/// The sysfs directory name of a device (`1-1.2`).
fn device_name(path: &Path) -> Option<String> {
    path.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// Scans sysfs once for devices under `controller`. Every device seen for the
/// first time is logged and its line kept for the probe, whether or not it is
/// the car. Returns the first device that carries the iAP2 pair and that the
/// kernel has configured (before that it cannot be claimed).
pub fn scan_once(controller: &str, scanner: &mut Scanner) -> Option<CarCandidate> {
    let root = Path::new("/sys/bus/usb/devices");
    let mut found = None;
    for name in list_names(root) {
        // Interfaces carry a colon; root hubs are `usbN`.
        if name.contains(':') || name.starts_with("usb") {
            continue;
        }
        let dir = root.join(&name);
        let Ok(real) = std::fs::canonicalize(&dir) else {
            continue;
        };
        if !real.components().any(|c| c.as_os_str() == controller) {
            continue;
        }
        let Some(vid) = read_optional(&dir.join("idVendor")).and_then(|t| parse_hex(&t)) else {
            continue;
        };
        let Some(pid) = read_optional(&dir.join("idProduct")).and_then(|t| parse_hex(&t)) else {
            continue;
        };
        let blob = std::fs::read(dir.join("descriptors")).unwrap_or_default();
        let config_value = read_optional(&dir.join("bConfigurationValue"))
            .and_then(|t| car::parse_configuration_value(&t));
        let interfaces = car::parse_configuration(&blob, config_value);
        let shape = car::shape_of(&interfaces);
        let speed = read_optional(&real.join("speed"));
        if scanner.seen.insert(dir.clone()) {
            let line = format!(
                "{vid:04x}:{pid:04x} at {} speed {speed:?} config {config_value:?} iap2 {} ncm {} descriptors[{}] {}",
                dir.display(),
                shape.iap2.is_some(),
                shape.ncm.is_some(),
                blob.len(),
                car::hex_dump(&blob, 1024)
            );
            tracing::info!("usb: device under {controller}: {line}");
            scanner.sightings.push(line);
            for i in &interfaces {
                let text = format!("  {}", car::describe_interface(i));
                tracing::info!("usb: device under {controller}:{text}");
                scanner.sightings.push(text);
            }
        }
        if let Some(config_value) = config_value
            && found.is_none()
            && shape.iap2.is_some()
        {
            found = Some(CarCandidate {
                sysfs: dir,
                vid,
                pid,
                config_value,
                interfaces,
                shape,
                speed,
            });
        }
    }
    found
}

/// Parses a sysfs hex value (`12a8` or `0x12a8`).
fn parse_hex(text: &str) -> Option<u16> {
    crate::sysfs::parse_hex_u16(text)
}

/// Waits for the car's device, polling every `car_enum_poll_ms` up to `timeout`.
/// Each scan runs on a blocking thread.
pub async fn wait_for_car(
    usb: &UsbConfig,
    controller: &str,
    timeout: Duration,
    scanner: &mut Scanner,
) -> Result<CarCandidate, UsbError> {
    let poll = Duration::from_millis(usb.car_enum_poll_ms.max(5));
    let deadline = Instant::now() + timeout;
    loop {
        let (name, mut own) = (controller.to_owned(), std::mem::take(scanner));
        let (found, own) = blocking("device scan", move || {
            let found = scan_once(&name, &mut own);
            (found, own)
        })
        .await?;
        *scanner = own;
        if let Some(c) = found {
            return Ok(c);
        }
        if Instant::now() >= deadline {
            return Err(UsbError::Timeout(format!(
                "no car device with an iAP2 bulk pair under {controller} within {timeout:?}"
            )));
        }
        tokio::time::sleep(poll).await;
    }
}

/// Reports the end of a pump to the supervisor.
#[derive(Clone)]
struct Reporter {
    tx: mpsc::UnboundedSender<PumpReport>,
    generation: u32,
}

impl Reporter {
    /// A pump that returns without an error stopped because the consumer
    /// closed its side of the pipe. Call this while the pump still holds its
    /// own end: once that is dropped the consumer closes the other direction,
    /// and that pump's report must not overtake this one.
    fn done(&self, pump: &'static str, result: Result<(), UsbError>) {
        let end = match result {
            Ok(()) => PumpEnd::ConsumerGone,
            Err(e) => PumpEnd::Failed(e.to_string()),
        };
        let _ = self.tx.send(PumpReport {
            generation: self.generation,
            pump,
            end,
        });
    }
}

/// The claimed car before its pumps run. Dropping it releases the interfaces.
struct Claimed {
    iap2_in: nusb::Endpoint<Bulk, In>,
    iap2_out: nusb::Endpoint<Bulk, Out>,
    interrupt: Option<nusb::Endpoint<Interrupt, In>>,
    ncm: Option<NcmLink>,
    ifaces: Vec<nusb::Interface>,
    device: nusb::Device,
}

/// One live attachment: its pumps and the interfaces and device they run on.
/// Dropping it aborts every pump. Field order matters: the pumps go before the
/// claims are released.
struct Session {
    tasks: Vec<JoinHandle<()>>,
    _ifaces: Vec<nusb::Interface>,
    _device: nusb::Device,
}

impl Session {
    /// Aborts the pumps and waits until each has dropped its endpoint and its
    /// end of the byte pipe, then releases the claims.
    async fn close(mut self) {
        for t in &self.tasks {
            t.abort();
        }
        for t in std::mem::take(&mut self.tasks) {
            let _ = t.await;
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// The NCM bulk pair after negotiation.
struct NcmLink {
    rx: nusb::Endpoint<Bulk, In>,
    tx: nusb::Endpoint<Bulk, Out>,
    /// IN buffer size in whole packets, from [`rx_buffer_size`].
    rx_buf: usize,
    /// Largest NTB we send.
    tx_cap: u32,
    /// Set up for the car's limits and alignment.
    encoder: NcmEncoder,
}

/// The NCM transmit cap: the configured cap, the device's limit when it gave
/// one, and the 16-bit NTB ceiling.
pub fn tx_cap(configured: u32, device_out_max: Option<u32>) -> u32 {
    let device = device_out_max.filter(|&v| v > 0).unwrap_or(u32::MAX);
    configured.min(device).min(65_535)
}

/// Whether a frame from the car is within the Ethernet limits we accept.
pub fn frame_len_ok(len: usize) -> bool {
    (MIN_FRAME..=MAX_FRAME_IN).contains(&len)
}

/// The transmit encoder for a car with these parameters. A value the encoder
/// cannot follow is logged, because the car may then refuse our blocks.
fn tx_encoder(cap: u32, out_max_packet: u16, params: Option<NtbParameters>) -> NcmEncoder {
    let mut encoder = NcmEncoder::new(NtbFormat::Ntb16, cap);
    encoder.set_max_packet(out_max_packet);
    encoder.set_max_datagrams(params.map_or(ncm::MAX_DATAGRAMS, |p| p.datagram_limit()));
    let Some(p) = params else {
        return encoder;
    };
    let ndp = encoder.set_ndp_alignment(p.out_alignment);
    if ndp != p.out_alignment {
        tracing::warn!(
            "usb: the car's wNdpOutAlignment {} is not a power of two from 4 to 64; NDPs are aligned to {ndp}",
            p.out_alignment
        );
    }
    let wanted = p.datagram_alignment();
    let used = encoder.set_datagram_alignment(wanted.0, wanted.1);
    if used != wanted || p.out_payload_remainder >= p.out_divisor {
        tracing::warn!(
            "usb: the car's wNdpOutDivisor {} and wNdpOutPayloadRemainder {} are not usable; datagrams start at {} modulo {}",
            p.out_divisor,
            p.out_payload_remainder,
            used.1,
            used.0
        );
    } else {
        tracing::info!(
            "usb: datagrams to the car start at {} modulo {}, NDPs at multiples of {ndp}",
            used.1,
            used.0
        );
    }
    encoder
}

/// Claims the car's iAP2 pair and, in userspace NCM mode, its NCM interfaces.
/// Nothing runs yet, so a failure leaves nothing behind.
async fn claim_car(c: &CarCandidate, usb: &UsbConfig) -> Result<Claimed, UsbError> {
    let iap2 = c
        .shape
        .iap2
        .as_ref()
        .ok_or_else(|| UsbError::Car("candidate has no iAP2 pair".into()))?;
    let info = nusb_info(&c.sysfs).await?;
    let device = info
        .open()
        .await
        .map_err(|e| UsbError::Car(format!("open {}: {e}", c.sysfs.display())))?;
    // Keep the car's device out of autosuspend while we hold it (spec 01 section 4.3).
    let sysfs = c.sysfs.clone();
    if let Err(e) = blocking("power/control", move || crate::role::pin_awake(&sysfs))
        .await
        .and_then(|r| r)
    {
        tracing::warn!("usb: could not set power/control=on on the car: {e}");
    }

    let iface = device
        .detach_and_claim_interface(iap2.interface)
        .await
        .map_err(|e| UsbError::Car(format!("claim iAP2 interface {}: {e}", iap2.interface)))?;
    if iap2.alt != 0 {
        iface
            .set_alt_setting(iap2.alt)
            .await
            .map_err(|e| UsbError::Car(format!("iAP2 alt {}: {e}", iap2.alt)))?;
    }
    let iap2_in = iface
        .endpoint::<Bulk, In>(iap2.bulk_in)
        .map_err(|e| UsbError::Car(format!("iAP2 bulk IN {:#04x}: {e}", iap2.bulk_in)))?;
    let iap2_out = iface
        .endpoint::<Bulk, Out>(iap2.bulk_out)
        .map_err(|e| UsbError::Car(format!("iAP2 bulk OUT {:#04x}: {e}", iap2.bulk_out)))?;
    let interrupt =
        iap2.interrupt_in
            .and_then(|addr| match iface.endpoint::<Interrupt, In>(addr) {
                Ok(ep) => Some(ep),
                Err(e) => {
                    tracing::warn!("usb: iAP2 interrupt IN {addr:#04x} unusable: {e}");
                    None
                }
            });
    let mut ifaces = vec![iface];

    let ncm = match (&c.shape.ncm, usb.ncm) {
        (Some(n), NcmMode::Userspace) => {
            // Without the network there is no picture, but iAP2 still shows what
            // the car says.
            match claim_ncm(&device, c, n, usb).await {
                Ok((claimed, link)) => {
                    ifaces.extend(claimed);
                    Some(link)
                }
                Err(e) => {
                    tracing::error!("usb: NCM set-up failed, going on with iAP2 only: {e}");
                    None
                }
            }
        }
        // Kernel mode: the cdc_ncm driver owns the NCM interfaces.
        _ => None,
    };
    Ok(Claimed {
        iap2_in,
        iap2_out,
        interrupt,
        ncm,
        ifaces,
        device,
    })
}

/// Claims the NCM control and data interfaces and negotiates the NTB limits.
/// The control requests are best effort: a failed one is logged and the
/// configured caps are used.
async fn claim_ncm(
    device: &nusb::Device,
    c: &CarCandidate,
    n: &NcmFunction,
    usb: &UsbConfig,
) -> Result<(Vec<nusb::Interface>, NcmLink), UsbError> {
    let dirs = [n.control_interface, n.data_interface]
        .map(|number| interface_dir(&c.sysfs, c.config_value, number));
    let drivers = blocking("driver check", move || {
        dirs.map(|dir| bound_driver(&dir).map(|driver| (dir, driver)))
    })
    .await?;
    for (dir, driver) in drivers.into_iter().flatten() {
        tracing::warn!(
            "usb: NCM interface {} is bound to kernel driver {driver}; detaching it, so the {} ms alt-setting delay cannot prevent the role-switch race",
            dir.display(),
            usb.ncm_alt_setting_delay_ms
        );
    }
    let ctl = device
        .detach_and_claim_interface(n.control_interface)
        .await
        .map_err(|e| {
            UsbError::Car(format!(
                "claim NCM control interface {}: {e}",
                n.control_interface
            ))
        })?;
    let data = device
        .detach_and_claim_interface(n.data_interface)
        .await
        .map_err(|e| {
            UsbError::Car(format!(
                "claim NCM data interface {}: {e}",
                n.data_interface
            ))
        })?;

    let params = match get_ntb_parameters(&ctl, n.control_interface).await {
        Ok(p) => {
            tracing::info!("usb: NCM parameters {p:?}");
            Some(p)
        }
        Err(e) => {
            tracing::warn!("usb: GET_NTB_PARAMETERS failed ({e}); using the configured caps");
            None
        }
    };
    // SET_NTB_INPUT_SIZE is optional in NCM 1.0. Whether the car took it
    // decides how large the IN buffer must be (see `rx_buffer_size`).
    let rx_target = ncm::rx_target(usb.ncm_rx_ntb_max, params);
    let input_size_error = ncm_request_out(
        &ctl,
        n.control_interface,
        REQ_SET_NTB_INPUT_SIZE,
        0,
        &rx_target.to_le_bytes(),
    )
    .await
    .err();

    tokio::time::sleep(Duration::from_millis(usb.ncm_alt_setting_delay_ms)).await;
    data.set_alt_setting(n.data_alt)
        .await
        .map_err(|e| UsbError::Car(format!("NCM data alt {}: {e}", n.data_alt)))?;
    if let Err(e) = ncm_request_out(
        &ctl,
        n.control_interface,
        REQ_SET_ETHERNET_PACKET_FILTER,
        PACKET_FILTER,
        &[],
    )
    .await
    {
        tracing::warn!("usb: SET_ETHERNET_PACKET_FILTER failed ({e}); the car may pass no traffic");
    }

    let ep_in = data
        .endpoint::<Bulk, In>(n.bulk_in)
        .map_err(|e| UsbError::Car(format!("NCM bulk IN: {e}")))?;
    let ep_out = data
        .endpoint::<Bulk, Out>(n.bulk_out)
        .map_err(|e| UsbError::Car(format!("NCM bulk OUT: {e}")))?;
    let rx_buf = rx_buffer_size(
        usb.ncm_rx_ntb_max,
        params,
        input_size_error.is_none(),
        ep_in.max_packet_size(),
    );
    if let Some(e) = &input_size_error {
        let declared = params.map(|p| p.in_max_size).filter(|&v| v > 0);
        tracing::warn!(
            "usb: SET_NTB_INPUT_SIZE {rx_target} failed ({e}); the car keeps its own NTB size (dwNtbInMaxSize {}), so the NCM IN buffer is {rx_buf} bytes instead of {} (usb.ncm_rx_ntb_max = {})",
            declared.map_or("unknown".to_owned(), |v| v.to_string()),
            round_up(rx_target as usize, ep_in.max_packet_size()),
            usb.ncm_rx_ntb_max
        );
        if let Some(v) = declared.filter(|&v| v > ncm::RX_BUFFER_FALLBACK_MAX) {
            tracing::error!(
                "usb: the car's dwNtbInMaxSize {v} is above the {} byte IN buffer limit and it refused a smaller size: its larger blocks will overflow the transfer and be lost; try usb.ncm = \"kernel\"",
                ncm::RX_BUFFER_FALLBACK_MAX
            );
        }
    }
    let tx_cap = tx_cap(usb.ncm_tx_ntb_max, params.map(|p| p.out_max_size));
    let link = NcmLink {
        rx: ep_in,
        tx: ep_out,
        rx_buf,
        tx_cap,
        encoder: tx_encoder(tx_cap, n.bulk_out_max_packet, params),
    };
    Ok((vec![ctl, data], link))
}

/// `GET_NTB_PARAMETERS` on the control interface.
async fn get_ntb_parameters(ctl: &nusb::Interface, interface: u8) -> Result<NtbParameters, String> {
    let reply = ctl
        .control_in(
            ControlIn {
                control_type: ControlType::Class,
                recipient: Recipient::Interface,
                request: REQ_GET_NTB_PARAMETERS,
                value: 0,
                index: u16::from(interface),
                length: 28,
            },
            NCM_CONTROL_TIMEOUT,
        )
        .await
        .map_err(|e| e.to_string())?;
    NtbParameters::parse(&reply).ok_or_else(|| format!("reply of {} bytes", reply.len()))
}

/// An NCM class request with host-to-device data (or none) on the control interface.
async fn ncm_request_out(
    ctl: &nusb::Interface,
    interface: u8,
    request: u8,
    value: u16,
    data: &[u8],
) -> Result<(), String> {
    ctl.control_out(
        ControlOut {
            control_type: ControlType::Class,
            recipient: Recipient::Interface,
            request,
            value,
            index: u16::from(interface),
            data,
        },
        NCM_CONTROL_TIMEOUT,
    )
    .await
    .map_err(|e| e.to_string())
}

/// The kernel driver bound to an interface directory.
fn bound_driver(interface_dir: &Path) -> Option<String> {
    std::fs::read_link(interface_dir.join("driver"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
}

/// The first network device name in a sorted directory listing.
pub fn netdev_name(entries: &[String]) -> Option<String> {
    entries.first().cloned()
}

/// Parses `aa:bb:cc:dd:ee:ff`.
pub fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut parts = text.trim().split(':');
    for slot in &mut out {
        *slot = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(out)
}

/// The kernel netdev on one of these interface directories, once its index and
/// address can be read.
fn find_netdev(dirs: &[PathBuf]) -> Option<NetLink> {
    dirs.iter().find_map(|dir| {
        let ifname = netdev_name(&list_names(&dir.join("net")))?;
        let base = Path::new("/sys/class/net").join(&ifname);
        Some(NetLink {
            ifindex: read_optional(&base.join("ifindex"))?.parse().ok()?,
            mac: parse_mac(&read_optional(&base.join("address"))?)?,
            ifname,
        })
    })
}

/// Waits for the kernel `cdc_ncm` netdev on the car's NCM interfaces (kernel
/// mode). Returns `None` on timeout.
async fn wait_for_netdev(c: &CarCandidate, n: &NcmFunction, settle: Duration) -> Option<NetLink> {
    let dirs = [n.control_interface, n.data_interface]
        .map(|number| interface_dir(&c.sysfs, c.config_value, number));
    let deadline = Instant::now() + settle;
    loop {
        let look = dirs.clone();
        match blocking("netdev lookup", move || find_netdev(&look)).await {
            Ok(Some(link)) => return Some(link),
            Ok(None) => {}
            Err(e) => tracing::warn!("usb: {e}"),
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(NETDEV_POLL).await;
    }
}

fn empty_netlink(mac: [u8; 6]) -> NetLink {
    NetLink {
        ifname: String::new(),
        ifindex: 0,
        mac,
    }
}

/// Why no attachment came about in time.
enum AcquireError {
    /// No device to claim at the deadline.
    NotFound(UsbError),
    /// A device was there but could not be claimed.
    Claim(UsbError),
}

/// The USB side of one host phase: finds and claims the car, and runs the
/// pumps of the current attachment.
struct HostCar {
    usb: UsbConfig,
    controller: String,
    tap_name: String,
    mac: [u8; 6],
    scanner: Scanner,
    /// Open from the first attachment with an NCM function to the end of the
    /// host phase, so the interface index stays the same.
    tap: Option<Arc<Tap>>,
    reports: mpsc::UnboundedSender<PumpReport>,
    /// Sysfs directory of the attached device.
    sysfs: PathBuf,
    session: Option<Session>,
}

impl HostCar {
    /// Opens the TAP when this car needs it, then claims the car.
    async fn claim(&mut self, candidate: &CarCandidate) -> Result<Claimed, UsbError> {
        let needs_tap = self.usb.ncm == NcmMode::Userspace && candidate.shape.ncm.is_some();
        if needs_tap && self.tap.is_none() {
            let (name, mac) = (self.tap_name.clone(), self.mac);
            let tap = blocking("TAP", move || Tap::open(&name, mac)).await??;
            self.tap = Some(Arc::new(tap));
        }
        claim_car(candidate, &self.usb).await
    }

    /// Claims the car within `window`: `first`, or whatever a scan finds. A
    /// failed claim (a stale sysfs node, or a car that is still enumerating) is
    /// retried with a new scan after `car_enum_poll_ms`.
    async fn acquire(
        &mut self,
        mut first: Option<CarCandidate>,
        window: Duration,
    ) -> Result<(CarCandidate, Claimed), AcquireError> {
        let poll = Duration::from_millis(self.usb.car_enum_poll_ms.max(5));
        let deadline = Instant::now() + window;
        let mut claim_error = None;
        loop {
            let candidate = match first.take() {
                Some(c) => c,
                None => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    wait_for_car(&self.usb, &self.controller, left, &mut self.scanner)
                        .await
                        .map_err(|e| AcquireError::NotFound(claim_error.take().unwrap_or(e)))?
                }
            };
            match self.claim(&candidate).await {
                Ok(claimed) => return Ok((candidate, claimed)),
                Err(e) if Instant::now() < deadline => {
                    tracing::debug!(
                        "usb: claim of {} not possible yet ({e}); retrying",
                        candidate.sysfs.display()
                    );
                    claim_error = Some(e);
                    tokio::time::sleep(poll).await;
                }
                Err(e) => return Err(AcquireError::Claim(e)),
            }
        }
    }

    /// Starts the pumps of a claimed car on a fresh byte pipe and returns the
    /// consumer's end of it.
    fn start(&mut self, candidate: &CarCandidate, claimed: Claimed, generation: u32) -> BytePipe {
        let (host, consumer) = BytePipe::pair(BYTE_PIPE_DEPTH);
        let retries = self.usb.transfer_retries;
        let report = Reporter {
            tx: self.reports.clone(),
            generation,
        };
        let mut tasks = Vec::new();

        let (done, from_car, ep) = (report.clone(), host.tx, claimed.iap2_in);
        tasks.push(tokio::spawn(async move {
            done.done("iap2-in", pump_in(ep, &from_car, IN_BUF, retries).await);
        }));
        let (done, mut to_car) = (report.clone(), host.rx);
        let out = OutPipe::new(claimed.iap2_out, "iAP2 bulk OUT", retries, 0);
        tasks.push(tokio::spawn(async move {
            done.done("iap2-out", pump_out(out, &mut to_car).await);
        }));
        if let Some(ep) = claimed.interrupt {
            // Its end does not end the attachment.
            tasks.push(tokio::spawn(async move {
                if let Err(e) = interrupt_pump(ep, retries).await {
                    tracing::warn!("usb: iAP2 interrupt pump stopped: {e}");
                }
            }));
        }
        if let (Some(link), Some(tap)) = (claimed.ncm, &self.tap) {
            let (done, rx_tap) = (report.clone(), Arc::clone(tap));
            tasks.push(tokio::spawn(async move {
                done.done(
                    "ncm-rx",
                    ncm_rx(link.rx, rx_tap, link.rx_buf, retries).await,
                );
            }));
            let tx_tap = Arc::clone(tap);
            let out = OutPipe::new(link.tx, "NCM bulk OUT", retries, link.tx_cap as usize);
            tasks.push(tokio::spawn(async move {
                report.done("ncm-tx", ncm_tx(out, tx_tap, link.encoder).await);
            }));
        }
        self.sysfs = candidate.sysfs.clone();
        self.session = Some(Session {
            tasks,
            _ifaces: claimed.ifaces,
            _device: claimed.device,
        });
        consumer
    }

    /// The IP link of the current attachment: the TAP, or in kernel mode the
    /// netdev `cdc_ncm` made for this enumeration of the car.
    async fn net(&self, candidate: &CarCandidate) -> NetLink {
        match (&self.tap, self.usb.ncm, &candidate.shape.ncm) {
            (Some(tap), NcmMode::Userspace, Some(_)) => NetLink {
                ifname: tap.name.clone(),
                ifindex: tap.ifindex,
                mac: self.mac,
            },
            (_, NcmMode::Kernel, Some(n)) => {
                let settle = Duration::from_millis(self.usb.ncm_settle_timeout_ms);
                match wait_for_netdev(candidate, n, settle).await {
                    Some(link) => {
                        tracing::info!(
                            "usb: kernel NCM netdev {} (ifindex {}, car MAC {:02x?})",
                            link.ifname,
                            link.ifindex,
                            link.mac
                        );
                        link
                    }
                    None => {
                        tracing::warn!(
                            "usb: no kernel NCM netdev within {} ms; the IP link is not up (start iAP2 anyway)",
                            self.usb.ncm_settle_timeout_ms
                        );
                        empty_netlink(self.mac)
                    }
                }
            }
            _ => {
                tracing::warn!(
                    "usb: car exposes no CDC-NCM function; the IP link will not come up and CarPlay cannot run"
                );
                empty_netlink(self.mac)
            }
        }
    }
}

impl Attacher for HostCar {
    fn present(&self) -> bool {
        self.sysfs.exists()
    }

    async fn detach(&mut self) {
        if let Some(session) = self.session.take() {
            session.close().await;
        }
    }

    async fn reattach(&mut self, generation: u32) -> Result<(BytePipe, NetLink), HostEnd> {
        let window = Duration::from_millis(self.usb.reattach_wait_ms);
        // Every device seen from now on is logged again.
        self.scanner = Scanner::new();
        match self.acquire(None, window).await {
            Ok((candidate, claimed)) => {
                tracing::info!("usb: car is back: {}", describe(&candidate));
                let pipe = self.start(&candidate, claimed, generation);
                let net = self.net(&candidate).await;
                Ok((pipe, net))
            }
            Err(AcquireError::NotFound(e)) => {
                tracing::warn!("usb: car not back within {window:?}: {e}");
                Err(HostEnd::Disconnected)
            }
            Err(AcquireError::Claim(e)) => {
                tracing::warn!("usb: re-claim failed for {window:?}: {e}");
                Err(HostEnd::TransferError)
            }
        }
    }
}

/// Claims the car and starts the pumps. The returned session ends (through
/// `ended`) when the car's device is gone for good, the re-claims are used up,
/// the consumer drops the pipe or the session, or `shutdown` fires.
pub async fn open(
    usb: &UsbConfig,
    candidate: CarCandidate,
    controller: &str,
    tap_name: &str,
    mac: [u8; 6],
    shutdown: Shutdown,
) -> Result<HostSession, UsbError> {
    log_first_contact(&candidate);
    let (reports, report_rx) = mpsc::unbounded_channel();
    let mut car = HostCar {
        usb: usb.clone(),
        controller: controller.to_owned(),
        tap_name: tap_name.to_owned(),
        mac,
        scanner: Scanner::new(),
        tap: None,
        reports,
        sysfs: candidate.sysfs.clone(),
        session: None,
    };
    let (candidate, claimed) = car
        .acquire(Some(candidate), FIRST_CLAIM_WAIT)
        .await
        .map_err(|e| match e {
            AcquireError::NotFound(e) | AcquireError::Claim(e) => e,
        })?;
    let iap2 = car.start(&candidate, claimed, Generation::first().current());
    let net = car.net(&candidate).await;

    let (ended_tx, ended) = watch::channel(None);
    let (signal, reattached) = ReattachSignal::new(usb.reattach_max);
    tokio::spawn(supervise(car, report_rx, signal, ended_tx, shutdown));

    Ok(HostSession {
        iap2,
        net,
        car: CarUsbInfo {
            vid: candidate.vid,
            pid: candidate.pid,
            interfaces: candidate.interfaces,
            speed: candidate.speed,
            shape: candidate.shape,
            sysfs_path: candidate.sysfs.display().to_string(),
        },
        ended,
        reattached,
    })
}

fn log_first_contact(c: &CarCandidate) {
    tracing::info!(
        "usb: car {:04x}:{:04x} at {} speed {:?}",
        c.vid,
        c.pid,
        c.sysfs.display(),
        c.speed
    );
    for i in &c.interfaces {
        tracing::info!("usb: car {}", car::describe_interface(i));
    }
}

/// Finds the nusb handle of the sysfs device by its directory name.
async fn nusb_info(sysfs: &Path) -> Result<nusb::DeviceInfo, UsbError> {
    let want = device_name(sysfs).ok_or_else(|| UsbError::Car("sysfs path has no name".into()))?;
    let devices = nusb::list_devices()
        .await
        .map_err(|e| UsbError::Car(format!("enumerate USB devices: {e}")))?;
    devices
        .into_iter()
        .find(|d| device_name(d.sysfs_path()).as_deref() == Some(want.as_str()))
        .ok_or_else(|| UsbError::Car(format!("{want} vanished before it could be opened")))
}

/// Counts a failed transfer. Returns the error, and the pump ends, once
/// `retries` transfers failed in a row or at once when the device is gone;
/// otherwise the caller clears the halt on the endpoint and retries.
fn count_failure(
    name: &str,
    failures: &mut u32,
    retries: u32,
    error: TransferError,
) -> Result<(), UsbError> {
    *failures += 1;
    tracing::warn!("usb: {name} transfer error ({failures} in a row): {error}");
    if error == TransferError::Disconnected || *failures >= retries {
        return Err(UsbError::Kernel(format!("{name}: {error}")));
    }
    Ok(())
}

/// Reads the car's iAP2 bytes and sends them to the consumer. Returns `Ok`
/// when the consumer is gone.
async fn pump_in(
    mut ep: nusb::Endpoint<Bulk, In>,
    tx: &mpsc::Sender<Bytes>,
    size: usize,
    retries: u32,
) -> Result<(), UsbError> {
    let mut buf = Buffer::new(size);
    let mut failures = 0u32;
    loop {
        ep.submit(buf);
        let done = ep.next_complete().await;
        let status = done.status;
        let mut data = done.buffer;
        if let Err(e) = status {
            count_failure("iAP2 bulk IN", &mut failures, retries, e)?;
            if let Err(ce) = ep.clear_halt().await {
                tracing::warn!("usb: iAP2 bulk IN clear-halt failed: {ce}");
            }
            tokio::time::sleep(RETRY_PAUSE).await;
            data.clear();
            data.set_requested_len(size);
            buf = data;
            continue;
        }
        failures = 0;
        if data.is_empty() {
            data.set_requested_len(size);
            buf = data;
            continue;
        }
        let payload = if data.len() <= COPY_LIMIT {
            let bytes = Bytes::copy_from_slice(&data);
            data.clear();
            data.set_requested_len(size);
            buf = data;
            bytes
        } else {
            buf = Buffer::new(size);
            Bytes::from(data.into_vec())
        };
        if tx.send(payload).await.is_err() {
            return Ok(());
        }
    }
}

/// Sends the consumer's iAP2 bytes to the car. Returns `Ok` when the consumer
/// is gone.
async fn pump_out(mut out: OutPipe, rx: &mut mpsc::Receiver<Bytes>) -> Result<(), UsbError> {
    while let Some(data) = rx.recv().await {
        if !data.is_empty() {
            out.send(&data).await?;
        }
    }
    Ok(())
}

/// A bulk OUT endpoint with the one transfer buffer it keeps reusing.
struct OutPipe {
    ep: nusb::Endpoint<Bulk, Out>,
    name: &'static str,
    retries: u32,
    /// Smallest buffer to allocate.
    capacity: usize,
    spare: Option<Buffer>,
}

impl OutPipe {
    fn new(
        ep: nusb::Endpoint<Bulk, Out>,
        name: &'static str,
        retries: u32,
        capacity: usize,
    ) -> Self {
        Self {
            ep,
            name,
            retries,
            capacity,
            spare: None,
        }
    }

    /// One transfer, repeated after a clear-halt when it fails. The buffer that
    /// comes back still holds the data, so a retry copies nothing.
    async fn send(&mut self, data: &[u8]) -> Result<(), UsbError> {
        let mut buf = match self.spare.take() {
            Some(b) if b.capacity() >= data.len() => b,
            _ => Buffer::new(data.len().max(self.capacity)),
        };
        buf.clear();
        buf.extend_from_slice(data);
        let mut failures = 0u32;
        loop {
            self.ep.submit(buf);
            let done = self.ep.next_complete().await;
            buf = done.buffer;
            match done.status {
                Ok(()) => {
                    self.spare = Some(buf);
                    return Ok(());
                }
                Err(e) => {
                    count_failure(self.name, &mut failures, self.retries, e)?;
                    if let Err(ce) = self.ep.clear_halt().await {
                        tracing::warn!("usb: {} clear-halt failed: {ce}", self.name);
                    }
                    tokio::time::sleep(RETRY_PAUSE).await;
                }
            }
        }
    }
}

/// Keeps one interrupt IN transfer submitted and discards what arrives.
async fn interrupt_pump(
    mut ep: nusb::Endpoint<Interrupt, In>,
    retries: u32,
) -> Result<(), UsbError> {
    // nusb refuses an IN length that is not a whole number of packets.
    let size = ep.max_packet_size().max(1);
    let mut failures = 0u32;
    loop {
        ep.submit(Buffer::new(size));
        let done = ep.next_complete().await;
        match done.status {
            Ok(()) => failures = 0,
            Err(e) => {
                count_failure("iAP2 interrupt IN", &mut failures, retries, e)?;
                if let Err(ce) = ep.clear_halt().await {
                    tracing::warn!("usb: iAP2 interrupt clear-halt failed: {ce}");
                }
                tokio::time::sleep(RETRY_PAUSE).await;
            }
        }
    }
}

/// Rate-limits the lines about frames and blocks dropped from the car.
#[derive(Debug, Default)]
struct DropLog {
    frames: u64,
    blocks: u64,
    last_warn: Option<Instant>,
}

impl DropLog {
    fn frame(&mut self) {
        self.frames += 1;
    }

    fn block(&mut self) {
        self.blocks += 1;
    }

    /// The line to log at `now`, when one is due (at most one per second).
    fn due(&mut self, now: Instant) -> Option<String> {
        if self.frames == 0 && self.blocks == 0 {
            return None;
        }
        if self
            .last_warn
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(1))
        {
            return None;
        }
        self.last_warn = Some(now);
        let line = format!(
            "usb: dropped {} frames and {} NTBs from the car since the last report",
            self.frames, self.blocks
        );
        self.frames = 0;
        self.blocks = 0;
        Some(line)
    }
}

/// NCM data in: each transfer is one NTB; its datagrams go to the TAP. A bad
/// block or frame is counted and dropped; only a dead TAP ends the pump.
async fn ncm_rx(
    mut ep: nusb::Endpoint<Bulk, In>,
    tap: Arc<Tap>,
    size: usize,
    retries: u32,
) -> Result<(), UsbError> {
    let mut decoder = NcmDecoder::new();
    let mut drops = DropLog::default();
    let mut failures = 0u32;
    let (mut any_block, mut any_frame) = (false, false);
    // One buffer for the life of the pump: it is resubmitted after each block.
    let mut buf = Buffer::new(size);
    loop {
        ep.submit(buf);
        let done = ep.next_complete().await;
        let status = done.status;
        let mut block = done.buffer;
        if let Err(e) = status {
            count_failure("NCM bulk IN", &mut failures, retries, e)?;
            if let Err(ce) = ep.clear_halt().await {
                tracing::warn!("usb: NCM bulk IN clear-halt failed: {ce}");
            }
            tokio::time::sleep(RETRY_PAUSE).await;
            block.clear();
            block.set_requested_len(size);
            buf = block;
            continue;
        }
        failures = 0;
        if block.is_empty() {
            // A zero-length transfer carries no NTB: nothing to decode or count.
            block.set_requested_len(size);
            buf = block;
            continue;
        }
        if !any_block {
            any_block = true;
            tracing::info!("usb: first NCM block from the car ({} bytes)", block.len());
        }
        let mut fatal: Option<std::io::Error> = None;
        let decoded = decoder.decode(&block[..], &mut |frame: &[u8]| {
            if fatal.is_some() {
                return;
            }
            if !frame_len_ok(frame.len()) {
                drops.frame();
                return;
            }
            match tap.write_frame(frame) {
                Ok(true) => {
                    if !any_frame {
                        any_frame = true;
                        tracing::info!(
                            "usb: first network frame from the car ({} bytes)",
                            frame.len()
                        );
                    }
                }
                Ok(false) => drops.frame(),
                Err(e) if matches!(e.raw_os_error(), Some(libc::EBADF | libc::ENODEV)) => {
                    fatal = Some(e);
                }
                Err(_) => drops.frame(),
            }
        });
        if let Some(e) = fatal {
            return Err(io_err("write TAP", e));
        }
        if decoded.is_err() {
            drops.block();
        }
        if let Some(line) = drops.due(Instant::now()) {
            tracing::warn!("{line}");
        }
        block.clear();
        block.set_requested_len(size);
        buf = block;
    }
}

/// TAP frames out. Every frame that is already waiting goes into the same NTB,
/// so a burst costs one transfer and a single frame never waits for company.
async fn ncm_tx(mut out: OutPipe, tap: Arc<Tap>, mut encoder: NcmEncoder) -> Result<(), UsbError> {
    let mut buf = vec![0u8; tap::MAX_FRAME];
    // A frame in `buf` that did not fit the previous block.
    let mut carried: Option<usize> = None;
    let mut any_sent = false;
    loop {
        let n = match carried.take() {
            Some(n) => n,
            None => tap.read_frame(&mut buf).await?,
        };
        carried = ncm::fill_block(&mut encoder, &mut buf, n, |b| tap.try_read_frame(b))
            .map_err(|e| io_err("read TAP", e))?;
        // Empty when the frame was too large for any block.
        if let Some(ntb) = encoder.finish() {
            out.send(&ntb).await?;
            if !any_sent {
                any_sent = true;
                tracing::info!("usb: first network frame sent to the car");
            }
        }
    }
}

/// One-line description of a candidate, for the probe's log.
pub fn describe(c: &CarCandidate) -> String {
    let mut s = format!("{:04x}:{:04x} at {}", c.vid, c.pid, c.sysfs.display());
    if let Some(Iap2Pair {
        interface,
        alt,
        bulk_in,
        bulk_out,
        ..
    }) = &c.shape.iap2
    {
        s.push_str(&format!(
            " iap2 if{interface}/alt{alt} in {bulk_in:#04x} out {bulk_out:#04x}"
        ));
    }
    if let Some(n) = &c.shape.ncm {
        s.push_str(&format!(
            " ncm ctl{} data{}/alt{}",
            n.control_interface, n.data_interface, n.data_alt
        ));
    } else {
        s.push_str(" ncm none");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names_come_from_the_last_component() {
        assert_eq!(
            device_name(Path::new("/sys/bus/usb/devices/1-1.2")).as_deref(),
            Some("1-1.2")
        );
    }

    #[test]
    fn describe_lists_missing_ncm() {
        let c = CarCandidate {
            sysfs: PathBuf::from("/sys/bus/usb/devices/1-1"),
            vid: 0x1234,
            pid: 0xABCD,
            config_value: 1,
            interfaces: Vec::new(),
            shape: CarShape {
                iap2: None,
                ncm: None,
            },
            speed: None,
        };
        assert!(describe(&c).ends_with("ncm none"));
    }

    #[test]
    fn mac_parsing_accepts_only_six_octets() {
        assert_eq!(
            parse_mac("02:43:4c:00:00:02\n"),
            Some([0x02, 0x43, 0x4C, 0x00, 0x00, 0x02])
        );
        assert_eq!(parse_mac("02:43:4c:00:00"), None);
        assert_eq!(parse_mac("02:43:4c:00:00:02:03"), None);
        assert_eq!(parse_mac("zz:43:4c:00:00:02"), None);
    }

    #[test]
    fn netdev_is_the_first_sorted_entry() {
        let names = vec!["usb0".to_owned(), "usb1".to_owned()];
        assert_eq!(netdev_name(&names).as_deref(), Some("usb0"));
        assert_eq!(netdev_name(&[]), None);
    }

    #[test]
    fn frame_limits_follow_ethernet() {
        assert!(!frame_len_ok(13));
        assert!(frame_len_ok(14));
        assert!(frame_len_ok(1518));
        assert!(!frame_len_ok(1519));
    }

    #[test]
    fn tx_cap_takes_the_smallest_limit() {
        assert_eq!(tx_cap(15_224, None), 15_224);
        assert_eq!(tx_cap(15_224, Some(0)), 15_224);
        assert_eq!(tx_cap(15_224, Some(8_192)), 8_192);
        assert_eq!(tx_cap(100_000, None), 65_535);
    }

    #[test]
    fn a_missing_device_ends_a_pump_without_retries() {
        let mut failures = 0;
        assert!(count_failure("x", &mut failures, 3, TransferError::Stall).is_ok());
        assert!(count_failure("x", &mut failures, 3, TransferError::Fault).is_ok());
        assert!(count_failure("x", &mut failures, 3, TransferError::Stall).is_err());
        let mut failures = 0;
        assert!(count_failure("x", &mut failures, 3, TransferError::Disconnected).is_err());
    }

    #[test]
    fn rx_buffer_follows_the_set_ntb_input_size_result() {
        let params = NtbParameters::parse(&{
            let mut r = [0u8; 28];
            r[4..8].copy_from_slice(&16_384u32.to_le_bytes());
            r
        });
        assert_eq!(rx_buffer_size(12_288, params, true, 512), 12_288);
        assert_eq!(rx_buffer_size(12_288, params, false, 512), 16_384);
        assert_eq!(rx_buffer_size(12_288, None, false, 512), 65_536);
        assert_eq!(round_up(12_300, 512), 12_800);
    }

    #[test]
    fn drop_log_reports_at_most_once_per_second() {
        let t0 = Instant::now();
        let mut log = DropLog::default();
        assert_eq!(log.due(t0), None);
        log.frame();
        log.frame();
        log.block();
        assert!(log.due(t0).unwrap().contains("2 frames and 1 NTBs"));
        log.frame();
        assert_eq!(log.due(t0 + Duration::from_millis(400)), None);
        assert!(
            log.due(t0 + Duration::from_millis(1_200))
                .unwrap()
                .contains("1 frames and 0 NTBs")
        );
    }

    /// Claims a real USB device with the car's interfaces and moves iAP2 bytes
    /// and Ethernet frames, as after the role switch. Needs root and a device
    /// under `CARLINK_TEST_CONTROLLER` that echoes on its bulk pair, such as a
    /// gadget on `usbip-vudc`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs root and a USB device that acts as the car"]
    async fn a_real_device_is_claimed_and_carries_data() {
        let _ = tracing_subscriber::fmt().try_init();
        let controller = std::env::var("CARLINK_TEST_CONTROLLER").unwrap();
        let usb = UsbConfig::default();
        let wait = Duration::from_secs(5);
        let candidate = wait_for_car(&usb, &controller, wait, &mut Scanner::new())
            .await
            .unwrap();
        assert!(candidate.shape.ncm.is_some());
        let (stop, shutdown) = carlink_core::ShutdownHandle::new();
        let mac = [2, 0, 0, 0, 0, 9];
        let begun = Instant::now();
        let mut session = open(&usb, candidate, &controller, "carlinktest", mac, shutdown)
            .await
            .unwrap();
        println!("claimed in {:?}", begun.elapsed());
        // Not a multiple of 512: a test device that reads with a large buffer
        // sees the end of a transfer only at a short packet.
        for size in [6usize, 700, 3000] {
            let sent = Bytes::from(vec![size as u8; size]);
            session.iap2.tx.send(sent.clone()).await.unwrap();
            let mut got = Vec::new();
            while got.len() < size {
                let part = tokio::time::timeout(wait, session.iap2.rx.recv()).await;
                got.extend_from_slice(&part.expect("no answer").expect("pipe closed"));
            }
            assert_eq!(got, sent);
        }
        // The other side of the link has fe80::1.
        let to = format!("fe80::1%{}", session.net.ifname);
        let ping = tokio::task::spawn_blocking(move || {
            std::process::Command::new("ping")
                .args(["-6", "-c", "5", "-i", "0.2", "-w", "8", &to])
                .output()
        });
        let ping = ping.await.unwrap().unwrap();
        println!("{}", String::from_utf8_lossy(&ping.stdout));
        assert!(ping.status.success());
        stop.trigger();
        session.ended.wait_for(Option::is_some).await.unwrap();
    }
}
