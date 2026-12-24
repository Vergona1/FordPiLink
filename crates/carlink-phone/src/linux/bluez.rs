//! BlueZ on the system bus: the pairing agent, the discoverable window, the
//! phone list, trust and HFP reconnects (spec 06 section 4.4).
//!
//! The agent answers `RequestConfirmation` by asking the owner through the
//! pairing state (a six-digit code on the car screen); an unanswered code is
//! rejected after [`crate::pairing::PASSKEY_TIMEOUT_MS`]. Pairing requests are
//! only accepted while the window is open, except for devices already trusted.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use carlink_core::config::PhoneConfig;
use carlink_core::ipc::PairingState;
use carlink_core::task::keep_running;
use carlink_core::time::mono_ms;
use carlink_core::{EventBus, ServiceError, ServiceResult, Shutdown, ToastLevel};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, interval};
use zbus::wire::{ObjectPath, OwnedObjectPath, OwnedVariant, Str};
use zbus::{Connection, Proxy, interface};

use super::pipewire::prop_str;
use super::{HFP_AG_UUID, HfpLink, bounded, bus_error, name_owner};
use crate::PairingCommand;
use crate::once::Outage;
use crate::pairing::PairingMachine;
use crate::reconnect::{self, KnownPhone, Outcome, Reconnect, outcome_of};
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
const RETRY: Duration = Duration::from_secs(2);
/// Longest the whole set-up (agent registration, adapter properties) may take.
const SETUP_TIMEOUT: Duration = Duration::from_secs(10);
/// The service in the text of a timeout.
const WHAT: &str = "BlueZ";
/// A phone that shows no sign of life for this long is away. A little more
/// than the page timeout of the kernel (5.12 s), after which BlueZ answers.
const PAGE_LIMIT: Duration = Duration::from_secs(6);
/// Longest one hands-free connect request may take once the phone is there.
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

/// Starts the pairing actor. It reconnects to BlueZ by itself. `link` comes
/// from the call backend; while hands-free is down the actor asks BlueZ to
/// connect a phone. After a panic it starts from nothing.
pub(crate) fn spawn(
    cfg: PhoneConfig,
    commands: mpsc::Receiver<PairingCommand>,
    state: watch::Sender<PairingState>,
    link: watch::Receiver<HfpLink>,
    events: EventBus,
    shutdown: Shutdown,
) {
    // There is one receiver, so it stays outside of what is started again.
    let commands = Arc::new(Mutex::new(commands));
    let stop = shutdown.clone();
    tokio::spawn(keep_running("Bluetooth", shutdown, move || {
        let (cfg, commands) = (cfg.clone(), Arc::clone(&commands));
        let (state, link) = (state.clone(), link.clone());
        let (events, stop) = (events.clone(), stop.clone());
        async move {
            let mut commands = commands.lock().await;
            run(cfg, &mut commands, state, link, events, stop).await;
        }
    }));
}

async fn run(
    cfg: PhoneConfig,
    commands: &mut mpsc::Receiver<PairingCommand>,
    state: watch::Sender<PairingState>,
    link: watch::Receiver<HfpLink>,
    events: EventBus,
    mut shutdown: Shutdown,
) {
    let mut outage = Outage::default();
    let last_phone = reconnect::last_phone_path(&cfg.contacts_cache_path);
    let path = last_phone.clone();
    let last = tokio::task::spawn_blocking(move || reconnect::load_last(&path))
        .await
        .ok()
        .flatten();
    let mut reconnect = Reconnect::new(cfg.reconnect_interval_s, last);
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
                    link: link.clone(),
                    events: events.clone(),
                    last_phone: last_phone.clone(),
                    reconnect: &mut reconnect,
                    attempts: JoinSet::new(),
                };
                // The adapter is there (again): the phone may be called at once.
                actor.reconnect.restart();
                tracing::info!("BlueZ pairing agent registered");
                if actor.serve(commands, &mut shutdown).await == Exit::Shutdown {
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
        if !pause_and_refuse(RETRY, commands, &mut shutdown).await {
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
    power_on(&conn, &adapter).await?;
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

async fn power_on(conn: &Connection, adapter: &str) -> ServiceResult<()> {
    let on = OwnedVariant::from(true);
    set_prop(conn, adapter, ADAPTER_IFACE, "Powered", on).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exit {
    Shutdown,
    Lost,
}

struct Actor<'a> {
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
    /// The hands-free link (written by the call backend).
    link: watch::Receiver<HfpLink>,
    events: EventBus,
    /// File with the address of the phone that was connected last.
    last_phone: PathBuf,
    reconnect: &'a mut Reconnect,
    /// The connect request in flight; one at a time.
    attempts: JoinSet<(DeviceInfo, Outcome)>,
}

impl Actor<'_> {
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
                if result.is_ok() && self.reconnect.forget(&address) {
                    self.remember(None).await;
                }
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
                let trusted = device_flag(&self.conn, &device, "Trusted").await;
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
            self.keep_powered().await?;
            self.refresh_devices().await?;
        }
        while let Some(ended) = self.attempts.try_join_next() {
            let Ok((phone, outcome)) = ended else {
                continue;
            };
            if self.reconnect.ended(&phone.address, outcome, now) {
                tracing::warn!("a phone no longer accepts the pairing; it has to be paired again");
                self.events.toast(
                    ToastLevel::Warning,
                    format!(
                        "{} no longer knows this car. Remove it here and on the phone, and pair again.",
                        phone.name
                    ),
                );
            }
        }
        // Reconnects are driven by the hands-free link, not by BlueZ's
        // "Connected" flag: a phone connected only for PBAP never gets HFP.
        let link = self.link.borrow_and_update().clone();
        if link.up {
            // The next outage starts the schedule again, right away.
            if self.reconnect.link_up(link.address.as_deref()) {
                self.remember(link.address).await;
            }
        } else if self.cfg.auto_connect
            && self.attempts.is_empty()
            && !self.machine.is_open(now_ms)
            && self.reconnect.due(now)
        {
            self.call_a_phone(now).await?;
        }
        Ok(())
    }

    /// Starts one hands-free connect attempt in its own task. It ends with the
    /// actor.
    async fn call_a_phone(&mut self, now: Instant) -> ServiceResult<()> {
        let mut devices = managed_devices(&self.conn, &self.adapter_prefix()).await?;
        // Other paired devices, such as an OBD-II adapter, have no hands-free.
        // An empty list only means that BlueZ has not asked the phone yet.
        devices.retain(|d| d.paired && (d.uuids.is_empty() || d.is_phone()));
        let phones: Vec<KnownPhone> = devices
            .iter()
            .map(|d| KnownPhone {
                address: d.address.clone(),
                connected: d.connected,
            })
            .collect();
        let Some(address) = self.reconnect.pick(now, &phones) else {
            return Ok(());
        };
        if let Some(phone) = devices.into_iter().find(|d| d.address == address) {
            let conn = self.conn.clone();
            let link = self.link.clone();
            self.attempts.spawn(async move {
                let outcome = attempt(&conn, &phone, link).await;
                (phone, outcome)
            });
        }
        Ok(())
    }

    async fn remember(&self, address: Option<String>) {
        let path = self.last_phone.clone();
        let save = move || reconnect::save_last(&path, address.as_deref());
        let _ = tokio::task::spawn_blocking(save).await;
    }

    /// Powers the adapter on again when something switched it off. Errors when
    /// it is gone; the set-up then waits for it.
    async fn keep_powered(&mut self) -> ServiceResult<()> {
        let powered = get_prop(&self.conn, &self.adapter, ADAPTER_IFACE, "Powered")
            .await
            .and_then(|v| bool::try_from(v).ok())
            .ok_or_else(|| ServiceError::unavailable("the Bluetooth adapter is gone"))?;
        if !powered {
            power_on(&self.conn, &self.adapter).await?;
            tracing::info!("Bluetooth was off; switched on");
            self.reconnect.restart();
        }
        Ok(())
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
        if newly_paired {
            self.reconnect.restart();
        }
        if newly_paired && self.machine.is_open(mono_ms()) {
            tracing::info!("phone paired; closing the pairing window");
            self.close_window().await;
        }
        self.publish();
        Ok(())
    }
}

/// Asks BlueZ to connect the HFP profile of one phone. A phone that is away
/// costs [`PAGE_LIMIT`]; one that is connecting gets [`CONNECT_TIMEOUT`]. Ends
/// early when another phone has hands-free. Errors are logged at debug by name
/// only.
async fn attempt(conn: &Connection, phone: &DeviceInfo, link: watch::Receiver<HfpLink>) -> Outcome {
    let Ok(device) = Proxy::new(conn, BLUEZ, phone.path.clone(), DEVICE_IFACE).await else {
        return Outcome::Away;
    };
    let args = (HFP_AG_UUID,);
    let request = device.call_method("ConnectProfile", &args);
    let paged = async {
        tokio::time::sleep(PAGE_LIMIT).await;
        if device_flag(conn, &phone.path, "Connected").await {
            tokio::time::sleep(CONNECT_TIMEOUT.saturating_sub(PAGE_LIMIT)).await;
        }
    };
    tokio::select! {
        answer = request => match answer {
            Ok(_) => {
                tracing::info!("hands-free connect requested");
                return Outcome::Reached;
            }
            Err(zbus::Error::MethodError(name, message, _)) => {
                tracing::debug!(error = %name.as_str(), "hands-free connect failed");
                return outcome_of(name.as_str(), message.as_deref().unwrap_or_default());
            }
            Err(e) => {
                tracing::debug!(error = %e, "hands-free connect failed");
                return Outcome::Away;
            }
        },
        () = paged => tracing::debug!("hands-free connect timed out"),
        () = other_phone_up(link, &phone.address) => {}
    }
    // BlueZ goes on with the request unless it is told to stop, and the next
    // phone would have to wait for it.
    if !device_flag(conn, &phone.path, "Connected").await {
        let _ = bounded(COMMAND_TIMEOUT, WHAT, async {
            device
                .call_method("Disconnect", &())
                .await
                .map_err(bus_error)
        })
        .await;
    }
    Outcome::Away
}

/// Resolves once a phone other than `address` has hands-free.
async fn other_phone_up(mut link: watch::Receiver<HfpLink>, address: &str) {
    let other = |l: &HfpLink| l.up && l.address.as_deref().is_some_and(|a| a != address);
    if link.wait_for(other).await.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn device_flag(conn: &Connection, device_path: &str, name: &str) -> bool {
    get_prop(conn, device_path, DEVICE_IFACE, name)
        .await
        .and_then(|v| bool::try_from(&v).ok())
        .unwrap_or(false)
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

impl DeviceInfo {
    /// Offers the Hands-Free Audio Gateway service.
    fn is_phone(&self) -> bool {
        self.uuids
            .iter()
            .any(|u| u.eq_ignore_ascii_case(HFP_AG_UUID))
    }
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
        .filter(|d| d.connected && d.is_phone())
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
