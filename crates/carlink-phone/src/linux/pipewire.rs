//! PipeWire native telephony: `org.pipewire.Telephony` on the session bus
//! (spec 06 section 4.5). Objects: `/org/pipewire/Telephony/agN` implements
//! `AudioGateway1` (one per connected phone); `.../agN/callM` implements `Call1`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::{ServiceError, ServiceResult};
use tokio::sync::Mutex;
use zbus::message::Type;
use zbus::wire::{OwnedObjectPath, OwnedVariant};
use zbus::{Connection, MatchRule, MessageStream, Proxy};

use super::{Session, bus_error, name_has_owner, wait_for_signals};
use crate::hfp::{HfpSnapshot, PhoneLink, RemoteCall, RemoteState};

const SERVICE: &str = "org.pipewire.Telephony";
const ROOT: &str = "/org/pipewire/Telephony";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const GATEWAY: &str = "org.pipewire.Telephony.AudioGateway1";
const CALL: &str = "org.pipewire.Telephony.Call1";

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
    unknown_states: std::sync::Mutex<BTreeSet<String>>,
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
        unknown_states: std::sync::Mutex::new(BTreeSet::new()),
    }))
}

/// The string property `key`, when present and a string.
pub(crate) fn prop_str(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    props
        .get(key)
        .and_then(|v| String::try_from(v.clone()).ok())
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

    /// Reports a call state this code does not know, once per distinct value.
    fn note_unknown_state(&self, text: &str) {
        let Ok(mut seen) = self.unknown_states.lock() else {
            return;
        };
        if seen.insert(text.to_owned()) {
            tracing::warn!(state = text, "unknown telephony call state; call ignored");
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
        result.map(|_| ()).map_err(bus_error)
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
                self.note_unknown_state(&text);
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
        let (address, name) = match &self.system {
            Some(sys) => super::bluez::connected_phone(sys, &self.adapter_prefix)
                .await
                .unwrap_or((None, None)),
            None => (None, None),
        };
        Ok(HfpSnapshot {
            phone: Some(PhoneLink { address, name }),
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
}
