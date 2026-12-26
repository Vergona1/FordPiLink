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
/// A phone that is back tells of its call within this time, or it is over. How long
/// PipeWire takes for that is not measured; the log says it each time.
pub(crate) const BACK_LIMIT: Duration = Duration::from_secs(8);
/// The same for one that has its audio link up and lists no call. Longer calls are rare
/// after such a fault, and a link that hangs must not keep Bluetooth busy for ever.
const UNLISTED_LIMIT: Duration = Duration::from_secs(600);

/// The last look, and what is in doubt since.
#[derive(Debug, Default)]
pub(crate) struct Line {
    last: HfpSnapshot,
    /// The last look found the call gone.
    doubt: bool,
    service_gone: Option<Instant>,
    /// Since when the phone of a call is away, and its address.
    lost: Option<(Instant, Option<String>)>,
    /// That phone is back, but without the call.
    unlisted: Option<Unlisted>,
}

/// A phone that is back and does not list its call.
#[derive(Debug)]
struct Unlisted {
    since: Instant,
    /// Since when its audio link is down. It opens that a moment after it is back.
    quiet: Option<Instant>,
}

fn has_call(snap: &HfpSnapshot) -> bool {
    let live = |s| s != RemoteState::Disconnected;
    snap.calls.values().any(|c| live(c.state))
}

impl Line {
    /// Takes in a look. `None`: look again after [`LOOK_AGAIN`].
    pub fn read(&mut self, snap: HfpSnapshot, now: Instant) -> Option<Vec<HfpEvent>> {
        let restarted = self.service_gone.take().is_some();
        let had = has_call(&self.last);
        let same = may_be_same(self.last.address(), snap.address());
        if had && same && restarted && snap.phone.is_some() && !has_call(&snap) {
            // It may not know of a call that was there before it. So the call is lost
            // with its phone, not over: the phone is back without it.
            self.doubt = false;
            self.lose(now);
            self.look_for_lost(&snap, now);
            let nobody = HfpSnapshot::default();
            let mut events = diff(&self.last, &nobody);
            events.extend(diff(&nobody, &snap));
            self.last = snap;
            return Some(events);
        }
        if had && same && snap.phone.is_some() && !has_call(&snap) && !self.doubt {
            self.doubt = true;
            return None;
        }
        self.doubt = false;
        if had && (snap.phone.is_none() || !same) {
            self.lose(now);
        }
        self.look_for_lost(&snap, now);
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
        // Whoever was back is away again.
        self.unlisted = None;
        self.doubt = false;
        let events = diff(&self.last, &HfpSnapshot::default());
        self.last = HfpSnapshot::default();
        Some(events)
    }

    /// The phone is in a call, or was when the link to it was lost a moment ago.
    pub fn in_call(&self, now: Instant) -> bool {
        has_call(&self.last) || self.lost(now).is_some()
    }

    /// The phone is back after a call was lost and does not list it, but the call may go
    /// on: the audio link is up, or was a moment ago, or may still come.
    pub fn is_unlisted(&self) -> bool {
        self.unlisted.is_some()
    }

    /// What a look says of the call that was lost. Another phone knows nothing of it.
    fn look_for_lost(&mut self, snap: &HfpSnapshot, now: Instant) {
        let back = |of: &Option<String>| may_be_same(of.as_deref(), snap.address());
        let Some((since, _)) = self.lost.as_mut().filter(|(_, of)| back(of)) else {
            return;
        };
        if snap.phone.is_none() {
            self.unlisted = None;
            return;
        }
        let unlisted = self.unlisted.get_or_insert(Unlisted {
            since: now,
            quiet: None,
        });
        let goes_on = if snap.audio == Some(true) {
            unlisted.quiet = None;
            *since = now;
            now < unlisted.since + UNLISTED_LIMIT
        } else {
            let quiet = *unlisted.quiet.get_or_insert(now);
            now < quiet + BACK_LIMIT && now < *since + PHONE_AWAY
        };
        if has_call(snap) || !goes_on {
            (self.lost, self.unlisted) = (None, None);
        }
    }

    /// The address of the phone whose call is out of reach. While there is one, no other
    /// phone is asked for. One that is back is not asked for either.
    pub fn lost_phone(&self, now: Instant) -> Option<&str> {
        let away = self.lost(now).filter(|_| self.unlisted.is_none());
        away?.as_deref()
    }

    fn lost(&self, now: Instant) -> Option<&Option<String>> {
        let (since, of) = self.lost.as_ref()?;
        (now < *since + PHONE_AWAY).then_some(of)
    }

    fn lose(&mut self, now: Instant) {
        self.lost = Some((now, self.last.address().map(str::to_owned)));
        self.unlisted = None;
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
    fn a_service_that_comes_back_without_the_call_has_not_ended_it() {
        let (mut line, t) = (Line::default(), Instant::now());
        line.read(phone(&[("a", RemoteState::Active)]), t);
        assert_eq!(line.service_is_gone(t), None);
        let mut back = phone(&[]);
        back.audio = Some(true);
        let events = line.read(back.clone(), t + s(3)).unwrap();
        assert_eq!(events[0], HfpEvent::PhoneDisconnected);
        assert!(matches!(events[1], HfpEvent::PhoneConnected { .. }));
        assert_eq!(events[2], HfpEvent::AudioLink(true));
        assert_eq!(events.len(), 3, "{events:?}");
        // While its sound is here it goes on.
        assert!(line.is_unlisted());
        line.read(back.clone(), t + s(90));
        assert!(line.in_call(t + s(91)));
        // The service finds the call again, or its link ends.
        let mut line_b = Line::default();
        line_b.read(phone(&[("a", RemoteState::Active)]), t);
        line_b.service_is_gone(t);
        line_b.read(back.clone(), t + s(3));
        let found = line_b.read(phone(&[("a", RemoteState::Active)]), t + s(5));
        assert!(matches!(
            found.unwrap().last(),
            Some(HfpEvent::CallAdded { .. })
        ));
        assert!(!line_b.is_unlisted() && line_b.in_call(t + s(5)));
        line.read(phone(&[]), t + s(100));
        line.read(phone(&[]), t + s(107));
        assert!(line.is_unlisted() && line.in_call(t + s(107)));
        line.read(phone(&[]), t + s(108));
        assert!(!line.is_unlisted() && !line.in_call(t + s(108)));

        // A link that hangs does not count for ever.
        let mut line = Line::default();
        line.read(phone(&[("a", RemoteState::Active)]), t);
        line.service_is_gone(t);
        for at in (0..=610).step_by(10) {
            line.read(back.clone(), t + s(at));
        }
        assert!(!line.is_unlisted() && !line.in_call(t + s(610)));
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
        // Back without a call: that is the answer, unless its sound comes in time.
        line.read(phone(&[]), t + s(5));
        line.read(phone(&[]), t + s(12));
        assert!(line.in_call(t + s(12)));
        line.read(phone(&[]), t + s(13));
        assert!(!line.in_call(t + s(13)));
    }

    #[test]
    fn a_phone_that_is_back_may_open_its_audio_a_moment_later() {
        let quiet = HfpSnapshot {
            audio: Some(false),
            ..phone(&[])
        };
        let heard = HfpSnapshot {
            audio: Some(true),
            ..phone(&[])
        };
        // Whether the service was gone for a moment, or so long that the call was lost.
        for away in [1, 20] {
            let (mut line, t) = (Line::default(), Instant::now());
            line.read(phone(&[("a", RemoteState::Active)]), t);
            line.service_is_gone(t);
            line.service_is_gone(t + s(away));
            let back = t + s(away + 1);
            line.read(quiet.clone(), back);
            assert!(line.in_call(back) && line.is_unlisted());
            for at in [1, 9, 300] {
                line.read(heard.clone(), back + s(at));
                assert!(line.in_call(back + s(at)) && line.is_unlisted());
            }
        }
    }

    #[test]
    fn a_phone_that_is_back_is_not_looked_for() {
        let address = "AA:BB:CC:DD:EE:01";
        let of = |calls: &[(&str, RemoteState)]| HfpSnapshot {
            phone: Some(PhoneLink {
                address: Some(address.to_owned()),
                name: None,
            }),
            audio: Some(true),
            ..phone(calls)
        };
        let (mut line, t) = (Line::default(), Instant::now());
        line.read(of(&[("a", RemoteState::Active)]), t);
        line.service_is_gone(t);
        line.read(of(&[]), t + s(2));
        assert!(line.in_call(t + s(2)));
        assert_eq!(line.lost_phone(t + s(2)), None, "it is here");
        // The service or the phone goes once more.
        line.service_is_gone(t + s(3));
        assert_eq!(line.lost_phone(t + s(3)), Some(address));
        line.read(of(&[]), t + s(4));
        line.read(HfpSnapshot::default(), t + s(5));
        assert_eq!(line.lost_phone(t + s(5)), Some(address));
    }
}
