//! BlueZ on the system bus: the pairing agent, the discoverable window, the
//! phone list, trust and HFP reconnects (spec 06 section 4.4).
//!
//! The agent answers `RequestConfirmation` by asking the owner through the
//! pairing state (a six-digit code on the car screen); an unanswered code is
//! rejected after [`crate::pairing::PASSKEY_TIMEOUT_MS`]. Pairing requests are
//! only accepted while the window is open, except for devices already trusted.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use carlink_core::config::PhoneConfig;
use carlink_core::ipc::PairingState;
use carlink_core::time::mono_ms;
use carlink_core::{ServiceError, ServiceResult, Shutdown};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use zbus::wire::{ObjectPath, OwnedObjectPath, OwnedVariant, Str};
use zbus::{Connection, Proxy, interface};

use super::pipewire::prop_str;
use super::{HFP_AG_UUID, bounded, bus_error, name_owner};
use crate::PairingCommand;
use crate::once::Outage;
use crate::pairing::{PairingMachine, reconnect_delay};
use crate::service::COMMAND_TIMEOUT;

const BLUEZ: &str = "org.bluez";
const ROOT: &str = "/";
const BLUEZ_ROOT: &str = "/org/bluez";
const ADAPTER_IFACE: &str = "org.bluez.Adapter1";
const DEVICE_IFACE: &str = "org.bluez.Device1";
const BATTERY_IFACE: &str = "org.bluez.Battery1";
const AGENT_MANAGER_IFACE: &str = "org.bluez.AgentManager1";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
/// Where our agent lives on the bus.
const AGENT_PATH: &str = "/org/carlink/agent";

/// How often the pairing state is refreshed and the window checked.
const TICK: Duration = Duration::from_secs(1);
/// How often the phone list is read from BlueZ.
const DEVICES_EVERY: Duration = Duration::from_secs(5);
/// Pause before trying to reach BlueZ again.
const RETRY: Duration = Duration::from_secs(5);
/// Longest the whole set-up (agent registration, adapter properties) may take.
const SETUP_TIMEOUT: Duration = Duration::from_secs(10);
/// The service in the text of a timeout.
const WHAT: &str = "BlueZ";
/// Longest one hands-free connect request may take. BlueZ answers only after
/// its page timeout, so an absent phone can take several seconds.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Requests from BlueZ to the actor.
enum AgentRequest {
    /// A six-digit passkey to confirm.
    Confirm {
        device: String,
        passkey: u32,
        reply: oneshot::Sender<bool>,
    },
    /// Authorise a connection or service from a device.
    Authorize {
        device: String,
        reply: oneshot::Sender<bool>,
    },
    /// BlueZ cancelled the pending request (the phone aborted pairing).
    Cancelled,
}

/// Errors BlueZ receives from the agent.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum AgentError {
    /// The request was refused.
    Rejected(String),
}

/// The pairing agent exported on the bus.
#[derive(Debug)]
struct Agent {
    tx: mpsc::Sender<AgentRequest>,
}

#[interface(name = "org.bluez.Agent1")]
impl Agent {
    async fn release(&self) {}

    async fn request_confirmation(
        &self,
        device: OwnedObjectPath,
        passkey: u32,
    ) -> Result<(), AgentError> {
        let (reply, answer) = oneshot::channel();
        self.tx
            .send(AgentRequest::Confirm {
                device: device.as_str().to_owned(),
                passkey,
                reply,
            })
            .await
            .map_err(|_| AgentError::Rejected("agent offline".into()))?;
        match answer.await {
            Ok(true) => Ok(()),
            _ => Err(AgentError::Rejected("pairing was not confirmed".into())),
        }
    }

    async fn request_authorization(&self, device: OwnedObjectPath) -> Result<(), AgentError> {
        self.authorize(device.as_str()).await
    }

    async fn authorize_service(
        &self,
        device: OwnedObjectPath,
        _uuid: String,
    ) -> Result<(), AgentError> {
        self.authorize(device.as_str()).await
    }

    async fn cancel(&self) {
        // The phone gave up; the actor drops the waiting passkey.
        let _ = self.tx.send(AgentRequest::Cancelled).await;
    }

    async fn display_passkey(&self, _device: OwnedObjectPath, _passkey: u32, _entered: u16) {}

    async fn display_pin_code(&self, _device: OwnedObjectPath, _pin: String) {}

    async fn request_pin_code(&self, _device: OwnedObjectPath) -> Result<String, AgentError> {
        Err(AgentError::Rejected("PIN pairing is not offered".into()))
    }

    async fn request_passkey(&self, _device: OwnedObjectPath) -> Result<u32, AgentError> {
        Err(AgentError::Rejected("passkey entry is not offered".into()))
    }
}

impl Agent {
    async fn authorize(&self, device: &str) -> Result<(), AgentError> {
        let (reply, answer) = oneshot::channel();
        self.tx
            .send(AgentRequest::Authorize {
                device: device.to_owned(),
                reply,
            })
            .await
            .map_err(|_| AgentError::Rejected("agent offline".into()))?;
        match answer.await {
            Ok(true) => Ok(()),
            _ => Err(AgentError::Rejected("not authorised".into())),
        }
    }
}

/// Starts the pairing actor. It reconnects to BlueZ by itself. `hfp_up` is set
/// by the call backend while the hands-free link is up; while it is down the
/// actor asks BlueZ to connect the phone.
pub(crate) fn spawn(
    cfg: PhoneConfig,
    commands: mpsc::Receiver<PairingCommand>,
    state: watch::Sender<PairingState>,
    hfp_up: Arc<AtomicBool>,
    shutdown: Shutdown,
) {
    tokio::spawn(run(cfg, commands, state, hfp_up, shutdown));
}

async fn run(
    cfg: PhoneConfig,
    mut commands: mpsc::Receiver<PairingCommand>,
    state: watch::Sender<PairingState>,
    hfp_up: Arc<AtomicBool>,
    mut shutdown: Shutdown,
) {
    let mut outage = Outage::default();
    loop {
        if shutdown.is_triggered() {
            return;
        }
        let ready = tokio::select! {
            r = bounded(SETUP_TIMEOUT, WHAT, setup(&cfg)) => r,
            _ = shutdown.wait() => return,
        };
        match ready {
            Ok((conn, owner, agent_rx)) => {
                outage.clear();
                let mut actor = Actor {
                    cfg: cfg.clone(),
                    conn,
                    owner,
                    machine: PairingMachine::new(),
                    state: state.clone(),
                    agent_rx,
                    responder: None,
                    adapter: format!("{BLUEZ_ROOT}/{}", cfg.adapter),
                    next_devices: Instant::now(),
                    next_connect: Instant::now(),
                    hfp_up: Arc::clone(&hfp_up),
                    connect_busy: Arc::new(AtomicBool::new(false)),
                    connect_step: 0,
                };
                tracing::info!("BlueZ pairing agent registered");
                if actor.serve(&mut commands, &mut shutdown).await == Exit::Shutdown {
                    return;
                }
                tracing::warn!("BlueZ connection lost; reconnecting");
            }
            // Tried every few seconds, so a reason is reported once.
            Err(e) if outage.is_news(&e.to_string()) => tracing::warn!(
                error = %e,
                adapter = %cfg.adapter,
                "BlueZ not available; pairing and reconnects are off until it answers. Check \
                 that bluetooth.service runs, that Bluetooth is not blocked (rfkill), and \
                 phone.adapter"
            ),
            Err(e) => tracing::debug!(error = %e, "BlueZ not available"),
        }
        let _ = state.send_replace(PairingState::default());
        // Commands that arrive while BlueZ is away are answered, not queued.
        if !pause_and_refuse(RETRY, &mut commands, &mut shutdown).await {
            return;
        }
    }
}

/// Waits `d`, answering any pairing command with `Unavailable`. `false` on
/// shutdown.
async fn pause_and_refuse(
    d: Duration,
    commands: &mut mpsc::Receiver<PairingCommand>,
    shutdown: &mut Shutdown,
) -> bool {
    let end = tokio::time::sleep(d);
    tokio::pin!(end);
    loop {
        tokio::select! {
            _ = &mut end => return true,
            _ = shutdown.wait() => return false,
            Some(cmd) = commands.recv() => refuse(cmd),
        }
    }
}

fn refuse(cmd: PairingCommand) {
    let err = || Err(ServiceError::unavailable("Bluetooth is not available"));
    match cmd {
        PairingCommand::Start { reply } | PairingCommand::Cancel { reply } => {
            let _ = reply.send(err());
        }
        PairingCommand::Confirm { reply, .. } | PairingCommand::Forget { reply, .. } => {
            let _ = reply.send(err());
        }
    }
}

/// Connects to BlueZ, exports the agent and registers it as the default. Also
/// returns the unique bus name of the daemon that holds the registration.
async fn setup(
    cfg: &PhoneConfig,
) -> ServiceResult<(Connection, String, mpsc::Receiver<AgentRequest>)> {
    let conn = Connection::system().await.map_err(bus_error)?;
    let (tx, agent_rx) = mpsc::channel(4);
    conn.object_server()
        .at(AGENT_PATH, Agent { tx })
        .await
        .map_err(bus_error)?;

    // The first call may start bluetoothd through the bus; asking for the owner
    // of a name does not. The owner is read before anything is registered, so a
    // restart in between shows up as a difference later.
    let _ = managed_devices(&conn, BLUEZ_ROOT).await?;
    let owner = name_owner(&conn, BLUEZ).await?;

    let manager = Proxy::new(&conn, BLUEZ, BLUEZ_ROOT, AGENT_MANAGER_IFACE)
        .await
        .map_err(bus_error)?;
    let agent_path = ObjectPath::try_from(AGENT_PATH).map_err(bus_error)?;
    manager
        .call_method("RegisterAgent", &(agent_path.clone(), "DisplayYesNo"))
        .await
        .map_err(bus_error)?;
    manager
        .call_method("RequestDefaultAgent", &(agent_path,))
        .await
        .map_err(bus_error)?;

    let adapter = format!("{BLUEZ_ROOT}/{}", cfg.adapter);
    set_prop(
        &conn,
        &adapter,
        ADAPTER_IFACE,
        "Alias",
        OwnedVariant::from(Str::from(cfg.alias.as_str())),
    )
    .await?;
    set_prop(
        &conn,
        &adapter,
        ADAPTER_IFACE,
        "Discoverable",
        OwnedVariant::from(false),
    )
    .await?;
    set_prop(
        &conn,
        &adapter,
        ADAPTER_IFACE,
        "Pairable",
        OwnedVariant::from(false),
    )
    .await?;
    Ok((conn, owner, agent_rx))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exit {
    Shutdown,
    Lost,
}

struct Actor {
    cfg: PhoneConfig,
    conn: Connection,
    /// Unique bus name of the bluetoothd our agent is registered with.
    owner: String,
    machine: PairingMachine,
    state: watch::Sender<PairingState>,
    agent_rx: mpsc::Receiver<AgentRequest>,
    /// Answers the passkey that is waiting for the owner.
    responder: Option<oneshot::Sender<bool>>,
    /// `/org/bluez/<adapter>`.
    adapter: String,
    next_devices: Instant,
    next_connect: Instant,
    /// The hands-free link is up (written by the call backend).
    hfp_up: Arc<AtomicBool>,
    /// A hands-free connect request is in flight; one at a time.
    connect_busy: Arc<AtomicBool>,
    /// Number of the next attempt of this outage, an index into
    /// [`crate::pairing::RECONNECT_STEPS_S`]; reset when HFP is up.
    connect_step: usize,
}

impl Actor {
    async fn serve(
        &mut self,
        commands: &mut mpsc::Receiver<PairingCommand>,
        shutdown: &mut Shutdown,
    ) -> Exit {
        let mut tick = interval(TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        if self.refresh_devices().await.is_err() {
            return Exit::Lost;
        }
        loop {
            tokio::select! {
                _ = shutdown.wait() => {
                    self.close_window().await;
                    return Exit::Shutdown;
                }
                cmd = commands.recv() => match cmd {
                    Some(cmd) => self.command(cmd).await,
                    None => return Exit::Shutdown,
                },
                req = self.agent_rx.recv() => match req {
                    Some(req) => self.agent_request(req).await,
                    None => return Exit::Lost,
                },
                _ = tick.tick() => {
                    if self.on_tick().await.is_err() {
                        return Exit::Lost;
                    }
                }
            }
        }
    }

    /// `/org/bluez/<adapter>/`, the prefix of this adapter's device objects.
    fn adapter_prefix(&self) -> String {
        format!("{}/", self.adapter)
    }

    fn publish(&self) {
        let now = mono_ms();
        self.state.send_replace(self.machine.snapshot(now));
    }

    async fn command(&mut self, cmd: PairingCommand) {
        match cmd {
            PairingCommand::Start { reply } => {
                let seconds = self.cfg.pairing_timeout_s;
                let result = self.set_window(true, seconds).await;
                match &result {
                    // The window is only recorded as open once BlueZ accepted it.
                    Ok(()) => {
                        self.machine.open(mono_ms(), seconds);
                        tracing::info!(seconds, "pairing window open");
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "could not open the pairing window");
                        // Undo whatever part of the change BlueZ accepted.
                        let _ = self.set_window(false, 0).await;
                    }
                }
                self.publish();
                let _ = reply.send(result);
            }
            PairingCommand::Cancel { reply } => {
                self.close_window().await;
                let _ = reply.send(Ok(()));
            }
            PairingCommand::Confirm { accept, reply } => {
                let result = match self.responder.take() {
                    Some(answer) => {
                        let _ = answer.send(accept);
                        self.machine.take_passkey();
                        tracing::info!(accepted = accept, "passkey answered");
                        Ok(())
                    }
                    None => Err(ServiceError::denied("no passkey is waiting")),
                };
                self.publish();
                let _ = reply.send(result);
            }
            PairingCommand::Forget { address, reply } => {
                let result = self.forget(&address).await;
                let _ = self.refresh_devices().await;
                let _ = reply.send(result);
            }
        }
    }

    async fn set_window(&self, on: bool, timeout_s: u32) -> ServiceResult<()> {
        set_prop(
            &self.conn,
            &self.adapter,
            ADAPTER_IFACE,
            "Pairable",
            OwnedVariant::from(on),
        )
        .await?;
        set_prop(
            &self.conn,
            &self.adapter,
            ADAPTER_IFACE,
            "PairableTimeout",
            OwnedVariant::from(if on { timeout_s } else { 0 }),
        )
        .await?;
        set_prop(
            &self.conn,
            &self.adapter,
            ADAPTER_IFACE,
            "DiscoverableTimeout",
            OwnedVariant::from(if on { timeout_s } else { 0 }),
        )
        .await?;
        set_prop(
            &self.conn,
            &self.adapter,
            ADAPTER_IFACE,
            "Discoverable",
            OwnedVariant::from(on),
        )
        .await
    }

    async fn close_window(&mut self) {
        let was_open = self.machine.close();
        if let Some(answer) = self.responder.take() {
            let _ = answer.send(false);
        }
        if was_open {
            tracing::info!("pairing window closed");
        }
        if let Err(e) = self.set_window(false, 0).await {
            tracing::warn!(error = %e, "could not close the pairing window");
        }
        self.publish();
    }

    async fn forget(&self, address: &str) -> ServiceResult<()> {
        let path = device_path(&self.adapter, address);
        let object = ObjectPath::try_from(path.as_str()).map_err(bus_error)?;
        bounded(COMMAND_TIMEOUT, WHAT, async {
            let adapter = Proxy::new(&self.conn, BLUEZ, self.adapter.clone(), ADAPTER_IFACE)
                .await
                .map_err(bus_error)?;
            adapter
                .call_method("RemoveDevice", &(object,))
                .await
                .map(|_| ())
                .map_err(bus_error)
        })
        .await
    }

    /// Errors when the bluetoothd our agent and adapter settings live in is no
    /// longer the one on the bus. A restart that fits between two polls leaves
    /// every other call working, but pairing would fail silently.
    async fn check_owner(&self) -> ServiceResult<()> {
        let owner = bounded(
            COMMAND_TIMEOUT,
            "the system bus",
            name_owner(&self.conn, BLUEZ),
        );
        if owner.await? == self.owner {
            Ok(())
        } else {
            Err(ServiceError::unavailable("bluetoothd was restarted"))
        }
    }

    async fn agent_request(&mut self, req: AgentRequest) {
        let now = mono_ms();
        match req {
            AgentRequest::Confirm {
                device,
                passkey,
                reply,
            } => {
                if self.cfg.auto_accept_pairing && self.machine.is_open(now) {
                    tracing::info!("pairing accepted without confirmation (auto_accept_pairing)");
                    let _ = reply.send(true);
                    return;
                }
                let name = self.device_name(&device).await;
                match self.machine.begin_confirmation(&name, passkey, now) {
                    Ok(()) => {
                        tracing::info!("passkey confirmation requested");
                        self.responder = Some(reply);
                    }
                    Err(e) => {
                        tracing::info!(reason = %e, "pairing request refused");
                        let _ = reply.send(false);
                    }
                }
                self.publish();
            }
            AgentRequest::Authorize { device, reply } => {
                let trusted = self.device_flag(&device, "Trusted").await;
                let _ = reply.send(trusted || self.machine.is_open(now));
            }
            AgentRequest::Cancelled => {
                // Dropping the responder makes the waiting BlueZ call fail, and
                // the passkey leaves the car screen now, not after 30 s.
                self.responder = None;
                if self.machine.take_passkey().is_some() {
                    tracing::info!("pairing cancelled by the phone");
                }
                self.publish();
            }
        }
    }

    /// The device's alias, or its address when BlueZ has no alias.
    async fn device_name(&self, device_path: &str) -> String {
        let alias = get_prop(&self.conn, device_path, DEVICE_IFACE, "Alias")
            .await
            .and_then(|v| String::try_from(v).ok());
        alias
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| address_of_path(device_path).unwrap_or_default())
    }

    async fn device_flag(&self, device_path: &str, name: &str) -> bool {
        get_prop(&self.conn, device_path, DEVICE_IFACE, name)
            .await
            .and_then(|v| bool::try_from(&v).ok())
            .unwrap_or(false)
    }

    async fn on_tick(&mut self) -> ServiceResult<()> {
        let now_ms = mono_ms();
        if let Some(closes) = self.machine.closes_at()
            && now_ms >= closes
        {
            self.close_window().await;
        }
        let passkey_expired = self
            .machine
            .pending()
            .is_some_and(|p| now_ms >= p.deadline_ms);
        if passkey_expired {
            tracing::info!("passkey not answered in time; rejected");
            self.machine.take_passkey();
            if let Some(answer) = self.responder.take() {
                let _ = answer.send(false);
            }
            self.publish();
        }
        let now = Instant::now();
        if now >= self.next_devices {
            self.next_devices = now + DEVICES_EVERY;
            self.check_owner().await?;
            self.refresh_devices().await?;
        }
        // Reconnects are driven by the hands-free link, not by BlueZ's
        // "Connected" flag: a phone connected only for PBAP never gets HFP.
        if self.hfp_up.load(Ordering::SeqCst) {
            // Up: the next outage starts the schedule again, right away.
            self.connect_step = 0;
            self.next_connect = now;
        } else if now >= self.next_connect
            && self.cfg.auto_connect
            && !self.machine.is_open(now_ms)
            && self.start_reconnect()
        {
            // Attempt `connect_step` has just started: wait the gap to the next.
            let delay = reconnect_delay(self.connect_step, self.cfg.reconnect_interval_s);
            self.connect_step = self.connect_step.saturating_add(1);
            self.next_connect = now + delay;
        }
        Ok(())
    }

    /// Starts one hands-free connect attempt in its own task, unless one is
    /// already in flight. Returns `true` when an attempt was started.
    fn start_reconnect(&self) -> bool {
        if self.connect_busy.swap(true, Ordering::SeqCst) {
            return false;
        }
        let conn = self.conn.clone();
        let busy = Arc::clone(&self.connect_busy);
        let adapter = self.adapter_prefix();
        tokio::spawn(async move {
            reconnect_once(&conn, &adapter).await;
            busy.store(false, Ordering::SeqCst);
        });
        true
    }

    /// Reads the phone list, trusts paired phones and publishes the list. A
    /// phone that becomes paired while the window is open ends the window.
    async fn refresh_devices(&mut self) -> ServiceResult<()> {
        let devices = managed_devices(&self.conn, &self.adapter_prefix()).await?;
        for d in devices.iter().filter(|d| d.paired && !d.trusted) {
            // A failed trust write is not fatal: the phone is still listed.
            if let Err(e) = set_prop(
                &self.conn,
                &d.path,
                DEVICE_IFACE,
                "Trusted",
                OwnedVariant::from(true),
            )
            .await
            {
                tracing::debug!(error = %e, "could not mark a phone as trusted");
            }
        }
        let paired: Vec<(String, String)> = devices
            .iter()
            .filter(|d| d.paired)
            .map(|d| (d.address.clone(), d.name.clone()))
            .collect();
        let newly_paired = paired.iter().any(|(address, _)| {
            !self
                .machine
                .devices()
                .iter()
                .any(|(known, _)| known == address)
        });
        self.machine.set_devices(paired);
        if newly_paired && self.machine.is_open(mono_ms()) {
            tracing::info!("phone paired; closing the pairing window");
            self.close_window().await;
        }
        self.publish();
        Ok(())
    }
}

/// One hands-free connect round: asks BlueZ to connect the HFP profile of the
/// paired phones, in address order, stopping at the first success. Each request
/// is bounded by [`CONNECT_TIMEOUT`]. Errors are logged at debug by name only.
async fn reconnect_once(conn: &Connection, adapter_prefix: &str) {
    let Ok(devices) = managed_devices(conn, adapter_prefix).await else {
        return;
    };
    let mut paired: Vec<DeviceInfo> = devices.into_iter().filter(|d| d.paired).collect();
    paired.sort_by(|a, b| a.address.cmp(&b.address));
    for d in paired {
        let Ok(device) = Proxy::new(conn, BLUEZ, d.path.clone(), DEVICE_IFACE).await else {
            continue;
        };
        match timeout(
            CONNECT_TIMEOUT,
            device.call_method("ConnectProfile", &(HFP_AG_UUID,)),
        )
        .await
        {
            Ok(Ok(_)) => {
                tracing::info!("hands-free connect requested");
                return;
            }
            Ok(Err(zbus::Error::MethodError(name, _, _)))
                if matches!(
                    name.as_str(),
                    "org.bluez.Error.InProgress" | "org.bluez.Error.AlreadyConnected"
                ) =>
            {
                return;
            }
            Ok(Err(e)) => {
                tracing::debug!(error = %dbus_error_name(&e), "hands-free connect failed");
            }
            Err(_) => tracing::debug!("hands-free connect timed out"),
        }
    }
}

/// The D-Bus error name of a failed call, or the error text for other failures.
fn dbus_error_name(e: &zbus::Error) -> String {
    match e {
        zbus::Error::MethodError(name, _, _) => name.as_str().to_owned(),
        other => other.to_string(),
    }
}

/// `/org/bluez/<adapter>/dev_AA_BB_CC_DD_EE_FF`.
pub(crate) fn device_path(adapter: &str, address: &str) -> String {
    format!("{adapter}/dev_{}", address.replace(':', "_"))
}

/// The address encoded in a device path.
fn address_of_path(path: &str) -> Option<String> {
    path.rsplit('/')
        .find_map(|s| s.strip_prefix("dev_"))
        .filter(|a| a.len() == 17)
        .map(|a| a.replace('_', ":"))
}

/// A device BlueZ knows.
#[derive(Debug, Clone)]
pub(crate) struct DeviceInfo {
    pub path: String,
    pub address: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
    pub trusted: bool,
    pub uuids: Vec<String>,
    /// Battery charge in percent (`org.bluez.Battery1`), when BlueZ knows it.
    pub battery: Option<u8>,
}

/// Every BlueZ device object below `prefix` (an adapter path such as
/// `/org/bluez/hci0/`, or `/org/bluez/` for all adapters).
pub(crate) async fn managed_devices(
    conn: &Connection,
    prefix: &str,
) -> ServiceResult<Vec<DeviceInfo>> {
    let objects: HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedVariant>>> =
        bounded(COMMAND_TIMEOUT, WHAT, async {
            let om = Proxy::new(conn, BLUEZ, ROOT, OBJECT_MANAGER)
                .await
                .map_err(bus_error)?;
            om.call("GetManagedObjects", &()).await.map_err(bus_error)
        })
        .await?;
    let mut out = Vec::new();
    for (path, ifaces) in &objects {
        let path = path.as_str();
        if !path.starts_with(prefix) {
            continue;
        }
        let Some(props) = ifaces.get(DEVICE_IFACE) else {
            continue;
        };
        let Some(address) = prop_str(props, "Address").or_else(|| address_of_path(path)) else {
            continue;
        };
        let name = prop_str(props, "Alias")
            .filter(|s| !s.is_empty())
            .or_else(|| prop_str(props, "Name").filter(|s| !s.is_empty()))
            .unwrap_or_else(|| address.clone());
        out.push(DeviceInfo {
            path: path.to_owned(),
            address,
            name,
            paired: flag(props, "Paired"),
            connected: flag(props, "Connected"),
            trusted: flag(props, "Trusted"),
            uuids: props
                .get("UUIDs")
                .and_then(|v| Vec::<String>::try_from(v.clone()).ok())
                .unwrap_or_default(),
            battery: ifaces
                .get(BATTERY_IFACE)
                .and_then(|p| p.get("Percentage"))
                .and_then(|v| u8::try_from(v).ok()),
        });
    }
    Ok(out)
}

/// The connected phone (the device offering the Hands-Free Audio Gateway
/// service) on `adapter_prefix` (`/org/bluez/hci0/`), if BlueZ reports one.
/// With several candidates the lowest address wins, so the answer is the same
/// on every poll.
pub(crate) async fn connected_phone(
    system: &Connection,
    adapter_prefix: &str,
) -> ServiceResult<Option<DeviceInfo>> {
    let devices = managed_devices(system, adapter_prefix).await?;
    Ok(devices
        .into_iter()
        .filter(|d| d.connected && d.uuids.iter().any(|u| u.eq_ignore_ascii_case(HFP_AG_UUID)))
        .min_by(|a, b| a.address.cmp(&b.address)))
}

fn flag(props: &HashMap<String, OwnedVariant>, key: &str) -> bool {
    props
        .get(key)
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

/// Reads one property through `org.freedesktop.DBus.Properties.Get`.
async fn get_prop(conn: &Connection, path: &str, iface: &str, name: &str) -> Option<OwnedVariant> {
    bounded(COMMAND_TIMEOUT, WHAT, async {
        let props = Proxy::new(conn, BLUEZ, path.to_owned(), PROPERTIES)
            .await
            .map_err(bus_error)?;
        props
            .call::<_, _, OwnedVariant>("Get", &(iface, name))
            .await
            .map_err(bus_error)
    })
    .await
    .ok()
}

/// Writes one property through `org.freedesktop.DBus.Properties.Set`.
async fn set_prop(
    conn: &Connection,
    path: &str,
    iface: &str,
    name: &str,
    value: OwnedVariant,
) -> ServiceResult<()> {
    bounded(COMMAND_TIMEOUT, WHAT, async {
        let props = Proxy::new(conn, BLUEZ, path.to_owned(), PROPERTIES)
            .await
            .map_err(bus_error)?;
        props
            .call_method("Set", &(iface, name, value))
            .await
            .map(|_| ())
            .map_err(bus_error)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_paths_round_trip_the_address() {
        let p = device_path("/org/bluez/hci0", "AA:BB:CC:DD:EE:01");
        assert_eq!(p, "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01");
        assert_eq!(address_of_path(&p).as_deref(), Some("AA:BB:CC:DD:EE:01"));
        assert_eq!(address_of_path("/org/bluez/hci0"), None);
    }
}
