use super::*;
use crate::session::Iap2Session;
use crate::testing::{FakeCar, FakeCarOptions, bring_up, pump};
use crate::{Iap2Command, Iap2Event, Iap2State, NowPlayingUpdate};
use carlink_core::config::Iap2Config;
use sha2::{Digest, Sha256};

const UPDATE: u16 = id::ROUTE_GUIDANCE_UPDATE;
const TURN: u16 = id::ROUTE_GUIDANCE_MANEUVER;

/// A session with a fake Bronco and a clock.
struct Rig {
    session: Iap2Session,
    car: FakeCar,
    now: Instant,
    /// Messages of the phone already looked at.
    seen: usize,
    events: Vec<Iap2Event>,
}

impl Rig {
    fn new(guidance: bool, demo: bool) -> Self {
        Self::with(guidance, demo, |_| {})
    }

    fn with(guidance: bool, demo: bool, prepare: impl FnOnce(&mut FakeCar)) -> Self {
        let cfg = Iap2Config {
            device_uuid: Some("00000000-0000-4000-8000-000000000001".into()),
            guidance,
            guidance_demo: demo,
            ..Iap2Config::default()
        };
        let now = Instant::now();
        let mut session = Iap2Session::new(&cfg);
        let mut car = FakeCar::new(FakeCarOptions {
            route_guidance: true,
            ..FakeCarOptions::default()
        });
        prepare(&mut car);
        let events = bring_up(&mut session, &mut car, now);
        assert_eq!(session.state(), Iap2State::Ready);
        let seen = car.received.len();
        Self {
            session,
            car,
            now,
            seen,
            events,
        }
    }

    fn exchange(&mut self) {
        let blocks = self.car.take_output();
        let events = pump(&mut self.session, &mut self.car, self.now, blocks);
        self.events.extend(events);
    }

    fn ask(&mut self, displays: &[u16]) {
        self.car.ask_for_turns(displays);
        self.exchange();
    }

    fn stop(&mut self, displays: &[u16]) {
        self.car.stop_turns(displays);
        self.exchange();
    }

    fn route(&mut self, route: Option<Guidance>) {
        self.session.handle_timeout(self.now);
        let command = Iap2Command::RouteGuidance(route);
        self.session.send(command).unwrap();
        self.exchange();
    }

    /// Runs every timer on the way, as the driver does.
    fn wait(&mut self, ms: u64) {
        let until = self.now + Duration::from_millis(ms);
        while let Some(next) = self.session.next_deadline().filter(|at| *at <= until) {
            assert!(next > self.now, "a deadline in the past");
            self.now = next;
            self.session.handle_timeout(next);
            self.exchange();
        }
        self.now = until;
        self.session.handle_timeout(until);
        self.exchange();
    }

    /// The turn messages since the last call.
    fn told(&mut self) -> Vec<Message> {
        let new = &self.car.received[self.seen..];
        let told = new.iter().filter(|m| m.id >> 8 == 0x52).cloned().collect();
        self.seen = self.car.received.len();
        told
    }

    fn wanted(&self) -> Vec<bool> {
        let wanted = |e: &Iap2Event| match e {
            Iap2Event::RouteGuidance { wanted } => Some(*wanted),
            _ => None,
        };
        self.events.iter().filter_map(wanted).collect()
    }
}

fn turn(kind: TurnKind, road: &str) -> Turn {
    Turn {
        kind,
        road: Some(road.into()),
        metres: None,
    }
}

fn two_turns() -> Guidance {
    Guidance {
        road: Some("TEST Start".into()),
        turns: vec![
            turn(TurnKind::Left, "TEST A"),
            turn(TurnKind::Roundabout { exit: 2 }, "TEST B"),
        ],
        metres_to_turn: Some(800),
        ..Guidance::default()
    }
}

fn many(count: usize) -> Guidance {
    Guidance {
        turns: (0..count)
            .map(|i| turn(TurnKind::Right, &format!("TEST {i}")))
            .collect(),
        ..Guidance::default()
    }
}

fn hex(text: &str) -> Vec<u8> {
    text.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

fn shape(told: &[Message]) -> Vec<(u16, u16)> {
    told.iter()
        .map(|m| (m.id, m.u16_value(0).unwrap()))
        .collect()
}

fn states(told: &[Message]) -> Vec<Option<u8>> {
    told.iter()
        .filter(|m| m.id == UPDATE)
        .map(|m| m.u8_value(update::STATE))
        .collect()
}

fn list(message: &Message) -> Vec<u16> {
    message.param(update::TURN_LIST).unwrap().as_u16_list()
}

#[test]
fn the_bytes_are_those_of_the_specification() {
    let mut rig = Rig::new(true, false);
    rig.route(Some(Guidance {
        state: GuidanceState::Active,
        app: None,
        road: Some("Elm".into()),
        destination: Some("Home".into()),
        turns: vec![Turn {
            kind: TurnKind::Left,
            road: Some("Oak".into()),
            metres: Some(800),
        }],
        metres_to_turn: Some(100),
        metres_left: Some(20_000),
        seconds_left: Some(1_200),
        arrival: Some(1_800_000_000),
    }));
    assert_eq!(rig.told(), [], "the car did not ask yet");
    rig.ask(&[1]);
    let told = rig.told();
    assert_eq!(told.len(), 2);
    assert_eq!(
        told[0].raw,
        hex("40 40 00 34 52 02 \
             00 06 00 00 00 01 \
             00 06 00 01 00 00 \
             00 05 00 03 01 \
             00 08 00 04 4F 61 6B 00 \
             00 08 00 05 00 00 03 20 \
             00 08 00 06 30 2E 35 00 \
             00 05 00 07 01")
    );
    // The Bronco declares no room for the name of the destination.
    assert_eq!(
        told[1].raw,
        hex("40 40 00 6B 52 01 \
             00 06 00 00 00 01 \
             00 05 00 01 01 \
             00 08 00 03 45 6C 6D 00 \
             00 0C 00 05 00 00 00 00 6B 49 D2 00 \
             00 0C 00 06 00 00 00 00 00 00 04 B0 \
             00 08 00 07 00 00 4E 20 \
             00 07 00 08 31 32 00 \
             00 05 00 09 01 \
             00 08 00 0A 00 00 00 64 \
             00 08 00 0B 33 35 30 00 \
             00 05 00 0C 04 \
             00 06 00 0D 00 00 \
             00 06 00 0E 00 01 \
             00 05 00 14 01")
    );
    rig.route(None);
    let told = rig.told();
    assert_eq!(told.len(), 1);
    assert_eq!(
        told[0].raw,
        hex("40 40 00 11 52 01 00 06 00 00 00 01 00 05 00 01 00")
    );
}

#[test]
fn the_car_may_ask_before_and_after_the_route_starts() {
    let mut before = Rig::new(true, false);
    before.ask(&[1, 2]);
    let told = before.told();
    assert_eq!(shape(&told), [(UPDATE, 1), (UPDATE, 2)]);
    assert_eq!(states(&told), [Some(0), Some(0)]);
    before.wait(1_000);
    before.route(Some(two_turns()));

    let mut after = Rig::new(true, false);
    after.route(Some(two_turns()));
    assert_eq!(after.told(), []);
    after.ask(&[1, 2]);

    for rig in [&mut before, &mut after] {
        let told = rig.told();
        let one = |display| [(TURN, display), (TURN, display), (UPDATE, display)];
        assert_eq!(shape(&told), [one(1), one(2)].concat());
        assert_eq!(list(&told[2]), [0, 1]);
        assert_eq!(told[0].u8_value(3), Some(1));
        assert_eq!(told[1].u8_value(3), Some(29));
        assert!(told[2].has(update::ROAD));
        assert!(!told[5].has(update::ROAD), "display 2 has no room for it");
        assert_eq!(rig.wanted(), [true]);
    }
}

#[test]
fn only_changes_are_told_and_at_most_once_a_second() {
    let mut rig = Rig::new(true, false);
    rig.ask(&[1]);
    rig.wait(1_000);
    rig.told();
    rig.route(Some(two_turns()));
    assert_eq!(rig.told().len(), 3);
    // Four readings in a second, the newest counts.
    for metres in [780, 760, 740, 720] {
        rig.wait(200);
        let mut route = two_turns();
        route.metres_to_turn = Some(metres);
        rig.route(Some(route));
    }
    assert_eq!(rig.told(), []);
    rig.wait(200);
    let told = rig.told();
    assert_eq!(shape(&told), [(UPDATE, 1)]);
    let ids: Vec<u16> = told[0].params.iter().map(|p| p.id).collect();
    assert_eq!(ids, [0, 10, 11], "the unit is still miles");
    assert_eq!(told[0].text_value(11).as_deref(), Some("0.4"));
    // The same again is no news.
    let mut route = two_turns();
    route.metres_to_turn = Some(720);
    rig.route(Some(route));
    rig.wait(2_000);
    assert_eq!(rig.told(), []);
}

#[test]
fn a_passed_turn_leaves_the_list_and_only_new_turns_are_told() {
    let mut rig = Rig::new(true, false);
    rig.ask(&[1]);
    rig.wait(1_000);
    rig.route(Some(two_turns()));
    rig.told();
    rig.wait(1_000);
    let mut route = two_turns();
    route.turns.remove(0);
    route.turns.push(turn(TurnKind::Arrive, "TEST End"));
    rig.route(Some(route.clone()));
    let told = rig.told();
    assert_eq!(shape(&told), [(TURN, 1), (UPDATE, 1)]);
    assert_eq!(told[0].u16_value(1), Some(2));
    assert_eq!(told[0].u8_value(3), Some(12));
    assert_eq!(list(&told[1]), [1, 2]);
    // A turn whose direction is lost is told again, without an arrow.
    rig.wait(1_000);
    route.turns[0].kind = TurnKind::Unknown;
    rig.route(Some(route));
    let told = rig.told();
    assert_eq!(told[0].u8_value(3), Some(0));
    assert_eq!(told[0].text_value(4).as_deref(), Some("TEST B"));
}

#[test]
fn a_stopped_display_hears_nothing_until_it_asks_again() {
    let mut rig = Rig::new(true, false);
    rig.route(Some(two_turns()));
    rig.ask(&[1, 2]);
    rig.told();
    rig.stop(&[1]);
    rig.wait(1_000);
    let mut route = two_turns();
    route.metres_to_turn = Some(400);
    rig.route(Some(route));
    assert_eq!(shape(&rig.told()), [(UPDATE, 2)]);
    // Without a display it means all of them.
    rig.stop(&[]);
    rig.wait(1_000);
    rig.route(Some(two_turns()));
    rig.route(None);
    rig.route(Some(two_turns()));
    assert_eq!(rig.told(), []);
    assert_eq!(rig.wanted(), [true, false]);
    rig.ask(&[1]);
    let told = rig.told();
    assert_eq!(shape(&told), [(TURN, 1), (TURN, 1), (UPDATE, 1)]);
    assert_eq!(told[2].u8_value(update::STATE), Some(1));
    // Asked while it runs: everything once more, without a pause.
    rig.ask(&[1]);
    assert_eq!(rig.told(), told);
    assert_eq!(rig.wanted(), [true, false, true]);
    // A display the car never declared.
    rig.ask(&[7]);
    assert_eq!(rig.told(), []);
}

#[test]
fn a_route_that_is_not_told_again_is_cleared() {
    let mut rig = Rig::new(true, false);
    rig.ask(&[1]);
    rig.wait(1_000);
    rig.route(Some(two_turns()));
    rig.told();
    rig.wait(7_900);
    assert_eq!(rig.told(), []);
    rig.wait(100);
    assert_eq!(states(&rig.told()), [Some(0)]);
    rig.wait(20_000);
    assert_eq!(rig.told(), [], "said once");
    // Neither does a late question bring the old route back.
    rig.stop(&[1]);
    rig.route(Some(two_turns()));
    rig.wait(9_000);
    rig.ask(&[1]);
    assert_eq!(states(&rig.told()), [Some(0)]);
}

#[test]
fn a_route_that_is_told_again_unchanged_stays_without_more_messages() {
    let mut rig = Rig::new(true, false);
    rig.ask(&[]);
    rig.route(Some(two_turns()));
    rig.wait(1_500);
    assert!(!rig.told().is_empty());
    for _ in 0..3 * LIFE.as_secs() {
        rig.wait(1_000);
        rig.route(Some(two_turns()));
    }
    assert!(rig.told().is_empty());
    rig.wait(LIFE.as_millis() as u64);
    assert_eq!(states(&rig.told()).first(), Some(&Some(0)));
}

#[test]
fn a_lost_route_is_cleared_at_once() {
    let mut rig = Rig::new(true, false);
    rig.ask(&[1]);
    rig.wait(1_000);
    rig.route(Some(two_turns()));
    rig.told();
    rig.wait(50);
    rig.route(None);
    assert_eq!(states(&rig.told()), [Some(0)]);
    // The next route is told from the start.
    rig.route(Some(two_turns()));
    assert_eq!(rig.told(), []);
    rig.wait(1_000);
    assert_eq!(rig.told().len(), 3);
}

#[test]
fn a_value_that_is_no_longer_known_does_not_stay() {
    let mut rig = Rig::new(true, false);
    rig.ask(&[1]);
    rig.wait(1_000);
    rig.route(Some(two_turns()));
    rig.told();
    rig.wait(1_000);
    let mut route = two_turns();
    route.road = None;
    rig.route(Some(route.clone()));
    let told = rig.told();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].text_value(update::ROAD).as_deref(), Some(""));
    // There is no empty number: the route starts over.
    rig.wait(1_000);
    route.metres_to_turn = None;
    rig.route(Some(route.clone()));
    let told = rig.told();
    assert_eq!(states(&told), [Some(0), Some(1)]);
    assert_eq!(told.len(), 4);
    assert!(!told[3].has(update::METRES_TO_TURN));
    rig.wait(1_000);
    route.turns.clear();
    rig.route(Some(route));
    let told = rig.told();
    assert_eq!(told.len(), 1);
    assert!(list(&told[0]).is_empty());
}

#[test]
fn twelve_turns_become_ten() {
    let mut rig = Rig::new(true, false);
    rig.route(Some(many(12)));
    rig.ask(&[1]);
    let told = rig.told();
    assert_eq!(told.len(), 11);
    assert_eq!(list(&told[10]), (0..10).collect::<Vec<u16>>());
    assert_eq!(told[10].u16_value(update::TURN_COUNT), Some(10));
    // One passed: the eleventh follows.
    rig.wait(1_000);
    let mut route = many(12);
    route.turns.remove(0);
    rig.route(Some(route));
    let told = rig.told();
    assert_eq!(shape(&told), [(TURN, 1), (UPDATE, 1)]);
    assert_eq!(told[0].text_value(4).as_deref(), Some("TEST 10"));
    assert_eq!(list(&told[1]), (1..11).collect::<Vec<u16>>());
}

#[test]
fn names_are_cut_at_the_end_of_a_letter() {
    // Name, its bytes, and what is left of it for the cluster (20 bytes) and
    // for the other display (18 bytes).
    let cases = [
        (
            "Avenida Jose Marí",
            18,
            "Avenida Jose Marí",
            "Avenida Jose Mar",
        ),
        (
            "Avenida José Mart",
            18,
            "Avenida José Mart",
            "Avenida José Mar",
        ),
        // The accent of the last letter but one is a character of its own.
        (
            "Avenida de Mexic\u{301}n",
            19,
            "Avenida de Mexic\u{301}n",
            "Avenida de Mexi",
        ),
        (
            "Avenida José Martí",
            20,
            "Avenida José Mart",
            "Avenida José Mar",
        ),
        (
            "Avenida José Martín",
            21,
            "Avenida José Mart",
            "Avenida José Mar",
        ),
    ];
    for (name, bytes, cluster, other) in cases {
        assert_eq!(name.len(), bytes, "{name}");
        assert_eq!(cut(Some(name), 20).as_deref(), Some(cluster), "{name}");
        assert_eq!(cut(Some(name), 18).as_deref(), Some(other), "{name}");
    }
    let plain = "abcdefghijklmnopqrstu";
    for bytes in 17..=21 {
        let name = &plain[..bytes];
        assert_eq!(cut(Some(name), 20).unwrap().len(), bytes.min(19));
        assert_eq!(cut(Some(name), 18).unwrap().len(), bytes.min(17));
    }
    assert_eq!(cut(Some("a\0b\n"), 20).as_deref(), Some("ab"));
    assert_eq!(cut(Some("  "), 20), None);
    assert_eq!(cut(Some("a"), 0), None);
}

#[test]
fn each_display_gets_names_of_its_own_length() {
    let mut rig = Rig::new(true, false);
    let mut route = many(1);
    route.turns[0].road = Some("Avenida José Martínez".into());
    route.road.clone_from(&route.turns[0].road);
    rig.route(Some(route));
    rig.ask(&[1, 2]);
    let told = rig.told();
    assert_eq!(told[0].text_value(4).as_deref(), Some("Avenida José Mart"));
    assert_eq!(told[1].text_value(3).as_deref(), Some("Avenida José Mart"));
    assert_eq!(told[2].text_value(4).as_deref(), Some("Avenida José Mar"));
}

#[test]
fn distances_read_like_a_road_sign() {
    let cases = [
        (0, "0", 4),
        (10, "50", 4),
        (100, "350", 4),
        (160, "500", 4),
        (161, "0.1", 1),
        (800, "0.5", 1),
        (1_609, "1.0", 1),
        (15_950, "9.9", 1),
        (16_090, "10", 1),
        (100_000, "62", 1),
    ];
    for (metres, text, unit) in cases {
        assert_eq!(shown(metres), (text.to_owned(), unit), "{metres} m");
    }
}

#[test]
fn a_roundabout_without_a_known_exit_has_no_number() {
    let code = |exit| kind_code(TurnKind::Roundabout { exit });
    assert_eq!([code(0), code(1), code(19), code(20)], [6, 28, 46, 6]);
}

#[test]
fn a_restarted_link_is_asked_anew_and_gets_the_route() {
    let mut rig = Rig::new(true, false);
    rig.route(Some(two_turns()));
    rig.ask(&[1]);
    rig.told();
    let blocks = rig.car.connect_at(0x40);
    let events = pump(&mut rig.session, &mut rig.car, rig.now, blocks);
    assert!(events.contains(&Iap2Event::LinkRestarted));
    assert_eq!(rig.told(), [], "not asked yet");
    rig.ask(&[1]);
    assert_eq!(rig.told().len(), 3);
}

#[test]
fn a_car_that_does_not_take_the_turns_gets_nothing() {
    let mut rig = Rig::with(true, false, |car| {
        // The list alone would name turns the car never got.
        car.accepted_override = Some(vec![UPDATE]);
    });
    rig.route(Some(two_turns()));
    rig.ask(&[1]);
    rig.wait(3_000);
    assert_eq!(rig.told(), []);
    assert_eq!(rig.session.state(), Iap2State::Ready);
}

#[test]
fn what_did_not_go_out_is_told_later() {
    let now = Instant::now();
    let mut guidance = RouteGuidance::new(false);
    let display = Param::raw(0, &[0, 1]);
    let ident = Message::new(id::IDENTIFICATION_INFORMATION)
        .group(30, &[display])
        .unwrap();
    guidance.set_displays(&ident);
    guidance.start(&Message::new(id::START_ROUTE_GUIDANCE_UPDATES));
    assert_eq!(guidance.due(now), [], "no answer without a route");
    guidance.set(Some(two_turns()), now);
    let first = guidance.due(now);
    assert_eq!(first.len(), 3);
    guidance.retry(now);
    assert_eq!(guidance.due(now), []);
    assert_eq!(guidance.next_deadline(), Some(now + INTERVAL));
    assert_eq!(guidance.due(now + INTERVAL), first);
    // The end of a route is not lost either.
    guidance.set(None, now + INTERVAL);
    let end = guidance.due(now + INTERVAL);
    assert_eq!(states(&end), [Some(0)]);
    guidance.retry(now + INTERVAL);
    assert_eq!(guidance.due(now + 2 * INTERVAL), end);
    assert_eq!(guidance.due(now + 3 * INTERVAL), []);
    assert_eq!(guidance.next_deadline(), None);
}

#[test]
fn the_demo_alone_does_not_answer_without_a_route() {
    let mut rig = Rig::new(false, true);
    rig.ask(&[1, 2]);
    assert_eq!(rig.told(), []);
    assert_eq!(rig.wanted(), [true]);
    rig.route(Some(two_turns()));
    assert_eq!(rig.told().len(), 6);
    rig.route(None);
    assert_eq!(states(&rig.told()), [Some(0), Some(0)]);
}

/// The count and the hash are those of a phone that knows nothing of turns.
#[test]
fn with_both_switches_off_the_phone_says_nothing_new() {
    let mut rig = Rig::new(false, false);
    for second in 1..=12 {
        rig.wait(1_000);
        match second {
            2 | 6 => rig.car.ask_for_turns(&[1, 2]),
            9 => rig.car.stop_turns(&[1, 2]),
            _ => {}
        }
        rig.route((second % 4 != 0).then(two_turns));
        let playing = NowPlayingUpdate {
            title: format!("Song {second}"),
            playing: true,
            ..Default::default()
        };
        let command = Iap2Command::NowPlaying(playing);
        rig.session.send(command).unwrap();
        rig.exchange();
    }
    let mut hash = Sha256::new();
    for message in &rig.car.received {
        // The challenge is random.
        if message.id != id::REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE {
            hash.update(&message.raw);
        }
    }
    assert_eq!(rig.car.received.len(), 33);
    let recorded = "b4 d8 62 f1 9a f0 75 ea 6c 1d 2c b4 97 68 2c 78 \
                    2f 5c e7 88 49 a3 01 df 85 b4 fb f6 f8 82 bb b6";
    assert_eq!(hash.finalize().as_slice(), hex(recorded));
    assert!(rig.wanted().is_empty());
    let unhandled = |e: &&Iap2Event| matches!(e, Iap2Event::Unhandled { id: 0x5200, .. });
    assert_eq!(rig.events.iter().filter(unhandled).count(), 1);
}
