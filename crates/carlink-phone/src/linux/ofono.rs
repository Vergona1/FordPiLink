//! oFono telephony: `org.ofono` on the system bus (spec 06 section 4.1, the
//! fallback backend). The modem for the phone is `/hfp/org/bluez/hciN/dev_…`,
//! its calls live under `org.ofono.VoiceCallManager` and `org.ofono.VoiceCall`.
//!
//! A phone whose hands-free modem is missing, unpowered or offline is reported
//! as "no phone" rather than as an error, so the run loop keeps its session and
//! simply polls again.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::{ServiceError, ServiceResult};
use tokio::sync::Mutex;
use zbus::Variant;
use zbus::message::Type;
use zbus::wire::{OwnedObjectPath, OwnedVariant};
use zbus::{Connection, MatchRule, MessageStream, Proxy};

use super::pipewire::{note_unknown_state, prop_str};
use super::{Session, bounded, bus_error, name_has_owner, wait_for_signals};
use crate::hfp::{
    HfpSnapshot, PhoneLevels, PhoneLink, RemoteCall, RemoteState, level_from_percent,
};
use crate::once::SeenOnce;
use crate::service::reject_then_end;

const SERVICE: &str = "org.ofono";
const MANAGER: &str = "org.ofono.Manager";
const MODEM_IFACE: &str = "org.ofono.Modem";
const CALL_MANAGER: &str = "org.ofono.VoiceCallManager";
const VOICE_CALL: &str = "org.ofono.VoiceCall";
const HANDSFREE: &str = "org.ofono.Handsfree";
const AUDIO_MANAGER: &str = "org.ofono.HandsfreeAudioManager";
const AUDIO_CARD: &str = "org.ofono.HandsfreeAudioCard";
const NETWORK: &str = "org.ofono.NetworkRegistration";
/// Longest the signal and battery levels may hold up a snapshot, each.
const LEVEL_TIMEOUT: Duration = Duration::from_secs(1);
/// Only oFono objects under this path are watched for changes.
const WATCH_ROOT: &str = "/hfp";

/// `GetModems` and `GetCalls` return `a(oa{sv})`.
type ObjectList = Vec<(OwnedObjectPath, HashMap<String, OwnedVariant>)>;

/// A live connection to oFono on the system bus.
pub(crate) struct OfonoSession {
    conn: Connection,
    signals: Mutex<MessageStream>,
    /// The first-contact dump has been logged for this session.
    dumped: AtomicBool,
    /// Modems for which `Powered` has been requested (once per modem path).
    power_asked: std::sync::Mutex<BTreeSet<String>>,
    /// Unknown `State` strings already reported, so each is logged once.
    unknown_states: std::sync::Mutex<SeenOnce>,
}

/// Connects when oFono is running.
pub(crate) async fn connect() -> ServiceResult<Arc<dyn Session>> {
    let conn = Connection::system().await.map_err(bus_error)?;
    if !name_has_owner(&conn, SERVICE).await {
        return Err(ServiceError::unavailable("org.ofono is not running"));
    }
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .path_namespace(WATCH_ROOT)
        .build()
        .map_err(bus_error)?;
    let signals = MessageStream::for_match_rule(rule, &conn, None)
        .await
        .map_err(bus_error)?;
    tracing::info!("using oFono telephony");
    Ok(Arc::new(OfonoSession {
        conn,
        signals: Mutex::new(signals),
        dumped: AtomicBool::new(false),
        power_asked: std::sync::Mutex::new(BTreeSet::new()),
        unknown_states: std::sync::Mutex::new(SeenOnce::default()),
    }))
}

/// The address encoded in a BlueZ-style modem path (`.../dev_AA_BB_..`).
pub(crate) fn address_from_modem_path(path: &str) -> Option<String> {
    path.rsplit('/')
        .find_map(|segment| segment.strip_prefix("dev_"))
        .filter(|a| a.len() == 17)
        .map(|a| a.replace('_', ":").to_ascii_uppercase())
}

/// `true` for the hands-free modem of a phone (not the other oFono modems).
fn is_hfp_modem(path: &str, props: &HashMap<String, OwnedVariant>) -> bool {
    path.starts_with("/hfp/") || prop_str(props, "Type").as_deref() == Some("hfp")
}

/// The boolean property `key`, `false` when absent.
fn flag(props: &HashMap<String, OwnedVariant>, key: &str) -> bool {
    props
        .get(key)
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

impl OfonoSession {
    async fn modems(&self) -> ServiceResult<ObjectList> {
        let manager = Proxy::new(&self.conn, SERVICE, "/", MANAGER)
            .await
            .map_err(bus_error)?;
        manager.call("GetModems", &()).await.map_err(bus_error)
    }

    /// The hands-free modem of the phone.
    async fn first_modem(&self) -> ServiceResult<String> {
        self.modems()
            .await?
            .into_iter()
            .find(|(path, props)| is_hfp_modem(path.as_str(), props))
            .map(|(path, _)| path.as_str().to_owned())
            .ok_or_else(|| ServiceError::unavailable("no phone connected"))
    }

    /// Asks for the hands-free modem to be powered on. Done once per modem
    /// path; the modem then exposes its voice call manager.
    async fn request_power(&self, modem: &str) {
        // The lock is released before the first await below.
        let first_request = match self.power_asked.lock() {
            Ok(mut asked) => asked.insert(modem.to_owned()),
            Err(_) => false,
        };
        if !first_request {
            return;
        }
        let outcome = async {
            let proxy = Proxy::new(&self.conn, SERVICE, modem.to_owned(), MODEM_IFACE)
                .await
                .map_err(bus_error)?;
            proxy
                .call_method("SetProperty", &("Powered", Variant::from(true)))
                .await
                .map(|_| ())
                .map_err(bus_error)
        }
        .await;
        match outcome {
            Ok(()) => tracing::info!("hands-free modem powered on"),
            Err(e) => tracing::info!(error = %e, "could not power on the hands-free modem"),
        }
    }

    /// Logs once per session the modems and their property keys, for tuning on
    /// the truck. The modem paths carry the phone's address, so they are not
    /// logged; the index stands in for them.
    fn dump_first_contact(modems: &ObjectList) {
        for (index, (_, props)) in modems.iter().enumerate() {
            let mut keys: Vec<&str> = props.keys().map(String::as_str).collect();
            keys.sort_unstable();
            tracing::info!(
                modem = index,
                keys = ?keys,
                kind = prop_str(props, "Type").unwrap_or_default(),
                powered = flag(props, "Powered"),
                online = flag(props, "Online"),
                "oFono modem on first contact"
            );
        }
    }

    /// One byte property of the modem; `None` when the interface is absent.
    async fn byte(&self, modem: &str, iface: &'static str, key: &str) -> Option<u8> {
        let props: HashMap<String, OwnedVariant> = bounded(LEVEL_TIMEOUT, "oFono", async {
            Proxy::new(&self.conn, SERVICE, modem.to_owned(), iface)
                .await
                .map_err(bus_error)?
                .call("GetProperties", &())
                .await
                .map_err(bus_error)
        })
        .await
        .ok()?;
        props.get(key).and_then(|v| u8::try_from(v).ok())
    }

    /// Signal (0 to 100 in oFono) and battery (0 to 5 in oFono) of the phone.
    async fn levels(&self, modem: &str) -> PhoneLevels {
        PhoneLevels {
            signal: self
                .byte(modem, NETWORK, "Strength")
                .await
                .map(level_from_percent),
            battery: self
                .byte(modem, HANDSFREE, "BatteryChargeLevel")
                .await
                .map(|level| level.min(5)),
        }
    }

    async fn method(
        &self,
        path: String,
        iface: &'static str,
        name: &'static str,
        arg: Option<&str>,
    ) -> ServiceResult<()> {
        let proxy = Proxy::new(&self.conn, SERVICE, path, iface)
            .await
            .map_err(bus_error)?;
        let result = match arg {
            Some(a) => proxy.call_method(name, &(a,)).await,
            None => proxy.call_method(name, &()).await,
        };
        result.map(|_| ()).map_err(bus_error)
    }
}

#[async_trait]
impl Session for OfonoSession {
    async fn snapshot(&self) -> ServiceResult<HfpSnapshot> {
        let modems = self.modems().await?;
        if !self.dumped.swap(true, Ordering::SeqCst) {
            Self::dump_first_contact(&modems);
        }
        let Some((modem, props)) = modems
            .iter()
            .find(|(path, props)| is_hfp_modem(path.as_str(), props))
        else {
            return Ok(HfpSnapshot::default());
        };
        let modem_path = modem.as_str().to_owned();
        if !flag(props, "Powered") {
            self.request_power(&modem_path).await;
            tracing::debug!("hands-free modem not powered yet");
            return Ok(HfpSnapshot::default());
        }
        if !flag(props, "Online") {
            tracing::debug!("hands-free modem not online");
            return Ok(HfpSnapshot::default());
        }
        let address = address_from_modem_path(&modem_path);
        let proxy = Proxy::new(&self.conn, SERVICE, modem_path.clone(), CALL_MANAGER)
            .await
            .map_err(bus_error)?;
        let objects: ObjectList = match proxy.call("GetCalls", &()).await {
            Ok(objects) => objects,
            Err(e) => {
                tracing::debug!(error = %e, "hands-free calls not readable yet");
                return Ok(HfpSnapshot::default());
            }
        };

        let mut calls = BTreeMap::new();
        for (path, props) in objects {
            let Some(text) = prop_str(&props, "State") else {
                continue;
            };
            let Some(state) = RemoteState::parse(&text) else {
                note_unknown_state(&self.unknown_states, &text);
                continue;
            };
            calls.insert(
                path.as_str().to_owned(),
                RemoteCall {
                    state,
                    number: prop_str(&props, "LineIdentification").filter(|s| !s.is_empty()),
                    name: prop_str(&props, "Name").filter(|s| !s.is_empty()),
                },
            );
        }
        Ok(HfpSnapshot {
            phone: Some(PhoneLink {
                address,
                name: None,
            }),
            calls,
            levels: self.levels(&modem_path).await,
            audio: None,
            codec: None,
            audio_failed: false,
            unopened: false,
        })
    }

    async fn changed(&self, max_wait: Duration) -> ServiceResult<()> {
        let mut signals = self.signals.lock().await;
        wait_for_signals(&mut signals, max_wait, "oFono").await
    }

    async fn dial(&self, number: &str) -> ServiceResult<()> {
        let modem = self.first_modem().await?;
        let proxy = Proxy::new(&self.conn, SERVICE, modem, CALL_MANAGER)
            .await
            .map_err(bus_error)?;
        // "default": let the network decide whether to show our caller ID.
        proxy
            .call_method("Dial", &(number, "default"))
            .await
            .map(|_| ())
            .map_err(bus_error)
    }

    async fn answer(&self, call_id: &str) -> ServiceResult<()> {
        self.method(call_id.to_owned(), VOICE_CALL, "Answer", None)
            .await
    }

    async fn hang_up(&self, call_id: &str) -> ServiceResult<()> {
        self.method(call_id.to_owned(), VOICE_CALL, "Hangup", None)
            .await
    }

    async fn answer_waiting(&self, _call_id: &str) -> ServiceResult<()> {
        // One call on the voice call manager: hold the connected call and
        // answer the waiting one.
        let modem = self.first_modem().await?;
        self.method(modem, CALL_MANAGER, "HoldAndAnswer", None)
            .await
    }

    async fn swap_calls(&self) -> ServiceResult<()> {
        let modem = self.first_modem().await?;
        self.method(modem, CALL_MANAGER, "SwapCalls", None).await
    }

    async fn bring_audio(&self) -> ServiceResult<()> {
        let modem = self.first_modem().await?;
        let manager = Proxy::new(&self.conn, SERVICE, "/", AUDIO_MANAGER)
            .await
            .map_err(bus_error)?;
        let cards: ObjectList = manager.call("GetCards", &()).await.map_err(bus_error)?;
        let address = address_from_modem_path(&modem);
        let (card, _) = cards
            .into_iter()
            .find(|(_, props)| prop_str(props, "RemoteAddress") == address)
            .ok_or_else(|| ServiceError::unavailable("the phone offers no call audio"))?;
        self.method(card.as_str().to_owned(), AUDIO_CARD, "Connect", None)
            .await
    }

    fn holds_one_call(&self) -> bool {
        true
    }

    /// `Dial` is refused only beside an active and a held call, or while one rings.
    /// The hands-free driver marks the active one as held after its `ATD`.
    fn adds_call(&self) -> bool {
        true
    }

    async fn hang_up_all(&self, waiting_id: Option<&str>) -> ServiceResult<()> {
        let end_all = async {
            let modem = self.first_modem().await?;
            self.method(modem, CALL_MANAGER, "HangupAll", None).await
        };
        // oFono is expected to leave a waiting call alone in HangupAll.
        match waiting_id {
            Some(id) => reject_then_end(self.hang_up(id), end_all).await,
            None => end_all.await,
        }
    }

    async fn send_tones(&self, digits: &str) -> ServiceResult<()> {
        let modem = self.first_modem().await?;
        self.method(modem, CALL_MANAGER, "SendTones", Some(digits))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_is_read_from_the_modem_path() {
        assert_eq!(
            address_from_modem_path("/hfp/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF").as_deref(),
            Some("AA:BB:CC:DD:EE:FF")
        );
        assert_eq!(address_from_modem_path("/hfp/other"), None);
        assert_eq!(address_from_modem_path("/hfp/dev_short"), None);
    }

    #[test]
    fn the_hands_free_modem_is_chosen_by_path_or_type() {
        let mut props = HashMap::new();
        assert!(is_hfp_modem(
            "/hfp/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF",
            &props
        ));
        assert!(!is_hfp_modem("/phonesim", &props));
        props.insert(
            "Type".to_owned(),
            OwnedVariant::from(zbus::Str::from("hfp")),
        );
        assert!(is_hfp_modem("/other/modem", &props));
    }
}
