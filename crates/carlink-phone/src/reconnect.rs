//! Which phone the Pi calls back, and when (spec 06 section 4.4), platform
//! neutral.
//!
//! The Pi gets its power with the ignition, so an outage usually starts with
//! the phone already in the cab: attempts are dense at first, then regular for
//! as long as it takes. Each attempt asks one phone, starting with the one that
//! was connected last. Paging shares the antenna with Wi-Fi, so there is never
//! more than one attempt and always a pause after it.
//!
//! A phone that its owner disconnected is left alone until the car starts
//! again, unless it comes back by itself.
//!
//! A phone that is near and turns the link down again and again is asked less and
//! less often: something else may have its calls, and may have one right now. Its owner
//! is told once, and not again before the link has worked.
//!
//! While a call is out of reach with its phone, only that phone is asked: another one
//! that connects would take its place.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use carlink_core::config::PhoneConfig;
use carlink_core::fsutil;
use tokio::time::Instant;

use crate::is_bluetooth_address;

/// Attempts are dense for this long after an outage began.
pub const DENSE_FOR: Duration = Duration::from_secs(120);
/// From one attempt to the next in that time.
pub const DENSE_EVERY: Duration = Duration::from_secs(3);
/// The antenna is left alone for at least this long after an attempt.
const REST: Duration = Duration::from_secs(1);
/// A phone that refused our key this often in a row has deleted the pairing.
const REFUSALS: u32 = 2;
/// Such a phone is asked again only after this long; each request may show a
/// question on it.
const REFUSED_PAUSE: Duration = Duration::from_secs(300);
/// Turned down this often, with no other failure in between, a phone is asked less often, and its owner is
/// told once.
const TURNED_DOWN: u32 = 5;
/// The pauses from then on; the last one stays.
const TURNED_DOWN_PAUSES: [Duration; 4] = [
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
];
/// Attempts for a phone that is connected without hands-free, before the
/// others get their turn again.
const CONNECTED_TRIES: u32 = 3;

/// A paired phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownPhone {
    /// Bluetooth address.
    pub address: String,
    /// Some connection to it is up (not necessarily hands-free).
    pub connected: bool,
}

/// How an attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The phone took it, or is connecting already.
    Reached,
    /// Not in range, busy, or no hands-free service here yet.
    Away,
    /// The phone does not accept our key: its owner deleted the pairing.
    Refused,
    /// The phone is near and answers, but does not want this link.
    TurnedDown,
}

/// What the owner is to be told, once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tell {
    /// The phone has to be paired again.
    PairAgain,
    /// The phone keeps turning the link down.
    TurnedDown,
}

/// Reads the answer of BlueZ to a failed connect request.
pub fn outcome_of(error_name: &str, message: &str) -> Outcome {
    let message = message.to_ascii_lowercase();
    match error_name.rsplit('.').next().unwrap_or_default() {
        "InProgress" | "AlreadyConnected" => Outcome::Reached,
        "AuthenticationFailed" | "AuthenticationRejected" => Outcome::Refused,
        _ if message.contains("key-missing") || message.contains("authentication") => {
            Outcome::Refused
        }
        // A phone that is away reads differently.
        _ if message.contains("refused") => Outcome::TurnedDown,
        _ => Outcome::Away,
    }
}

/// The schedule of one adapter.
#[derive(Debug, Clone)]
pub struct Reconnect {
    interval: Duration,
    /// The phone that was connected last.
    last: Option<String>,
    /// First attempt of this outage.
    began: Option<Instant>,
    next: Option<Instant>,
    /// Phones that had their turn in this round.
    tried: Vec<String>,
    connected_tries: u32,
    /// Refusals in a row, and when the phone may be asked again.
    refused: BTreeMap<String, (u32, Instant)>,
    /// The same for links that were turned down.
    turned_down: BTreeMap<String, (u32, Instant)>,
    /// Phones whose owner was told that they turn the link down.
    told: BTreeSet<String>,
    /// Phones that were disconnected on purpose.
    held: BTreeSet<String>,
}

impl Reconnect {
    /// `interval_s` applies after the dense phase; `last` is the phone that was
    /// connected before the start.
    pub fn new(interval_s: u32, last: Option<String>) -> Self {
        Self {
            interval: Duration::from_secs(u64::from(interval_s)).max(DENSE_EVERY),
            last,
            began: None,
            next: None,
            tried: Vec::new(),
            connected_tries: 0,
            refused: BTreeMap::new(),
            turned_down: BTreeMap::new(),
            told: BTreeSet::new(),
            held: BTreeSet::new(),
        }
    }

    /// The next outage starts now: the first attempt is due at once.
    pub fn restart(&mut self) {
        self.began = None;
        self.next = None;
        self.tried.clear();
        self.connected_tries = 0;
    }

    /// The car was started, or the owner asked for it: every phone is called
    /// again, at once.
    pub fn start_over(&mut self) {
        self.held.clear();
        self.turned_down.clear();
        self.restart();
    }

    /// The owner asks for a phone by hand, or looks at the page that says why there is
    /// none: every phone may be asked at once. What is known of them stays.
    pub fn ask_now(&mut self, now: Instant) {
        self.held.clear();
        for (times, again) in self.turned_down.values_mut() {
            // The pauses begin again at the shortest one.
            *times = (*times).min(TURNED_DOWN);
            *again = now;
        }
        self.restart();
    }

    /// Phones whose owner was told earlier that they turn the link down.
    pub fn set_told(&mut self, told: BTreeSet<String>) {
        self.told = told;
    }

    /// See [`Reconnect::set_told`]; to be kept over a restart.
    pub fn told(&self) -> &BTreeSet<String> {
        &self.told
    }

    /// The owner disconnected this phone; it is not called back.
    pub fn hold(&mut self, address: &str) {
        self.held.insert(address.to_owned());
    }

    /// Hands-free is up. `true` when this is another phone than the last time,
    /// which is worth remembering.
    pub fn link_up(&mut self, address: Option<&str>) -> bool {
        self.restart();
        let Some(address) = address else {
            return false;
        };
        self.turned_down.remove(address);
        self.told.remove(address);
        self.refused.remove(address);
        self.held.remove(address);
        if self.last.as_deref() == Some(address) {
            return false;
        }
        self.last = Some(address.to_owned());
        true
    }

    /// The owner removed this phone. `true` when it was the last one connected.
    pub fn forget(&mut self, address: &str) -> bool {
        self.turned_down.remove(address);
        self.told.remove(address);
        self.refused.remove(address);
        self.held.remove(address);
        self.last.take_if(|last| last == address).is_some()
    }

    /// A phone keeps turning the link down.
    pub fn is_turned_down(&self) -> bool {
        self.turned_down
            .values()
            .any(|(times, _)| *times >= TURNED_DOWN)
    }

    /// It is time for an attempt.
    pub fn due(&self, now: Instant) -> bool {
        self.next.is_none_or(|next| now >= next)
    }

    /// The phone to ask now, if there is one. The attempt counts as started.
    pub fn pick(&mut self, now: Instant, phones: &[KnownPhone]) -> Option<String> {
        self.pick_from(now, phones, |_| true)
    }

    /// The same while a call is out of reach: only its phone is asked, or the last one
    /// when nobody knows which that is.
    pub fn pick_for_call(
        &mut self,
        now: Instant,
        phones: &[KnownPhone],
        lost: Option<&str>,
    ) -> Option<String> {
        let only = lost.map(str::to_owned).or_else(|| self.last.clone())?;
        self.pick_from(now, phones, |p| p.address.eq_ignore_ascii_case(&only))
    }

    fn pick_from(
        &mut self,
        now: Instant,
        phones: &[KnownPhone],
        may: impl Fn(&KnownPhone) -> bool,
    ) -> Option<String> {
        let began = *self.began.get_or_insert(now);
        let dense = now.saturating_duration_since(began) < DENSE_FOR;
        self.next = Some(now + if dense { DENSE_EVERY } else { self.interval });

        self.refused
            .retain(|address, _| phones.iter().any(|p| p.address == *address));
        self.turned_down
            .retain(|address, _| phones.iter().any(|p| p.address == *address));
        let mut turn: Vec<&KnownPhone> = phones
            .iter()
            .filter(|p| may(p))
            .filter(|p| !self.held.contains(&p.address))
            .filter(|p| {
                self.refused
                    .get(&p.address)
                    .is_none_or(|(times, again)| *times < REFUSALS || now >= *again)
            })
            .filter(|p| {
                self.turned_down
                    .get(&p.address)
                    .is_none_or(|(_, again)| now >= *again)
            })
            .collect();
        turn.sort_by_key(|p| (self.last.as_ref() != Some(&p.address), &p.address));

        // A phone that is here: paging another one would only disturb it, and
        // a call may be up on it while the telephony service restarts.
        match turn.iter().find(|p| p.connected) {
            Some(here) if self.connected_tries < CONNECTED_TRIES => {
                self.connected_tries += 1;
                return Some(here.address.clone());
            }
            Some(_) => {}
            None => self.connected_tries = 0,
        }
        if turn.iter().all(|p| self.tried.contains(&p.address)) {
            self.tried.clear();
        }
        let address = turn
            .iter()
            .find(|p| !self.tried.contains(&p.address))?
            .address
            .clone();
        self.tried.push(address.clone());
        Some(address)
    }

    /// An attempt is over. Returns what the owner is to be told; that is said once.
    pub fn ended(&mut self, address: &str, outcome: Outcome, now: Instant) -> Option<Tell> {
        let rested = now + REST;
        self.next = self.next.map(|next| next.max(rested));
        match outcome {
            Outcome::Reached => {
                self.refused.remove(address);
                None
            }
            Outcome::Away => {
                self.turned_down.remove(address);
                None
            }
            Outcome::TurnedDown => {
                let (times, again) = self
                    .turned_down
                    .entry(address.to_owned())
                    .or_insert((0, now));
                *times = times.saturating_add(1);
                if let Some(more) = times.checked_sub(TURNED_DOWN) {
                    let pause = usize::try_from(more).unwrap_or(usize::MAX);
                    *again = now + TURNED_DOWN_PAUSES[pause.min(TURNED_DOWN_PAUSES.len() - 1)];
                }
                let often = *times >= TURNED_DOWN;
                (often && self.told.insert(address.to_owned())).then_some(Tell::TurnedDown)
            }
            Outcome::Refused => {
                self.turned_down.remove(address);
                let entry = self.refused.entry(address.to_owned()).or_insert((0, now));
                entry.0 = entry.0.saturating_add(1);
                entry.1 = now + REFUSED_PAUSE;
                (entry.0 == REFUSALS).then_some(Tell::PairAgain)
            }
        }
    }
}

/// Where the address of the last phone is kept: next to the phone book.
pub fn last_phone_path(contacts_cache: &Path) -> PathBuf {
    contacts_cache.with_file_name("last-phone")
}

/// The phone that was connected last. Anything unreadable counts as none: it
/// only changes who is asked first.
pub fn load_last(path: &Path) -> Option<String> {
    let bytes = fsutil::read_optional(path).ok().flatten()?;
    let address = std::str::from_utf8(&bytes).ok()?.trim();
    is_bluetooth_address(address).then(|| address.to_owned())
}

/// Where the phones are kept whose owner was told that they turn the link down.
pub fn told_path(contacts_cache: &Path) -> PathBuf {
    contacts_cache.with_file_name("phones-told")
}

/// Reads what [`save_told`] wrote. Anything unreadable counts as none: the note is
/// then shown once more.
pub fn load_told(path: &Path) -> BTreeSet<String> {
    let bytes = fsutil::read_optional(path).ok().flatten();
    let text = String::from_utf8(bytes.unwrap_or_default()).unwrap_or_default();
    let known = text.lines().filter(|line| is_bluetooth_address(line));
    known.map(str::to_owned).collect()
}

/// Keeps the phones over a restart (atomically, mode 0600).
pub fn save_told(path: &Path, told: &BTreeSet<String>) {
    let text: String = told.iter().map(|address| format!("{address}\n")).collect();
    if let Err(e) = fsutil::write_atomic_private(path, text.as_bytes()) {
        tracing::warn!(error = %e, "it could not be noted that the owner was told");
    }
}

/// Remembers the phone (atomically, mode 0600), or forgets it.
pub fn save_last(path: &Path, address: Option<&str>) {
    let saved = match address {
        Some(address) => {
            fsutil::write_atomic_private(path, address.as_bytes()).map_err(|e| e.to_string())
        }
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        },
    };
    if let Err(e) = saved {
        tracing::warn!(error = %e, "the last phone could not be remembered");
    }
}

/// A car that was away for less than this only lost the link for a moment.
const CAR_AWAY: Duration = Duration::from_secs(60);

/// Bluetooth stays on for this long after the last sign of a call: another one may
/// follow, and a link that was lost may come back.
const AFTER_CALL: Duration = Duration::from_secs(30);

/// Tells a start of the car from a short loss of its link, and whether there is a
/// reason to keep the phone.
#[derive(Debug, Default)]
pub struct CarWatch {
    up: bool,
    down_since: Option<Instant>,
    call_until: Option<Instant>,
}

impl CarWatch {
    /// A phone is connected although the car said nothing yet: this program was
    /// started anew in the middle of a drive.
    pub fn phone_is_here(&mut self, now: Instant) {
        if !self.up {
            self.down_since.get_or_insert(now);
        }
    }

    /// Called regularly; a call must not end because the car went away.
    pub fn note_call(&mut self, in_call: bool, now: Instant) {
        if in_call {
            self.call_until = Some(now + AFTER_CALL);
        }
    }

    /// `true` when the car was started.
    pub fn started(&mut self, up: bool, now: Instant) -> bool {
        if std::mem::replace(&mut self.up, up) == up {
            return false;
        }
        if !up {
            self.down_since = Some(now);
            return false;
        }
        self.down_since.take().is_none_or(|at| now >= at + CAR_AWAY)
    }

    /// CarPlay runs, its link was lost only a moment ago, or there is a call.
    pub fn is_near(&self, now: Instant) -> bool {
        self.up
            || self.down_since.is_some_and(|at| now < at + CAR_AWAY)
            || self.call_until.is_some_and(|until| now < until)
    }
}

/// Whether the adapter is to be on.
pub fn wants_bluetooth(cfg: &PhoneConfig, car: &CarWatch, pairing: bool, now: Instant) -> bool {
    cfg.bluetooth && (!cfg.bluetooth_with_car || pairing || car.is_near(now))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "AA:BB:CC:DD:EE:01";
    const B: &str = "AA:BB:CC:DD:EE:02";
    const C: &str = "AA:BB:CC:DD:EE:03";

    fn phones(addresses: &[&str]) -> Vec<KnownPhone> {
        addresses
            .iter()
            .map(|a| KnownPhone {
                address: (*a).to_owned(),
                connected: false,
            })
            .collect()
    }

    fn s(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    /// The attempts of the first `until` seconds, looked for every second, when
    /// each takes `takes` and ends with what `answer` says.
    fn play(
        r: &mut Reconnect,
        known: &[KnownPhone],
        until: u64,
        takes: u64,
        answer: impl Fn(&str) -> Outcome,
    ) -> Vec<(u64, String)> {
        let start = Instant::now();
        let mut made = Vec::new();
        let mut running: Option<(u64, String)> = None;
        for at in 0..until {
            let now = start + s(at);
            if let Some((_, address)) = running.take_if(|(end, _)| at >= *end) {
                r.ended(&address, answer(&address), now);
            }
            if running.is_none()
                && r.due(now)
                && let Some(address) = r.pick(now, known)
            {
                made.push((at, address.clone()));
                running = Some((at + takes, address));
            }
        }
        made
    }

    fn times(made: &[(u64, String)]) -> Vec<u64> {
        made.iter().map(|(at, _)| *at).collect()
    }

    #[test]
    fn attempts_are_dense_for_two_minutes_and_regular_for_ever() {
        let mut r = Reconnect::new(10, None);
        let made = times(&play(&mut r, &phones(&[A]), 100_000, 1, |_| Outcome::Away));
        assert_eq!(made[..4], [0, 3, 6, 9], "the first one at once");
        assert!(made.contains(&117) && made.contains(&120));
        assert!(made.contains(&130) && !made.contains(&123));
        assert!(*made.last().unwrap() >= 99_990, "it never gives up");
        // The next outage starts over.
        r.link_up(Some(A));
        let again = times(&play(&mut r, &phones(&[A]), 10, 1, |_| Outcome::Away));
        assert_eq!(again, [0, 3, 6, 9]);
    }

    #[test]
    fn a_slow_attempt_is_followed_by_a_rest() {
        let mut r = Reconnect::new(10, None);
        let made = times(&play(&mut r, &phones(&[A]), 20, 6, |_| Outcome::Away));
        assert_eq!(made, [0, 7, 14]);
    }

    #[test]
    fn the_last_phone_is_first_and_the_others_take_turns() {
        let mut r = Reconnect::new(10, Some(C.into()));
        let made = play(&mut r, &phones(&[B, A, C]), 12, 1, |_| Outcome::Away);
        let order: Vec<&str> = made.iter().map(|(_, a)| a.as_str()).collect();
        assert_eq!(order, [C, A, B, C]);
        assert!(r.link_up(Some(B)), "another phone is remembered");
        assert!(!r.link_up(Some(B)), "the same one is not written again");
        assert_eq!(r.pick(Instant::now(), &phones(&[A, B])).as_deref(), Some(B));
        assert!(r.forget(B) && !r.forget(B));
    }

    #[test]
    fn a_phone_that_is_here_is_not_disturbed_by_paging_others() {
        let mut known = phones(&[A, B]);
        known[1].connected = true;
        let mut r = Reconnect::new(10, Some(A.into()));
        let made = play(&mut r, &known, 15, 1, |_| Outcome::Away);
        let order: Vec<&str> = made.iter().map(|(_, a)| a.as_str()).collect();
        // Not for ever: it may be connected for something else.
        assert_eq!(order, [B, B, B, A, B]);
    }

    #[test]
    fn a_deleted_pairing_is_told_once_and_does_not_hold_up_the_others() {
        let mut r = Reconnect::new(10, Some(A.into()));
        let t = Instant::now();
        assert_eq!(r.ended(A, Outcome::Refused, t), None, "may be a mishap");
        assert_eq!(r.ended(A, Outcome::Refused, t), Some(Tell::PairAgain));
        assert_eq!(r.ended(A, Outcome::Refused, t), None);
        let known = phones(&[A, B]);
        for at in [0, 3, 6] {
            assert_eq!(r.pick(t + s(at), &known).as_deref(), Some(B));
        }
        // It is asked again later, in case its owner paired it anew.
        r.tried = vec![B.into()];
        assert_eq!(r.pick(t + REFUSED_PAUSE, &known).as_deref(), Some(A));
        r.link_up(Some(A));
        assert_eq!(r.ended(A, Outcome::Refused, t), None, "from the start");
    }

    #[test]
    fn a_phone_that_turns_the_link_down_is_asked_less_and_less() {
        let mut r = Reconnect::new(10, Some(A.into()));
        let answer = |_: &str| Outcome::TurnedDown;
        let made = times(&play(&mut r, &phones(&[A]), 1_200, 1, answer));
        assert_eq!(made[..5], [0, 3, 6, 9, 12]);
        let gaps: Vec<u64> = made[4..].windows(2).map(|w| w[1] - w[0]).collect();
        for (gap, pause) in gaps.iter().zip([30, 60, 120, 300, 300]) {
            assert!((pause..pause + 14).contains(gap), "{gaps:?}");
        }
        assert!(gaps.len() >= 4 && r.is_turned_down());
        // The next start of the car asks at once.
        r.start_over();
        assert!(!r.is_turned_down());
        assert_eq!(r.pick(Instant::now(), &phones(&[A])).as_deref(), Some(A));
    }

    #[test]
    fn a_link_turned_down_is_told_once_and_the_others_get_their_turn() {
        let mut r = Reconnect::new(10, Some(A.into()));
        let t = Instant::now();
        let told: Vec<_> = (0..20)
            .filter_map(|_| r.ended(A, Outcome::TurnedDown, t))
            .collect();
        assert_eq!(told, [Tell::TurnedDown]);
        // Neither the next start of the car nor one of the Pi says it again.
        r.start_over();
        let kept = r.told().clone();
        let mut after = Reconnect::new(10, Some(A.into()));
        after.set_told(kept);
        for r in [&mut r, &mut after] {
            assert!((0..20).all(|_| r.ended(A, Outcome::TurnedDown, t).is_none()));
            assert!(r.is_turned_down());
        }
        assert_eq!(r.pick(t, &phones(&[A, B])).as_deref(), Some(B));
        // Once it has worked, it is news again.
        r.link_up(Some(A));
        assert!(!r.is_turned_down() && r.told().is_empty());
        let told = (0..20).filter_map(|_| r.ended(A, Outcome::TurnedDown, t));
        assert_eq!(told.count(), 1);
    }

    #[test]
    fn another_failure_in_between_starts_the_count_again() {
        let mut r = Reconnect::new(10, None);
        let t = Instant::now();
        for _ in 0..5 {
            for _ in 1..TURNED_DOWN {
                assert_eq!(r.ended(A, Outcome::TurnedDown, t), None);
            }
            r.ended(A, Outcome::Away, t);
            assert!(!r.is_turned_down());
        }
    }

    #[test]
    fn a_phone_asked_for_by_hand_is_asked_at_once() {
        let mut r = Reconnect::new(10, Some(A.into()));
        let t = Instant::now();
        for _ in 0..12 {
            r.ended(A, Outcome::TurnedDown, t);
        }
        assert_eq!(r.pick(t + s(200), &phones(&[A])), None, "a long pause");
        r.ask_now(t + s(200));
        assert!(r.is_turned_down(), "the page still says why");
        assert!(r.due(t + s(200)));
        let asked = r.pick(t + s(200), &phones(&[A]));
        assert_eq!(asked.as_deref(), Some(A));
        // It says no again: not five minutes of silence after that.
        r.ended(A, Outcome::TurnedDown, t + s(201));
        assert_eq!(r.pick(t + s(262), &phones(&[A])).as_deref(), Some(A));
    }

    #[test]
    fn while_a_call_is_out_of_reach_only_its_phone_is_asked() {
        let mut r = Reconnect::new(10, Some(B.into()));
        let t = Instant::now();
        let mut known = phones(&[A, B]);
        for at in [0, 3, 6, 9] {
            let asked = r.pick_for_call(t + s(at), &known, Some(A));
            assert_eq!(asked.as_deref(), Some(A));
            r.ended(A, Outcome::Away, t + s(at));
        }
        // Also when the other one is here.
        known[1].connected = true;
        let asked = r.pick_for_call(t + s(12), &known, Some(A));
        assert_eq!(asked.as_deref(), Some(A));
        // Nobody knows whose call it was: the last phone, and no other.
        assert_eq!(r.pick_for_call(t + s(15), &known, None).as_deref(), Some(B));
        let mut r = Reconnect::new(10, None);
        assert_eq!(r.pick_for_call(t, &known, None), None);
    }

    #[test]
    fn a_phone_disconnected_on_purpose_waits_for_the_next_start_of_the_car() {
        let mut r = Reconnect::new(10, Some(A.into()));
        let now = Instant::now();
        r.hold(A);
        assert_eq!(r.pick(now, &phones(&[A])), None);
        assert_eq!(r.pick(now, &phones(&[A, B])).as_deref(), Some(B));
        r.restart();
        assert_eq!(
            r.pick(now, &phones(&[A])),
            None,
            "an outage changes nothing"
        );
        r.start_over();
        assert!(r.due(now));
        assert_eq!(r.pick(now, &phones(&[A, B])).as_deref(), Some(A));
        // It came back by itself: the next outage is an ordinary one.
        r.hold(A);
        r.link_up(Some(A));
        assert_eq!(r.pick(now, &phones(&[A])).as_deref(), Some(A));
    }

    #[test]
    fn no_phone_means_no_attempt() {
        let mut r = Reconnect::new(0, None);
        let now = Instant::now();
        assert_eq!(r.pick(now, &[]), None);
        assert!(!r.due(now) && r.due(now + DENSE_EVERY));
        r.restart();
        assert!(r.due(now), "a phone was paired, or the adapter is back");
    }

    #[test]
    fn bluez_answers_are_told_apart() {
        for (name, message, want) in [
            ("org.bluez.Error.InProgress", "", Outcome::Reached),
            ("org.bluez.Error.AlreadyConnected", "", Outcome::Reached),
            ("org.bluez.Error.AuthenticationFailed", "", Outcome::Refused),
            (
                "org.bluez.Error.Failed",
                "br-connection-key-missing",
                Outcome::Refused,
            ),
            (
                "org.bluez.Error.Failed",
                "br-connection-page-timeout",
                Outcome::Away,
            ),
            ("org.bluez.Error.Failed", "Host is down", Outcome::Away),
            (
                "org.bluez.Error.Failed",
                "br-connection-refused",
                Outcome::TurnedDown,
            ),
            (
                "org.bluez.Error.Failed",
                "Connection refused",
                Outcome::TurnedDown,
            ),
            ("org.bluez.Error.NotAvailable", "", Outcome::Away),
            ("", "", Outcome::Away),
        ] {
            assert_eq!(outcome_of(name, message), want, "{name} {message}");
        }
    }

    #[test]
    fn the_last_phone_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = last_phone_path(&dir.path().join("contacts.json"));
        assert_eq!(load_last(&path), None);
        save_last(&path, Some(A));
        assert_eq!(load_last(&path).as_deref(), Some(A));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::write(&path, "/org/bluez").unwrap();
        assert_eq!(load_last(&path), None, "only an address is taken");
        save_last(&path, None);
        assert!(!path.exists());
        save_last(&path, None);
    }

    #[test]
    fn who_was_told_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = told_path(&dir.path().join("contacts.json"));
        assert!(load_told(&path).is_empty());
        let told = BTreeSet::from([A.to_owned(), B.to_owned()]);
        save_told(&path, &told);
        assert_eq!(load_told(&path), told);
        std::fs::write(&path, "nonsense\n").unwrap();
        assert!(load_told(&path).is_empty());
    }

    #[test]
    fn a_short_loss_of_the_car_is_not_a_start() {
        let mut car = CarWatch::default();
        let start = Instant::now();
        let s = |s: u64| start + Duration::from_secs(s);
        assert!(!car.started(false, s(0)));
        assert!(car.started(true, s(1)), "the first one");
        assert!(!car.started(true, s(2)));
        assert!(!car.started(false, s(100)));
        assert!(!car.started(true, s(120)));
        assert!(!car.started(false, s(200)));
        assert!(car.started(true, s(300)));
    }

    #[test]
    fn bluetooth_follows_the_car_when_asked_to() {
        let start = Instant::now();
        let s = |s: u64| start + Duration::from_secs(s);
        let mut car = CarWatch::default();
        let mut cfg = PhoneConfig::default();
        assert!(wants_bluetooth(&cfg, &car, false, s(0)), "it is not asked");
        cfg.bluetooth_with_car = true;
        assert!(!wants_bluetooth(&cfg, &car, false, s(0)), "at home");
        assert!(wants_bluetooth(&cfg, &car, true, s(0)), "a phone is paired");
        car.started(true, s(10));
        assert!(wants_bluetooth(&cfg, &car, false, s(10)));
        car.started(false, s(600));
        assert!(
            wants_bluetooth(&cfg, &car, false, s(630)),
            "a short loss of the link must not end a call"
        );
        assert!(!wants_bluetooth(&cfg, &car, false, s(660)));
        // A call keeps it, however long the car is away, and a moment longer.
        for at in 600..2_000 {
            car.note_call(true, s(at));
            assert!(wants_bluetooth(&cfg, &car, false, s(at)));
        }
        car.note_call(false, s(2_000));
        assert!(wants_bluetooth(&cfg, &car, false, s(2_020)));
        assert!(!wants_bluetooth(&cfg, &car, false, s(2_030)));
        cfg.bluetooth = false;
        car.started(true, s(2_100));
        assert!(!wants_bluetooth(&cfg, &car, true, s(2_100)), "switched off");
    }

    #[test]
    fn a_start_in_the_middle_of_a_drive_keeps_the_phone() {
        let start = Instant::now();
        let s = |s: u64| start + Duration::from_secs(s);
        let cfg = PhoneConfig {
            bluetooth_with_car: true,
            ..PhoneConfig::default()
        };
        let mut car = CarWatch::default();
        car.phone_is_here(s(0));
        assert!(wants_bluetooth(&cfg, &car, false, s(59)));
        assert!(!wants_bluetooth(&cfg, &car, false, s(60)), "no car came");
        car.started(true, s(61));
        car.phone_is_here(s(62));
        assert!(wants_bluetooth(&cfg, &car, false, s(900)));
    }
}
