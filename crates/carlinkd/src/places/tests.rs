#![allow(clippy::unwrap_used)]

//! Invented drives in the sea west of Africa.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use carlink_core::vehicle::{FixQuality, GeoFix, VehicleReading, VehicleSample};
use carlink_core::{AppId, AssistantUiState, CallState, Config, NavStatus, ShutdownHandle};
use serde_json::json;
use tokio::sync::broadcast;

use super::*;

const HOME: GeoPoint = GeoPoint {
    lat: 0.5,
    lon: -20.0,
};
const WORK: GeoPoint = GeoPoint {
    lat: 0.6,
    lon: -20.05,
};

/// A Monday in January, at noon of the world's clock.
const MONDAY_MS: u64 = 1_704_715_200_000;
const DAY_MS: u64 = 86_400_000;

#[derive(Default)]
struct FakeMaps {
    asked: std::sync::Mutex<Vec<NavRequest>>,
    route: AtomicBool,
    under_way: AtomicBool,
    streets: AtomicUsize,
    looks: AtomicUsize,
    question: AtomicBool,
}

#[async_trait]
impl Maps for FakeMaps {
    async fn navigate(&self, request: NavRequest) -> ServiceResult<NavOutcome> {
        self.asked.lock().unwrap().push(request.clone());
        Ok(NavOutcome {
            status: NavDelivery::Started,
            app: request.app.unwrap(),
            destination: request.destination,
            candidates: Vec::new(),
            reason: None,
        })
    }
    async fn may_have_route_in(&self, _: NavApp) -> bool {
        self.looks.fetch_add(1, Ordering::SeqCst);
        self.route.load(Ordering::SeqCst)
    }
    fn note_question(&self, there: bool) {
        self.question.store(there, Ordering::SeqCst);
    }
    fn is_under_way(&self) -> bool {
        self.under_way.load(Ordering::SeqCst)
    }
    async fn recents(&self) -> Vec<Destination> {
        Vec::new()
    }
    async fn street_at(&self, _: GeoPoint) -> ServiceResult<String> {
        self.streets.fetch_add(1, Ordering::SeqCst);
        Ok("Invented Street".into())
    }
}

struct FakeClock(AtomicU64);

impl Clock for FakeClock {
    fn now(&self) -> Option<u64> {
        Some(self.0.load(Ordering::SeqCst)).filter(|ms| *ms > 0)
    }
}

struct Bench {
    places: Arc<Places>,
    maps: Arc<FakeMaps>,
    clock: Arc<FakeClock>,
    settings: Arc<Settings>,
    hub: Arc<Hub>,
    bus: VehicleBus,
    screen: broadcast::Receiver<Arc<ShellEvent>>,
    file: PathBuf,
    _dir: tempfile::TempDir,
}

/// Drives to work and back on `days` working days.
fn drives(days: u64) -> Routine {
    ways(days, &[(0, HOME, WORK), (8, WORK, HOME)])
}

/// Drives of `days` working days: the hour after noon, from where, and where to.
fn ways(days: u64, of_a_day: &[(u64, GeoPoint, GeoPoint)]) -> Routine {
    let mut routine = Routine::default();
    let mut up = 0;
    for day in (0..).filter(|d| d % 7 < 5).take(days as usize) {
        // At noon there, and eight hours later back.
        for &(hours, from, to) in of_a_day {
            let start = MONDAY_MS + day * DAY_MS + hours * 3_600_000;
            let mut now = start - 30_000;
            for step in -6_i32..=160 {
                let share = f64::from(step.clamp(0, 120)) / 120.0;
                now += 5_000;
                up += 5;
                routine.look(&Look {
                    at_s: up,
                    local_s: local_seconds(now),
                    position: Some(GeoPoint {
                        lat: from.lat + (to.lat - from.lat) * share,
                        lon: from.lon + (to.lon - from.lon) * share,
                    }),
                    in_park: Some(!(1..120).contains(&step)),
                });
            }
            // Ten minutes in P.
            for _ in 0..70 {
                now += 10_000;
                up += 10;
                routine.look(&Look {
                    at_s: up,
                    local_s: local_seconds(now),
                    position: Some(to),
                    in_park: Some(true),
                });
            }
        }
    }
    routine
}

fn bench(learned: &Routine) -> Bench {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("usual_places.json");
    if let Some(bytes) = learned.to_bytes().filter(|_| !learned.is_empty()) {
        std::fs::write(&file, bytes).unwrap();
    }
    let mut cfg = Config::default();
    cfg.general.data_dir = dir.path().to_path_buf();
    let settings = Arc::new(Settings::new(Arc::new(cfg), Default::default()));
    let hub = Hub::new(20);
    let (_, screen) = hub.attach();
    let maps = Arc::new(FakeMaps::default());
    let clock = Arc::new(FakeClock(AtomicU64::new(MONDAY_MS + 14 * DAY_MS)));
    let bus = VehicleBus::new(60_000);
    let places = Places::new(Deps {
        hub: hub.clone(),
        settings: settings.clone(),
        vehicle: bus.clone(),
        clock: clock.clone(),
        maps: maps.clone(),
        file: file.clone(),
    });
    Bench {
        places,
        maps,
        clock,
        settings,
        hub,
        bus,
        screen,
        file,
        _dir: dir,
    }
}

impl Bench {
    /// The car stands or drives here for some seconds.
    async fn seconds(&mut self, count: u64, at: GeoPoint, gear: Gear) {
        self.places.load().await;
        for _ in 0..count {
            let fix = GeoFix::new(at, FixQuality::Dgps);
            for sample in [VehicleSample::Position(fix), VehicleSample::Gear(gear)] {
                self.bus
                    .apply(&VehicleReading::now(DataSource::Iap2Location, sample));
            }
            self.places.look().await;
            tokio::time::advance(LOOK).await;
            if self.clock.0.load(Ordering::SeqCst) > 0 {
                self.clock.0.fetch_add(1_000, Ordering::SeqCst);
            }
        }
    }

    fn open(&self, app: AppId) {
        self.hub.show(ShellEvent::Foreground { app });
    }

    /// The last card event; `None` when there was none.
    fn card(&mut self) -> Option<Option<PlaceCard>> {
        let mut last = None;
        while let Ok(event) = self.screen.try_recv() {
            if let ShellEvent::PlaceCard { card } = &*event {
                last = Some(card.clone());
            }
        }
        last
    }

    async fn asks(&mut self) -> PlaceCard {
        self.open(AppId::Waze);
        self.seconds(8, HOME, Gear::Park).await;
        self.card().flatten().expect("a card")
    }
}

#[tokio::test(start_paused = true)]
async fn one_tap_on_the_card_starts_the_route_in_the_open_app() {
    let mut b = bench(&drives(10));
    b.seconds(5, HOME, Gear::Park).await;
    assert_eq!(b.card(), None, "only over a map");
    b.open(AppId::GoogleMaps);
    b.seconds(8, HOME, Gear::Park).await;
    let card = b.card().flatten().expect("a card");
    assert_eq!(card.first.name, "Work");
    assert_eq!(card.first.guess, Some(PlaceKind::Work));
    let told = |b: &Bench| b.maps.question.load(Ordering::SeqCst);
    assert!(told(&b), "the map stays as it is under the card");

    let place = card.first.place;
    let go = RoutineCommand::Go {
        card: card.id,
        place,
    };
    b.places.perform(go.clone()).await.unwrap();
    assert_eq!(b.card(), Some(None), "the card goes at once");
    assert!(!told(&b));
    let asked = b.maps.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].app, Some(NavApp::GoogleMaps));
    assert_eq!(asked[0].destination.source, DestinationSource::Learned);
    assert!(asked[0].destination.coords.unwrap().distance_m(&WORK) < 50.0);
    assert!(b.places.perform(go).await.is_err(), "once only");

    // The tap has confirmed it, and it is in the file.
    let kept = Routine::from_bytes(&std::fs::read(&b.file).unwrap()).unwrap();
    assert_eq!(kept.named("work"), Some(place));
}

#[tokio::test(start_paused = true)]
async fn nothing_lies_over_a_route_a_call_or_the_assistant() {
    let ringing = ShellEvent::Call(CallState {
        status: CallStatus::Incoming,
        ..CallState::default()
    });
    let talking = ShellEvent::Assistant(AssistantUiState {
        phase: AssistantPhase::Listening,
        ..AssistantUiState::default()
    });
    let route = ShellEvent::Nav(NavStatus {
        navigating: true,
        ..NavStatus::default()
    });
    for busy in [ringing, talking, route] {
        let mut b = bench(&drives(10));
        b.hub.show(busy.clone());
        b.open(AppId::Waze);
        b.seconds(15, HOME, Gear::Park).await;
        assert_eq!(b.card(), None, "{busy:?}");

        // And one that is there goes.
        let mut b = bench(&drives(10));
        b.asks().await;
        b.hub.show(busy);
        b.seconds(1, HOME, Gear::Park).await;
        assert_eq!(b.card(), Some(None));
    }
}

#[tokio::test(start_paused = true)]
async fn a_route_that_was_started_by_hand_is_looked_for_once() {
    let mut b = bench(&drives(10));
    b.maps.route.store(true, Ordering::SeqCst);
    b.open(AppId::Waze);
    b.seconds(20, HOME, Gear::Park).await;
    assert_eq!(b.card(), None);
    assert_eq!(b.maps.looks.load(Ordering::SeqCst), 1);
    // Nor is the app disturbed when there is nothing to ask.
    let mut b = bench(&drives(1));
    b.open(AppId::Waze);
    b.seconds(20, HOME, Gear::Park).await;
    assert_eq!(b.maps.looks.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn it_goes_by_itself_and_comes_once_more_at_most() {
    let mut b = bench(&drives(10));
    b.asks().await;
    b.seconds(u64::from(CARD_S) + 1, HOME, Gear::Park).await;
    assert_eq!(b.card(), Some(None));
    assert!(!b.maps.question.load(Ordering::SeqCst));
    b.seconds(30, HOME, Gear::Park).await;
    assert_eq!(b.card(), None, "not again over the same map");
    b.open(AppId::Home);
    b.seconds(2, HOME, Gear::Park).await;
    b.asks().await;
    b.open(AppId::Home);
    b.seconds(2, HOME, Gear::Park).await;
    b.open(AppId::Waze);
    b.card();
    b.seconds(20, HOME, Gear::Park).await;
    assert_eq!(b.card(), None, "twice is enough");
}

#[tokio::test(start_paused = true)]
async fn once_closed_it_does_not_come_again_in_this_drive() {
    let mut b = bench(&drives(10));
    let card = b.asks().await;
    let close = RoutineCommand::Close { card: card.id };
    b.places.perform(close).await.unwrap();
    assert_eq!(b.card(), Some(None));
    b.open(AppId::Home);
    b.seconds(2, HOME, Gear::Park).await;
    b.open(AppId::Waze);
    b.seconds(20, HOME, Gear::Drive).await;
    assert_eq!(b.card(), None);
}

#[tokio::test(start_paused = true)]
async fn without_the_right_time_there_is_no_card() {
    let mut b = bench(&drives(10));
    b.clock.0.store(0, Ordering::SeqCst);
    b.open(AppId::Waze);
    b.seconds(20, HOME, Gear::Park).await;
    assert_eq!(b.card(), None);
    // It comes from the car a little later.
    let now = MONDAY_MS + 14 * DAY_MS;
    b.clock.0.store(now, Ordering::SeqCst);
    b.seconds(5, HOME, Gear::Park).await;
    assert!(b.card().flatten().is_some());
}

#[tokio::test(start_paused = true)]
async fn the_switch_ends_learning_and_the_card_at_once() {
    let mut b = bench(&drives(10));
    b.asks().await;
    b.settings
        .set("nav.suggest_places", json!(false))
        .await
        .unwrap();
    b.seconds(1, HOME, Gear::Park).await;
    assert_eq!(b.card(), Some(None));
    let before = std::fs::read(&b.file).unwrap();
    // A whole drive leaves nothing behind.
    for i in 0..60 {
        let at = GeoPoint {
            lat: HOME.lat - f64::from(i) * 0.000_5,
            ..HOME
        };
        b.seconds(1, at, Gear::Drive).await;
    }
    b.open(AppId::Home);
    b.open(AppId::Waze);
    b.seconds(20, HOME, Gear::Park).await;
    assert_eq!(b.card(), None);
    assert_eq!(std::fs::read(&b.file).unwrap(), before);
    assert_eq!(b.places.usual_now(), None);
    assert_eq!(b.places.named("Work", true), Named::Nothing);
    let ShellEvent::UsualPlaces { items } = b.places.list().await else {
        panic!("a list");
    };
    assert_eq!(items.len(), 2, "what was learned stays until it is deleted");
}

#[tokio::test(start_paused = true)]
async fn deleting_everything_leaves_no_file() {
    let mut b = bench(&drives(10));
    b.seconds(3, HOME, Gear::Park).await;
    assert!(b.file.exists());
    b.places.perform(RoutineCommand::DeleteAll).await.unwrap();
    assert!(!b.file.exists());
    let ShellEvent::UsualPlaces { items } = b.places.list().await else {
        panic!("a list");
    };
    assert!(items.is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_assistant_uses_what_it_has_just_told() {
    let mut b = bench(&drives(10));
    b.seconds(5, HOME, Gear::Park).await;
    assert_eq!(
        b.places.named("work", true),
        Named::OnlyGuessed(PlaceKind::Work),
        "a guess is not driven to unseen"
    );
    assert_eq!(b.places.usual_now(), Some(vec!["Work".to_owned()]));
    assert!(matches!(b.places.named("Work", true), Named::Place(_)));
    assert!(!matches!(b.places.named("Work", false), Named::Place(_)));
    tokio::time::advance(TOLD).await;
    assert!(!matches!(b.places.named("work", true), Named::Place(_)));

    let ShellEvent::UsualPlaces { items } = b.places.list().await else {
        panic!("a list");
    };
    let work = items.iter().find(|p| p.guess == Some(PlaceKind::Work));
    let place = work.unwrap().id;
    let name = "The Lab".to_owned();
    let rename = RoutineCommand::Rename { place, name };
    b.places.perform(rename).await.unwrap();
    let Named::Place(there) = b.places.named("the lab", false) else {
        panic!("a place");
    };
    assert_eq!(there.label, "The Lab");
}

#[tokio::test(start_paused = true)]
async fn a_damaged_file_and_a_stop_are_no_trouble() {
    let mut b = bench(&Routine::default());
    std::fs::write(&b.file, b"{\"version\":1,\"places\":[{").unwrap();
    b.seconds(3, HOME, Gear::Park).await;
    let (stop, shutdown) = ShutdownHandle::new();
    let run = tokio::spawn(b.places.clone().run(shutdown));
    stop.trigger();
    run.await.unwrap();
}

#[test]
fn the_screen_gets_no_coordinates_of_a_usual_place() {
    let place = learned(WORK, "Work".into());
    let status = NavStatus {
        navigating: true,
        destination: Some(place.clone()),
        ..NavStatus::default()
    };
    let events = [
        ShellEvent::Nav(status),
        ShellEvent::Arrival {
            destination: place.clone(),
            timeout_s: 5,
        },
        ShellEvent::ContinueRoute {
            destination: place,
            timeout_s: 5,
        },
    ];
    for event in events {
        let sent = without_place(&event).expect("another one");
        let text = serde_json::to_string(&sent).unwrap();
        assert!(!text.contains("20.05") && text.contains("Work"), "{text}");
    }
    let typed = Destination::from_coords("The Lake", WORK, DestinationSource::Screen);
    let event = ShellEvent::Arrival {
        destination: typed,
        timeout_s: 5,
    };
    assert!(without_place(&event).is_none());
}

#[tokio::test(start_paused = true)]
async fn after_a_route_or_some_time_in_the_app_it_does_not_ask() {
    let route = |navigating| {
        ShellEvent::Nav(NavStatus {
            navigating,
            ..NavStatus::default()
        })
    };
    let mut b = bench(&drives(10));
    b.hub.show(route(true));
    b.open(AppId::Waze);
    b.seconds(5, HOME, Gear::Park).await;
    b.hub.show(route(false));
    b.seconds(20, HOME, Gear::Park).await;
    assert_eq!(b.card(), None, "he has just ended one");

    // Nothing to ask at first, and some time later nobody expects it.
    let mut b = bench(&drives(10));
    let right = b.clock.0.load(Ordering::SeqCst);
    b.clock.0.store(right + 5 * 3_600_000, Ordering::SeqCst);
    b.open(AppId::Waze);
    b.seconds(40, HOME, Gear::Park).await;
    b.clock.0.store(right, Ordering::SeqCst);
    b.seconds(20, HOME, Gear::Park).await;
    assert_eq!(b.card(), None);
}

#[tokio::test(start_paused = true)]
async fn a_street_is_asked_only_when_it_is_wanted_and_never_of_home_or_work() {
    let shop = GeoPoint {
        lat: HOME.lat - 0.05,
        ..HOME
    };
    let day = [
        (0, HOME, WORK),
        (8, WORK, HOME),
        (9, HOME, shop),
        (10, shop, HOME),
    ];
    let want = async |b: &Bench| {
        let on = json!(true);
        b.settings.set("nav.look_up_streets", on).await.unwrap();
        b.places.ask_street().await;
        b.maps.streets.load(Ordering::SeqCst)
    };
    let mut b = bench(&ways(10, &day));
    b.seconds(5, HOME, Gear::Park).await;
    b.places.ask_street().await;
    assert_eq!(b.maps.streets.load(Ordering::SeqCst), 0, "off at first");
    assert_eq!(want(&b).await, 1, "the shop");
    let mut b = bench(&drives(10));
    b.seconds(5, HOME, Gear::Park).await;
    assert_eq!(want(&b).await, 0);
}
