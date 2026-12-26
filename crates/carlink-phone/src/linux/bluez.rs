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

use carlink_core::config::{CurrentConfig, PhoneConfig};
use carlink_core::ipc::PairingState;
use carlink_core::patience::{Patience, Say};
use carlink_core::task::keep_running;
use carlink_core::time::mono_ms;
use carlink_core::{CoreEvent, EventBus, ServiceError, ServiceResult, Shutdown, ToastLevel};
use futures_util::StreamExt;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, interval};
use zbus::message::Type;
use zbus::wire::{ObjectPath, OwnedObjectPath, OwnedVariant, Str};
use zbus::{Connection, MatchRule, MessageStream, Proxy, interface};

use super::pipewire::prop_str;
use super::{HFP_AG_UUID, HfpLink, bounded, bus_error, name_owner};
use crate::PairingCommand;
use crate::once::Outage;
use crate::pairing::PairingMachine;
use crate::reconnect::{
    self, CarWatch, KnownPhone, Outcome, Reconnect, Tell, outcome_of, wants_bluetooth,
};
use crate::service::COMMAND_TIMEOUT;

pub(super) const BLUEZ: &str = "org.bluez";
pub(super) const ROOT: &str = "/";
const BLUEZ_ROOT: &str = "/org/bluez";
const ADAPTER_IFACE: &str = "org.bluez.Adapter1";
pub(super) const DEVICE_IFACE: &str = "org.bluez.Device1";
const BATTERY_IFACE: &str = "org.bluez.Battery1";
const AGENT_MANAGER_IFACE: &str = "org.bluez.AgentManager1";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
pub(super) const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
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
/// The phone ended the connection, not the distance to it. BlueZ 5.82
/// gives no reason; there a second end right after our call back counts.
const ENDED_BY_PHONE: &str = "org.bluez.Reason.Remote";
/// A link that ends sooner than this failed; nobody disconnected it.
const SETTLED: Duration = Duration::from_secs(10);
/// The end of hands-free and that of the connection are reported this close
/// together.
const SAME_END: Duration = Duration::from_secs(5);
/// A link that came back this soon was called back by us, with the phone near.
const CALLED_BACK: Duration = Duration::from_secs(30);
/// Ended again within this time, somebody does not want it.
const UNWANTED: Duration = Duration::from_secs(60);
/// The answer to pairing while Bluetooth is switched off.
const SWITCHED_OFF: &str = "Bluetooth is switched off in Settings";
/// Said once when the phone keeps turning us down. That it is the truck is likely, not
/// known.
const TURNED_DOWN: &str = "Your iPhone refuses calls here. See Settings, iPhone";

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

/// The last hands-free link: whose it was, and when it began and ended.
#[derive(Debug)]
struct LastLink {
    address: String,
    since: Instant,
    ended: Option<Instant>,
    /// When the working link of the same phone before this one ended.
    before: Option<Instant>,
}

impl LastLink {
    /// The link of `address` that follows `last`.
    fn new(address: &str, now: Instant, last: Option<&Self>) -> Self {
        let before = last
            .filter(|last| last.address == address)
            .filter(|last| last.ends_with(address, last.ended.unwrap_or(now)))
            .and_then(|last| last.ended);
        Self {
            address: address.to_owned(),
            since: now,
            ended: None,
            before,
        }
    }

    /// `true` when the phone was disconnected, called back, and disconnected again.
    fn unwanted(&self) -> bool {
        let (Some(before), Some(ended)) = (self.before, self.ended) else {
            return false;
        };
        self.since.saturating_duration_since(before) <= CALLED_BACK
            && ended.saturating_duration_since(self.since) <= UNWANTED
    }

    /// `true` when `address` going away now ends a link that worked.
    fn ends_with(&self, address: &str, now: Instant) -> bool {
        let end = self.ended.unwrap_or(now);
        self.address == address
            && end.saturating_duration_since(self.since) >= SETTLED
            && now.saturating_duration_since(end) <= SAME_END
    }
}

/// Starts the pairing actor. It reconnects to BlueZ by itself. `link` comes
/// from the call backend; while hands-free is down the actor asks BlueZ to
/// connect a phone. After a panic it starts from nothing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn(
    cfg: PhoneConfig,
    settings: CurrentConfig,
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
        let settings = settings.clone();
        let (state, link) = (state.clone(), link.clone());
        let (events, stop) = (events.clone(), stop.clone());
        async move {
            let mut commands = commands.lock().await;
            run(cfg, settings, &mut commands, state, link, events, stop).await;
        }
    }));
}

async fn run(
    cfg: PhoneConfig,
    settings: CurrentConfig,
    commands: &mut mpsc::Receiver<PairingCommand>,
    state: watch::Sender<PairingState>,
    link: watch::Receiver<HfpLink>,
    events: EventBus,
    mut shutdown: Shutdown,
) {
    let mut outage = Outage::default();
    let mut patience = Patience::new(super::PATIENCE);
    let mut car_events = events.subscribe();
    let mut car = CarWatch::default();
    let last_phone = reconnect::last_phone_path(&cfg.contacts_cache_path);
    let path = last_phone.clone();
    let last = tokio::task::spawn_blocking(move || reconnect::load_last(&path))
        .await
        .ok()
        .flatten();
    let mut reconnect = Reconnect::new(cfg.reconnect_interval_s, last);
    let told_file = reconnect::told_path(&cfg.contacts_cache_path);
    let path = told_file.clone();
    let told = tokio::task::spawn_blocking(move || reconnect::load_told(&path)).await;
    reconnect.set_told(told.unwrap_or_default());
    loop {
        if shutdown.is_triggered() {
            return;
        }
        let ready = tokio::select! {
            r = bounded(SETUP_TIMEOUT, WHAT, setup(&cfg, &settings, &mut car, &link)) => r,
            _ = shutdown.wait() => return,
        };
        match ready {
            Ok((on, conn, owner, agent_rx, [goodbyes, changes])) => {
                outage.clear();
                patience.over();
                let now = settings.get();
                let mut actor = Actor {
                    cfg: cfg.clone(),
                    settings: settings.clone(),
                    bluetooth: on,
                    auto_connect: now.phone.auto_connect,
                    car_events: &mut car_events,
                    car: &mut car,
                    goodbyes,
                    changes,
                    last_link: None,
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
                    told_file: told_file.clone(),
                    by_hand: false,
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
            Err(e) => match patience.failed(outage.is_news(&e.to_string())) {
                Say::Info => tracing::info!(error = %e, "BlueZ is not there yet; trying again"),
                Say::Quiet => tracing::debug!(error = %e, "BlueZ not available"),
                Say::Warn => tracing::warn!(
                    error = %e,
                    adapter = %cfg.adapter,
                    "BlueZ not available; pairing and reconnects are off until it answers. Check \
                     that bluetooth.service runs, that Bluetooth is not blocked (rfkill), and \
                     phone.adapter"
                ),
            },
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
        PairingCommand::Start { reply }
        | PairingCommand::Cancel { reply }
        | PairingCommand::Connect { reply } => {
            let _ = reply.send(err());
        }
        PairingCommand::Confirm { reply, .. } | PairingCommand::Forget { reply, .. } => {
            let _ = reply.send(err());
        }
    }
}

/// Connects to BlueZ, exports the agent and registers it as the default. Also
/// returns whether Bluetooth is on now, and the unique bus name of the daemon that
/// holds the registration.
async fn setup(
    cfg: &PhoneConfig,
    settings: &CurrentConfig,
    car: &mut CarWatch,
    link: &watch::Receiver<HfpLink>,
) -> ServiceResult<(
    bool,
    Connection,
    String,
    mpsc::Receiver<AgentRequest>,
    [MessageStream; 2],
)> {
    let conn = Connection::system().await.map_err(bus_error)?;
    let (tx, agent_rx) = mpsc::channel(4);
    conn.object_server()
        .at(AGENT_PATH, Agent { tx })
        .await
        .map_err(bus_error)?;

    // The first call may start bluetoothd through the bus; asking for the owner
    // of a name does not. The owner is read before anything is registered, so a
    // restart in between shows up as a difference later.
    let devices = managed_devices(&conn, BLUEZ_ROOT).await?;
    let now = Instant::now();
    if devices.iter().any(|d| d.connected && d.paired) {
        // Started anew during a drive: switching off would end a call.
        car.phone_is_here(now);
    }
    car.note_call(link.borrow().in_call, now);
    let powered = wants_bluetooth(&settings.get().phone, car, false, now);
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
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .path_namespace(adapter.as_str())
        .interface(DEVICE_IFACE)
        .member("Disconnected")
        .build()
        .map_err(bus_error)?;
    let goodbyes = MessageStream::for_match_rule(rule, &conn, None)
        .await
        .map_err(bus_error)?;
    // BlueZ 5.82 does not send that one yet, but says for each device that it is gone.
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .path_namespace(adapter.as_str())
        .interface(PROPERTIES)
        .member("PropertiesChanged")
        .arg(0, DEVICE_IFACE)
        .build()
        .map_err(bus_error)?;
    let changes = MessageStream::for_match_rule(rule, &conn, None)
        .await
        .map_err(bus_error)?;
    set_power(&conn, &adapter, powered).await?;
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
    Ok((powered, conn, owner, agent_rx, [goodbyes, changes]))
}

async fn set_power(conn: &Connection, adapter: &str, on: bool) -> ServiceResult<()> {
    let on = OwnedVariant::from(on);
    set_prop(conn, adapter, ADAPTER_IFACE, "Powered", on).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exit {
    Shutdown,
    Lost,
}

struct Actor<'a> {
    cfg: PhoneConfig,
    /// The switches of the Settings screen, and what of them is in effect.
    settings: CurrentConfig,
    bluetooth: bool,
    auto_connect: bool,
    car_events: &'a mut broadcast::Receiver<CoreEvent>,
    car: &'a mut CarWatch,
    /// Phones that disconnect, with the reason.
    goodbyes: MessageStream,
    /// Changes of the devices, for the log.
    changes: MessageStream,
    last_link: Option<LastLink>,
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
    /// File with the phones whose owner was told that they turn the link down.
    told_file: PathBuf,
    /// One round was asked for by hand, also when phones are not called by themselves.
    by_hand: bool,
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
                event = self.car_events.recv() => match event {
                    Ok(CoreEvent::Link(link)) => {
                        let up = link.phase.is_session_up();
                        if self.link.borrow().in_call {
                            tracing::info!(phase = ?link.phase, "car link during a call");
                        }
                        if self.car.started(up, Instant::now()) {
                            tracing::info!("the car is there; calling the phones");
                            self.reconnect.start_over();
                        }
                    }
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    // Only while everything stops.
                    Err(RecvError::Closed) => return Exit::Shutdown,
                },
                goodbye = self.goodbyes.next() => match goodbye {
                    Some(Ok(message)) => self.goodbye(&message),
                    Some(Err(_)) => {}
                    None => return Exit::Lost,
                },
                change = self.changes.next() => match change {
                    Some(Ok(message)) => self.note_change(&message),
                    Some(Err(_)) => {}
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

    /// Logs when a device comes or goes, to be laid beside the times of a call.
    fn note_change(&self, message: &zbus::Message) {
        let body = message.body();
        let Ok((_, changed, _)) =
            body.deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
        else {
            return;
        };
        let Some(connected) = changed
            .get("Connected")
            .and_then(|v| bool::try_from(v).ok())
        else {
            return;
        };
        let header = message.header();
        let address = header.path().and_then(|p| address_of_path(p.as_str()));
        let link = self.link.borrow();
        tracing::info!(
            connected,
            has_the_calls = address.is_some() && address == link.address,
            in_call = link.in_call,
            "Bluetooth device"
        );
    }

    /// A phone its owner disconnected is not called back.
    fn goodbye(&mut self, message: &zbus::Message) {
        let Ok((reason, _)) = message.body().deserialize::<(String, String)>() else {
            return;
        };
        let header = message.header();
        let Some(address) = header
            .path()
            .and_then(|path| address_of_path(path.as_str()))
        else {
            return;
        };
        let in_call = self.link.borrow().in_call;
        tracing::info!(reason = %reason, in_call, "a phone disconnected");
        if in_call {
            // Nobody disconnects a phone in the middle of a call.
            return;
        }
        let worked = self
            .last_link
            .as_ref()
            .is_some_and(|link| link.ends_with(&address, Instant::now()));
        if reason == ENDED_BY_PHONE && worked {
            tracing::info!("it was disconnected on the phone; not called until the car starts");
            self.reconnect.hold(&address);
        }
    }

    /// Takes over the switches of the Settings screen.
    async fn follow_settings(&mut self, now: Instant) {
        let cfg = self.settings.get();
        let pairing = self.machine.is_open(mono_ms());
        let in_call = self.link.borrow().in_call;
        self.car.note_call(in_call, now);
        let on = wants_bluetooth(&cfg.phone, self.car, pairing, now);
        if self.bluetooth != on {
            self.bluetooth = on;
            self.next_devices = now;
            if !self.bluetooth {
                self.close_window().await;
                self.attempts.abort_all();
            }
        }
        if self.auto_connect != cfg.phone.auto_connect {
            self.auto_connect = cfg.phone.auto_connect;
            self.reconnect.start_over();
        }
    }

    async fn command(&mut self, cmd: PairingCommand) {
        match cmd {
            PairingCommand::Start { reply } if !self.settings.get().phone.bluetooth => {
                let _ = reply.send(Err(ServiceError::unavailable(SWITCHED_OFF)));
            }
            PairingCommand::Start { reply } => {
                let seconds = self.cfg.pairing_timeout_s;
                // Away from the car it is off; pairing at home must still work.
                let result = match self.switch_on().await {
                    Ok(()) => self.set_window(true, seconds).await,
                    Err(e) => Err(e),
                };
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
            PairingCommand::Connect { reply } if !self.settings.get().phone.bluetooth => {
                let _ = reply.send(Err(ServiceError::unavailable(SWITCHED_OFF)));
            }
            PairingCommand::Connect { reply } => {
                let result = self.switch_on().await;
                self.reconnect.ask_now(Instant::now());
                self.by_hand = true;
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

    async fn switch_on(&mut self) -> ServiceResult<()> {
        if !self.bluetooth {
            set_power(&self.conn, &self.adapter, true).await?;
            self.bluetooth = true;
        }
        Ok(())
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
        self.follow_settings(now).await;
        if now >= self.next_devices {
            self.next_devices = now + DEVICES_EVERY;
            self.check_owner().await?;
            self.keep_powered().await?;
            self.refresh_devices().await?;
        }
        let told = self.reconnect.told().clone();
        while let Some(ended) = self.attempts.try_join_next() {
            let Ok((phone, outcome)) = ended else {
                continue;
            };
            match self.reconnect.ended(&phone.address, outcome, now) {
                Some(Tell::PairAgain) => {
                    tracing::warn!(
                        "a phone no longer accepts the pairing; it has to be paired again"
                    );
                    self.events.toast(
                        ToastLevel::Warning,
                        format!("Pair {} again in Settings", phone.name),
                    );
                }
                Some(Tell::TurnedDown) => {
                    tracing::warn!(
                        "a phone that is near keeps turning the hands-free link down; it is \
                         asked less often now. Another car kit may have its calls"
                    );
                    // It comes only once, so a map in front must not hide it.
                    self.events.toast(ToastLevel::Warning, TURNED_DOWN);
                }
                None => {}
            }
        }
        if self
            .machine
            .set_turned_down(self.reconnect.is_turned_down())
        {
            self.publish();
        }
        // Reconnects are driven by the hands-free link, not by BlueZ's
        // "Connected" flag: a phone connected only for PBAP never gets HFP.
        let link = self.link.borrow_and_update().clone();
        self.note_link(&link, now);
        // Another phone that is up does not bring the call back.
        let calls_for_lost = link.in_call && (!link.up || link.lost.is_some());
        if link.up && !calls_for_lost {
            self.by_hand = false;
            // The next outage starts the schedule again, right away.
            if self.reconnect.link_up(link.address.as_deref()) {
                self.remember(link.address).await;
            }
        } else if (self.auto_connect || self.by_hand || link.in_call)
            && self.bluetooth
            && self.attempts.is_empty()
            && !self.machine.is_open(now_ms)
            && self.reconnect.due(now)
        {
            self.by_hand = false;
            self.call_a_phone(now, &link).await?;
        }
        if *self.reconnect.told() != told {
            let (path, told) = (self.told_file.clone(), self.reconnect.told().clone());
            let _ = tokio::task::spawn_blocking(move || reconnect::save_told(&path, &told)).await;
        }
        Ok(())
    }

    fn note_link(&mut self, link: &HfpLink, now: Instant) {
        let address = link.address.as_deref().filter(|_| link.up);
        match (&mut self.last_link, address) {
            (Some(last), Some(address)) if last.address == address && last.ended.is_none() => {}
            (_, Some(address)) => {
                self.last_link = Some(LastLink::new(address, now, self.last_link.as_ref()));
            }
            (Some(last), None) => {
                if last.ended.is_none() {
                    last.ended = Some(now);
                    if last.unwanted() && !link.in_call {
                        tracing::info!(
                            "a phone was disconnected twice; not called until the car starts"
                        );
                        let address = last.address.clone();
                        self.reconnect.hold(&address);
                    }
                }
            }
            (None, None) => {}
        }
    }

    /// Starts one hands-free connect attempt in its own task. It ends with the
    /// actor.
    async fn call_a_phone(&mut self, now: Instant, up: &HfpLink) -> ServiceResult<()> {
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
        let picked = if up.in_call {
            let lost = up.lost.as_deref();
            self.reconnect.pick_for_call(now, &phones, lost)
        } else {
            self.reconnect.pick(now, &phones)
        };
        let Some(address) = picked else {
            return Ok(());
        };
        let for_call = up.in_call;
        if let Some(phone) = devices.into_iter().find(|d| d.address == address) {
            let conn = self.conn.clone();
            let link = self.link.clone();
            self.attempts.spawn(async move {
                let outcome = attempt(&conn, &phone, link, for_call).await;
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

    /// Keeps the adapter as the setting says, also when something else switched
    /// it. Errors when it is gone; the set-up then waits for it.
    async fn keep_powered(&mut self) -> ServiceResult<()> {
        let powered = get_prop(&self.conn, &self.adapter, ADAPTER_IFACE, "Powered")
            .await
            .and_then(|v| bool::try_from(v).ok())
            .ok_or_else(|| ServiceError::unavailable("the Bluetooth adapter is gone"))?;
        if powered != self.bluetooth {
            set_power(&self.conn, &self.adapter, self.bluetooth).await?;
            tracing::info!(on = self.bluetooth, "Bluetooth switched");
            self.reconnect.start_over();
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
/// early when another phone has hands-free, but not when it is asked `for_call`. Errors
/// are logged at debug by name only.
async fn attempt(
    conn: &Connection,
    phone: &DeviceInfo,
    link: watch::Receiver<HfpLink>,
    for_call: bool,
) -> Outcome {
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
                let message = message.as_deref().unwrap_or_default();
                let outcome = outcome_of(name.as_str(), message);
                tracing::debug!(error = %name.as_str(), message, ?outcome, "hands-free connect failed");
                return outcome;
            }
            Err(e) => {
                tracing::debug!(error = %e, "hands-free connect failed");
                return Outcome::Away;
            }
        },
        () = paged => tracing::debug!("hands-free connect timed out"),
        () = other_phone_up(link, &phone.address), if !for_call => {}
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
/// service) on `adapter_prefix` (`/org/bluez/hci0/`), if BlueZ reports one: the one with
/// `address`, when that is known.
/// With several candidates the lowest address wins, so the answer is the same
/// on every poll.
pub(crate) async fn connected_phone(
    system: &Connection,
    adapter_prefix: &str,
    address: Option<&str>,
) -> ServiceResult<Option<DeviceInfo>> {
    let devices = managed_devices(system, adapter_prefix).await?;
    Ok(devices
        .into_iter()
        .filter(|d| d.connected && d.is_phone())
        .filter(|d| address.is_none_or(|a| d.address.eq_ignore_ascii_case(a)))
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
pub(super) async fn set_prop(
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
    fn only_a_link_that_worked_can_be_disconnected_on_purpose() {
        let start = Instant::now();
        let s = |s: u64| start + Duration::from_secs(s);
        let mut link = LastLink::new("AA:BB:CC:DD:EE:01", s(0), None);
        assert!(
            !link.ends_with("AA:BB:CC:DD:EE:01", s(3)),
            "it just came up"
        );
        assert!(link.ends_with("AA:BB:CC:DD:EE:01", s(60)));
        assert!(!link.ends_with("AA:BB:CC:DD:EE:02", s(60)));
        link.ended = Some(s(60));
        assert!(link.ends_with("AA:BB:CC:DD:EE:01", s(62)));
        assert!(!link.ends_with("AA:BB:CC:DD:EE:01", s(90)), "another end");

        // Called back and ended again: nobody wants it.
        let mut again = LastLink::new("AA:BB:CC:DD:EE:01", s(65), Some(&link));
        again.ended = Some(s(75));
        assert!(again.unwanted());
        again.ended = Some(s(600));
        assert!(!again.unwanted(), "it was in use");
        // It came back later, or the first one never worked.
        let mut later = LastLink::new("AA:BB:CC:DD:EE:01", s(300), Some(&link));
        later.ended = Some(s(310));
        assert!(!later.unwanted());
        link.ended = Some(s(4));
        let mut first = LastLink::new("AA:BB:CC:DD:EE:01", s(8), Some(&link));
        first.ended = Some(s(12));
        assert!(!first.unwanted());
    }

    #[test]
    fn device_paths_round_trip_the_address() {
        let p = device_path("/org/bluez/hci0", "AA:BB:CC:DD:EE:01");
        assert_eq!(p, "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01");
        assert_eq!(address_of_path(&p).as_deref(), Some("AA:BB:CC:DD:EE:01"));
        assert_eq!(address_of_path("/org/bluez/hci0"), None);
    }
}
