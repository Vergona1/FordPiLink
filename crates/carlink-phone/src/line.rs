//! What one look at the telephony service says about a call, platform neutral.
//!
//! The service and the link to the phone are not the call: it goes on at the phone
//! when they are away. So a look that failed says nothing about the call for a
//! while, and a look that suddenly finds none is repeated before it is believed: as
//! a call is answered, the phone takes it off one list a moment before it is on the
//! other.

use std::time::Duration;

use tokio::time::Instant;

use crate::hfp::{HfpEvent, HfpSnapshot, RemoteState, diff, may_be_same};

/// How soon a look that found the call gone is repeated.
pub(crate) const LOOK_AGAIN: Duration = Duration::from_millis(300);
/// How long the telephony service may be away before its calls are lost.
const SERVICE_AWAY: Duration = Duration::from_secs(15);
/// A call whose phone went away counts as a call for this long.
const PHONE_AWAY: Duration = Duration::from_secs(60);

/// The last look, and what is in doubt since.
#[derive(Debug, Default)]
pub(crate) struct Line {
    last: HfpSnapshot,
    /// The last look found the call gone.
    doubt: bool,
    service_gone: Option<Instant>,
    /// Since when the phone of a call is away, and its address.
    lost: Option<(Instant, Option<String>)>,
}

fn has_call(snap: &HfpSnapshot) -> bool {
    let live = |s| s != RemoteState::Disconnected;
    snap.calls.values().any(|c| live(c.state))
}

impl Line {
    /// Takes in a look. `None`: look again after [`LOOK_AGAIN`].
    pub fn read(&mut self, snap: HfpSnapshot, now: Instant) -> Option<Vec<HfpEvent>> {
        self.service_gone = None;
        let had = has_call(&self.last);
        let same = may_be_same(self.last.address(), snap.address());
        if had && same && snap.phone.is_some() && !has_call(&snap) && !self.doubt {
            self.doubt = true;
            return None;
        }
        self.doubt = false;
        if had && (snap.phone.is_none() || !same) {
            self.lose(now);
        }
        // Another phone knows nothing of that call.
        let back = |of: &Option<String>| may_be_same(of.as_deref(), snap.address());
        if snap.phone.is_some() && self.lost.as_ref().is_some_and(|(_, of)| back(of)) {
            self.lost = None;
        }
        let events = diff(&self.last, &snap);
        self.last = snap;
        Some(events)
    }

    /// The service does not answer. `None`: there is a call, and it may be back soon.
    pub fn service_is_gone(&mut self, now: Instant) -> Option<Vec<HfpEvent>> {
        let since = *self.service_gone.get_or_insert(now);
        let had = has_call(&self.last);
        if had && now < since + SERVICE_AWAY {
            return None;
        }
        if had {
            self.lose(now);
        }
        self.doubt = false;
        let events = diff(&self.last, &HfpSnapshot::default());
        self.last = HfpSnapshot::default();
        Some(events)
    }

    /// The phone is in a call, or was when the link to it was lost a moment ago.
    pub fn in_call(&self, now: Instant) -> bool {
        has_call(&self.last) || self.lost(now).is_some()
    }

    /// The address of the phone whose call is out of reach. While there is one, no other
    /// phone is asked for.
    pub fn lost_phone(&self, now: Instant) -> Option<&str> {
        self.lost(now)?.as_deref()
    }

    fn lost(&self, now: Instant) -> Option<&Option<String>> {
        let (since, of) = self.lost.as_ref()?;
        (now < *since + PHONE_AWAY).then_some(of)
    }

    fn lose(&mut self, now: Instant) {
        self.lost = Some((now, self.last.address().map(str::to_owned)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hfp::{PhoneLink, RemoteCall};

    fn phone(calls: &[(&str, RemoteState)]) -> HfpSnapshot {
        let call = |state| RemoteCall {
            state,
            number: Some("1".into()),
            name: None,
        };
        HfpSnapshot {
            phone: Some(PhoneLink::default()),
            calls: calls
                .iter()
                .map(|(id, state)| ((*id).to_owned(), call(*state)))
                .collect(),
            ..HfpSnapshot::default()
        }
    }

    fn s(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn another_phone_is_not_the_one_with_the_call() {
        let of = |address: &str, calls: &[(&str, RemoteState)]| {
            let mut snap = phone(calls);
            snap.phone = Some(PhoneLink {
                address: Some(address.to_owned()),
                name: None,
            });
            snap
        };
        let (a, b) = ("AA:BB:CC:DD:EE:01", "AA:BB:CC:DD:EE:02");
        let active = [("a", RemoteState::Active)];
        let (mut line, t) = (Line::default(), Instant::now());
        line.read(of(a, &active), t);
        line.read(HfpSnapshot::default(), t);
        assert_eq!(line.lost_phone(t), Some(a));
        assert!(line.read(of(b, &[]), t + s(5)).is_some());
        assert_eq!(line.lost_phone(t + s(5)), Some(a), "still that one");
        assert!(line.in_call(t + s(59)) && !line.in_call(t + s(60)));
        line.read(of(a, &active), t + s(20));
        assert_eq!(line.lost_phone(t + s(20)), None);
        // It may also take the place of the first between two looks.
        let events = line.read(of(b, &[]), t + s(30)).unwrap();
        assert_eq!(events[0], HfpEvent::PhoneDisconnected);
        assert_eq!(line.lost_phone(t + s(31)), Some(a));
    }

    #[test]
    fn one_look_without_the_call_does_not_end_it() {
        let (mut line, t) = (Line::default(), Instant::now());
        assert!(
            line.read(phone(&[("a", RemoteState::Incoming)]), t)
                .is_some()
        );
        assert_eq!(line.read(phone(&[]), t), None, "look again");
        assert!(line.in_call(t));
        // It is there again under another name: told in one piece.
        let events = line.read(phone(&[("b", RemoteState::Active)]), t).unwrap();
        assert_eq!(events.len(), 2, "{events:?}");
        // Gone twice is gone.
        assert_eq!(line.read(phone(&[]), t), None);
        let events = line.read(phone(&[]), t).unwrap();
        assert_eq!(events, [HfpEvent::CallRemoved { id: "b".into() }]);
        assert!(!line.in_call(t));
    }

    #[test]
    fn a_service_that_comes_back_in_time_loses_no_call() {
        let (mut line, t) = (Line::default(), Instant::now());
        line.read(phone(&[("a", RemoteState::Active)]), t);
        for at in 0..15 {
            assert_eq!(line.service_is_gone(t + s(at)), None);
        }
        assert_eq!(
            line.read(phone(&[("a", RemoteState::Active)]), t + s(15)),
            Some(vec![])
        );
        // The next outage has its own time, and then it is lost.
        assert_eq!(line.service_is_gone(t + s(20)), None);
        let events = line.service_is_gone(t + s(35)).unwrap();
        assert_eq!(events, [HfpEvent::PhoneDisconnected]);
        assert!(line.in_call(t + s(90)) && !line.in_call(t + s(96)));
    }

    #[test]
    fn without_a_call_an_outage_is_told_at_once() {
        let (mut line, t) = (Line::default(), Instant::now());
        assert_eq!(line.service_is_gone(t), Some(vec![]));
        line.read(phone(&[]), t);
        let events = line.service_is_gone(t).unwrap();
        assert_eq!(events, [HfpEvent::PhoneDisconnected]);
        assert!(!line.in_call(t));
    }

    #[test]
    fn a_phone_lost_in_a_call_still_counts_for_a_minute() {
        let (mut line, t) = (Line::default(), Instant::now());
        line.read(phone(&[("a", RemoteState::Active)]), t);
        let events = line.read(HfpSnapshot::default(), t).unwrap();
        assert_eq!(events, [HfpEvent::PhoneDisconnected], "told at once");
        line.read(HfpSnapshot::default(), t + s(2));
        assert!(line.in_call(t + s(59)) && !line.in_call(t + s(60)));
        // Back without a call: that is the answer.
        line.read(phone(&[]), t + s(5));
        assert!(!line.in_call(t + s(6)));
    }
}
