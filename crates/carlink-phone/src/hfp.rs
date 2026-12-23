//! Platform-neutral model of what the telephony service reports.
//!
//! The Linux backends (PipeWire telephony or oFono over D-Bus) read the whole
//! state as an [`HfpSnapshot`] and hand the difference between two snapshots
//! to the call tracker as [`HfpEvent`]s. Keeping this step pure makes the
//! event sequence testable without a bus.

use std::collections::BTreeMap;

use carlink_core::Contact;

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

/// Everything the telephony service currently reports.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HfpSnapshot {
    /// The phone, when an audio gateway is connected.
    pub phone: Option<PhoneLink>,
    /// Calls by service object id (a D-Bus object path or oFono call path).
    pub calls: BTreeMap<String, RemoteCall>,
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
    /// The phone went away; all its calls are gone.
    PhoneDisconnected,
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
}

/// The events that turn snapshot `old` into snapshot `new`, in an order that
/// keeps the tracker consistent: calls end before the phone disconnects and
/// the phone connects before its calls appear.
///
/// A call in state [`RemoteState::Disconnected`] counts as absent.
pub fn diff(old: &HfpSnapshot, new: &HfpSnapshot) -> Vec<HfpEvent> {
    let mut out = Vec::new();
    let live = |c: &RemoteCall| c.state != RemoteState::Disconnected;
    let new_calls: BTreeMap<&String, &RemoteCall> =
        new.calls.iter().filter(|(_, c)| live(c)).collect();

    match (&old.phone, &new.phone) {
        (Some(_), None) => {
            for id in old.calls.keys() {
                out.push(HfpEvent::CallRemoved { id: id.clone() });
            }
            out.push(HfpEvent::PhoneDisconnected);
        }
        (old_phone, Some(phone)) if old_phone.as_ref() != Some(phone) => {
            out.push(HfpEvent::PhoneConnected {
                address: phone.address.clone(),
                name: phone.name.clone(),
            });
        }
        _ => {}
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
    fn disconnect_ends_calls_before_the_phone() {
        let mut old = HfpSnapshot {
            phone: Some(phone()),
            calls: BTreeMap::new(),
        };
        old.calls
            .insert("/c/0".into(), call(RemoteState::Active, None));
        let ev = diff(&old, &HfpSnapshot::default());
        assert_eq!(
            ev,
            vec![
                HfpEvent::CallRemoved { id: "/c/0".into() },
                HfpEvent::PhoneDisconnected
            ]
        );
    }

    #[test]
    fn changed_fields_only() {
        let mut old = HfpSnapshot {
            phone: Some(phone()),
            calls: BTreeMap::new(),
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
    fn identical_snapshots_produce_nothing() {
        let s = HfpSnapshot {
            phone: Some(phone()),
            calls: BTreeMap::new(),
        };
        assert!(diff(&s, &s.clone()).is_empty());
    }
}
