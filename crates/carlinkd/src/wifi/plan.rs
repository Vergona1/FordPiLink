//! When to look for a network and which one to join. No D-Bus and no clock of its own
//! here, so all of it can be tested.
//!
//! This is the only place that decides. NetworkManager would join a network by itself
//! too, but it takes the first one in an order of its own and can stay with one that
//! fails, so that is switched off while the daemon runs ([`Sight::by_itself`]).

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::time::Duration;

use carlink_core::wifi::{WifiKey as Key, WifiNetwork};
use tokio::time::Instant;

/// A look around finds the networks one after the other: after this time the better
/// ones have shown up too.
const SETTLE: Duration = Duration::from_secs(4);

/// How long after the loss of the link, how often we look and try. The router of the
/// truck needs minutes to start, or stays off for days: it never ends.
const PACE: [(Duration, Duration); 2] = [
    (Duration::from_secs(5 * 60), Duration::from_secs(10)),
    (Duration::from_secs(30 * 60), Duration::from_secs(30)),
];
const CALM: Duration = Duration::from_secs(60);

/// While somebody looks at the list, the networks are looked for this often.
const LIST: Duration = Duration::from_secs(12);

/// How often a link without the internet is asked whether it has it now, at first and
/// after [`SOON_FOR`].
const SOON: Duration = Duration::from_secs(5);
const SOON_FOR: Duration = Duration::from_secs(10 * 60);
const LATER: Duration = Duration::from_secs(30);

/// A router that does not answer at all for this long and this often is gone, whatever
/// the Wi-Fi chip says. The link is built anew then, but not more often than this.
const SILENT_FOR: Duration = Duration::from_secs(90);
const SILENT_LOOKS: u32 = 6;
const RENEW: Duration = Duration::from_secs(5 * 60);

/// More networks than this are not told to the screen.
const MAX_NETWORKS: usize = 40;

/// A network in range: the strongest access point of its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Around {
    pub name: String,
    /// The name as it is sent; it need not be text.
    pub ssid: Vec<u8>,
    /// Per cent.
    pub strength: u8,
    pub key: Key,
}

/// A network that NetworkManager knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// Its UUID.
    pub id: String,
    pub name: String,
    /// It does not say its name.
    pub hidden: bool,
}

/// What the radio does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    /// Switched off, or not ready.
    #[default]
    Asleep,
    /// Ready, without a network.
    Idle,
    /// Joining or leaving one.
    Busy,
    Joined,
}

/// One look at NetworkManager.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sight {
    pub on: bool,
    /// NetworkManager joins networks by its own choice.
    pub by_itself: bool,
    pub phase: Phase,
    /// The profile in use, or the one that is being joined.
    pub joined: Option<Profile>,
    pub around: Vec<Around>,
    pub known: Vec<Profile>,
    pub online: Option<bool>,
    /// Whether the router answers; `None` when nobody could tell.
    pub router: Option<bool>,
}

impl Sight {
    pub fn around(&self, name: &str) -> Option<&Around> {
        self.around.iter().find(|a| a.name == name)
    }
}

/// What to do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Look for networks.
    Scan,
    /// Join this known network.
    Join(String),
    /// Ask whether the internet is there.
    Check,
    /// Build the link of this network anew: its router is gone.
    Renew(String),
}

/// Brings the Wi-Fi back, for ever, and leaves a link that works alone.
#[derive(Debug, Default)]
pub struct Watcher {
    /// Since when there is no link.
    down: Option<Instant>,
    /// Since when a known network is in range that is not joined.
    waiting: Option<Instant>,
    /// How often each was tried since then.
    tries: BTreeMap<String, u32>,
    /// The network that was last asked for here, until it was seen to end.
    asked: Option<String>,
    /// The network that is being joined, whoever asked for it.
    joining: Option<String>,
    joined_at: Option<Instant>,
    scanned: Option<Instant>,
    checked: Option<Instant>,
    offline: Option<Instant>,
    silent: Option<(Instant, u32)>,
    renewed: Option<Instant>,
}

fn due(last: Option<Instant>, every: Duration, now: Instant) -> bool {
    last.is_none_or(|at| now.duration_since(at) >= every)
}

impl Watcher {
    /// The next step, if any. `call`: somebody is on the phone, which shares the antenna,
    /// so nothing is looked for, joined or built anew until it ends.
    /// `list`: somebody looks at the list of networks. `chosen`: the network that was
    /// last chosen on the screen.
    pub fn next(
        &mut self,
        now: Instant,
        sight: &Sight,
        call: bool,
        list: bool,
        chosen: Option<&str>,
    ) -> Option<Step> {
        match sight.phase {
            Phase::Asleep => {
                *self = Self {
                    renewed: self.renewed,
                    ..Self::default()
                };
                None
            }
            Phase::Busy => {
                self.waiting = None;
                if let Some(joining) = &sight.joined {
                    self.joining = Some(joining.id.clone());
                }
                None
            }
            Phase::Idle => {
                // One that failed without being asked for here counts as a try too.
                if let Some(failed) = self.joining.take()
                    && self.asked.take().as_ref() != Some(&failed)
                {
                    *self.tries.entry(failed).or_default() += 1;
                }
                self.search(now, sight, call, list, chosen)
            }
            Phase::Joined => {
                self.down = None;
                self.waiting = None;
                self.tries.clear();
                (self.joining, self.asked) = (None, None);
                self.keep(now, sight, call).or_else(|| {
                    (list && !call && due(self.scanned, LIST, now)).then(|| {
                        self.scanned = Some(now);
                        Step::Scan
                    })
                })
            }
        }
    }

    fn search(
        &mut self,
        now: Instant,
        sight: &Sight,
        call: bool,
        list: bool,
        chosen: Option<&str>,
    ) -> Option<Step> {
        (self.offline, self.silent, self.checked) = (None, None, None);
        let down = now.duration_since(*self.down.get_or_insert(now));
        let mut pace = PACE
            .iter()
            .find(|(until, _)| down < *until)
            .map_or(CALM, |(_, every)| *every);
        if let Some(id) = self.candidate(sight, chosen) {
            let since = *self.waiting.get_or_insert(now);
            if !call && now.duration_since(since) >= SETTLE && due(self.joined_at, pace, now) {
                self.joined_at = Some(now);
                *self.tries.entry(id.clone()).or_default() += 1;
                self.asked = Some(id.clone());
                return Some(Step::Join(id));
            }
        } else {
            self.waiting = None;
        }
        if list {
            pace = pace.min(LIST);
        }
        if !call && due(self.scanned, pace, now) {
            self.scanned = Some(now);
            return Some(Step::Scan);
        }
        None
    }

    /// The network last chosen, else the strongest one; but one that did not work lets
    /// the others go first.
    fn candidate(&self, sight: &Sight, chosen: Option<&str>) -> Option<String> {
        let in_range = sight.known.iter().filter_map(|known| {
            let around = sight.around(&known.name)?;
            let tries = self.tries.get(&known.id).copied().unwrap_or(0);
            let other = chosen != Some(known.id.as_str());
            Some(((tries, other, Reverse(around.strength)), &known.id))
        });
        in_range.min().map(|(_, id)| id.clone())
    }

    /// A link is there. Without the internet it stays, unless its router is gone.
    fn keep(&mut self, now: Instant, sight: &Sight, call: bool) -> Option<Step> {
        if sight.online == Some(true) {
            (self.offline, self.silent) = (None, None);
            return None;
        }
        let offline = now.duration_since(*self.offline.get_or_insert(now));
        if sight.router == Some(false) {
            let (since, looks) = self.silent.get_or_insert((now, 0));
            *looks += 1;
            let gone = now.duration_since(*since) >= SILENT_FOR && *looks >= SILENT_LOOKS;
            if gone
                && !call
                && due(self.renewed, RENEW, now)
                && let Some(joined) = &sight.joined
            {
                (self.renewed, self.silent) = (Some(now), None);
                return Some(Step::Renew(joined.id.clone()));
            }
        } else if sight.router == Some(true) {
            self.silent = None;
        }
        let every = if offline < SOON_FOR { SOON } else { LATER };
        due(self.checked, every, now).then(|| {
            self.checked = Some(now);
            Step::Check
        })
    }
}

/// Bars for a strength. It has to change a little more to leave those of `before`, so
/// that a network does not jump about in the list.
fn bars(strength: u8, before: Option<u8>) -> u8 {
    let of = |s: u8| match s {
        0..34 => 1,
        34..67 => 2,
        _ => 3,
    };
    let near = of(strength.saturating_sub(6))..=of(strength.saturating_add(6));
    before
        .filter(|b| near.contains(b))
        .unwrap_or_else(|| of(strength))
}

/// The list for the screen: known networks first, each part with the strongest first.
/// `before` is what the screen has now.
pub fn list(sight: &Sight, before: &[WifiNetwork]) -> Vec<WifiNetwork> {
    let mut all: Vec<WifiNetwork> = Vec::new();
    for around in &sight.around {
        let old = before.iter().find(|n| n.name == around.name);
        all.push(WifiNetwork {
            name: around.name.clone(),
            bars: bars(around.strength, old.map(|n| n.bars)),
            lock: around.key.lock(),
            known: sight.known.iter().any(|k| k.name == around.name),
            hidden: false,
        });
    }
    for known in &sight.known {
        if all.iter().all(|n| n.name != known.name) {
            all.push(WifiNetwork {
                name: known.name.clone(),
                known: true,
                hidden: known.hidden,
                ..WifiNetwork::default()
            });
        }
    }
    all.sort_by(|a, b| (!a.known, b.bars, &a.name).cmp(&(!b.known, a.bars, &b.name)));
    all.truncate(MAX_NETWORKS);
    all
}

/// The name of a network as text. It can hold anything a stranger likes.
pub fn shown(ssid: &[u8]) -> String {
    let text = String::from_utf8_lossy(ssid);
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Whether the neighbour table of the kernel says that `address` answers.
pub fn answers(table: &str, address: &str) -> Option<bool> {
    let line = table
        .lines()
        .find(|l| l.split_whitespace().next() == Some(address))?;
    let flags = line.split_whitespace().nth(2)?;
    let flags = u32::from_str_radix(flags.trim_start_matches("0x"), 16).ok()?;
    Some(flags & 0x2 != 0)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn around(name: &str, strength: u8) -> Around {
        Around {
            name: name.into(),
            ssid: name.as_bytes().to_vec(),
            strength,
            key: Key::Psk,
        }
    }

    pub fn known(name: &str) -> Profile {
        Profile {
            id: format!("id-{name}"),
            name: name.into(),
            hidden: false,
        }
    }

    fn idle(networks: &[(&str, u8)]) -> Sight {
        Sight {
            on: true,
            phase: Phase::Idle,
            around: networks.iter().map(|(n, s)| around(n, *s)).collect(),
            known: vec![known("Truck"), known("Home")],
            ..Sight::default()
        }
    }

    fn joined(online: Option<bool>, router: Option<bool>) -> Sight {
        Sight {
            phase: Phase::Joined,
            joined: Some(known("Truck")),
            online,
            router,
            ..idle(&[("Truck", 80)])
        }
    }

    /// The steps of `seconds` with a look every other one.
    fn steps(
        watcher: &mut Watcher,
        start: Instant,
        seconds: std::ops::Range<u64>,
        sight: &Sight,
    ) -> Vec<(u64, Step)> {
        seconds
            .step_by(2)
            .filter_map(|s| {
                let now = start + Duration::from_secs(s);
                Some((s, watcher.next(now, sight, false, false, None)?))
            })
            .collect()
    }

    #[test]
    fn it_looks_for_ever_quickly_at_first_and_calmly_later() {
        let (mut watcher, start) = (Watcher::default(), Instant::now());
        let nothing = idle(&[("Neighbour", 90)]);
        let scans = |watcher: &mut Watcher, seconds| {
            let all = steps(watcher, start, seconds, &nothing);
            assert!(all.iter().all(|(_, s)| *s == Step::Scan));
            all.len()
        };
        assert_eq!(scans(&mut watcher, 0..300), 30);
        assert_eq!(scans(&mut watcher, 300..1_800), 50);
        let day = 24 * 3_600;
        for from in [1_800, day, 30 * day] {
            assert!((59..=61).contains(&scans(&mut watcher, from..from + 3_600)));
        }
        // After weeks a network that comes back is joined within seconds.
        let back = idle(&[("Truck", 70)]);
        let from = 31 * day;
        let first = steps(&mut watcher, start, from..from + 120, &back)
            .into_iter()
            .find(|(_, s)| matches!(s, Step::Join(_)));
        let (at, step) = first.expect("a join");
        assert_eq!(step, Step::Join("id-Truck".into()));
        assert!(at <= from + 6, "{}", at - from);
    }

    #[test]
    fn a_network_that_does_not_work_is_tried_for_ever_but_not_alone() {
        let (mut watcher, start) = (Watcher::default(), Instant::now());
        let one = idle(&[("Truck", 70)]);
        let joins = |all: Vec<(u64, Step)>| {
            all.into_iter()
                .filter_map(|(_, s)| match s {
                    Step::Join(id) => Some(id),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(joins(steps(&mut watcher, start, 0..300, &one)).len() >= 25);
        assert!(joins(steps(&mut watcher, start, 300..7_200, &one)).len() >= 120);
        let mut watcher = Watcher::default();
        let two = idle(&[("Truck", 70), ("Home", 40)]);
        let tried = joins(steps(&mut watcher, start, 0..60, &two));
        assert_eq!(tried[..4], ["id-Truck", "id-Home", "id-Truck", "id-Home"]);
    }

    #[test]
    fn the_network_last_chosen_goes_first_then_the_strongest() {
        let start = Instant::now();
        let two = idle(&[("Truck", 70), ("Home", 40)]);
        for (chosen, first) in [
            (None, "id-Truck"),
            (Some("id-Home"), "id-Home"),
            (Some("gone"), "id-Truck"),
        ] {
            let mut watcher = Watcher::default();
            let step = (0..30).find_map(|s| {
                let now = start + Duration::from_secs(s);
                match watcher.next(now, &two, false, false, chosen) {
                    Some(Step::Join(id)) => Some(id),
                    _ => None,
                }
            });
            assert_eq!(step.as_deref(), Some(first));
        }
    }

    #[test]
    fn a_link_that_works_is_left_alone() {
        let (mut watcher, start) = (Watcher::default(), Instant::now());
        for router in [None, Some(true), Some(false)] {
            let works = joined(Some(true), router);
            assert_eq!(steps(&mut watcher, start, 0..7_200, &works), []);
        }
        // Only for the list, and never during a call.
        let works = joined(Some(true), None);
        let mut looks = |from: u64, call| {
            (from..from + 60)
                .filter_map(|s| {
                    watcher.next(start + Duration::from_secs(s), &works, call, true, None)
                })
                .count()
        };
        assert_eq!(looks(8_000, true), 0);
        assert_eq!(looks(9_000, false), 5);
    }

    #[test]
    fn a_call_is_not_disturbed_by_looking() {
        let (mut watcher, start) = (Watcher::default(), Instant::now());
        let nothing = idle(&[]);
        for s in 0..600 {
            let now = start + Duration::from_secs(s);
            assert_eq!(watcher.next(now, &nothing, true, true, None), None);
        }
        let now = start + Duration::from_secs(601);
        let after = watcher.next(now, &nothing, false, false, None);
        assert_eq!(after, Some(Step::Scan), "right after it");
    }

    #[test]
    fn a_known_network_is_joined_only_after_a_call() {
        let (mut watcher, start) = (Watcher::default(), Instant::now());
        let there = idle(&[("Truck", 30)]);
        for s in 0..1_800 {
            let now = start + Duration::from_secs(s);
            assert_eq!(watcher.next(now, &there, true, true, None), None);
        }
        let now = start + Duration::from_secs(1_800);
        let after = watcher.next(now, &there, false, false, None);
        assert_eq!(after, Some(Step::Join("id-Truck".into())), "right after it");
    }

    #[test]
    fn a_network_that_failed_by_itself_lets_the_others_go_first() {
        let (mut watcher, start) = (Watcher::default(), Instant::now());
        let two = idle(&[("Truck", 90), ("Home", 40)]);
        // NetworkManager had begun with it before anybody asked.
        let begun = Sight {
            phase: Phase::Busy,
            joined: Some(known("Truck")),
            ..two.clone()
        };
        assert_eq!(steps(&mut watcher, start, 0..45, &begun), []);
        let next = steps(&mut watcher, start, 45..50, &two);
        let join = next.iter().find(|(_, s)| matches!(s, Step::Join(_)));
        assert_eq!(join.unwrap().1, Step::Join("id-Home".into()));
        // One that was asked for here counts once, not twice.
        let begun = Sight {
            joined: Some(known("Home")),
            ..begun
        };
        steps(&mut watcher, start, 50..70, &begun);
        steps(&mut watcher, start, 70..72, &two);
        assert_eq!(watcher.tries["id-Home"], 1);
    }

    #[test]
    fn a_link_without_the_internet_is_kept_and_asked() {
        let (mut watcher, start) = (Watcher::default(), Instant::now());
        // The router answers, but the dish still starts.
        for (from, router) in [(0, Some(true)), (1_000, None)] {
            let all = steps(
                &mut watcher,
                start,
                from..from + 900,
                &joined(Some(false), router),
            );
            assert!(all.len() > 20);
            assert!(all.iter().all(|(_, s)| *s == Step::Check), "{all:?}");
        }
    }

    #[test]
    fn a_link_to_a_router_that_is_gone_is_built_anew() {
        let (mut watcher, start) = (Watcher::default(), Instant::now());
        let gone = joined(Some(false), Some(false));
        let all = steps(&mut watcher, start, 0..1_000, &gone);
        let renewed: Vec<u64> = all
            .iter()
            .filter(|(_, s)| *s == Step::Renew("id-Truck".into()))
            .map(|(at, _)| *at)
            .collect();
        assert_eq!(renewed.first(), Some(&90));
        assert!(
            renewed.windows(2).all(|w| w[1] - w[0] >= 300),
            "{renewed:?}"
        );
        // One answer in between, and the wait begins again.
        let mut watcher = Watcher::default();
        steps(&mut watcher, start, 0..80, &gone);
        steps(
            &mut watcher,
            start,
            80..82,
            &joined(Some(false), Some(true)),
        );
        let all = steps(&mut watcher, start, 82..170, &gone);
        assert!(all.iter().all(|(_, s)| *s == Step::Check));
    }

    #[test]
    fn nothing_happens_while_it_is_off_or_busy() {
        let (mut watcher, start) = (Watcher::default(), Instant::now());
        for phase in [Phase::Asleep, Phase::Busy] {
            let sight = Sight {
                phase,
                ..idle(&[("Truck", 90)])
            };
            assert_eq!(steps(&mut watcher, start, 0..600, &sight), []);
        }
    }

    #[test]
    fn the_list_has_known_networks_first_and_stays_calm() {
        let sight = idle(&[("Cafe", 90), ("Home", 40), ("Ants", 90), ("Weak", 10)]);
        let first = list(&sight, &[]);
        let names: Vec<_> = first.iter().map(|n| (n.name.as_str(), n.bars)).collect();
        let expected = [
            ("Home", 2),
            ("Truck", 0),
            ("Ants", 3),
            ("Cafe", 3),
            ("Weak", 1),
        ];
        assert_eq!(names, expected);
        // A little less strength moves nothing.
        let mut next = sight.clone();
        next.around[0].strength = 63;
        assert_eq!(list(&next, &first), first);
        next.around[0].strength = 50;
        assert_eq!(list(&next, &first)[3].bars, 2);
    }

    #[test]
    fn a_name_can_hold_anything() {
        assert_eq!(shown(b"Joe's 5G"), "Joe's 5G");
        assert_eq!(shown(b"a\nb\x1b[2J"), "a b [2J");
        assert_eq!(shown(&[0xff, b'x']), "\u{fffd}x");
    }

    #[test]
    fn a_router_is_gone_only_when_the_kernel_says_so() {
        let table = "IP address       HW type     Flags       HW address            Mask     Device\n\
                     192.0.2.1        0x1         0x0         00:00:00:00:00:00     *        wlan0\n\
                     192.0.2.10       0x1         0x2         02:00:00:00:00:01     *        wlan0\n";
        assert_eq!(answers(table, "192.0.2.1"), Some(false));
        assert_eq!(answers(table, "192.0.2.10"), Some(true));
        assert_eq!(answers(table, "192.0.2.100"), None);
        assert_eq!(answers("", "192.0.2.1"), None);
    }
}
