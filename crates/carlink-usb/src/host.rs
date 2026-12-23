//! Host phase: find the car's device under the switched controller, claim its
//! iAP2 bulk pair and (in userspace NCM mode) its CDC-NCM interfaces, and pump
//! bytes and frames (spec 01 section 5).
//!
//! Discovery reads only sysfs (`idVendor`, `idProduct`, the binary
//! `descriptors`). No string descriptor is ever requested from the car: the
//! 255-byte string fetch wedges some cars (spec 01 section 4.4). The car is
//! recognised by interface class codes, never by its VID:PID.
//!
//! Pumps report their end to a supervisor. A stall is retried after
//! `clear_halt`. When a pump ends or the car's device vanishes, the supervisor
//! waits up to [`REACQUIRE_WAIT`] for the car to re-present and re-claims it
//! (the role is not touched), at most [`REACQUIRE_MAX`] times per session.
//! Each attachment has a generation, so a late report from a pump of a
//! replaced attachment is ignored (see [`crate::reclaim`]).

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use carlink_core::config::{NcmMode, UsbConfig};
use carlink_core::transport::{BytePipe, NetLink};
use nusb::transfer::{
    Buffer, Bulk, ControlIn, ControlOut, ControlType, In, Interrupt, Out, Recipient,
};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;

use crate::car::{self, CarShape, Iap2Pair, Interface, NcmFunction};
pub use crate::ncm::rx_buffer_size;
use crate::ncm::{self, NcmDecoder, NcmEncoder, NtbFormat, NtbParameters, round_up};
use crate::reclaim::{Generation, PumpReport};
use crate::sysfs::{io_err, list_names, read_optional};
use crate::tap::{self, Tap};
use crate::{CarUsbInfo, HostEnd, HostSession, UsbError};

/// iAP2 IN transfer size.
const IN_BUF: usize = 16_384;
/// Poll interval of the supervisor's presence check.
const PRESENCE_POLL: Duration = Duration::from_millis(500);
/// How long a lost car may take to re-present before the session ends.
pub const REACQUIRE_WAIT: Duration = Duration::from_millis(1_500);
/// Re-claims allowed per session (after a lost device or a failed pump).
pub const REACQUIRE_MAX: u32 = 3;
/// Consecutive failed transfers on one endpoint before its pump gives up.
const STALL_RETRIES: u32 = 3;
/// Timeout of each NCM class request on the control interface.
const NCM_CONTROL_TIMEOUT: Duration = Duration::from_secs(1);
/// Payloads up to this size are copied out of the transfer buffer, which is
/// then reused; larger ones are handed over and a new buffer is allocated.
const COPY_LIMIT: usize = 1024;
/// Shortest Ethernet frame the TAP takes from the car (header only).
const MIN_FRAME: usize = 14;
/// Longest frame from the car: 1514 bytes plus a VLAN tag and FCS.
const MAX_FRAME_IN: usize = 1518;
/// Interrupt IN transfer size; the data is discarded.
const INTERRUPT_BUF: usize = 64;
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
    /// Parsed configuration.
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
/// the car. Returns the first device that carries the iAP2 pair.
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
        let interfaces = car::parse_interfaces(&blob);
        let shape = car::shape_of(&interfaces);
        let speed = read_optional(&real.join("speed"));
        if scanner.seen.insert(dir.clone()) {
            let line = format!(
                "{vid:04x}:{pid:04x} at {} speed {speed:?} iap2 {} ncm {} descriptors[{}] {}",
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
        if found.is_none() && shape.iap2.is_some() {
            found = Some(CarCandidate {
                sysfs: dir,
                vid,
                pid,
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
pub async fn wait_for_car(
    usb: &UsbConfig,
    controller: &str,
    timeout: Duration,
    scanner: &mut Scanner,
) -> Result<CarCandidate, UsbError> {
    let poll = Duration::from_millis(usb.car_enum_poll_ms.max(5));
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(c) = scan_once(controller, scanner) {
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

/// What the attachment of the car needs, from one sysfs view of it.
#[derive(Debug, Clone)]
struct Attachment {
    sysfs: PathBuf,
    iap2: Iap2Pair,
    ncm: Option<NcmFunction>,
    mode: NcmMode,
}

impl Attachment {
    fn new(sysfs: &Path, shape: &CarShape, mode: NcmMode) -> Result<Self, UsbError> {
        let iap2 = shape
            .iap2
            .clone()
            .ok_or_else(|| UsbError::Car("candidate has no iAP2 pair".into()))?;
        Ok(Self {
            sysfs: sysfs.to_path_buf(),
            iap2,
            ncm: shape.ncm.clone(),
            mode,
        })
    }
}

/// The byte-pipe ends the pumps move data through. Shared by every attachment
/// of one session, so a re-claim keeps the same pipe.
#[derive(Clone)]
struct PumpIo {
    /// Car to consumer.
    from_car: mpsc::Sender<Bytes>,
    /// Consumer to car. Locked by the one live `pump_out`.
    to_car: Arc<Mutex<mpsc::Receiver<Bytes>>>,
    /// Where a pump reports its end.
    report: mpsc::UnboundedSender<PumpReport>,
}

/// The task handles of one attachment. Dropping them aborts every pump.
struct Pumps {
    /// Generation of the attachment these pumps belong to.
    generation: u32,
    /// Where the watched pumps report their end.
    report: mpsc::UnboundedSender<PumpReport>,
    tasks: Vec<JoinHandle<()>>,
}

impl Pumps {
    fn new(generation: u32, report: mpsc::UnboundedSender<PumpReport>) -> Self {
        Self {
            generation,
            report,
            tasks: Vec::new(),
        }
    }

    /// Runs `fut` as a task that reports its end, with this attachment's
    /// generation, to the supervisor.
    fn watch<F>(&mut self, name: &'static str, fut: F)
    where
        F: Future<Output = Result<(), UsbError>> + Send + 'static,
    {
        let report = self.report.clone();
        let generation = self.generation;
        self.tasks.push(tokio::spawn(async move {
            let why = match fut.await {
                Ok(()) => "finished".to_owned(),
                Err(e) => e.to_string(),
            };
            let _ = report.send((generation, name, why));
        }));
    }

    /// Runs `fut` as a task whose end is not reported (it does not end the
    /// attachment). The task is still aborted with the others on drop, so it
    /// cannot keep an endpoint and its interface claim alive.
    fn spawn_unreported<F>(&mut self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.tasks.push(tokio::spawn(fut));
    }
}

impl Drop for Pumps {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// One live attachment: its pumps and the interfaces and device they run on.
/// Field order matters: the pumps stop before the claims are released.
struct Session {
    _pumps: Pumps,
    _ifaces: Vec<nusb::Interface>,
    _device: nusb::Device,
}

/// The NCM bulk pair after negotiation.
struct NcmLink {
    rx: nusb::Endpoint<Bulk, In>,
    tx: nusb::Endpoint<Bulk, Out>,
    /// IN buffer size in whole packets, from [`rx_buffer_size`].
    rx_buf: usize,
    /// Largest NTB we send.
    tx_cap: u32,
    /// Max packet size of the OUT endpoint (short-packet padding).
    out_max_packet: u16,
    /// The car's `wNdpOutAlignment` (4 when it gave none).
    ndp_alignment: u16,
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

/// Claims the car's iAP2 pair and, in userspace NCM mode, its NCM interfaces,
/// and starts the pumps. Every fallible step runs before a pump is spawned, so
/// a failure leaves nothing running.
async fn attach(
    att: &Attachment,
    usb: &UsbConfig,
    tap: Option<&Arc<Tap>>,
    io: &PumpIo,
    generation: u32,
) -> Result<Session, UsbError> {
    let info = nusb_info(&att.sysfs).await?;
    let device = info
        .open()
        .await
        .map_err(|e| UsbError::Car(format!("open {}: {e}", att.sysfs.display())))?;
    // Keep the car's device out of autosuspend while we hold it (spec 01 section 4.3).
    if let Err(e) = crate::role::pin_awake(&att.sysfs) {
        tracing::warn!("usb: could not set power/control=on on the car: {e}");
    }

    let iap2 = &att.iap2;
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
    let ep_in = iface
        .endpoint::<Bulk, In>(iap2.bulk_in)
        .map_err(|e| UsbError::Car(format!("iAP2 bulk IN {:#04x}: {e}", iap2.bulk_in)))?;
    let ep_out = iface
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

    let ncm = match (&att.ncm, att.mode) {
        (Some(n), NcmMode::Userspace) => {
            let (claimed, link) = claim_ncm(&device, &att.sysfs, n, usb).await?;
            ifaces.extend(claimed);
            Some(link)
        }
        // Kernel mode: the cdc_ncm driver owns the NCM interfaces.
        _ => None,
    };
    if ncm.is_some() && tap.is_none() {
        return Err(UsbError::Config(
            "NCM link negotiated without a TAP interface".into(),
        ));
    }

    let mut pumps = Pumps::new(generation, io.report.clone());
    pumps.watch("iap2-in", pump_in(ep_in, io.from_car.clone(), IN_BUF));
    pumps.watch("iap2-out", pump_out(ep_out, Arc::clone(&io.to_car)));
    if let Some(ep) = interrupt {
        pumps.spawn_unreported(async move {
            if let Err(e) = interrupt_pump(ep).await {
                tracing::warn!("usb: iAP2 interrupt pump stopped: {e}");
            }
        });
    }
    if let (Some(link), Some(tap)) = (ncm, tap) {
        pumps.watch("ncm-rx", ncm_rx(link.rx, Arc::clone(tap), link.rx_buf));
        pumps.watch(
            "ncm-tx",
            ncm_tx(
                link.tx,
                Arc::clone(tap),
                link.tx_cap,
                link.out_max_packet,
                link.ndp_alignment,
            ),
        );
    }
    Ok(Session {
        _pumps: pumps,
        _ifaces: ifaces,
        _device: device,
    })
}

/// Claims the NCM control and data interfaces and negotiates the NTB limits.
/// The control requests are best effort: a failed one is logged and the
/// configured caps are used.
async fn claim_ncm(
    device: &nusb::Device,
    device_sysfs: &Path,
    n: &NcmFunction,
    usb: &UsbConfig,
) -> Result<(Vec<nusb::Interface>, NcmLink), UsbError> {
    for number in [n.control_interface, n.data_interface] {
        if let Some(driver) = bound_driver(&interface_dir(device_sysfs, number)) {
            tracing::warn!(
                "usb: NCM interface {number} is bound to kernel driver {driver}; detaching it, so the {} ms alt-setting delay cannot prevent the role-switch race",
                usb.ncm_alt_setting_delay_ms
            );
        }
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
    let device_out_max = params.map(|p| p.out_max_size);
    let link = NcmLink {
        rx: ep_in,
        tx: ep_out,
        rx_buf,
        tx_cap: tx_cap(usb.ncm_tx_ntb_max, device_out_max),
        out_max_packet: n.bulk_out_max_packet,
        ndp_alignment: params.map_or(ncm::NDP_ALIGNMENT_DEFAULT, |p| p.out_alignment),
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

/// Logs a driver bound to the interface directory, for the NCM interfaces.
fn bound_driver(interface_dir: &Path) -> Option<String> {
    std::fs::read_link(interface_dir.join("driver"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
}

/// The sysfs directory of one interface of a device: `1-1.2` gives `1-1.2:1.<n>`.
pub fn interface_dir(device_sysfs: &Path, interface: u8) -> PathBuf {
    let name = device_name(device_sysfs).unwrap_or_default();
    device_sysfs.with_file_name(format!("{name}:1.{interface}"))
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

/// Waits for the kernel `cdc_ncm` netdev on the car's NCM interfaces (kernel
/// mode). Returns `None` on timeout.
async fn wait_for_netdev(
    device_sysfs: &Path,
    n: &NcmFunction,
    settle: Duration,
) -> Option<NetLink> {
    let dirs = [
        interface_dir(device_sysfs, n.control_interface),
        interface_dir(device_sysfs, n.data_interface),
    ];
    let deadline = Instant::now() + settle;
    loop {
        for dir in &dirs {
            if let Some(ifname) = netdev_name(&list_names(&dir.join("net"))) {
                let base = Path::new("/sys/class/net").join(&ifname);
                let ifindex =
                    read_optional(&base.join("ifindex")).and_then(|t| t.parse::<u32>().ok());
                let mac = read_optional(&base.join("address")).and_then(|t| parse_mac(&t));
                return match (ifindex, mac) {
                    (Some(ifindex), Some(mac)) => Some(NetLink {
                        ifname,
                        ifindex,
                        mac,
                    }),
                    _ => {
                        tracing::warn!("usb: netdev {ifname} has no readable ifindex or address");
                        None
                    }
                };
            }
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

/// Claims the car and starts the pumps. The returned session ends (through
/// `ended`) when the car's device is gone for good, a pump fails beyond its
/// budget, or the consumer drops the pipe.
pub async fn open(
    usb: &UsbConfig,
    candidate: CarCandidate,
    controller: &str,
    tap_name: &str,
    mac: [u8; 6],
) -> Result<HostSession, UsbError> {
    let attachment = Attachment::new(&candidate.sysfs, &candidate.shape, usb.ncm)?;
    log_first_contact(&candidate);
    let tap = match (usb.ncm, candidate.shape.ncm.is_some()) {
        (NcmMode::Userspace, true) => Some(Arc::new(Tap::open(tap_name, mac)?)),
        _ => None,
    };

    let (host_end, consumer_end) = BytePipe::pair(carlink_core::transport::BYTE_PIPE_DEPTH);
    let (report_tx, report_rx) = mpsc::unbounded_channel();
    let io = PumpIo {
        from_car: host_end.tx,
        to_car: Arc::new(Mutex::new(host_end.rx)),
        report: report_tx,
    };
    let generation = Generation::first();
    let session = attach(&attachment, usb, tap.as_ref(), &io, generation.current()).await?;

    let net = match (&tap, usb.ncm, &candidate.shape.ncm) {
        (Some(t), _, _) => NetLink {
            ifname: t.name.clone(),
            ifindex: t.ifindex,
            mac,
        },
        (None, NcmMode::Kernel, Some(n)) => {
            let settle = Duration::from_millis(usb.ncm_settle_timeout_ms);
            match wait_for_netdev(&candidate.sysfs, n, settle).await {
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
                        usb.ncm_settle_timeout_ms
                    );
                    empty_netlink(mac)
                }
            }
        }
        _ => {
            tracing::warn!(
                "usb: car exposes no CDC-NCM function; the IP link will not come up and CarPlay cannot run"
            );
            empty_netlink(mac)
        }
    };

    let (ended_tx, ended_rx) = watch::channel(None);
    let sup = Supervisor {
        usb: Arc::new(usb.clone()),
        controller: controller.to_owned(),
        attachment,
        tap,
        io,
        reports: report_rx,
        session: Some(session),
        generation,
        reattaches: 0,
    };
    tokio::spawn(supervise(sup, ended_tx));

    let car = CarUsbInfo {
        vid: candidate.vid,
        pid: candidate.pid,
        interfaces: candidate.interfaces,
        speed: candidate.speed,
        shape: candidate.shape,
        sysfs_path: candidate.sysfs.display().to_string(),
    };
    Ok(HostSession {
        iap2: consumer_end,
        net,
        car,
        ended: ended_rx,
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

/// Counts a failed transfer. Once [`STALL_RETRIES`] failures came in a row this
/// returns the error and the pump ends; otherwise the caller clears the halt
/// on the endpoint and retries.
fn count_failure(
    name: &str,
    failures: &mut u32,
    error: &dyn std::fmt::Display,
) -> Result<(), UsbError> {
    *failures += 1;
    tracing::warn!("usb: {name} transfer error ({failures} in a row): {error}");
    if *failures >= STALL_RETRIES {
        return Err(UsbError::Kernel(format!("{name}: {error}")));
    }
    Ok(())
}

/// Reads the car's iAP2 bytes and sends them to the consumer.
async fn pump_in(
    mut ep: nusb::Endpoint<Bulk, In>,
    tx: mpsc::Sender<Bytes>,
    size: usize,
) -> Result<(), UsbError> {
    let mut buf = Buffer::new(size);
    let mut failures = 0u32;
    loop {
        ep.submit(buf);
        let done = ep.next_complete().await;
        let status = done.status;
        let mut data = done.buffer;
        if let Err(e) = status {
            count_failure("iAP2 bulk IN", &mut failures, &e)?;
            if let Err(ce) = ep.clear_halt().await {
                tracing::warn!("usb: iAP2 bulk IN clear-halt failed: {ce}");
            }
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
            tracing::info!("usb: consumer of the iAP2 pipe is gone");
            return Ok(());
        }
    }
}

/// Sends the consumer's iAP2 bytes to the car. Only one pump holds the receiver.
async fn pump_out(
    mut ep: nusb::Endpoint<Bulk, Out>,
    shared: Arc<Mutex<mpsc::Receiver<Bytes>>>,
) -> Result<(), UsbError> {
    let mut rx = shared.lock().await;
    while let Some(data) = rx.recv().await {
        if data.is_empty() {
            continue;
        }
        send_out(&mut ep, "iAP2 bulk OUT", &data).await?;
    }
    Ok(())
}

/// One OUT transfer, retried after a clear-halt on a stall.
async fn send_out(
    ep: &mut nusb::Endpoint<Bulk, Out>,
    name: &str,
    data: &[u8],
) -> Result<(), UsbError> {
    let mut failures = 0u32;
    loop {
        let mut buf = Buffer::new(data.len());
        buf.extend_from_slice(data);
        ep.submit(buf);
        let done = ep.next_complete().await;
        match done.status {
            Ok(()) => return Ok(()),
            Err(e) => {
                count_failure(name, &mut failures, &e)?;
                if let Err(ce) = ep.clear_halt().await {
                    tracing::warn!("usb: {name} clear-halt failed: {ce}");
                }
            }
        }
    }
}

/// Keeps one interrupt IN transfer submitted and discards what arrives.
async fn interrupt_pump(mut ep: nusb::Endpoint<Interrupt, In>) -> Result<(), UsbError> {
    let size = ep.max_packet_size().clamp(1, INTERRUPT_BUF);
    let mut failures = 0u32;
    loop {
        ep.submit(Buffer::new(size));
        let done = ep.next_complete().await;
        match done.status {
            Ok(()) => failures = 0,
            Err(e) => {
                count_failure("iAP2 interrupt IN", &mut failures, &e)?;
                if let Err(ce) = ep.clear_halt().await {
                    tracing::warn!("usb: iAP2 interrupt clear-halt failed: {ce}");
                }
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
) -> Result<(), UsbError> {
    let mut decoder = NcmDecoder::new();
    let mut drops = DropLog::default();
    let mut failures = 0u32;
    // One buffer for the life of the pump: it is resubmitted after each block.
    let mut buf = Buffer::new(size);
    loop {
        ep.submit(buf);
        let done = ep.next_complete().await;
        let status = done.status;
        let mut block = done.buffer;
        if let Err(e) = status {
            count_failure("NCM bulk IN", &mut failures, &e)?;
            if let Err(ce) = ep.clear_halt().await {
                tracing::warn!("usb: NCM bulk IN clear-halt failed: {ce}");
            }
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
                Ok(true) => {}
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

/// TAP frames out: one frame per NTB. Batching is a measured follow-up.
async fn ncm_tx(
    mut ep: nusb::Endpoint<Bulk, Out>,
    tap: Arc<Tap>,
    cap: u32,
    out_max_packet: u16,
    ndp_alignment: u16,
) -> Result<(), UsbError> {
    let mut buf = vec![0u8; tap::MAX_FRAME];
    let mut encoder = NcmEncoder::new(NtbFormat::Ntb16, cap);
    encoder.set_max_packet(out_max_packet);
    let used = encoder.set_ndp_alignment(ndp_alignment);
    if used != ndp_alignment {
        tracing::warn!(
            "usb: the car's wNdpOutAlignment {ndp_alignment} is not a power of two from 4 to 64; NDPs are aligned to {used}"
        );
    } else if used != ncm::NDP_ALIGNMENT_DEFAULT {
        tracing::info!("usb: NDPs to the car are aligned to {used} bytes (wNdpOutAlignment)");
    }
    loop {
        let n = tap.read_frame(&mut buf).await?;
        if !encoder.push(&buf[..n]) {
            continue; // oversize or empty frame
        }
        let Some(ntb) = encoder.finish() else {
            continue;
        };
        send_out(&mut ep, "NCM bulk OUT", &ntb).await?;
    }
}

/// What the supervisor waits for.
enum Event {
    PumpEnded(PumpReport),
    Tick,
}

/// Everything the supervisor owns for one host phase.
struct Supervisor {
    usb: Arc<UsbConfig>,
    controller: String,
    attachment: Attachment,
    tap: Option<Arc<Tap>>,
    io: PumpIo,
    reports: mpsc::UnboundedReceiver<PumpReport>,
    session: Option<Session>,
    /// Generation of `session`; reports with another one are stale.
    generation: Generation,
    reattaches: u32,
}

impl Supervisor {
    /// Drops the current attachment (aborting its pumps and releasing the
    /// claims) and makes every report it may still send stale.
    fn drop_session(&mut self) {
        self.session = None;
        self.generation.bump();
    }
}

/// Watches the pumps and the car's presence; re-claims the car when it can,
/// ends the session when it cannot.
async fn supervise(mut sup: Supervisor, ended: watch::Sender<Option<HostEnd>>) {
    let end = loop {
        let event = tokio::select! {
            Some(report) = sup.reports.recv() => Event::PumpEnded(report),
            () = tokio::time::sleep(PRESENCE_POLL) => Event::Tick,
        };
        let stop = match event {
            Event::PumpEnded(report) if !sup.generation.accepts(&report) => {
                // A pump of an attachment that was already replaced.
                tracing::debug!(
                    "usb: ignoring late report of pump {} (generation {}, current {}): {}",
                    report.1,
                    report.0,
                    sup.generation.current(),
                    report.2
                );
                None
            }
            Event::PumpEnded((_, name, why)) => {
                tracing::warn!(
                    "usb: host pump {name} ended: {why}; re-claiming the car within {} ms",
                    REACQUIRE_WAIT.as_millis()
                );
                sup.drop_session();
                recover(&mut sup, false).await
            }
            Event::Tick => {
                if sup.attachment.sysfs.exists() {
                    None
                } else {
                    tracing::warn!(
                        "usb: car device {} disappeared; waiting {} ms for it to return",
                        sup.attachment.sysfs.display(),
                        REACQUIRE_WAIT.as_millis()
                    );
                    sup.drop_session();
                    recover(&mut sup, true).await
                }
            }
        };
        if let Some(end) = stop {
            break end;
        }
    };
    let _ = ended.send(Some(end));
}

/// Re-claims the car after its attachment was dropped (spec 01 section 5.2).
/// The car typically falls off the bus and re-presents 0.3 to 0.5 s later, so
/// both callers get the same treatment: until [`REACQUIRE_WAIT`] has passed,
/// wait for a device with the iAP2 pair and try to claim it; a failed claim
/// (a stale sysfs node, or the car still enumerating) is retried after
/// `car_enum_poll_ms`. Returns the end when the session must stop;
/// `after_disconnect` only selects which end is reported once the re-claim
/// budget is used up. The role is never touched here.
async fn recover(sup: &mut Supervisor, after_disconnect: bool) -> Option<HostEnd> {
    if sup.io.from_car.is_closed() {
        tracing::info!("usb: the consumer dropped the iAP2 pipe; ending the host phase");
        return Some(HostEnd::TransferError);
    }
    if sup.reattaches >= REACQUIRE_MAX {
        tracing::warn!("usb: {REACQUIRE_MAX} re-claims used in this session; ending it");
        return Some(if after_disconnect {
            HostEnd::Disconnected
        } else {
            HostEnd::TransferError
        });
    }
    sup.reattaches += 1;
    let poll = Duration::from_millis(sup.usb.car_enum_poll_ms.max(5));
    let deadline = Instant::now() + REACQUIRE_WAIT;
    let mut scanner = Scanner::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let candidate = match wait_for_car(&sup.usb, &sup.controller, remaining, &mut scanner).await
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("usb: car not back: {e}");
                return Some(HostEnd::Disconnected);
            }
        };
        let claimed = match Attachment::new(&candidate.sysfs, &candidate.shape, sup.usb.ncm) {
            Ok(attachment) => attach(
                &attachment,
                &sup.usb,
                sup.tap.as_ref(),
                &sup.io,
                sup.generation.current(),
            )
            .await
            .map(|session| (attachment, session)),
            Err(e) => Err(e),
        };
        match claimed {
            Ok((attachment, session)) => {
                tracing::info!(
                    "usb: car re-claimed at {} (re-claim {} of {REACQUIRE_MAX})",
                    attachment.sysfs.display(),
                    sup.reattaches
                );
                sup.attachment = attachment;
                sup.session = Some(session);
                return None;
            }
            Err(e) if Instant::now() < deadline => {
                // The node may be the stale one, or the car is still enumerating.
                tracing::debug!(
                    "usb: re-claim of {} not possible yet ({e}); retrying",
                    candidate.sysfs.display()
                );
                tokio::time::sleep(poll).await;
            }
            Err(e) => {
                tracing::warn!(
                    "usb: re-claim failed for {} ms: {e}",
                    REACQUIRE_WAIT.as_millis()
                );
                return Some(HostEnd::TransferError);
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
    fn interface_directories_are_siblings_of_the_device() {
        assert_eq!(
            interface_dir(Path::new("/sys/bus/usb/devices/1-1.2"), 1),
            PathBuf::from("/sys/bus/usb/devices/1-1.2:1.1")
        );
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
    fn stale_pump_reports_do_not_match_the_current_generation() {
        let mut generation = Generation::first();
        let old: PumpReport = (generation.current(), "iap2-out", "ENODEV".into());
        generation.bump();
        assert!(!generation.accepts(&old));
        assert!(generation.accepts(&(generation.current(), "iap2-in", "stall".into())));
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
}
