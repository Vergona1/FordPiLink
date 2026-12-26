//! Platform-neutral model of what the telephony service reports.
//!
//! The Linux backends (PipeWire telephony or oFono over D-Bus) read the whole
//! state as an [`HfpSnapshot`] and hand the difference between two snapshots
//! to the call tracker as [`HfpEvent`]s. Keeping this step pure makes the
//! event sequence testable without a bus.

use std::collections::BTreeMap;

use carlink_core::{CallRecord, Contact, ContactsRead, ServiceError};

/// Call phase as reported by the telephony service (the `State` vocabulary
/// shared by PipeWire's `Call1` and oFono's `VoiceCall`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RemoteState {
    /// Connected call with audio.
    Active,
    /// On hold.
    Held,
    /// Outgoing, not yet ringing at the far end.
    Dialing,
    /// Outgoing, far end is ringing.
    Alerting,
    /// Ringing in.
    Incoming,
    /// Second incoming call while another call is active (call waiting).
    Waiting,
    /// The call has ended; the object is about to disappear.
    Disconnected,
}

impl RemoteState {
    /// Parses the D-Bus string. Unknown values yield `None` and are ignored
    /// by the caller, so a newer service cannot break the tracker.
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "active" => Self::Active,
            "held" => Self::Held,
            "dialing" => Self::Dialing,
            "alerting" => Self::Alerting,
            "incoming" => Self::Incoming,
            "waiting" => Self::Waiting,
            "disconnected" => Self::Disconnected,
            _ => return None,
        })
    }
}

/// Maps a D-Bus error of `org.pipewire.Telephony` that says why the phone link
/// refuses a request. `None` for every other error.
pub fn telephony_refusal(error_name: &str) -> Option<ServiceError> {
    match error_name.strip_prefix("org.pipewire.Telephony.Error.")? {
        "NotSupported" => Some(ServiceError::not_supported(
            "the phone does not offer this on its hands-free link",
        )),
        "InProgress" => Some(ServiceError::denied(
            "the phone is still busy with the last request",
        )),
        "InvalidState" => Some(ServiceError::denied("not possible in this call state")),
        "Failed" | "CME" => Some(ServiceError::denied("the phone refused")),
        _ => None,
    }
}

/// The connected phone.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PhoneLink {
    /// Bluetooth address (`AA:BB:CC:DD:EE:FF`), when known.
    pub address: Option<String>,
    /// Bluetooth name.
    pub name: Option<String>,
}

/// One call as the service describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCall {
    /// Phase.
    pub state: RemoteState,
    /// Remote number (`LineIdentification`).
    pub number: Option<String>,
    /// Remote name when the service knows it.
    pub name: Option<String>,
}

/// Levels of the phone on the 0 to 5 scale of the HFP indicators. `None` when
/// the service does not report one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PhoneLevels {
    /// Cellular signal.
    pub signal: Option<u8>,
    /// Battery charge.
    pub battery: Option<u8>,
}

/// Maps a percentage onto the 0 to 5 scale of [`PhoneLevels`], rounded to the
/// nearest step. Values above 100 count as 100.
pub fn level_from_percent(percent: u8) -> u8 {
    (percent.min(100) + 10) / 20
}

/// Everything the telephony service currently reports.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HfpSnapshot {
    /// The phone, when an audio gateway is connected.
    pub phone: Option<PhoneLink>,
    /// Calls by service object id (a D-Bus object path or oFono call path).
    pub calls: BTreeMap<String, RemoteCall>,
    /// Signal and battery of the phone.
    pub levels: PhoneLevels,
    /// The call audio link to the phone is up. `None` when the service does not
    /// report it.
    pub audio: Option<bool>,
    /// The codec of that link, by its number. For the log.
    pub codec: Option<u8>,
    /// That link is down because of an error, not because somebody ended it.
    pub audio_failed: bool,
    /// The phone has not opened call audio since it connected, so it must not be asked
    /// for it.
    pub unopened: bool,
}

/// A change reported by a backend.
#[derive(Debug, Clone, PartialEq)]
pub enum HfpEvent {
    /// A phone connected or changed its details.
    PhoneConnected {
        /// Bluetooth address when known.
        address: Option<String>,
        /// Bluetooth name when known.
        name: Option<String>,
    },
    /// The phone went away, and took its calls along. They may go on there.
    PhoneDisconnected,
    /// Changes of one moment. Nobody is to see what is between them.
    Together(Vec<HfpEvent>),
    /// The phone's signal or battery level changed.
    Levels(PhoneLevels),
    /// The call audio link went up or down.
    AudioLink(bool),
    /// The call audio link broke. [`HfpEvent::AudioLink`] follows.
    AudioFailed,
    /// See [`HfpSnapshot::unopened`]. A phone that connects has opened it unless this
    /// says otherwise.
    AudioUnopened(bool),
    /// A call appeared.
    CallAdded {
        /// Service object id.
        id: String,
        /// Phase.
        state: RemoteState,
        /// Remote number.
        number: Option<String>,
        /// Remote name.
        name: Option<String>,
    },
    /// A call changed. Carries the full new values of its fields.
    CallChanged {
        /// Service object id.
        id: String,
        /// New phase.
        state: RemoteState,
        /// New number (`None` when the service no longer reports one).
        number: Option<String>,
        /// New name.
        name: Option<String>,
    },
    /// A call ended.
    CallRemoved {
        /// Service object id.
        id: String,
    },
    /// The phone book was downloaded (PBAP). Contacts never leave the device.
    PhoneBook(Vec<Contact>),
    /// A read of the phone book ended without contacts.
    NoPhoneBook(ContactsRead),
    /// A read that somebody asked for by hand begins.
    ListsAsked,
    /// The favourites of the phone, or why there are none.
    Favourites(Result<Vec<Contact>, ContactsRead>),
    /// The newest calls of the phone, or why there are none.
    Calls(Result<Vec<CallRecord>, ContactsRead>),
}

/// Whether two addresses may be those of one phone. One that is not known may be any.
pub(crate) fn may_be_same(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => true,
    }
}

impl HfpSnapshot {
    /// The address of the phone, when known.
    pub(crate) fn address(&self) -> Option<&str> {
        self.phone.as_ref()?.address.as_deref()
    }
}

/// The events that turn snapshot `old` into snapshot `new`, in an order that
/// keeps the tracker consistent: the phone connects before its calls appear. When
/// the phone goes away nothing is said about its calls, because nobody knows.
///
/// A call in state [`RemoteState::Disconnected`] counts as absent.
pub fn diff(old: &HfpSnapshot, new: &HfpSnapshot) -> Vec<HfpEvent> {
    if !may_be_same(old.address(), new.address()) {
        // Another phone took its place. That says nothing about the calls of the first.
        let nobody = HfpSnapshot::default();
        let mut out = diff(old, &nobody);
        out.extend(diff(&nobody, new));
        return out;
    }
    let mut out = Vec::new();
    let live = |c: &RemoteCall| c.state != RemoteState::Disconnected;
    let new_calls: BTreeMap<&String, &RemoteCall> =
        new.calls.iter().filter(|(_, c)| live(c)).collect();

    match (&old.phone, &new.phone) {
        (Some(_), None) => out.push(HfpEvent::PhoneDisconnected),
        (old_phone, Some(phone)) if old_phone.as_ref() != Some(phone) => {
            out.push(HfpEvent::PhoneConnected {
                address: phone.address.clone(),
                name: phone.name.clone(),
            });
        }
        _ => {}
    }

    // A disconnect clears the levels in the tracker, so only a phone that is
    // still there has any to report.
    if new.phone.is_some() && old.levels != new.levels {
        out.push(HfpEvent::Levels(new.levels));
    }

    if new.phone.is_some() && old.unopened != new.unopened {
        out.push(HfpEvent::AudioUnopened(new.unopened));
    }

    if new.phone.is_some()
        && old.audio != new.audio
        && let Some(up) = new.audio
    {
        if !up && new.audio_failed && old.audio == Some(true) {
            out.push(HfpEvent::AudioFailed);
        }
        out.push(HfpEvent::AudioLink(up));
    }

    let phone_gone = old.phone.is_some() && new.phone.is_none();
    if !phone_gone {
        for id in old.calls.iter().filter(|(_, c)| live(c)).map(|(id, _)| id) {
            if !new_calls.contains_key(id) {
                out.push(HfpEvent::CallRemoved { id: id.clone() });
            }
        }
    }
    for (id, call) in &new_calls {
        match old.calls.get(*id).filter(|c| live(c)) {
            None => out.push(HfpEvent::CallAdded {
                id: (*id).clone(),
                state: call.state,
                number: call.number.clone(),
                name: call.name.clone(),
            }),
            Some(prev) if prev != *call => out.push(HfpEvent::CallChanged {
                id: (*id).clone(),
                state: call.state,
                number: call.number.clone(),
                name: call.name.clone(),
            }),
            Some(_) => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(state: RemoteState, number: Option<&str>) -> RemoteCall {
        RemoteCall {
            state,
            number: number.map(str::to_owned),
            name: None,
        }
    }

    fn phone() -> PhoneLink {
        PhoneLink {
            address: Some("AA:BB:CC:DD:EE:FF".into()),
            name: Some("iPhone".into()),
        }
    }

    #[test]
    fn parses_known_states_only() {
        assert_eq!(RemoteState::parse("alerting"), Some(RemoteState::Alerting));
        assert_eq!(RemoteState::parse("waiting"), Some(RemoteState::Waiting));
        assert_eq!(RemoteState::parse("ringing-ish"), None);
        assert_eq!(RemoteState::parse(""), None);
    }

    #[test]
    fn connect_then_call_appears_in_order() {
        let old = HfpSnapshot::default();
        let mut new = HfpSnapshot {
            phone: Some(phone()),
            calls: BTreeMap::new(),
            levels: PhoneLevels::default(),
            audio: None,
            codec: None,
            audio_failed: false,
            unopened: false,
        };
        new.calls.insert(
            "/c/0".into(),
            call(RemoteState::Incoming, Some("5550102030")),
        );
        let ev = diff(&old, &new);
        assert_eq!(ev.len(), 2);
        assert!(matches!(ev[0], HfpEvent::PhoneConnected { .. }));
        assert!(matches!(
            &ev[1],
            HfpEvent::CallAdded { id, state: RemoteState::Incoming, .. } if id == "/c/0"
        ));
    }

    #[test]
    fn another_phone_does_not_end_the_call_of_the_first() {
        let other = PhoneLink {
            address: Some("AA:BB:CC:DD:EE:00".into()),
            name: None,
        };
        let mut old = HfpSnapshot {
            phone: Some(phone()),
            ..HfpSnapshot::default()
        };
        old.calls
            .insert("/c/0".into(), call(RemoteState::Active, None));
        let new = HfpSnapshot {
            phone: Some(other),
            ..HfpSnapshot::default()
        };
        let events = diff(&old, &new);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0], HfpEvent::PhoneDisconnected);
        assert!(matches!(events[1], HfpEvent::PhoneConnected { .. }));
    }

    #[test]
    fn a_phone_that_has_not_opened_call_audio_says_so_with_each_connection() {
        let link = |unopened| HfpSnapshot {
            phone: Some(phone()),
            unopened,
            ..HfpSnapshot::default()
        };
        let away = HfpSnapshot::default();
        let said = |old: &HfpSnapshot, new: &HfpSnapshot| {
            let mut events = diff(old, new);
            events.retain(|e| matches!(e, HfpEvent::AudioUnopened(_)));
            events
        };
        let not_yet = [HfpEvent::AudioUnopened(true)];
        assert_eq!(said(&away, &link(true)), not_yet);
        assert_eq!(said(&link(true), &link(true)), []);
        assert_eq!(
            said(&link(true), &link(false)),
            [HfpEvent::AudioUnopened(false)]
        );
        // The telephony service started again: it has to be opened anew.
        assert_eq!(said(&link(false), &link(true)), not_yet);
        assert_eq!(said(&link(true), &away), []);
        assert_eq!(said(&away, &link(false)), []);
    }

    #[test]
    fn an_audio_link_that_breaks_says_so() {
        let link = |up, audio_failed| HfpSnapshot {
            phone: Some(phone()),
            audio: Some(up),
            audio_failed,
            ..HfpSnapshot::default()
        };
        assert_eq!(
            diff(&link(true, false), &link(false, true)),
            [HfpEvent::AudioFailed, HfpEvent::AudioLink(false)]
        );
        assert_eq!(
            diff(&link(true, false), &link(false, false)),
            [HfpEvent::AudioLink(false)]
        );
    }

    #[test]
    fn a_phone_that_goes_away_does_not_say_that_its_call_ended() {
        let mut old = HfpSnapshot {
            phone: Some(phone()),
            calls: BTreeMap::new(),
            levels: PhoneLevels::default(),
            audio: None,
            codec: None,
            audio_failed: false,
            unopened: false,
        };
        old.calls
            .insert("/c/0".into(), call(RemoteState::Active, None));
        let ev = diff(&old, &HfpSnapshot::default());
        assert_eq!(ev, vec![HfpEvent::PhoneDisconnected]);
    }

    #[test]
    fn the_audio_link_is_reported_when_it_changes() {
        let read = |audio| HfpSnapshot {
            phone: Some(phone()),
            audio,
            ..HfpSnapshot::default()
        };
        let (down, up) = (read(Some(false)), read(Some(true)));
        assert_eq!(diff(&down, &up), vec![HfpEvent::AudioLink(true)]);
        assert_eq!(diff(&up, &down), vec![HfpEvent::AudioLink(false)]);
        assert_eq!(diff(&up, &up), vec![]);
        assert_eq!(diff(&read(None), &read(None)), vec![]);
    }

    #[test]
    fn changed_fields_only() {
        let mut old = HfpSnapshot {
            phone: Some(phone()),
            calls: BTreeMap::new(),
            levels: PhoneLevels::default(),
            audio: None,
            codec: None,
            audio_failed: false,
            unopened: false,
        };
        old.calls
            .insert("/c/0".into(), call(RemoteState::Dialing, Some("1")));
        let mut new = old.clone();
        new.calls
            .insert("/c/0".into(), call(RemoteState::Active, Some("1")));
        assert_eq!(
            diff(&old, &new),
            vec![HfpEvent::CallChanged {
                id: "/c/0".into(),
                state: RemoteState::Active,
                number: Some("1".into()),
                name: None,
            }]
        );
    }

    #[test]
    fn disconnected_state_counts_as_removed() {
        let mut old = HfpSnapshot {
            phone: Some(phone()),
            calls: BTreeMap::new(),
            levels: PhoneLevels::default(),
            audio: None,
            codec: None,
            audio_failed: false,
            unopened: false,
        };
        old.calls
            .insert("/c/0".into(), call(RemoteState::Active, None));
        let mut new = old.clone();
        new.calls
            .insert("/c/0".into(), call(RemoteState::Disconnected, None));
        assert_eq!(
            diff(&old, &new),
            vec![HfpEvent::CallRemoved { id: "/c/0".into() }]
        );
    }

    #[test]
    fn number_cleared_is_reported() {
        let mut old = HfpSnapshot {
            phone: Some(phone()),
            calls: BTreeMap::new(),
            levels: PhoneLevels::default(),
            audio: None,
            codec: None,
            audio_failed: false,
            unopened: false,
        };
        old.calls
            .insert("/c/0".into(), call(RemoteState::Incoming, Some("9")));
        let mut new = old.clone();
        new.calls
            .insert("/c/0".into(), call(RemoteState::Incoming, None));
        assert_eq!(
            diff(&old, &new),
            vec![HfpEvent::CallChanged {
                id: "/c/0".into(),
                state: RemoteState::Incoming,
                number: None,
                name: None,
            }]
        );
    }

    #[test]
    fn refusals_of_the_telephony_service_keep_their_meaning() {
        let kind = |name: &str| telephony_refusal(name).map(|e| e.kind());
        let ours = "org.pipewire.Telephony.Error";
        assert_eq!(kind(&format!("{ours}.NotSupported")), Some("not_supported"));
        assert_eq!(kind(&format!("{ours}.InProgress")), Some("denied"));
        assert_eq!(kind(&format!("{ours}.InvalidState")), Some("denied"));
        assert_eq!(kind(&format!("{ours}.CME")), Some("denied"));
        assert_eq!(kind(&format!("{ours}.Newer")), None);
        assert_eq!(kind("org.freedesktop.DBus.Error.Failed"), None);
    }

    #[test]
    fn percentages_map_onto_the_five_step_scale() {
        for (percent, level) in [(0, 0), (9, 0), (10, 1), (50, 3), (89, 4), (90, 5), (255, 5)] {
            assert_eq!(level_from_percent(percent), level, "{percent}%");
        }
    }

    #[test]
    fn level_changes_are_reported_without_a_new_connection() {
        let levels = PhoneLevels {
            signal: Some(4),
            battery: Some(2),
        };
        let old = HfpSnapshot {
            phone: Some(phone()),
            ..HfpSnapshot::default()
        };
        let new = HfpSnapshot {
            levels,
            ..old.clone()
        };
        assert_eq!(diff(&old, &new), vec![HfpEvent::Levels(levels)]);
        // Going away reports the disconnect only.
        assert_eq!(
            diff(&new, &HfpSnapshot::default()),
            vec![HfpEvent::PhoneDisconnected]
        );
    }

    #[test]
    fn identical_snapshots_produce_nothing() {
        let s = HfpSnapshot {
            phone: Some(phone()),
            calls: BTreeMap::new(),
            levels: PhoneLevels::default(),
            audio: None,
            codec: None,
            audio_failed: false,
            unopened: false,
        };
        assert!(diff(&s, &s.clone()).is_empty());
    }
}
