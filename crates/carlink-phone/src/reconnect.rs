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
        self.restart();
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
        self.refused.remove(address);
        self.held.remove(address);
        self.last.take_if(|last| last == address).is_some()
    }

    /// It is time for an attempt.
    pub fn due(&self, now: Instant) -> bool {
        self.next.is_none_or(|next| now >= next)
    }

    /// The phone to ask now, if there is one. The attempt counts as started.
    pub fn pick(&mut self, now: Instant, phones: &[KnownPhone]) -> Option<String> {
        let began = *self.began.get_or_insert(now);
        let dense = now.saturating_duration_since(began) < DENSE_FOR;
        self.next = Some(now + if dense { DENSE_EVERY } else { self.interval });

        self.refused
            .retain(|address, _| phones.iter().any(|p| p.address == *address));
        let mut turn: Vec<&KnownPhone> = phones
            .iter()
            .filter(|p| !self.held.contains(&p.address))
            .filter(|p| {
                self.refused
                    .get(&p.address)
                    .is_none_or(|(times, again)| *times < REFUSALS || now >= *again)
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

    /// An attempt is over. `true` when the owner is to be told that this phone
    /// has to be paired again; that is said once.
    pub fn ended(&mut self, address: &str, outcome: Outcome, now: Instant) -> bool {
        let rested = now + REST;
        self.next = self.next.map(|next| next.max(rested));
        match outcome {
            Outcome::Reached => {
                self.refused.remove(address);
                false
            }
            Outcome::Away => false,
            Outcome::Refused => {
                let entry = self.refused.entry(address.to_owned()).or_insert((0, now));
                entry.0 = entry.0.saturating_add(1);
                entry.1 = now + REFUSED_PAUSE;
                entry.0 == REFUSALS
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

/// Tells a start of the car from a short loss of its link.
#[derive(Debug, Default)]
pub struct CarWatch {
    up: bool,
    down_since: Option<Instant>,
}

impl CarWatch {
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

    /// CarPlay runs, or its link was lost only a moment ago.
    pub fn is_near(&self, now: Instant) -> bool {
        self.up || self.down_since.is_some_and(|at| now < at + CAR_AWAY)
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
        assert!(!r.ended(A, Outcome::Refused, t), "once may be a mishap");
        assert!(r.ended(A, Outcome::Refused, t));
        assert!(!r.ended(A, Outcome::Refused, t));
        let known = phones(&[A, B]);
        for at in [0, 3, 6] {
            assert_eq!(r.pick(t + s(at), &known).as_deref(), Some(B));
        }
        // It is asked again later, in case its owner paired it anew.
        r.tried = vec![B.into()];
        assert_eq!(r.pick(t + REFUSED_PAUSE, &known).as_deref(), Some(A));
        r.link_up(Some(A));
        assert!(!r.ended(A, Outcome::Refused, t), "counted from the start");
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
        cfg.bluetooth = false;
        car.started(true, s(700));
        assert!(!wants_bluetooth(&cfg, &car, true, s(700)), "switched off");
    }
}
