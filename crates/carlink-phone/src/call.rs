//! The call state machine (spec 06 section 4.5), as a pure data structure.
//!
//! [`CallTracker`] takes the [`HfpEvent`]s of a backend and answers the
//! questions the service needs: which call is primary, does the car ring, does
//! call audio have to flow, and what the public [`CallState`] looks like.
//!
//! ```text
//! Idle --incoming--> Ringing --answer--> Active --disconnected--> Idle
//! Idle --dial------> Dialing --alerting--> Alerting --active--> Active
//! Active --waiting call--> Active + Waiting --hold/release and answer--> Active (+ Held)
//! Active <-> Held (swap)
//! ```

use std::collections::BTreeMap;

use carlink_core::{CallState, CallStatus, ContactsRead, WaitingCall};

use crate::hfp::{HfpEvent, PhoneLevels, PhoneLink, RemoteState, may_be_same};

/// One call as the tracker keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedCall {
    /// Phase.
    pub state: RemoteState,
    /// Remote number.
    pub number: Option<String>,
    /// Remote name (from the service or the phone book).
    pub name: Option<String>,
    /// It has been ringing here: they called us.
    pub incoming: bool,
    /// Unix time (ms) the call first became active.
    pub active_since_unix_ms: Option<u64>,
}

/// Tracks the phone and its calls from backend events.
#[derive(Debug, Clone, Default)]
pub struct CallTracker {
    phone: Option<PhoneLink>,
    levels: PhoneLevels,
    calls: BTreeMap<String, TrackedCall>,
    /// Calls that were on when the link to the phone was lost. They may go on there.
    away: Vec<TrackedCall>,
    /// The address of the phone they were on.
    away_on: Option<String>,
    muted: bool,
}

impl CallTracker {
    /// An empty tracker (no phone, no calls).
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies one backend event. Phone-book events are not the tracker's job
    /// and are ignored here.
    pub fn apply(&mut self, event: &HfpEvent, now_unix_ms: u64) {
        match event {
            HfpEvent::PhoneConnected { address, name } => {
                self.phone = Some(PhoneLink {
                    address: address.clone(),
                    name: name.clone(),
                });
            }
            HfpEvent::PhoneDisconnected => {
                let phone = self.phone.take();
                self.levels = PhoneLevels::default();
                let calls = std::mem::take(&mut self.calls);
                // One that only rang goes on ringing at the phone.
                let on: Vec<TrackedCall> = calls
                    .into_values()
                    .filter(|c| !rings_here(c.state) && c.state != RemoteState::Disconnected)
                    .collect();
                if !on.is_empty() {
                    self.away = on;
                    self.away_on = phone.and_then(|p| p.address);
                }
            }
            HfpEvent::Together(events) => {
                let before = self.calls.clone();
                for event in events {
                    self.apply(event, now_unix_ms);
                }
                // A call the service lists under another name is still the same call.
                let gone: Vec<TrackedCall> = before
                    .iter()
                    .filter(|(id, _)| !self.calls.contains_key(*id))
                    .map(|(_, call)| call.clone())
                    .collect();
                for (id, call) in &mut self.calls {
                    if !before.contains_key(id) {
                        call.go_on_from(&gone);
                    }
                }
            }
            HfpEvent::Levels(levels) => self.levels = *levels,
            HfpEvent::CallAdded {
                id,
                state,
                number,
                name,
            } => {
                let active_since = (*state == RemoteState::Active).then_some(now_unix_ms);
                let mut call = TrackedCall {
                    state: *state,
                    number: number.clone(),
                    name: name.clone(),
                    incoming: rings_here(*state),
                    active_since_unix_ms: active_since,
                };
                // The phone is back and says what became of the call, or another phone
                // has one of its own.
                let same = self.phone_is_back();
                let away = std::mem::take(&mut self.away);
                if same {
                    call.go_on_from(&away);
                }
                self.calls.insert(id.clone(), call);
            }
            HfpEvent::CallChanged {
                id,
                state,
                number,
                name,
            } => {
                let Some(call) = self.calls.get_mut(id) else {
                    // The service reports a change for a call we never saw
                    // added (a missed signal): adopt it as a new call.
                    self.apply(
                        &HfpEvent::CallAdded {
                            id: id.clone(),
                            state: *state,
                            number: number.clone(),
                            name: name.clone(),
                        },
                        now_unix_ms,
                    );
                    return;
                };
                // The call timer starts at the first connection and keeps running
                // through hold and resume.
                if *state == RemoteState::Active {
                    call.active_since_unix_ms.get_or_insert(now_unix_ms);
                }
                call.state = *state;
                call.incoming |= rings_here(*state);
                call.number = number.clone();
                // A name the service stopped reporting keeps the one we had
                // (the phone book may still know it).
                if name.is_some() {
                    call.name = name.clone();
                }
            }
            HfpEvent::CallRemoved { id } => {
                self.calls.remove(id);
            }
            HfpEvent::PhoneBook(_)
            | HfpEvent::NoPhoneBook(_)
            | HfpEvent::ListsAsked
            | HfpEvent::Favourites(_)
            | HfpEvent::Calls(_)
            | HfpEvent::AudioFailed
            | HfpEvent::AudioUnopened(_)
            | HfpEvent::AudioLink(_) => {}
        }
    }

    /// The link to the phone was lost in a call, and the phone has not said yet what
    /// became of it.
    pub fn is_away(&self) -> bool {
        self.calls.is_empty() && !self.away.is_empty()
    }

    /// The phone that had the lost call is connected, not just any.
    pub fn phone_is_back(&self) -> bool {
        let here = self.phone.as_ref();
        here.is_some_and(|p| may_be_same(p.address.as_deref(), self.away_on.as_deref()))
    }

    /// The ids of the calls in any phase.
    pub fn ids(&self) -> Vec<String> {
        self.calls.keys().cloned().collect()
    }

    /// Nothing more is expected of the calls that were lost with the link.
    pub fn drop_away(&mut self) {
        self.away.clear();
    }

    /// Records a name found in the phone book for a call.
    pub fn set_name(&mut self, id: &str, name: String) {
        if let Some(call) = self.calls.get_mut(id) {
            call.name = Some(name);
        }
    }

    /// Records the microphone mute state (the car microphone is muted by us).
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    /// Microphone mute state.
    pub const fn muted(&self) -> bool {
        self.muted
    }

    /// The connected phone, if any.
    pub fn phone(&self) -> Option<&PhoneLink> {
        self.phone.as_ref()
    }

    /// `true` when any call exists in any phase.
    pub fn has_calls(&self) -> bool {
        !self.calls.is_empty()
    }

    /// The number of calls in any phase.
    pub fn call_count(&self) -> usize {
        self.calls.len()
    }

    /// The call being shown, which is also the one "end" acts on: an outgoing call
    /// first, then an active one, a held one, and one that rings. A call dialled beside
    /// another is there before the phone reports the first one as held.
    pub fn primary_id(&self) -> Option<&str> {
        const ORDER: [RemoteState; 6] = [
            RemoteState::Alerting,
            RemoteState::Dialing,
            RemoteState::Active,
            RemoteState::Held,
            RemoteState::Incoming,
            RemoteState::Waiting,
        ];
        ORDER.iter().find_map(|s| self.first_in(*s))
    }

    /// The call on hold behind the one being shown.
    pub fn held_behind_id(&self) -> Option<&str> {
        let primary = self.primary_id();
        self.first_in(RemoteState::Held)
            .filter(|id| Some(*id) != primary)
    }

    /// The connected call behind the one being shown: on hold, or about to be while
    /// another one is dialled.
    fn behind_id(&self) -> Option<&str> {
        let primary = self.primary_id();
        self.first_in(RemoteState::Active)
            .filter(|id| Some(*id) != primary)
            .or_else(|| self.held_behind_id())
    }

    /// `true` when the only call is on hold.
    pub fn only_held(&self) -> bool {
        self.calls.len() == 1 && self.first_in(RemoteState::Held).is_some()
    }

    /// The call that rings the car: the first incoming call, or a waiting call
    /// whose connected call has ended (PipeWire may keep calling it "waiting").
    pub fn ringing_id(&self) -> Option<&str> {
        self.first_in(RemoteState::Incoming).or_else(|| {
            if self.has_active_or_held() {
                None
            } else {
                self.first_in(RemoteState::Waiting)
            }
        })
    }

    /// A second incoming call while another call is connected (call waiting).
    pub fn waiting_id(&self) -> Option<&str> {
        if self.has_active_or_held() {
            self.first_in(RemoteState::Incoming)
                .or_else(|| self.first_in(RemoteState::Waiting))
        } else {
            None
        }
    }

    /// Spec 4.5: an incoming call exists and no call is active.
    pub fn ring_wanted(&self) -> bool {
        self.ringing_id().is_some() && self.first_in(RemoteState::Active).is_none()
    }

    /// Spec 4.5: a call is dialing, alerting, active or held, so the call audio
    /// bridge should be running.
    pub fn audio_wanted(&self) -> bool {
        self.calls.values().any(|c| {
            matches!(
                c.state,
                RemoteState::Dialing
                    | RemoteState::Alerting
                    | RemoteState::Active
                    | RemoteState::Held
            )
        })
    }

    /// Calls with a number but no name yet, for phone-book lookup. Some phones give
    /// the number as the name.
    pub fn unnamed_numbers(&self) -> Vec<(String, String)> {
        self.calls
            .iter()
            .filter(|(_, c)| {
                let name = c.name.as_deref().unwrap_or_default();
                !name.chars().any(char::is_alphabetic)
            })
            .filter_map(|(id, c)| c.number.as_ref().map(|n| (id.clone(), n.clone())))
            .collect()
    }

    /// The public snapshot for the shell and the event bus.
    pub fn snapshot(&self) -> CallState {
        let call = |id: Option<&str>| id.and_then(|id| self.calls.get(id));
        let other = |id: Option<&str>| {
            call(id).map(|c| WaitingCall {
                number: c.number.clone(),
                name: c.name.clone(),
                incoming: c.incoming,
            })
        };
        let lost = self.is_away();
        let (primary, behind) = if lost {
            // The one that was talking first.
            let first = self.away.iter().position(|c| c.state != RemoteState::Held);
            let first = first.unwrap_or(0);
            let mut rest = self.away.iter().enumerate();
            let behind = rest.find(|(i, _)| *i != first).map(|(_, c)| WaitingCall {
                number: c.number.clone(),
                name: c.name.clone(),
                incoming: c.incoming,
            });
            (self.away.get(first), behind)
        } else {
            (call(self.primary_id()), other(self.behind_id()))
        };
        CallState {
            link_lost: lost,
            phone_connected: self.phone.is_some(),
            phone: 0,
            phone_name: self.phone.as_ref().and_then(|p| p.name.clone()),
            status: primary.map_or(CallStatus::Idle, |c| status_of(c.state)),
            number: primary.and_then(|c| c.number.clone()),
            name: primary.and_then(|c| c.name.clone()),
            incoming: primary.is_some_and(|c| c.incoming),
            active_since_unix_ms: primary.and_then(|c| c.active_since_unix_ms),
            muted: self.muted,
            signal: self.levels.signal,
            battery: self.levels.battery,
            waiting: other(self.waiting_id()),
            held: behind,
            // The backend knows this, not the calls.
            can_hold: false,
            can_add: false,
            audio_in_car: None,
            car_has_call: false,
            // The actor knows these, and the number of the phone.
            contacts: ContactsRead::NotYet,
            contacts_at_unix_ms: None,
        }
    }

    /// The first call in `state`. PipeWire may list a dialled call twice, once
    /// without its number, so one with a number comes first.
    fn first_in(&self, state: RemoteState) -> Option<&str> {
        self.calls
            .iter()
            .filter(|(_, c)| c.state == state)
            .min_by_key(|(_, c)| c.number.is_none())
            .map(|(id, _)| id.as_str())
    }

    /// `true` when a call is connected (active or on hold).
    pub fn has_active_or_held(&self) -> bool {
        self.first_in(RemoteState::Active).is_some() || self.first_in(RemoteState::Held).is_some()
    }
}

impl TrackedCall {
    /// Takes over what is known of the call among `earlier` that this one is.
    fn go_on_from(&mut self, earlier: &[Self]) {
        let connected = matches!(self.state, RemoteState::Active | RemoteState::Held);
        let same = |c: &&Self| match (&c.number, &self.number) {
            (Some(a), Some(b)) => a == b,
            _ => earlier.len() == 1,
        };
        let Some(before) = earlier.iter().find(same).filter(|_| connected) else {
            return;
        };
        self.active_since_unix_ms = before.active_since_unix_ms.or(self.active_since_unix_ms);
        self.incoming |= before.incoming;
        if self.number.is_none() {
            self.number.clone_from(&before.number);
        }
        if self.name.is_none() {
            self.name.clone_from(&before.name);
        }
    }
}

/// The call rings on our side.
const fn rings_here(state: RemoteState) -> bool {
    matches!(state, RemoteState::Incoming | RemoteState::Waiting)
}

/// Maps a service phase to the public phase.
const fn status_of(state: RemoteState) -> CallStatus {
    match state {
        RemoteState::Active => CallStatus::Active,
        RemoteState::Held => CallStatus::Held,
        RemoteState::Dialing => CallStatus::Dialing,
        RemoteState::Alerting => CallStatus::Alerting,
        RemoteState::Incoming | RemoteState::Waiting => CallStatus::Incoming,
        RemoteState::Disconnected => CallStatus::Idle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000;

    fn connect(t: &mut CallTracker) {
        t.apply(
            &HfpEvent::PhoneConnected {
                address: Some("AA:BB:CC:DD:EE:FF".into()),
                name: Some("iPhone".into()),
            },
            NOW,
        );
    }

    fn add(t: &mut CallTracker, id: &str, state: RemoteState, number: Option<&str>) {
        t.apply(
            &HfpEvent::CallAdded {
                id: id.into(),
                state,
                number: number.map(str::to_owned),
                name: None,
            },
            NOW,
        );
    }

    fn set(t: &mut CallTracker, id: &str, state: RemoteState, at: u64) {
        t.apply(
            &HfpEvent::CallChanged {
                id: id.into(),
                state,
                number: None,
                name: None,
            },
            at,
        );
    }

    #[test]
    fn incoming_call_rings_and_answers() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(
            &mut t,
            "/ag0/call0",
            RemoteState::Incoming,
            Some("5550102030"),
        );
        assert!(t.ring_wanted());
        assert!(!t.audio_wanted());
        assert_eq!(t.ringing_id(), Some("/ag0/call0"));
        let s = t.snapshot();
        assert_eq!(s.status, CallStatus::Incoming);
        assert_eq!(s.number.as_deref(), Some("5550102030"));

        set(&mut t, "/ag0/call0", RemoteState::Active, 2_000);
        assert!(!t.ring_wanted());
        assert!(t.audio_wanted());
        let s = t.snapshot();
        assert_eq!(s.status, CallStatus::Active);
        assert_eq!(s.active_since_unix_ms, Some(2_000));
    }

    #[test]
    fn a_call_outlives_the_link_to_its_phone() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "a", RemoteState::Incoming, Some("1"));
        set(&mut t, "a", RemoteState::Active, 2_000);
        t.apply(&HfpEvent::PhoneDisconnected, 9_000);
        let s = t.snapshot();
        assert!(s.link_lost && !s.phone_connected);
        assert_eq!(
            (s.status, s.active_since_unix_ms),
            (CallStatus::Active, Some(2_000))
        );
        assert!(
            !t.has_calls() && !t.audio_wanted(),
            "there is no sound to bring"
        );
        // A second loss on the way back changes nothing.
        connect(&mut t);
        assert!(t.snapshot().link_lost);
        t.apply(&HfpEvent::PhoneDisconnected, 10_000);
        connect(&mut t);
        // The phone tells of it, under another name.
        add(&mut t, "b", RemoteState::Active, None);
        let s = t.snapshot();
        assert!(!s.link_lost && s.incoming);
        assert_eq!(
            (s.status, s.active_since_unix_ms),
            (CallStatus::Active, Some(2_000))
        );

        t.apply(&HfpEvent::PhoneDisconnected, 11_000);
        t.drop_away();
        assert_eq!(t.snapshot().status, CallStatus::Idle);
    }

    #[test]
    fn what_only_rang_is_gone_with_the_phone() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "a", RemoteState::Incoming, Some("1"));
        t.apply(&HfpEvent::PhoneDisconnected, NOW);
        assert_eq!(t.snapshot().status, CallStatus::Idle);
        assert!(!t.snapshot().link_lost);
    }

    #[test]
    fn a_call_listed_under_another_name_keeps_its_time() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "a", RemoteState::Active, Some("1"));
        let moved = HfpEvent::Together(vec![
            HfpEvent::CallRemoved { id: "a".into() },
            HfpEvent::CallAdded {
                id: "b".into(),
                state: RemoteState::Active,
                number: Some("1".into()),
                name: None,
            },
        ]);
        t.apply(&moved, 60_000);
        assert_eq!(t.snapshot().active_since_unix_ms, Some(NOW));
        // Another call is another call.
        let next = HfpEvent::Together(vec![
            HfpEvent::CallRemoved { id: "b".into() },
            HfpEvent::CallAdded {
                id: "c".into(),
                state: RemoteState::Active,
                number: Some("2".into()),
                name: None,
            },
        ]);
        t.apply(&next, 90_000);
        assert_eq!(t.snapshot().active_since_unix_ms, Some(90_000));
    }

    #[test]
    fn outgoing_call_walks_dialing_alerting_active() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "c", RemoteState::Dialing, Some("1"));
        assert!(t.audio_wanted());
        assert!(!t.ring_wanted());
        assert_eq!(t.snapshot().status, CallStatus::Dialing);
        set(&mut t, "c", RemoteState::Alerting, NOW);
        assert_eq!(t.snapshot().status, CallStatus::Alerting);
        assert_eq!(t.snapshot().active_since_unix_ms, None);
        set(&mut t, "c", RemoteState::Active, 3_000);
        assert_eq!(t.snapshot().status, CallStatus::Active);
    }

    #[test]
    fn active_call_with_waiting_call() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "a", RemoteState::Active, Some("1"));
        add(&mut t, "b", RemoteState::Incoming, Some("2"));
        // A call is active, so the second one does not ring the car.
        assert!(!t.ring_wanted());
        assert_eq!(t.primary_id(), Some("a"));
        assert_eq!(t.waiting_id(), Some("b"));
        let snapshot = t.snapshot();
        assert_eq!(snapshot.number.as_deref(), Some("1"));
        let waiting = snapshot.waiting.expect("the second call is reported");
        assert_eq!(waiting.number.as_deref(), Some("2"));
    }

    #[test]
    fn held_call_is_primary_when_nothing_is_active() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "a", RemoteState::Held, Some("1"));
        add(&mut t, "b", RemoteState::Active, Some("2"));
        assert_eq!(t.primary_id(), Some("b"));
        set(&mut t, "b", RemoteState::Held, NOW);
        set(&mut t, "a", RemoteState::Active, NOW);
        assert_eq!(t.primary_id(), Some("a"));
    }

    #[test]
    fn waiting_state_is_reported_as_incoming() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "a", RemoteState::Active, Some("1"));
        add(&mut t, "b", RemoteState::Waiting, Some("2"));
        assert_eq!(t.waiting_id(), Some("b"));
        assert!(t.waiting_id().is_some());
        assert_eq!(status_of(RemoteState::Waiting), CallStatus::Incoming);
    }

    #[test]
    fn waiting_state_call_is_the_waiting_call_while_another_is_active() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "a", RemoteState::Active, Some("1"));
        add(&mut t, "b", RemoteState::Waiting, Some("2"));
        assert_eq!(t.waiting_id(), Some("b"));
        // It does not ring the car, and the connected call stays primary.
        assert_eq!(t.ringing_id(), None);
        assert!(!t.ring_wanted());
        assert_eq!(t.primary_id(), Some("a"));
    }

    #[test]
    fn no_waiting_call_without_a_connected_call() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "b", RemoteState::Waiting, Some("2"));
        assert_eq!(t.waiting_id(), None);
    }

    #[test]
    fn a_waiting_call_rings_once_the_connected_call_ended() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "a", RemoteState::Active, Some("1"));
        add(&mut t, "b", RemoteState::Waiting, Some("2"));
        t.apply(&HfpEvent::CallRemoved { id: "a".into() }, NOW);
        assert_eq!(t.snapshot().status, CallStatus::Incoming);
        assert_eq!(t.ringing_id(), Some("b"));
        assert!(t.ring_wanted());
    }

    #[test]
    fn hang_up_acts_on_the_foreground_call() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "a", RemoteState::Held, Some("1"));
        assert_eq!(t.primary_id(), Some("a"));
        assert!(t.only_held());
        add(&mut t, "b", RemoteState::Dialing, Some("2"));
        assert_eq!(t.primary_id(), Some("b"));
        assert!(!t.only_held());
    }

    #[test]
    fn a_call_dialled_beside_an_active_one_is_the_one_shown_and_ended() {
        for state in [RemoteState::Dialing, RemoteState::Alerting] {
            let mut t = CallTracker::new();
            connect(&mut t);
            add(&mut t, "a", RemoteState::Active, Some("1"));
            add(&mut t, "b", state, Some("2"));
            assert_eq!(t.primary_id(), Some("b"));
            let two = t.snapshot();
            assert_eq!(two.status, status_of(state));
            assert_eq!(two.number.as_deref(), Some("2"));
            let first = two.held.expect("the first call is behind it");
            assert_eq!(first.number.as_deref(), Some("1"));
            // Not on hold yet, so there is nothing to swap with.
            assert_eq!(t.held_behind_id(), None);
        }
    }

    #[test]
    fn a_held_call_is_shown_as_held_and_behind_another_one() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "a", RemoteState::Incoming, Some("1"));
        t.apply(
            &HfpEvent::CallChanged {
                id: "a".into(),
                state: RemoteState::Held,
                number: Some("1".into()),
                name: None,
            },
            NOW,
        );
        let alone = t.snapshot();
        assert_eq!(alone.status, CallStatus::Held);
        assert!(alone.incoming);
        assert_eq!(alone.held, None);

        add(&mut t, "b", RemoteState::Dialing, Some("2"));
        let two = t.snapshot();
        assert_eq!(two.status, CallStatus::Dialing);
        assert_eq!(two.number.as_deref(), Some("2"));
        assert!(!two.incoming);
        let held = two.held.expect("the first call is behind it");
        assert_eq!(held.number.as_deref(), Some("1"));
        assert!(held.incoming);
    }

    #[test]
    fn a_dialled_call_listed_twice_shows_its_number() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "call1", RemoteState::Dialing, None);
        add(&mut t, "call2", RemoteState::Dialing, Some("2"));
        assert_eq!(t.snapshot().number.as_deref(), Some("2"));
    }

    #[test]
    fn call_ends_and_state_returns_to_idle() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "c", RemoteState::Active, Some("1"));
        t.apply(&HfpEvent::CallRemoved { id: "c".into() }, NOW);
        assert!(!t.has_calls());
        assert!(!t.audio_wanted());
        assert_eq!(t.snapshot().status, CallStatus::Idle);
        assert!(t.snapshot().phone_connected);
    }

    #[test]
    fn phone_disconnect_clears_everything() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "c", RemoteState::Active, None);
        t.apply(&HfpEvent::PhoneDisconnected, NOW);
        assert!(!t.has_calls());
        assert!(t.phone().is_none());
        assert!(!t.snapshot().phone_connected);
    }

    #[test]
    fn name_is_kept_when_service_stops_sending_it() {
        let mut t = CallTracker::new();
        connect(&mut t);
        t.apply(
            &HfpEvent::CallAdded {
                id: "c".into(),
                state: RemoteState::Incoming,
                number: Some("5".into()),
                name: Some("Ana".into()),
            },
            NOW,
        );
        set(&mut t, "c", RemoteState::Active, NOW);
        assert_eq!(t.snapshot().name.as_deref(), Some("Ana"));
    }

    #[test]
    fn phone_book_name_fills_unnamed_calls() {
        let mut t = CallTracker::new();
        connect(&mut t);
        add(&mut t, "c", RemoteState::Incoming, Some("5550102030"));
        assert_eq!(
            t.unnamed_numbers(),
            vec![("c".to_owned(), "5550102030".to_owned())]
        );
        t.set_name("c", "Ana".into());
        assert!(t.unnamed_numbers().is_empty());
        assert_eq!(t.snapshot().name.as_deref(), Some("Ana"));
    }

    #[test]
    fn change_for_unknown_call_is_adopted() {
        let mut t = CallTracker::new();
        connect(&mut t);
        set(&mut t, "ghost", RemoteState::Alerting, NOW);
        assert_eq!(t.snapshot().status, CallStatus::Alerting);
    }

    #[test]
    fn mute_is_reported_in_snapshot() {
        let mut t = CallTracker::new();
        connect(&mut t);
        t.set_muted(true);
        assert!(t.snapshot().muted);
        assert_eq!(t.snapshot().phone_name.as_deref(), Some("iPhone"));
    }

    #[test]
    fn levels_are_shown_and_cleared_with_the_phone() {
        let mut t = CallTracker::new();
        connect(&mut t);
        t.apply(
            &HfpEvent::Levels(PhoneLevels {
                signal: Some(3),
                battery: Some(5),
            }),
            NOW,
        );
        assert_eq!(t.snapshot().signal, Some(3));
        assert_eq!(t.snapshot().battery, Some(5));
        t.apply(&HfpEvent::PhoneDisconnected, NOW);
        assert_eq!(t.snapshot().signal, None);
        assert_eq!(t.snapshot().battery, None);
    }

    #[test]
    fn idle_snapshot_has_no_call_fields() {
        let s = CallTracker::new().snapshot();
        assert_eq!(s.status, CallStatus::Idle);
        assert!(s.number.is_none());
        assert!(!s.phone_connected);
    }
}
