//! PipeWire native telephony: `org.pipewire.Telephony` on the session bus
//! (spec 06 section 4.5). Objects: `/org/pipewire/Telephony/agN` implements
//! `AudioGateway1` (one per connected phone); `.../agN/callM` implements `Call1`.
//! Each level lists only what is directly below it: `GetManagedObjects` on the
//! root names the phones, and the calls are asked for on the phone's own object.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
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
use crate::service::{NOT_OPENED, reject_then_end};

const SERVICE: &str = "org.pipewire.Telephony";
const ROOT: &str = "/org/pipewire/Telephony";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const GATEWAY: &str = "org.pipewire.Telephony.AudioGateway1";
const TRANSPORT: &str = "org.pipewire.Telephony.AudioGatewayTransport1";
const CALL: &str = "org.pipewire.Telephony.Call1";

/// PipeWire's error for a request the calls do not allow right now.
const INVALID_STATE: &str = "org.pipewire.Telephony.Error.InvalidState";
/// The bus's errors for an object that is gone.
const GONE: [&str; 2] = [
    "org.freedesktop.DBus.Error.UnknownMethod",
    "org.freedesktop.DBus.Error.UnknownObject",
];
/// The bus's errors for a service that went away, perhaps while it was asked.
const NO_ANSWER: [&str; 5] = [
    "org.freedesktop.DBus.Error.NoReply",
    "org.freedesktop.DBus.Error.ServiceUnknown",
    "org.freedesktop.DBus.Error.NameHasNoOwner",
    "org.freedesktop.DBus.Error.Disconnected",
    "org.freedesktop.DBus.Error.Timeout",
];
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
    /// The kinds of object already logged.
    seen_kinds: std::sync::Mutex<SeenOnce>,
    /// Unknown `State` strings already reported, so each is logged once.
    unknown_states: std::sync::Mutex<SeenOnce>,
    /// The phone as BlueZ last described it, used while BlueZ does not answer.
    last_phone: std::sync::Mutex<Option<DeviceInfo>>,
    /// The gateway object that the last snapshot is of; commands go there.
    in_use: std::sync::Mutex<Option<String>>,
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
    let signals = telephony_signals(&conn).await?;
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
    Ok(Arc::new(PipewireSession::new(
        conn, system, adapter, signals,
    )))
}

/// The signals of the phones and of their calls.
async fn telephony_signals(conn: &Connection) -> ServiceResult<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .path_namespace(ROOT)
        .build()
        .map_err(bus_error)?;
    MessageStream::for_match_rule(rule, conn, None)
        .await
        .map_err(bus_error)
}

/// The string property `key`, when present and a string.
pub(crate) fn prop_str(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    props
        .get(key)
        .and_then(|v| String::try_from(v.clone()).ok())
}

/// Runs `report` the first time `text` comes up.
fn note_once(seen: &std::sync::Mutex<SeenOnce>, text: &str, report: impl FnOnce()) {
    if seen.lock().is_ok_and(|mut seen| seen.first_time(text)) {
        report();
    }
}

/// Reports a call state this code does not know, once per distinct value.
pub(crate) fn note_unknown_state(seen: &std::sync::Mutex<SeenOnce>, text: &str) {
    note_once(seen, text, || {
        tracing::warn!(state = text, "unknown telephony call state; call ignored");
    });
}

/// The phones that are connected.
fn gateways(managed: &Managed) -> Vec<String> {
    let mut paths: Vec<String> = managed
        .iter()
        .filter(|(_, ifaces)| ifaces.contains_key(GATEWAY))
        .map(|(path, _)| path.as_str().to_owned())
        .collect();
    paths.sort_unstable();
    paths
}

/// The gateway object in use: one with a call, else the one that was `in_use`, else the
/// one with the smallest object path. So a second phone changes nothing, and a phone
/// that comes back with its call is seen beside it.
fn gateway_path(managed: &Managed, in_use: Option<&str>) -> Option<String> {
    let has_call = |gateway: &str| {
        let prefix = format!("{gateway}/");
        let calls = managed
            .iter()
            .filter(|(_, ifaces)| ifaces.contains_key(CALL));
        calls
            .into_iter()
            .any(|(path, _)| path.as_str().starts_with(&prefix))
    };
    // Sorted, and the first of equals wins.
    gateways(managed)
        .into_iter()
        .min_by_key(|path| (!has_call(path), Some(path.as_str()) != in_use))
}

/// The address of the phone behind `gateway`.
fn gateway_address(managed: &Managed, gateway: &str) -> Option<String> {
    let (_, ifaces) = managed.iter().find(|(path, _)| path.as_str() == gateway)?;
    prop_str(ifaces.get(GATEWAY)?, "Address").filter(|a| crate::is_bluetooth_address(a))
}

/// Whether the audio link of `gateway` ended with an error.
fn audio_failed(managed: &Managed, gateway: &str) -> bool {
    let object = managed.iter().find(|(path, _)| path.as_str() == gateway);
    let link = object.and_then(|(_, ifaces)| ifaces.get(TRANSPORT));
    link.and_then(|props| prop_str(props, "State")).as_deref() == Some("error")
}

/// Whether the audio link of `gateway` is up; it is "pending" until the sound is
/// played.
fn audio_link(managed: &Managed, gateway: &str) -> Option<bool> {
    let (_, ifaces) = managed.iter().find(|(path, _)| path.as_str() == gateway)?;
    let state = prop_str(ifaces.get(TRANSPORT)?, "State")?;
    Some(matches!(state.as_str(), "pending" | "active"))
}

/// The number of the codec of `gateway`'s audio link.
fn audio_codec(managed: &Managed, gateway: &str) -> Option<u8> {
    let (_, ifaces) = managed.iter().find(|(path, _)| path.as_str() == gateway)?;
    u8::try_from(ifaces.get(TRANSPORT)?.get("Codec")?).ok()
}

/// Whether the phone has opened call audio since it connected. Before, PipeWire has no
/// audio link object for a phone that agrees on a codec, and the codec reads 0. PipeWire
/// 1.4.2 follows a null pointer when it is asked to activate that link.
fn audio_opened(managed: &Managed, gateway: &str) -> bool {
    audio_codec(managed, gateway).is_some_and(|codec| codec != 0)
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

/// The D-Bus name of an error the other side answered with. zbus keeps the
/// standard ones apart from those of a service.
fn error_name(e: &zbus::Error) -> Option<String> {
    use zbus::DBusError;
    match e {
        zbus::Error::MethodError(name, _, _) => Some(name.as_str().to_owned()),
        zbus::Error::FDO(e) => Some(e.name().as_str().to_owned()),
        _ => None,
    }
}

/// Maps a failed telephony request; a refusal keeps its meaning.
fn call_error(e: zbus::Error) -> ServiceError {
    match error_name(&e).as_deref() {
        Some(name) if GONE.contains(&name) => {
            Some(ServiceError::not_found("the call has already ended"))
        }
        Some(name) if NO_ANSWER.contains(&name) => Some(ServiceError::unavailable(
            "the telephony service gave no answer",
        )),
        Some(name) => telephony_refusal(name),
        None => None,
    }
    .unwrap_or_else(|| bus_error(e))
}

impl PipewireSession {
    fn new(
        conn: Connection,
        system: Option<Connection>,
        adapter: &str,
        signals: MessageStream,
    ) -> Self {
        Self {
            conn,
            system,
            adapter_prefix: format!("/org/bluez/{adapter}/"),
            signals: Mutex::new(signals),
            seen_kinds: std::sync::Mutex::new(SeenOnce::default()),
            unknown_states: std::sync::Mutex::new(SeenOnce::default()),
            last_phone: std::sync::Mutex::new(None),
            in_use: std::sync::Mutex::new(None),
        }
    }

    /// What the object manager at `path` lists.
    async fn listed(&self, path: &str) -> zbus::Result<Managed> {
        Proxy::new(&self.conn, SERVICE, path, OBJECT_MANAGER)
            .await?
            .call("GetManagedObjects", &())
            .await
    }

    /// The phone in use, and every object of it that is listed: the root knows
    /// only the phones, each phone lists its own calls.
    async fn objects(&self) -> ServiceResult<Option<(String, Managed)>> {
        let mut objects = self.listed(ROOT).await.map_err(bus_error)?;
        for gateway in gateways(&objects) {
            match self.listed(&gateway).await {
                Ok(calls) => objects.extend(calls),
                // It may have left since; the next read tells.
                Err(e) => {
                    let Some(name) = error_name(&e) else {
                        return Err(bus_error(e));
                    };
                    note_once(&self.seen_kinds, &name, || {
                        tracing::warn!(error = name, "the phone's calls could not be listed");
                    });
                }
            }
        }
        let gateway = gateway_path(&objects, self.in_use().as_deref());
        Ok(gateway.map(|gateway| (gateway, objects)))
    }

    fn in_use(&self) -> Option<String> {
        self.in_use.lock().ok()?.clone()
    }

    /// The gateway object of the phone in use.
    async fn first_gateway(&self) -> ServiceResult<String> {
        let phones = self.listed(ROOT).await.map_err(bus_error)?;
        gateway_path(&phones, self.in_use().as_deref())
            .ok_or_else(|| ServiceError::unavailable("no phone connected"))
    }

    /// Logs once per kind of object what the service exposes: object path,
    /// interface names and property keys. Values are not logged (they hold
    /// numbers and names).
    fn log_new_kinds(&self, managed: &Managed) {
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
            note_once(&self.seen_kinds, &detail.join(" "), || {
                tracing::info!(object = path.as_str(), ?detail, "telephony object");
            });
        }
    }

    /// The phone on the other end, as BlueZ describes it. A failed read keeps
    /// the last answer: the gateway object says the phone is still there, and
    /// losing its address would stop the call audio.
    async fn phone(&self, address: Option<&str>) -> Option<DeviceInfo> {
        let system = self.system.as_ref()?;
        let read = bounded(
            PHONE_TIMEOUT,
            "BlueZ",
            connected_phone(system, &self.adapter_prefix, address),
        )
        .await;
        let mut last = self.last_phone.lock().ok()?;
        match read {
            Ok(phone) => *last = phone,
            Err(e) => tracing::debug!(error = %e, "phone details not read; keeping the last ones"),
        }
        let same = |p: &DeviceInfo| address.is_none_or(|a| p.address.eq_ignore_ascii_case(a));
        last.clone().filter(same)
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
        let Some((gateway, managed)) = self.objects().await? else {
            self.forget_phone();
            return Ok(HfpSnapshot::default());
        };
        self.log_new_kinds(&managed);
        if let Ok(mut in_use) = self.in_use.lock() {
            *in_use = Some(gateway.clone());
        }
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
        let address = gateway_address(&managed, &gateway);
        let phone = self.phone(address.as_deref()).await;
        Ok(HfpSnapshot {
            audio: audio_link(&managed, &gateway),
            codec: audio_codec(&managed, &gateway),
            audio_failed: audio_failed(&managed, &gateway),
            unopened: !audio_opened(&managed, &gateway),
            // This service reports no signal strength.
            levels: PhoneLevels {
                signal: None,
                battery: phone
                    .as_ref()
                    .and_then(|p| p.battery)
                    .map(level_from_percent),
            },
            phone: Some(PhoneLink {
                address: phone.as_ref().map(|p| p.address.clone()).or(address),
                name: phone.map(|p| p.name),
            }),
            calls,
        })
    }

    async fn changed(&self, max_wait: Duration) -> ServiceResult<()> {
        let mut signals = self.signals.lock().await;
        wait_for_signals(&mut signals, max_wait, "telephony").await
    }

    async fn bring_audio(&self) -> ServiceResult<()> {
        self.refuse_audio(false).await?;
        // One fresh answer decides: what the last snapshot said may be old.
        let phones = self.listed(ROOT).await.map_err(call_error)?;
        let gateway = gateway_path(&phones, self.in_use().as_deref())
            .ok_or_else(|| ServiceError::unavailable("no phone connected"))?;
        if audio_link(&phones, &gateway) == Some(true) {
            return Ok(());
        }
        if !audio_opened(&phones, &gateway) {
            return Err(ServiceError::denied(NOT_OPENED));
        }
        self.invoke(gateway, TRANSPORT, "Activate", None).await
    }

    async fn refuse_audio(&self, refuse: bool) -> ServiceResult<()> {
        let gateway = self.first_gateway().await?;
        Proxy::new(&self.conn, SERVICE, gateway, PROPERTIES)
            .await
            .map_err(bus_error)?
            .call_method(
                "Set",
                &(TRANSPORT, "RejectSCO", zbus::Variant::from(refuse)),
            )
            .await
            .map(|_| ())
            .map_err(call_error)
    }

    fn moves_audio(&self) -> bool {
        true
    }

    /// `Dial` sends `ATD` whatever calls there are, and nothing before it. The phone
    /// holds the active call for the new one, and says so with `callheld` and in
    /// its list of calls.
    fn adds_call(&self) -> bool {
        true
    }

    async fn dial(&self, number: &str) -> ServiceResult<()> {
        let gateway = self.first_gateway().await?;
        self.invoke(gateway, GATEWAY, "Dial", Some(number)).await
    }

    async fn answer(&self, call_id: &str) -> ServiceResult<()> {
        self.invoke(call_id.to_owned(), CALL, "Answer", None).await
    }

    async fn hang_up(&self, call_id: &str) -> ServiceResult<()> {
        match self.invoke(call_id.to_owned(), CALL, "Hangup", None).await {
            // It ended by itself while the button was pressed.
            Err(ServiceError::NotFound(_)) => Ok(()),
            result => result,
        }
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
        let (gateway, managed) = self
            .objects()
            .await?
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
    use std::net::{TcpListener, TcpStream};
    use zbus::connection::{AuthMechanism, Builder};

    /// The phone of the stand-in.
    const AG1: &str = "/org/pipewire/Telephony/ag1";

    /// Path, interface and string properties of an object.
    type Listed = (
        &'static str,
        &'static str,
        Vec<(&'static str, &'static str)>,
    );

    /// An object manager that lists what it is given.
    struct Lister(Vec<Listed>);

    #[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
    impl Lister {
        fn get_managed_objects(&self) -> Managed {
            self.0
                .iter()
                .map(|(path, iface, props)| {
                    let props = props
                        .iter()
                        .map(|(k, v)| ((*k).to_owned(), OwnedVariant::from(zbus::Str::from(*v))))
                        .collect();
                    (
                        OwnedObjectPath::try_from((*path).to_owned()).unwrap(),
                        HashMap::from([((*iface).to_owned(), props)]),
                    )
                })
                .collect()
        }
    }

    /// A session that talks to a stand-in for PipeWire 1.4.2, with these calls on
    /// the phone `ag1`. The second connection is the service's end.
    async fn session_with(calls: Vec<Listed>) -> (PipewireSession, Connection) {
        session_on(Lister(vec![(AG1, GATEWAY, Vec::new())]), calls).await
    }

    async fn session_on(
        root: impl zbus::object_server::Interface,
        calls: Vec<Listed>,
    ) -> (PipewireSession, Connection) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (theirs, _) = listener.accept().unwrap();
        for stream in [&ours, &theirs] {
            stream.set_nonblocking(true).unwrap();
        }
        let service = Builder::tcp_stream(theirs)
            .server(zbus::Guid::generate())
            .p2p()
            .auth_mechanism(AuthMechanism::Anonymous)
            .serve_at(ROOT, root)
            .serve_at(AG1, Lister(calls))
            .build();
        let client = Builder::tcp_stream(ours)
            .p2p()
            .auth_mechanism(AuthMechanism::Anonymous)
            .build();
        let (service, client) = tokio::try_join!(service, client).unwrap();
        let signals = telephony_signals(&client).await.unwrap();
        (PipewireSession::new(client, None, "hci0", signals), service)
    }

    #[tokio::test]
    async fn calls_are_read_from_the_phone_not_from_the_root() {
        let (session, _service) = session_with(vec![
            (
                "/org/pipewire/Telephony/ag1/call1",
                CALL,
                vec![("LineIdentification", "5550102030"), ("State", "held")],
            ),
            (
                "/org/pipewire/Telephony/ag1/call2",
                CALL,
                vec![("LineIdentification", ""), ("State", "alerting")],
            ),
        ])
        .await;
        let snapshot = session.snapshot().await.unwrap();
        assert!(snapshot.phone.is_some());
        let calls: Vec<_> = snapshot
            .calls
            .values()
            .map(|c| (c.state, c.number.as_deref()))
            .collect();
        assert_eq!(
            calls,
            [
                (RemoteState::Held, Some("5550102030")),
                (RemoteState::Alerting, None)
            ]
        );
    }

    #[tokio::test]
    async fn a_new_call_on_the_phone_object_wakes_the_reader() {
        let (session, service) = session_with(Vec::new()).await;
        assert!(session.snapshot().await.unwrap().calls.is_empty());
        service
            .emit_signal(
                None::<&str>,
                "/org/pipewire/Telephony/ag1",
                OBJECT_MANAGER,
                "InterfacesRemoved",
                &("x",),
            )
            .await
            .unwrap();
        let day = Duration::from_secs(86_400);
        tokio::time::timeout(Duration::from_secs(5), session.changed(day))
            .await
            .expect("the signal was seen")
            .unwrap();
    }

    /// The audio link object of a phone; keeps what it was asked, in order.
    #[derive(Clone, Default)]
    struct Link(Arc<std::sync::Mutex<Vec<String>>>);

    #[zbus::interface(name = "org.pipewire.Telephony.AudioGatewayTransport1")]
    impl Link {
        fn activate(&self) {
            self.0.lock().unwrap().push("activate".to_owned());
        }

        #[zbus(property, name = "RejectSCO")]
        fn reject_sco(&self) -> bool {
            false
        }

        #[zbus(property, name = "RejectSCO")]
        fn set_reject_sco(&self, reject: bool) {
            self.0.lock().unwrap().push(format!("reject {reject}"));
        }
    }

    /// A root that lists one phone with an audio link in this state.
    struct Phone {
        state: &'static str,
        codec: Option<u8>,
    }

    #[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
    impl Phone {
        fn get_managed_objects(&self) -> Managed {
            let state = OwnedVariant::from(zbus::Str::from(self.state));
            let mut link = HashMap::from([("State".to_owned(), state)]);
            if let Some(codec) = self.codec {
                link.insert("Codec".to_owned(), OwnedVariant::from(codec));
            }
            let mut ifaces = object(&[GATEWAY]);
            ifaces.insert(TRANSPORT.to_owned(), link);
            let path = OwnedObjectPath::try_from(AG1.to_owned()).unwrap();
            HashMap::from([(path, ifaces)])
        }
    }

    /// What the audio link was asked when the audio was wanted, and the answer.
    async fn bring(state: &'static str, codec: Option<u8>) -> (Vec<String>, ServiceResult<()>) {
        let (session, service) = session_on(Phone { state, codec }, Vec::new()).await;
        let link = Link::default();
        let server = service.object_server();
        server.at(AG1, link.clone()).await.unwrap();
        let unopened = session.snapshot().await.unwrap().unopened;
        assert_eq!(unopened, codec.unwrap_or(0) == 0);
        let answer = session.bring_audio().await;
        let asked = link.0.lock().unwrap().clone();
        (asked, answer)
    }

    #[tokio::test]
    async fn a_phone_that_has_not_opened_call_audio_is_never_asked_for_it() {
        for codec in [Some(0), None] {
            let (asked, answer) = bring("idle", codec).await;
            assert_eq!(asked, ["reject false"], "codec {codec:?}");
            assert_eq!(answer.unwrap_err().message(), NOT_OPENED);
        }
    }

    #[tokio::test]
    async fn an_audio_link_that_is_up_is_not_asked_for() {
        for state in ["pending", "active"] {
            let (asked, answer) = bring(state, Some(2)).await;
            assert_eq!(asked, ["reject false"], "{state}");
            answer.unwrap();
        }
        for state in ["idle", "error"] {
            let (asked, answer) = bring(state, Some(1)).await;
            assert_eq!(asked, ["reject false", "activate"], "{state}");
            answer.unwrap();
        }
    }

    #[test]
    fn a_service_that_went_away_is_told_from_one_that_refuses() {
        use zbus::fdo::Error;
        let kind = |e: Error| call_error(zbus::Error::FDO(Box::new(e))).kind();
        assert_eq!(kind(Error::NoReply("x".into())), "unavailable");
        assert_eq!(kind(Error::ServiceUnknown("x".into())), "unavailable");
        assert_eq!(kind(Error::Failed("x".into())), "backend");
    }

    #[tokio::test]
    async fn the_audio_link_is_asked_for_and_refused() {
        let opened = Phone {
            state: "idle",
            codec: Some(2),
        };
        let (session, service) = session_on(opened, Vec::new()).await;
        let link = Link::default();
        service
            .object_server()
            .at("/org/pipewire/Telephony/ag1", link.clone())
            .await
            .unwrap();
        session.refuse_audio(true).await.unwrap();
        session.bring_audio().await.unwrap();
        let asked = link.0.lock().unwrap().clone();
        assert_eq!(asked, ["reject true", "reject false", "activate"]);
    }

    #[test]
    fn the_audio_link_is_up_from_pending_on() {
        let gateway = "/org/pipewire/Telephony/ag1";
        for (text, up) in [
            ("idle", false),
            ("pending", true),
            ("active", true),
            ("error", false),
        ] {
            let state = OwnedVariant::from(zbus::Str::from(text));
            let mut ifaces = object(&[GATEWAY, TRANSPORT]);
            ifaces
                .entry(TRANSPORT.to_owned())
                .or_default()
                .insert("State".to_owned(), state);
            let path = OwnedObjectPath::try_from(gateway.to_owned()).unwrap();
            let managed: Managed = HashMap::from([(path, ifaces)]);
            assert_eq!(audio_link(&managed, gateway), Some(up));
            assert_eq!(audio_failed(&managed, gateway), text == "error");
        }
        assert_eq!(audio_link(&Managed::new(), gateway), None);
    }

    #[tokio::test]
    async fn a_call_that_is_gone_counts_as_ended() {
        let (session, _service) = session_with(Vec::new()).await;
        let gone = "/org/pipewire/Telephony/ag1/call1";
        session.hang_up(gone).await.unwrap();
        assert_eq!(session.answer(gone).await.unwrap_err().kind(), "not_found");
    }

    fn object(ifaces: &[&str]) -> HashMap<String, HashMap<String, OwnedVariant>> {
        ifaces
            .iter()
            .map(|i| ((*i).to_owned(), HashMap::new()))
            .collect()
    }

    #[test]
    fn the_gateway_in_use_is_the_one_with_the_call_and_else_stays() {
        let mut managed: Managed = HashMap::new();
        let path = |p: &str| OwnedObjectPath::try_from(p.to_owned()).unwrap();
        managed.insert(path("/org/pipewire/Telephony/ag1"), object(&[GATEWAY]));
        managed.insert(path("/org/pipewire/Telephony/ag0"), object(&[GATEWAY]));
        let (ag0, ag1) = ("/org/pipewire/Telephony/ag0", "/org/pipewire/Telephony/ag1");
        assert_eq!(gateway_path(&managed, None).as_deref(), Some(ag0));
        assert_eq!(gateway_path(&managed, Some(ag1)).as_deref(), Some(ag1));
        // A phone that comes back with its call, beside another one.
        managed.insert(path("/org/pipewire/Telephony/ag1/call0"), object(&[CALL]));
        assert_eq!(gateway_path(&managed, Some(ag0)).as_deref(), Some(ag1));
        assert_eq!(gateway_path(&Managed::new(), None), None);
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
