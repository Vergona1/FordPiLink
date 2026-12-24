//! PipeWire native telephony: `org.pipewire.Telephony` on the session bus
//! (spec 06 section 4.5). Objects: `/org/pipewire/Telephony/agN` implements
//! `AudioGateway1` (one per connected phone); `.../agN/callM` implements `Call1`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::{ServiceError, ServiceResult};
use tokio::sync::Mutex;
use zbus::message::Type;
use zbus::wire::{OwnedObjectPath, OwnedVariant};
use zbus::{Connection, MatchRule, MessageStream, Proxy};

use super::bluez::{DeviceInfo, connected_phone};
use super::{Session, bounded, bus_error, name_has_owner, wait_for_signals};
use crate::hfp::{
    HfpSnapshot, PhoneLevels, PhoneLink, RemoteCall, RemoteState, level_from_percent,
    telephony_refusal,
};
use crate::once::SeenOnce;
use crate::service::reject_then_end;

const SERVICE: &str = "org.pipewire.Telephony";
const ROOT: &str = "/org/pipewire/Telephony";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const GATEWAY: &str = "org.pipewire.Telephony.AudioGateway1";
const CALL: &str = "org.pipewire.Telephony.Call1";

/// PipeWire's error for a request the calls do not allow right now.
const INVALID_STATE: &str = "org.pipewire.Telephony.Error.InvalidState";
/// Longest BlueZ may take to name the phone. Well below the limit of a whole
/// snapshot, so a wedged bluetoothd does not take call control down with it.
const PHONE_TIMEOUT: Duration = Duration::from_secs(2);

/// `GetManagedObjects` result: path -> interface -> property -> value.
type Managed = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedVariant>>>;

/// A live connection to the PipeWire telephony service.
pub(crate) struct PipewireSession {
    conn: Connection,
    /// The system bus, for the phone's Bluetooth address (BlueZ). `None` when
    /// it is unavailable; calls still work, call audio cannot be bridged.
    system: Option<Connection>,
    /// `/org/bluez/<adapter>/`, where the phone's device objects live.
    adapter_prefix: String,
    signals: Mutex<MessageStream>,
    /// The first-contact dump has been logged for this session.
    dumped: AtomicBool,
    /// Unknown `State` strings already reported, so each is logged once.
    unknown_states: std::sync::Mutex<SeenOnce>,
    /// The phone as BlueZ last described it, used while BlueZ does not answer.
    last_phone: std::sync::Mutex<Option<DeviceInfo>>,
}

/// Connects when the telephony service is running. `adapter` is the BlueZ
/// adapter name (for example `hci0`) the phone is paired on.
pub(crate) async fn connect(adapter: &str) -> ServiceResult<Arc<dyn Session>> {
    let conn = Connection::session().await.map_err(bus_error)?;
    if !name_has_owner(&conn, SERVICE).await {
        return Err(ServiceError::unavailable(
            "org.pipewire.Telephony is not running",
        ));
    }
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .path_namespace(ROOT)
        .build()
        .map_err(bus_error)?;
    let signals = MessageStream::for_match_rule(rule, &conn, None)
        .await
        .map_err(bus_error)?;
    let system = match Connection::system().await {
        Ok(system) => Some(system),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "system bus not reachable: the phone's address stays unknown, so call audio \
                 cannot be bridged to the car and the phone book is not downloaded"
            );
            None
        }
    };
    tracing::info!("using PipeWire telephony");
    Ok(Arc::new(PipewireSession {
        conn,
        system,
        adapter_prefix: format!("/org/bluez/{adapter}/"),
        signals: Mutex::new(signals),
        dumped: AtomicBool::new(false),
        unknown_states: std::sync::Mutex::new(SeenOnce::default()),
        last_phone: std::sync::Mutex::new(None),
    }))
}

/// The string property `key`, when present and a string.
pub(crate) fn prop_str(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    props
        .get(key)
        .and_then(|v| String::try_from(v.clone()).ok())
}

/// Reports a call state this code does not know, once per distinct value.
pub(crate) fn note_unknown_state(seen: &std::sync::Mutex<SeenOnce>, text: &str) {
    if seen.lock().is_ok_and(|mut seen| seen.first_time(text)) {
        tracing::warn!(state = text, "unknown telephony call state; call ignored");
    }
}

/// The gateway object in use: the one with the smallest object path, so the
/// choice is the same on every poll when two phones are connected.
fn gateway_path(managed: &Managed) -> Option<String> {
    managed
        .iter()
        .filter(|(_, ifaces)| ifaces.contains_key(GATEWAY))
        .map(|(path, _)| path.as_str())
        .min()
        .map(str::to_owned)
}

/// `true` when `gateway` has a call on hold.
fn has_held_call(managed: &Managed, gateway: &str) -> bool {
    let prefix = format!("{gateway}/");
    managed
        .iter()
        .filter(|(path, _)| path.as_str().starts_with(&prefix))
        .filter_map(|(_, ifaces)| ifaces.get(CALL))
        .filter_map(|props| prop_str(props, "State"))
        .any(|text| RemoteState::parse(&text) == Some(RemoteState::Held))
}

/// Maps a failed telephony request; a refusal keeps its meaning.
fn call_error(e: zbus::Error) -> ServiceError {
    match &e {
        zbus::Error::MethodError(name, _, _) => telephony_refusal(name.as_str()),
        _ => None,
    }
    .unwrap_or_else(|| bus_error(e))
}

impl PipewireSession {
    async fn managed(&self) -> ServiceResult<Managed> {
        let om = Proxy::new(&self.conn, SERVICE, ROOT, OBJECT_MANAGER)
            .await
            .map_err(bus_error)?;
        om.call("GetManagedObjects", &()).await.map_err(bus_error)
    }

    /// The gateway object of the phone in use.
    async fn first_gateway(&self) -> ServiceResult<String> {
        let managed = self.managed().await?;
        gateway_path(&managed).ok_or_else(|| ServiceError::unavailable("no phone connected"))
    }

    /// Logs once per session what the service exposes: object paths, interface
    /// names and property keys. Values are not logged (they hold numbers and
    /// names).
    fn dump_first_contact(managed: &Managed) {
        let mut paths: Vec<_> = managed.iter().collect();
        paths.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        for (path, ifaces) in paths {
            let mut detail: Vec<String> = ifaces
                .iter()
                .map(|(iface, props)| {
                    let mut keys: Vec<&str> = props.keys().map(String::as_str).collect();
                    keys.sort_unstable();
                    format!("{iface}[{}]", keys.join(","))
                })
                .collect();
            detail.sort_unstable();
            tracing::info!(object = path.as_str(), ?detail, "telephony object");
        }
    }

    /// The phone on the other end, as BlueZ describes it. A failed read keeps
    /// the last answer: the gateway object says the phone is still there, and
    /// losing its address would stop the call audio.
    async fn phone(&self) -> Option<DeviceInfo> {
        let system = self.system.as_ref()?;
        let read = bounded(
            PHONE_TIMEOUT,
            "BlueZ",
            connected_phone(system, &self.adapter_prefix),
        )
        .await;
        let mut last = self.last_phone.lock().ok()?;
        match read {
            Ok(phone) => *last = phone,
            Err(e) => tracing::debug!(error = %e, "phone details not read; keeping the last ones"),
        }
        last.clone()
    }

    /// Forgets the phone: the next one may be another.
    fn forget_phone(&self) {
        if let Ok(mut last) = self.last_phone.lock() {
            *last = None;
        }
    }

    /// Calls `method` on `path`/`iface`, with an optional string argument.
    async fn invoke(
        &self,
        path: String,
        iface: &'static str,
        method: &'static str,
        arg: Option<&str>,
    ) -> ServiceResult<()> {
        let proxy = Proxy::new(&self.conn, SERVICE, path, iface)
            .await
            .map_err(bus_error)?;
        let result = match arg {
            Some(a) => proxy.call_method(method, &(a,)).await,
            None => proxy.call_method(method, &()).await,
        };
        result.map(|_| ()).map_err(call_error)
    }
}

#[async_trait]
impl Session for PipewireSession {
    async fn snapshot(&self) -> ServiceResult<HfpSnapshot> {
        let managed = self.managed().await?;
        if !self.dumped.swap(true, Ordering::SeqCst) {
            Self::dump_first_contact(&managed);
        }
        let Some(gateway) = gateway_path(&managed) else {
            self.forget_phone();
            return Ok(HfpSnapshot::default());
        };
        // Only the calls of the gateway in use.
        let prefix = format!("{gateway}/");
        let mut calls = BTreeMap::new();
        for (path, ifaces) in &managed {
            let path = path.as_str();
            if !path.starts_with(&prefix) {
                continue;
            }
            let Some(props) = ifaces.get(CALL) else {
                continue;
            };
            let Some(text) = prop_str(props, "State") else {
                continue;
            };
            let Some(state) = RemoteState::parse(&text) else {
                note_unknown_state(&self.unknown_states, &text);
                continue;
            };
            calls.insert(
                path.to_owned(),
                RemoteCall {
                    state,
                    number: prop_str(props, "LineIdentification").filter(|s| !s.is_empty()),
                    name: prop_str(props, "Name").filter(|s| !s.is_empty()),
                },
            );
        }
        let phone = self.phone().await;
        Ok(HfpSnapshot {
            // This service reports no signal strength.
            levels: PhoneLevels {
                signal: None,
                battery: phone
                    .as_ref()
                    .and_then(|p| p.battery)
                    .map(level_from_percent),
            },
            phone: Some(PhoneLink {
                address: phone.as_ref().map(|p| p.address.clone()),
                name: phone.map(|p| p.name),
            }),
            calls,
        })
    }

    async fn changed(&self, max_wait: Duration) -> ServiceResult<()> {
        let mut signals = self.signals.lock().await;
        wait_for_signals(&mut signals, max_wait, "telephony").await
    }

    async fn dial(&self, number: &str) -> ServiceResult<()> {
        let gateway = self.first_gateway().await?;
        self.invoke(gateway, GATEWAY, "Dial", Some(number)).await
    }

    async fn answer(&self, call_id: &str) -> ServiceResult<()> {
        self.invoke(call_id.to_owned(), CALL, "Answer", None).await
    }

    async fn hang_up(&self, call_id: &str) -> ServiceResult<()> {
        self.invoke(call_id.to_owned(), CALL, "Hangup", None).await
    }

    async fn answer_waiting(&self, _call_id: &str) -> ServiceResult<()> {
        // The gateway holds the connected call and answers the waiting one.
        let gateway = self.first_gateway().await?;
        self.invoke(gateway, GATEWAY, "HoldAndAnswer", None).await
    }

    async fn swap_calls(&self) -> ServiceResult<()> {
        let gateway = self.first_gateway().await?;
        let proxy = Proxy::new(&self.conn, SERVICE, gateway, GATEWAY)
            .await
            .map_err(bus_error)?;
        match proxy.call_method("SwapCalls", &()).await {
            Ok(_) => Ok(()),
            // It needs an active and a held call: a single call cannot be put
            // on hold through this service.
            Err(zbus::Error::MethodError(name, _, _)) if name.as_str() == INVALID_STATE => Err(
                ServiceError::not_supported("this phone link cannot hold or swap now"),
            ),
            Err(e) => Err(call_error(e)),
        }
    }

    async fn hang_up_all(&self, waiting_id: Option<&str>) -> ServiceResult<()> {
        let managed = self.managed().await?;
        let gateway = gateway_path(&managed)
            .ok_or_else(|| ServiceError::unavailable("no phone connected"))?;
        // HangupAll sends AT+CHLD=0 once for held and waiting calls together,
        // and with both present the phone only rejects the waiting one. Without
        // a held call the extra reject would make that command fail.
        let reject = waiting_id.filter(|_| has_held_call(&managed, &gateway));
        let end_all = self.invoke(gateway, GATEWAY, "HangupAll", None);
        match reject {
            Some(id) => reject_then_end(self.hang_up(id), end_all).await,
            None => end_all.await,
        }
    }

    async fn send_tones(&self, digits: &str) -> ServiceResult<()> {
        let gateway = self.first_gateway().await?;
        self.invoke(gateway, GATEWAY, "SendTones", Some(digits))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(ifaces: &[&str]) -> HashMap<String, HashMap<String, OwnedVariant>> {
        ifaces
            .iter()
            .map(|i| ((*i).to_owned(), HashMap::new()))
            .collect()
    }

    #[test]
    fn the_gateway_in_use_is_the_lowest_path() {
        let mut managed: Managed = HashMap::new();
        let path = |p: &str| OwnedObjectPath::try_from(p.to_owned()).unwrap();
        managed.insert(path("/org/pipewire/Telephony/ag1"), object(&[GATEWAY]));
        managed.insert(path("/org/pipewire/Telephony/ag0"), object(&[GATEWAY]));
        managed.insert(path("/org/pipewire/Telephony/ag0/call0"), object(&[CALL]));
        assert_eq!(
            gateway_path(&managed).as_deref(),
            Some("/org/pipewire/Telephony/ag0")
        );
        assert_eq!(gateway_path(&Managed::new()), None);
    }

    #[test]
    fn a_held_call_counts_only_on_its_own_gateway() {
        let mut props = HashMap::new();
        props.insert(
            "State".to_owned(),
            OwnedVariant::from(zbus::Str::from("held")),
        );
        let mut managed: Managed = HashMap::new();
        managed.insert(
            OwnedObjectPath::try_from("/org/pipewire/Telephony/ag0/call1".to_owned()).unwrap(),
            HashMap::from([(CALL.to_owned(), props)]),
        );
        assert!(has_held_call(&managed, "/org/pipewire/Telephony/ag0"));
        assert!(!has_held_call(&managed, "/org/pipewire/Telephony/ag1"));
    }
}
