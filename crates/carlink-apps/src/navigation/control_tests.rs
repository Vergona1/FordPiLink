//! Operating the apps through [`NavigationService`], with a small Waze that
//! lives in the fakes of the container and of the screen.

use std::collections::HashMap;
use std::sync::MutexGuard;

use super::*;
use crate::app_screen::{Action, AppScreen, Node, Screen};
use crate::geocode::Geocoder;
use crate::waydroid::AndroidKey;
use crate::waze::WazeOptions;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    /// Another app is in front.
    Away,
    Map,
    ReportMenu,
    Sheet,
    Trip,
    Search,
    Place,
    NewDrive,
}

#[derive(Debug)]
struct State {
    linked: bool,
    page: Page,
    driving: bool,
    /// Waze never answers.
    hangs: bool,
    /// The trip bar has names the driver does not know.
    strange: bool,
    /// The search finds nothing.
    nothing_found: bool,
    /// The trip panel has no Stop.
    no_stop: bool,
    look: u64,
    keys: HashMap<u32, &'static str>,
    pressed: Vec<&'static str>,
    typed: Vec<String>,
    lines: Vec<String>,
    maps: Vec<&'static str>,
    /// Google Maps has run since Android started, and Waze has.
    ran: [bool; 2],
    fired: Vec<String>,
    launched: Vec<String>,
    stopped: Vec<String>,
    /// How long Android takes for a link, and how long it is seen behind.
    slow: Duration,
    behind: Duration,
    /// How long an app takes to open.
    opens: Duration,
    /// Waze loads for this long, and then has a route by itself or not.
    wakes: Option<(Duration, bool)>,
    /// Android has not started yet.
    boots: bool,
    /// So many links are taken and forgotten: Waze has only just started.
    loses: u32,
    /// Android takes no link.
    refuses: bool,
    /// The page that Waze shows from then on.
    comes: Option<(tokio::time::Instant, Page)>,
}

/// Android with Waze in it: the container and the screen are one.
#[derive(Debug)]
struct Car(Mutex<State>);

impl Car {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(State {
            linked: true,
            page: Page::Map,
            driving: true,
            hangs: false,
            strange: false,
            nothing_found: false,
            no_stop: false,
            look: 0,
            keys: HashMap::new(),
            pressed: Vec::new(),
            typed: Vec::new(),
            lines: Vec::new(),
            maps: Vec::new(),
            ran: [false, true],
            fired: Vec::new(),
            launched: Vec::new(),
            stopped: Vec::new(),
            slow: Duration::ZERO,
            behind: Duration::ZERO,
            opens: Duration::ZERO,
            wakes: None,
            boots: false,
            loses: 0,
            refuses: false,
            comes: None,
        })))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.0)
    }
}

impl State {
    fn draw(&mut self) -> ServiceResult<Screen> {
        self.look += 1;
        self.keys.clear();
        let now = tokio::time::Instant::now();
        if let Some((_, page)) = self.comes.take_if(|(at, _)| *at <= now) {
            self.page = page;
        }
        let mut nodes = vec![Node::default()];
        let mut list = 0;
        // (resource name, text, key); an entry with a key takes a press.
        let mut add = |res: &str, text: &str, key: &'static str| {
            let id = nodes.len() as u32;
            if !key.is_empty() {
                self.keys.insert(id, key);
            }
            nodes.push(Node {
                id,
                parent: Some(if key == "oak" || key == "elm" {
                    list
                } else {
                    0
                }),
                res: res.into(),
                text: text.into(),
                class: "View".into(),
                clickable: !key.is_empty(),
                enabled: true,
                editable: key == "field",
                scrollable: res == "list",
                bounds: [0, 0, 100, 50],
                ..Node::default()
            });
            if res == "list" {
                list = id;
            }
        };
        if matches!(self.page, Page::Map | Page::Trip) {
            add("mapReportButtonView", "Report", "map_report");
            if self.driving && self.strange {
                add("somethingNew", "soon", "trip");
            } else if self.driving {
                add("lblArrivalTime", "9:02 PM", "trip");
                add("navBarStreetLine", "Main St", "");
            }
        }
        match self.page {
            Page::Away => return Err(ServiceError::not_found("not in front")),
            Page::Map => {}
            Page::ReportMenu => {
                add("", "What do you see?", "");
                add("", "Police", "police");
                add("", "Traffic", "traffic");
            }
            Page::Sheet => {
                add("", "Police", "");
                add("", "Hidden", "choice");
                add("", "Cancel", "cancel");
                add("", "Report (4)", "send");
            }
            Page::Trip => {
                add("", "Add a stop", "add_stop");
                if !self.no_stop {
                    add("", "Stop", "stop");
                }
            }
            Page::Search => {
                add("", "", "field");
                if !self.typed.is_empty() && !self.nothing_found {
                    add("list", "", "");
                    for (text, key) in [
                        ("Joe's Diner, 12 Oak St", "oak"),
                        ("Joe's Diner, 400 Elm Ave", "elm"),
                    ] {
                        add("", text, key);
                    }
                }
            }
            Page::Place => {
                add("", "Joe's Diner", "");
                add("", "Add a stop", "stop_here");
                add("", "Go", "go");
            }
            Page::NewDrive => {
                add("", "New drive", "new_drive");
                add("", "Add a stop", "stop_here");
            }
        }
        Ok(Screen {
            look: self.look,
            nodes,
        })
    }

    fn press(&mut self, key: &'static str) {
        self.pressed.push(key);
        self.page = match key {
            "map_report" => Page::ReportMenu,
            "police" => Page::Sheet,
            "trip" => Page::Trip,
            "add_stop" => Page::Search,
            "oak" | "elm" => Page::Place,
            "stop" => {
                self.driving = false;
                Page::Map
            }
            _ => Page::Map,
        };
    }
}

#[async_trait]
impl AppScreen for Car {
    fn is_ready(&self) -> bool {
        self.state().linked
    }

    async fn look(&self, app: NavApp) -> ServiceResult<Screen> {
        let hangs = self.state().hangs;
        if hangs {
            std::future::pending::<()>().await;
        }
        let mut s = self.state();
        if app == NavApp::GoogleMaps {
            let text = |t: &&str| Node {
                text: (*t).into(),
                ..Node::default()
            };
            let nodes = s.maps.iter().map(text).collect();
            return Ok(Screen { look: 1, nodes });
        }
        s.draw()
    }

    async fn act(&self, app: NavApp, look: u64, action: Action) -> ServiceResult<Screen> {
        {
            let mut s = self.state();
            assert_eq!((app, look), (NavApp::Waze, s.look));
            match action {
                Action::Press { node } => match s.keys.get(&node).copied() {
                    Some(key) => s.press(key),
                    None => return Err(ServiceError::unavailable("not a button")),
                },
                Action::SetText { text, .. } => s.typed.push(text),
                Action::Scroll { .. } => {}
                Action::Back => s.page = Page::Map,
            }
        }
        self.look(app).await
    }

    async fn guidance(&self, _: NavApp) -> ServiceResult<Vec<String>> {
        Ok(self.state().lines.clone())
    }
}

#[async_trait]
impl AndroidHost for Car {
    fn may_have_run(&self, app: NavApp) -> bool {
        self.state().ran[usize::from(app == NavApp::Waze)]
    }
    async fn is_ready(&self) -> bool {
        !self.state().boots
    }
    async fn launch(&self, package: &str) -> ServiceResult<()> {
        let opens = self.state().opens;
        tokio::time::sleep(opens).await;
        let mut s = self.state();
        s.launched.push(package.to_owned());
        s.page = Page::Map;
        if let Some((after, driving)) = s.wakes {
            s.page = Page::Search;
            s.comes = Some((tokio::time::Instant::now() + after, Page::Map));
            s.driving = driving;
        }
        Ok(())
    }
    async fn force_stop(&self, package: &str) -> ServiceResult<()> {
        self.state().stopped.push(package.to_owned());
        Ok(())
    }
    async fn fire_intent(&self, app: NavApp, uri_text: &str) -> ServiceResult<()> {
        self.send_link(app, uri_text).await.map(|_| ())
    }
    async fn send_link(&self, app: NavApp, uri_text: &str) -> ServiceResult<Fired> {
        uri::check_fire(app, uri_text).expect("a link the gate takes");
        let slow = self.state().slow;
        tokio::time::sleep(slow).await;
        let mut s = self.state();
        if s.refuses {
            return Err(ServiceError::backend("refused"));
        }
        s.fired.push(uri_text.to_owned());
        s.hangs = false;
        if s.loses > 0 {
            s.loses -= 1;
            s.page = Page::Map;
            return Ok(Fired::Opened);
        }
        let behind = s.behind;
        if app == NavApp::Waze {
            let start = uri_text.contains("navigate=yes");
            s.page = match (start, s.driving) {
                (true, true) => Page::NewDrive,
                (true, false) => Page::Map,
                (false, _) => Page::Place,
            };
            s.driving |= start;
            if !behind.is_zero() {
                let page = std::mem::replace(&mut s.page, Page::Away);
                s.comes = Some((tokio::time::Instant::now() + behind, page));
                return Ok(Fired::Opening);
            }
        }
        Ok(Fired::Opened)
    }
    async fn type_text(&self, _: &str) -> ServiceResult<()> {
        Ok(())
    }
    async fn press(&self, _: AndroidKey) -> ServiceResult<()> {
        Ok(())
    }
    async fn set_location(&self, _: GeoPoint, _: f64) -> ServiceResult<String> {
        Ok("ok".into())
    }
    async fn companion_installed(&self) -> ServiceResult<bool> {
        Ok(true)
    }
    async fn start_companion(
        &self,
        _: std::net::Ipv4Addr,
        _: Option<&crate::app_link::LinkToken>,
    ) -> ServiceResult<crate::waydroid::CompanionStart> {
        Ok(crate::waydroid::CompanionStart::Started)
    }
}

/// Knows one diner, at this address.
struct Diner(&'static str);

#[async_trait]
impl Geocoder for Diner {
    fn name(&self) -> &'static str {
        "diner"
    }
    async fn suggest(
        &self,
        _: &str,
        _: Option<GeoPoint>,
        _: &str,
    ) -> ServiceResult<Vec<PlaceSuggestion>> {
        Ok(vec![PlaceSuggestion {
            title: "Joe's Diner".into(),
            subtitle: None,
            location: None,
            place_id: Some("1".into()),
            distance_m: None,
        }])
    }
    async fn resolve(&self, _: &PlaceSuggestion, _: &str) -> ServiceResult<Place> {
        let mut place = unlocated("Joe's Diner".into());
        place.address = Some(self.0.into());
        place.location = GeoPoint::new(30.2, -97.2);
        Ok(place)
    }
    async fn places(&self, _: &PlaceSearch) -> ServiceResult<Vec<Place>> {
        Ok(Vec::new())
    }
}

struct Bench {
    car: Arc<Car>,
    nav: Arc<NavigationService>,
    _dir: tempfile::TempDir,
}

fn bench(address: Option<&'static str>) -> Bench {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.nav.recents_path = dir.path().join("recents.json");
    let car = Car::new();
    let providers = address.map(|a| Arc::new(Diner(a)) as Arc<dyn Geocoder>);
    let nav = NavigationService::new(
        Arc::new(cfg),
        VehicleBus::new(5_000),
        EventBus::new(64),
        car.clone(),
        Arc::new(GeocoderChain::new(providers.into_iter().collect(), 3)),
        None,
    )
    .with_control(NavControl::new(car.clone(), WazeOptions::default()));
    Bench {
        car,
        nav: Arc::new(nav),
        _dir: dir,
    }
}

fn at(label: &str, lat: f64, lon: f64) -> Destination {
    Destination::from_coords(label, GeoPoint::new(lat, lon), DestinationSource::Assistant)
}

fn text(query: &str) -> Destination {
    Destination::from_query(query, DestinationSource::Assistant)
}

impl Bench {
    async fn drive(&self, app: NavApp, dest: Destination) -> NavOutcome {
        self.nav
            .navigate(NavRequest {
                destination: dest,
                app: Some(app),
                action: NavAction::Navigate,
                replace_active: true,
            })
            .await
            .unwrap()
    }

    /// Guidance in Waze is on, and what led to it is forgotten.
    async fn in_waze(address: Option<&'static str>) -> Self {
        let bench = bench(address);
        bench.car.state().driving = false;
        bench.drive(NavApp::Waze, at("Lake", 30.5, -97.5)).await;
        bench.car.state().fired.clear();
        bench
    }

    fn pressed(&self) -> Vec<&'static str> {
        self.car.state().pressed.clone()
    }

    fn last_fired(&self) -> String {
        self.car.state().fired.last().cloned().unwrap_or_default()
    }
}

#[tokio::test(start_paused = true)]
async fn a_report_goes_through_waze_once() {
    let b = Bench::in_waze(None).await;
    b.nav.report(ReportKind::Police).await.unwrap();
    assert_eq!(b.pressed(), ["map_report", "police", "send"]);
    // The minute between two reports holds over a new destination too.
    b.drive(NavApp::Waze, at("Park", 30.6, -97.6)).await;
    let again = b.nav.report(ReportKind::Police).await;
    assert!(matches!(again, Err(ServiceError::Denied(_))), "{again:?}");
    let sent = b.pressed().iter().filter(|k| **k == "send").count();
    assert_eq!(sent, 1);
}

#[tokio::test(start_paused = true)]
async fn waze_comes_to_the_front_only_when_it_is_not_there() {
    let b = Bench::in_waze(None).await;
    assert_eq!(
        b.nav.progress().await.unwrap().arrival.as_deref(),
        Some("9:02 PM")
    );
    assert!(b.car.state().launched.is_empty());
    // Its notification is enough while something else is in front.
    b.car.state().page = Page::Away;
    b.car.state().lines = vec!["18 min \u{b7} 12 mi \u{b7} 9:05 PM".into()];
    assert_eq!(b.nav.progress().await.unwrap().minutes_left, Some(18));
    assert!(b.car.state().launched.is_empty());
    b.car.state().lines.clear();
    let mut events = b.nav.events.subscribe();
    b.nav.progress().await.unwrap();
    assert_eq!(b.car.state().launched, ["com.waze"]);
    assert!(matches!(
        events.try_recv(),
        Ok(CoreEvent::Foreground(AppId::Waze))
    ));
}

#[tokio::test(start_paused = true)]
async fn a_text_stop_is_searched_by_name_and_chosen_by_address() {
    let b = Bench::in_waze(Some("400 Elm Ave, Springfield")).await;
    let out = b.nav.add_stop(text("that diner")).await.unwrap();
    assert_eq!(out.status, NavDelivery::Started);
    assert_eq!(out.destination.label, "that diner");
    assert_eq!(out.destination.coords, Some(GeoPoint::new(30.2, -97.2)));
    assert_eq!(b.car.state().typed, ["Joe's Diner"]);
    assert_eq!(b.pressed(), ["trip", "add_stop", "elm", "stop_here"]);
    assert!(b.car.state().fired.is_empty());
    // The destination stays what it was.
    let status = b.nav.status().await.unwrap();
    assert!(status.navigating);
    assert_eq!(status.destination.unwrap().label, "Lake");
}

#[tokio::test(start_paused = true)]
async fn an_unclear_search_is_decided_by_the_position_or_the_driver() {
    let b = Bench::in_waze(Some("7 Pine Rd")).await;
    let out = b.nav.add_stop(text("a diner")).await.unwrap();
    assert_eq!(out.status, NavDelivery::Started);
    assert_eq!(out.destination.label, "Joe's Diner, 7 Pine Rd");
    assert_eq!(
        b.car.state().fired,
        ["https://waze.com/ul?ll=30.200000%2C-97.200000"]
    );
    assert!(!b.pressed().contains(&"go"));

    // Without a position the driver has to say which.
    let b = Bench::in_waze(None).await;
    let out = b.nav.add_stop(text("Joe's Diner")).await.unwrap();
    assert_eq!(out.status, NavDelivery::NeedsChoice);
    assert_eq!(out.candidates.len(), 2);
    assert!(b.car.state().fired.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_search_without_a_result_is_decided_by_the_position() {
    let b = Bench::in_waze(Some("7 Pine Rd")).await;
    b.car.state().nothing_found = true;
    let out = b.nav.add_stop(text("a diner")).await.unwrap();
    assert_eq!(out.status, NavDelivery::Started);
    assert_eq!(b.car.state().fired.len(), 1);

    // Without a route no link is opened, position or not.
    let b = Bench::in_waze(Some("7 Pine Rd")).await;
    b.car.state().driving = false;
    let none = b.nav.add_stop(text("a diner")).await;
    assert!(matches!(none, Err(ServiceError::NotFound(_))), "{none:?}");
    assert!(b.car.state().fired.is_empty());

    let b = Bench::in_waze(None).await;
    b.car.state().nothing_found = true;
    let none = b.nav.add_stop(text("a diner")).await;
    assert!(matches!(none, Err(ServiceError::NotFound(_))), "{none:?}");
    assert_eq!(b.car.state().page, Page::Map);
}

#[tokio::test(start_paused = true)]
async fn an_operation_that_is_dropped_closes_its_screen() {
    let b = Bench::in_waze(None).await;
    // The search waits for a second look at its results.
    let dropped = timeout(
        Duration::from_millis(100),
        b.nav.add_stop(text("Joe's Diner")),
    );
    assert!(dropped.await.is_err());
    assert_eq!(b.car.state().page, Page::Search);
    b.nav.route_options().await.unwrap_err();
    assert_eq!(b.car.state().page, Page::Map);
}

#[tokio::test(start_paused = true)]
async fn an_operation_that_only_waited_ends_no_other() {
    let b = Bench::in_waze(None).await;
    // Answers "New drive" beside the caller and has the turn meanwhile.
    b.drive(NavApp::Waze, at("Park", 30.6, -97.6)).await;
    let waiting = timeout(Duration::from_millis(1), b.nav.progress()).await;
    assert!(waiting.is_err());
    b.nav.progress().await.unwrap();
    assert_eq!(b.pressed(), ["new_drive"]);
}

#[tokio::test(start_paused = true)]
async fn a_new_destination_ends_a_report_that_is_not_open_yet() {
    let b = Bench::in_waze(None).await;
    b.car.state().hangs = true;
    let nav = b.nav.clone();
    let report = tokio::spawn(async move { nav.report(ReportKind::Police).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    b.drive(NavApp::Waze, at("Park", 30.6, -97.6)).await;
    let error = report.await.unwrap().unwrap_err();
    assert!(matches!(error, ServiceError::Unavailable(_)), "{error}");
    b.nav.progress().await.unwrap();
    assert_eq!(b.pressed(), ["new_drive"]);

    // And one that cannot begin in time is not sent later.
    b.car.state().hangs = true;
    let asked = tokio::time::Instant::now();
    let error = b.nav.report(ReportKind::Police).await.unwrap_err();
    assert!(error.message().contains("nothing was reported"), "{error}");
    assert!(asked.elapsed() <= REPORT_START);
    b.car.state().hangs = false;
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(b.pressed(), ["new_drive"]);
}

#[tokio::test(start_paused = true)]
async fn a_route_seen_only_on_the_screen_does_not_count_for_ever() {
    let phone = || NavRequest {
        destination: Destination::from_coords(
            "Park",
            GeoPoint::new(30.6, -97.6),
            DestinationSource::Shortcut,
        ),
        app: Some(NavApp::Waze),
        action: NavAction::Navigate,
        replace_active: false,
    };
    // It is still there: the destination waits for a tap.
    let b = bench(None);
    b.nav.route_options().await.unwrap_err();
    b.nav.progress().await.unwrap();
    let out = b.nav.navigate(phone()).await.unwrap();
    assert_eq!(out.status, NavDelivery::PendingConfirm);
    // It is gone: a look before the answer finds out.
    b.car.state().driving = false;
    assert!(!b.nav.status().await.unwrap().navigating);
    b.car.state().driving = true;
    b.nav.progress().await.unwrap();
    b.car.state().driving = false;
    let out = b.nav.navigate(phone()).await.unwrap();
    assert_eq!(out.status, NavDelivery::Started);
    // Any operation finds out as well.
    let b = bench(None);
    b.nav.progress().await.unwrap();
    b.car.state().driving = false;
    b.nav.remove_stops().await.unwrap_err();
    assert!(!b.nav.is_navigating());
    // Waze is not in front: then only for a while.
    b.car.state().driving = true;
    b.nav.progress().await.unwrap();
    b.car.state().page = Page::Away;
    let now = Instant::now();
    b.nav.check_arrival(None, now + SEEN_FOR / 2);
    assert!(b.nav.status().await.unwrap().navigating);
    b.nav.check_arrival(None, now + SEEN_FOR * 2);
    assert!(!b.nav.is_navigating());
}

#[tokio::test(start_paused = true)]
async fn cancel_never_says_done_when_nothing_was_stopped() {
    // A route started by hand, which no operation has seen yet.
    let b = bench(None);
    b.nav.cancel().await.unwrap();
    assert_eq!(b.pressed(), ["trip", "stop"]);
    // No route.
    let none = b.nav.cancel().await;
    assert!(matches!(none, Err(ServiceError::NotFound(_))), "{none:?}");
    // The button is not found, but Waze was seen guiding.
    let b = bench(None);
    b.car.state().no_stop = true;
    let error = b.nav.cancel().await.unwrap_err();
    assert!(error.message().contains("on the screen of Waze"), "{error}");
    assert!(b.car.state().stopped.is_empty());
    // Nothing can be seen.
    let b = bench(None);
    b.car.state().linked = false;
    let unknown = b.nav.cancel().await;
    assert!(
        matches!(unknown, Err(ServiceError::Unavailable(_))),
        "{unknown:?}"
    );
    assert!(b.car.state().stopped.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_stop_by_position_needs_a_route_before_anything_opens() {
    let b = Bench::in_waze(None).await;
    b.car.state().driving = false;
    let stop = || at("Fuel", 30.1, -97.1);
    let none = b.nav.add_stop(stop()).await;
    assert!(matches!(none, Err(ServiceError::NotFound(_))), "{none:?}");
    assert!(b.car.state().fired.is_empty());
    b.car.state().driving = true;
    b.nav.add_stop(stop()).await.unwrap();
    assert_eq!(b.pressed(), ["stop_here"]);
}

#[tokio::test(start_paused = true)]
async fn a_route_started_by_hand_becomes_known_and_ends_again() {
    let b = bench(None);
    assert!(!b.nav.is_navigating());
    b.nav.progress().await.unwrap();
    let status = b.nav.status().await.unwrap();
    assert!(status.navigating && status.destination.is_none());
    assert_eq!(status.app, Some(NavApp::Waze));
    b.car.state().driving = false;
    assert!(b.nav.progress().await.is_err());
    assert!(!b.nav.is_navigating());
    // A route with a known destination is not ended by a missing trip bar.
    let b = Bench::in_waze(None).await;
    b.car.state().driving = false;
    assert!(b.nav.progress().await.is_err());
    assert!(b.nav.is_navigating());
}

#[tokio::test(start_paused = true)]
async fn cancel_presses_stop_in_waze_or_says_that_it_could_not() {
    let b = Bench::in_waze(None).await;
    b.nav.cancel().await.unwrap();
    assert_eq!(b.pressed(), ["trip", "stop"]);
    assert!(b.car.state().stopped.is_empty());
    assert!(!b.nav.is_navigating());

    // Behind another app: it comes to the front for it.
    let b = Bench::in_waze(None).await;
    b.car.state().page = Page::Away;
    b.nav.cancel().await.unwrap();
    assert_eq!(b.car.state().launched, ["com.waze"]);
    assert_eq!(b.pressed(), ["trip", "stop"]);

    // A trip bar with other names, no answer, no link. Whether we still think
    // that it guides afterwards.
    type Spoil = fn(&mut State);
    let spoil: [(Spoil, bool); 3] = [
        (|s| s.strange = true, false),
        (|s| s.hangs = true, true),
        (|s| s.linked = false, true),
    ];
    for (i, (spoil, guides)) in spoil.into_iter().enumerate() {
        let b = Bench::in_waze(None).await;
        spoil(&mut b.car.state());
        let cancel = timeout(Duration::from_secs(29), b.nav.cancel()).await;
        let error = cancel.expect("in time").unwrap_err();
        assert!(error.message().contains("on the screen of Waze"), "{error}");
        assert!(b.car.state().stopped.is_empty(), "case {i}");
        assert_eq!(b.nav.is_navigating(), guides, "case {i}");
    }

    // Google Maps has no other way.
    let b = bench(None);
    b.drive(NavApp::GoogleMaps, at("Lake", 31.0, -97.0)).await;
    b.nav.cancel().await.unwrap();
    assert_eq!(b.car.state().stopped, ["com.google.android.apps.maps"]);
}

#[tokio::test(start_paused = true)]
async fn a_waze_that_is_still_opening_is_no_failure() {
    let b = Bench::in_waze(None).await;
    let mut events = b.nav.events.subscribe();
    b.car.state().behind = Duration::from_secs(9);
    let out = b.drive(NavApp::Waze, at("Park", 30.6, -97.6)).await;
    assert_eq!(out.status, NavDelivery::Started);
    assert_eq!(out.reason.as_deref(), Some("Waze is still opening"));
    assert!(b.nav.is_navigating());
    let mut shown = || {
        let mut front = false;
        while let Ok(event) = events.try_recv() {
            front |= matches!(event, CoreEvent::Foreground(AppId::Waze));
        }
        front
    };
    // The screen changes to it only when it is there.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!shown());
    // Its question about the new drive is answered then, too.
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert!(shown());
    assert_eq!(b.pressed(), ["new_drive"]);
    assert_eq!(b.car.state().fired.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_slow_waze_does_not_take_the_screen_from_what_was_opened_meanwhile() {
    let b = Bench::in_waze(None).await;
    b.car.state().behind = Duration::from_secs(9);
    b.drive(NavApp::Waze, at("Park", 30.6, -97.6)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    b.nav.events.publish(CoreEvent::Foreground(AppId::Phone));
    let mut events = b.nav.events.subscribe();
    tokio::time::sleep(Duration::from_secs(30)).await;
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, CoreEvent::Foreground(_)), "{event:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_slow_app_is_answered_in_time_and_gets_its_link_once() {
    let b = Bench::in_waze(None).await;
    b.car.state().slow = Duration::from_secs(33);
    let asked = tokio::time::Instant::now();
    let out = b.drive(NavApp::Waze, at("Park", 30.6, -97.6)).await;
    assert!(asked.elapsed() < Duration::from_secs(30));
    assert_eq!(out.status, NavDelivery::Started);
    assert!(out.reason.is_some());
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(b.car.state().fired.len(), 1);

    // Its question comes long after the answer, with the old drive on the screen.
    let b = Bench::in_waze(None).await;
    b.car.state().slow = Duration::from_secs(50);
    b.drive(NavApp::Waze, at("Park", 30.6, -97.6)).await;
    tokio::time::sleep(Duration::from_secs(40)).await;
    assert_eq!(b.pressed(), ["new_drive"]);

    // Refused after the answer: then nothing guides there.
    let b = bench(None);
    b.car.state().slow = Duration::from_secs(50);
    b.car.state().refuses = true;
    b.drive(NavApp::Waze, at("Park", 30.6, -97.6)).await;
    assert!(b.nav.is_navigating());
    tokio::time::sleep(Duration::from_secs(40)).await;
    assert!(!b.nav.is_navigating());

    // While Android itself starts, the destination waits for a tap instead.
    let b = Bench::in_waze(None).await;
    b.car.state().slow = Duration::from_secs(33);
    b.car.state().boots = true;
    let out = b.drive(NavApp::Waze, at("Park", 30.6, -97.6)).await;
    assert_eq!(out.status, NavDelivery::Queued);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert!(b.car.state().fired.is_empty());
    assert_eq!(b.nav.pending_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_older_link_never_comes_after_a_newer_one() {
    for dropped in [false, true] {
        let b = Bench::in_waze(None).await;
        b.car.state().slow = Duration::from_secs(10);
        let nav = b.nav.clone();
        let first = tokio::spawn(async move {
            nav.navigate(NavRequest {
                destination: at("First", 30.6, -97.6),
                app: Some(NavApp::Waze),
                action: NavAction::Navigate,
                replace_active: true,
            })
            .await
        });
        tokio::time::sleep(Duration::from_secs(4)).await;
        if dropped {
            first.abort();
        }
        b.car.state().slow = Duration::ZERO;
        b.drive(NavApp::Waze, at("Second", 30.7, -97.7)).await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        let fired = b.car.state().fired.clone();
        assert_eq!(fired.len(), 1, "{fired:?}");
        assert!(fired[0].contains("30.7"));
        let status = b.nav.status().await.unwrap();
        assert_eq!(status.destination.unwrap().label, "Second");
        if !dropped {
            let first = first.await.unwrap().unwrap();
            assert_eq!(first.status, NavDelivery::Failed);
        }
    }
    // A cancel ends it too.
    let b = Bench::in_waze(None).await;
    b.car.state().slow = Duration::from_secs(10);
    let nav = b.nav.clone();
    let going = tokio::spawn(async move {
        let to = NavRequest {
            destination: at("First", 30.6, -97.6),
            app: Some(NavApp::Waze),
            action: NavAction::Navigate,
            replace_active: true,
        };
        nav.navigate(to).await
    });
    tokio::time::sleep(Duration::from_secs(4)).await;
    b.nav.cancel().await.unwrap();
    going.await.unwrap().unwrap();
    assert!(b.car.state().fired.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_new_destination_ends_what_is_going_on() {
    let b = Bench::in_waze(None).await;
    b.car.state().hangs = true;
    let (one, two) = (b.nav.clone(), b.nav.clone());
    let routes = tokio::spawn(async move { one.route_options().await });
    let waiting = tokio::spawn(async move { two.remove_stops().await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    let asked = tokio::time::Instant::now();
    let out = b.drive(NavApp::Waze, at("Park", 30.6, -97.6)).await;
    assert_eq!(out.status, NavDelivery::Started);
    assert!(asked.elapsed() < Duration::from_secs(1));
    assert!(matches!(
        routes.await.unwrap(),
        Err(ServiceError::Backend(_))
    ));
    assert!(waiting.await.unwrap().is_err());
    // Waze asks about the new route; that is answered beside the caller, and
    // the next operation waits for it.
    b.nav.progress().await.unwrap();
    assert_eq!(b.pressed(), ["new_drive"]);
    let status = b.nav.status().await.unwrap();
    assert_eq!(status.destination.unwrap().label, "Park");
}

#[tokio::test(start_paused = true)]
async fn one_operation_at_a_time_and_a_hanging_one_ends() {
    let b = Bench::in_waze(None).await;
    let roads = RoutePreferences::default();
    assert!(b.nav.set_route_preferences(roads).await.is_err());
    let (a, c) = tokio::join!(b.nav.progress(), b.nav.add_stop(at("Fuel", 30.1, -97.1)));
    assert!(a.is_ok() && c.is_ok(), "{a:?} {c:?}");
    b.car.state().hangs = true;
    let asked = tokio::time::Instant::now();
    assert!(b.nav.route_options().await.is_err());
    assert!(asked.elapsed() <= OPERATION);
}

#[tokio::test(start_paused = true)]
async fn without_the_link_navigation_works_and_the_rest_says_so() {
    let b = Bench::in_waze(None).await;
    b.car.state().linked = false;
    let nav = &b.nav;
    let unavailable = |e: ServiceError| matches!(e, ServiceError::Unavailable(_));
    let roads = RoutePreferences {
        avoid_tolls: Some(true),
        ..RoutePreferences::default()
    };
    assert!(unavailable(
        nav.report(ReportKind::Crash).await.unwrap_err()
    ));
    assert!(unavailable(nav.add_stop(text("x")).await.unwrap_err()));
    assert!(unavailable(nav.remove_stops().await.unwrap_err()));
    assert!(unavailable(nav.route_options().await.unwrap_err()));
    assert!(unavailable(nav.choose_route(1).await.unwrap_err()));
    assert!(unavailable(
        nav.set_route_preferences(roads).await.unwrap_err()
    ));
    assert!(unavailable(nav.progress().await.unwrap_err()));
    assert!(b.pressed().is_empty() && b.car.state().launched.is_empty());
    let out = b.drive(NavApp::Waze, at("Park", 30.6, -97.6)).await;
    assert_eq!(out.status, NavDelivery::Started);
    assert!(b.last_fired().ends_with("&navigate=yes"));
    assert!(b.pressed().is_empty());
}

#[tokio::test(start_paused = true)]
async fn google_maps_gets_stops_and_roads_by_url() {
    let b = bench(None);
    // Its URLs need no link.
    b.car.state().linked = false;
    let avoid = |tolls| RoutePreferences {
        avoid_tolls: Some(tolls),
        ..RoutePreferences::default()
    };
    b.drive(NavApp::GoogleMaps, at("Lake", 31.0, -97.0)).await;
    let far = at("Far", 30.8, -97.0);
    let near = at("Near", 30.2, -97.0);
    b.nav.add_stop(far.clone()).await.unwrap();
    let route = |stops: &str, roads: &str| {
        format!(
            "https://www.google.com/maps/dir/?api=1&destination=31.000000%2C-97.000000\
             &waypoints={stops}&travelmode=driving{roads}&dir_action=navigate"
        )
    };
    let (f, n) = ("30.800000%2C-97.000000", "30.200000%2C-97.000000");
    assert_eq!(b.last_fired(), route(f, ""));
    b.nav.add_stop(near).await.unwrap();
    // The car's position is not known here: the new one goes last.
    assert_eq!(b.last_fired(), route(&format!("{f}%7C{n}"), ""));
    b.nav.set_route_preferences(avoid(true)).await.unwrap();
    assert_eq!(b.last_fired(), route(&format!("{f}%7C{n}"), "&avoid=tolls"));
    // A stop that was reached is not driven to again.
    b.nav
        .check_arrival(Some(GeoPoint::new(30.2001, -97.0)), Instant::now());
    b.nav.set_route_preferences(avoid(false)).await.unwrap();
    assert_eq!(b.last_fired(), route(f, ""));
    b.nav.set_route_preferences(avoid(true)).await.unwrap();
    b.nav.remove_stops().await.unwrap();
    let plain = "google.navigation:q=31.000000,-97.000000&mode=d&avoid=t";
    assert_eq!(b.last_fired(), plain);
    assert!(b.nav.remove_stops().await.is_err());
    // The roads stay for the next destination; the stops do not.
    b.nav.add_stop(far).await.unwrap();
    b.drive(NavApp::GoogleMaps, at("Lake", 31.0, -97.0)).await;
    assert_eq!(b.last_fired(), plain);
    assert!(b.nav.remove_stops().await.is_err());
    // What only Waze can do is not tried.
    for refused in [
        b.nav.report(ReportKind::Police).await.unwrap_err(),
        b.nav.route_options().await.unwrap_err(),
        b.nav.choose_route(1).await.unwrap_err(),
    ] {
        assert!(matches!(refused, ServiceError::NotSupported(_)));
    }
}

#[tokio::test(start_paused = true)]
async fn google_maps_tells_the_drive_by_notification_then_screen() {
    let b = bench(None);
    b.drive(NavApp::GoogleMaps, at("Lake", 31.0, -97.0)).await;
    b.car.state().maps = vec!["18 min", "12 mi \u{b7} 5:42 PM"];
    b.car.state().lines = vec!["0.4 mi".into(), "Turn right onto Main St".into()];
    let drive = b.nav.progress().await.unwrap();
    assert_eq!(drive.next_turn.as_deref(), Some("Turn right onto Main St"));
    assert_eq!(drive.arrival.as_deref(), Some("5:42 PM"));
    assert_eq!(drive.minutes_left, Some(18));
    b.car.state().maps.clear();
    b.car.state().lines.clear();
    assert!(matches!(
        b.nav.progress().await,
        Err(ServiceError::Unavailable(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn the_turn_that_is_read_all_the_time_goes_before_old_lines() {
    use carlink_core::nav::{Turn, TurnKind};
    let mut b = bench(None);
    let (source, turns) = watch::channel(None);
    let nav = Arc::into_inner(b.nav).unwrap();
    b.nav = Arc::new(nav.with_turns(turns));
    b.car.state().maps = vec!["18 min", "12 mi \u{b7} 5:42 PM"];
    b.car.state().lines = vec!["0.4 mi".into(), "Turn right onto Main St".into()];
    source.send_replace(Some(Guidance {
        turns: vec![Turn {
            kind: TurnKind::Left,
            road: Some("Elm Ave".into()),
            metres: None,
        }],
        metres_to_turn: Some(152),
        seconds_left: Some(1_000),
        ..Guidance::default()
    }));
    b.drive(NavApp::GoogleMaps, at("Lake", 31.0, -97.0)).await;
    let drive = b.nav.progress().await.unwrap();
    assert_eq!(drive.next_turn.as_deref(), Some("Turn left onto Elm Ave"));
    assert_eq!(drive.next_turn_distance.as_deref(), Some("500 ft"));
    assert_eq!(drive.arrival.as_deref(), Some("5:42 PM"));
    assert_eq!(drive.minutes_left, Some(18));
    // The app shows nothing now, but the turn is known.
    b.car.state().maps.clear();
    b.car.state().lines.clear();
    let drive = b.nav.progress().await.unwrap();
    assert_eq!(drive.next_turn.as_deref(), Some("Turn left onto Elm Ave"));
    assert_eq!(drive.minutes_left, Some(17));
    source.send_replace(None);
    assert!(b.nav.progress().await.is_err());
}

/// A bench with the live guidance, and what feeds it.
fn guided() -> (Bench, watch::Sender<Option<Guidance>>, watch::Sender<Signs>) {
    let mut b = bench(None);
    let (turns, turns_rx) = watch::channel(None);
    let (signs, signs_rx) = watch::channel(Signs::default());
    let nav = Arc::into_inner(b.nav).unwrap();
    b.nav = Arc::new(nav.with_turns(turns_rx).with_signs(signs_rx));
    (b, turns, signs)
}

fn sign(app: NavApp, sign: Sign) -> Signs {
    let mut signs = Signs::default();
    match app {
        NavApp::Waze => signs.waze = sign,
        NavApp::GoogleMaps => signs.maps = sign,
    }
    signs
}

fn turn_of(app: NavApp) -> Guidance {
    use carlink_core::nav::{Turn, TurnKind};
    Guidance {
        app: Some(app),
        turns: vec![Turn {
            kind: TurnKind::Left,
            road: Some("Elm Ave".into()),
            metres: None,
        }],
        metres_to_turn: Some(152),
        ..Guidance::default()
    }
}

#[tokio::test(start_paused = true)]
async fn a_route_started_by_hand_is_known_answered_and_ended() {
    let (b, turns, signs) = guided();
    let now = Instant::now();
    b.nav.follow_signs(now);
    assert!(!b.nav.is_navigating());
    // An old notification begins nothing.
    signs.send_replace(sign(NavApp::GoogleMaps, Sign::Old));
    b.nav.follow_signs(now);
    assert!(!b.nav.is_navigating());
    signs.send_replace(sign(NavApp::GoogleMaps, Sign::Fresh));
    turns.send_replace(Some(Guidance {
        metres_left: Some(3_862),
        seconds_left: Some(910),
        ..turn_of(NavApp::GoogleMaps)
    }));
    b.nav.follow_signs(now);
    let status = b.nav.status().await.unwrap();
    assert!(status.navigating && status.destination.is_none());
    assert_eq!(status.app, Some(NavApp::GoogleMaps));
    assert_eq!(b.nav.route_app()(), Some(NavApp::GoogleMaps));
    // Android does not even answer, and nothing comes to the front.
    b.car.state().linked = false;
    let drive = b.nav.progress().await.unwrap();
    assert_eq!(drive.next_turn.as_deref(), Some("Turn left onto Elm Ave"));
    assert_eq!(drive.minutes_left, Some(16));
    assert_eq!(drive.distance_left.as_deref(), Some("2.4 mi"));
    assert!(b.car.state().launched.is_empty());
    b.car.state().linked = true;
    // A change that needs the destination says why it cannot be made.
    let avoid = RoutePreferences {
        avoid_tolls: Some(true),
        ..RoutePreferences::default()
    };
    let refused = b.nav.set_route_preferences(avoid).await.unwrap_err();
    assert!(refused.message().contains("by hand"));
    // It ends like any other, and the notification that is still there does not
    // bring it back.
    b.nav.cancel().await.unwrap();
    assert_eq!(b.car.state().stopped, [NavApp::GoogleMaps.package()]);
    b.nav.follow_signs(now);
    assert!(!b.nav.is_navigating());
    signs.send_replace(Signs::default());
    b.nav.follow_signs(now);
    signs.send_replace(sign(NavApp::GoogleMaps, Sign::Fresh));
    b.nav.follow_signs(now);
    assert!(b.nav.is_navigating(), "the next one counts again");
}

#[tokio::test(start_paused = true)]
async fn a_destination_that_waited_for_the_tap_is_kept_when_its_route_starts() {
    let (b, _turns, signs) = guided();
    b.car.state().driving = false;
    let start = Instant::now();
    let after = |s: u64| start + Duration::from_secs(s);
    let known = || {
        let s = lock(&b.nav.status).clone();
        (s.app, s.navigating, s.destination.map(|d| d.label))
    };
    let waze = Some(NavApp::Waze);
    let place = || Some("66 Acacia Avenue".to_owned());
    let out = b.drive(NavApp::Waze, text("66 Acacia Avenue")).await;
    assert_eq!(out.status, NavDelivery::NeedsTap);
    b.nav.follow_signs(start);
    assert_eq!(known(), (waze, false, place()));
    signs.send_replace(sign(NavApp::Waze, Sign::Fresh));
    b.nav.follow_signs(after(5));
    assert_eq!(known(), (waze, true, place()));
    // It is ours: no sign for a while does not end it.
    signs.send_replace(Signs::default());
    b.nav.follow_signs(after(10));
    b.nav.follow_signs(after(100));
    assert_eq!(known(), (waze, true, place()));

    // The guidance of ours was not confirmed, and comes after all.
    b.drive(NavApp::Waze, at("Lake", 30.5, -97.5)).await;
    lock(&b.nav.status).navigating = false;
    signs.send_replace(sign(NavApp::Waze, Sign::Fresh));
    b.nav.follow_signs(after(110));
    assert_eq!(known(), (waze, true, Some("Lake".into())));

    // Another app, or a trip that has ended: the destination is not of this route.
    b.drive(NavApp::Waze, text("66 Acacia Avenue")).await;
    signs.send_replace(sign(NavApp::GoogleMaps, Sign::Fresh));
    b.nav.follow_signs(after(120));
    assert_eq!(known(), (Some(NavApp::GoogleMaps), true, None));
    signs.send_replace(Signs::default());
    b.drive(NavApp::Waze, at("Lake", 30.5, -97.5)).await;
    b.nav.note_app_closed(NavApp::Waze);
    signs.send_replace(sign(NavApp::Waze, Sign::Fresh));
    b.nav.follow_signs(after(130));
    assert_eq!(known(), (waze, true, None));
}

#[tokio::test(start_paused = true)]
async fn the_route_before_is_not_the_one_to_a_destination_that_waits() {
    let start = Instant::now();
    let after = |s: u64| start + Duration::from_secs(s);
    // The new route follows at once, or long after the old one ended.
    for gone in [10, 60] {
        let (b, _turns, signs) = guided();
        let known = || {
            let s = lock(&b.nav.status).clone();
            (s.navigating, s.destination.map(|d| d.label))
        };
        let place = || Some("66 Acacia Avenue".to_owned());
        signs.send_replace(sign(NavApp::Waze, Sign::Fresh));
        b.nav.follow_signs(start);
        assert_eq!(known(), (true, None));
        let out = b.drive(NavApp::Waze, text("66 Acacia Avenue")).await;
        assert_eq!(out.status, NavDelivery::NeedsTap);
        // The old guidance goes on: where to is not known.
        for now in [Sign::Fresh, Sign::Old, Sign::Fresh] {
            signs.send_replace(sign(NavApp::Waze, now));
            b.nav.follow_signs(after(100));
            assert_eq!(known(), (true, None));
        }
        signs.send_replace(Signs::default());
        b.nav.follow_signs(after(105));
        b.nav.follow_signs(after(100 + gone));
        let over = gone >= GONE_FOR.as_secs();
        assert_eq!(known(), (!over, over.then(place).flatten()));
        signs.send_replace(sign(NavApp::Waze, Sign::Fresh));
        b.nav.follow_signs(after(101 + gone));
        assert_eq!(known(), (true, place()));
    }
}

#[tokio::test(start_paused = true)]
async fn the_end_of_the_guidance_ends_a_route_started_by_hand_only() {
    let (b, _turns, signs) = guided();
    let start = Instant::now();
    let after = |s: u64| start + Duration::from_secs(s);
    signs.send_replace(sign(NavApp::GoogleMaps, Sign::Fresh));
    b.nav.follow_signs(start);
    // A long light, and a notification that is gone for a moment.
    signs.send_replace(sign(NavApp::GoogleMaps, Sign::Old));
    b.nav.follow_signs(after(300));
    signs.send_replace(Signs::default());
    b.nav.follow_signs(after(310));
    assert!(b.nav.is_navigating());
    b.nav.follow_signs(after(321));
    assert!(!b.nav.is_navigating());
    // The driver goes on in the other app: the old sign does not hold him.
    signs.send_replace(sign(NavApp::GoogleMaps, Sign::Fresh));
    b.nav.follow_signs(after(330));
    signs.send_replace(Signs {
        waze: Sign::Fresh,
        maps: Sign::Old,
    });
    b.nav.follow_signs(after(340));
    assert_eq!(b.nav.route_app()(), Some(NavApp::Waze));
    // A route from here keeps its app and its destination.
    b.drive(NavApp::Waze, at("Lake", 30.5, -97.5)).await;
    for now in [sign(NavApp::GoogleMaps, Sign::Fresh), Signs::default()] {
        signs.send_replace(now);
        b.nav.follow_signs(after(1_000));
        b.nav.follow_signs(after(2_000));
        let s = lock(&b.nav.status).clone();
        assert_eq!((s.app, s.navigating), (Some(NavApp::Waze), true));
        assert_eq!(s.destination.unwrap().label, "Lake");
    }
}

#[tokio::test(start_paused = true)]
async fn a_question_about_the_turn_leaves_waze_where_it_is() {
    let (b, turns, signs) = guided();
    b.car.state().page = Page::Away;
    signs.send_replace(sign(NavApp::Waze, Sign::Fresh));
    b.nav.follow_signs(Instant::now());
    // The panel of Waze has the turn, and nothing of the rest of the drive.
    turns.send_replace(Some(turn_of(NavApp::Waze)));
    let told = b.nav.next_turn().await.unwrap();
    assert_eq!(told.next_turn.as_deref(), Some("Turn left onto Elm Ave"));
    assert_eq!(told.next_turn_distance.as_deref(), Some("500 ft"));
    assert_eq!(b.car.state().page, Page::Away);
    // The turn of another app is no answer: then Waze is looked at.
    turns.send_replace(Some(turn_of(NavApp::GoogleMaps)));
    let told = b.nav.next_turn().await.unwrap();
    assert_ne!(told.next_turn.as_deref(), Some("Turn left onto Elm Ave"));
    assert_ne!(b.car.state().page, Page::Away);
}

#[tokio::test(start_paused = true)]
async fn the_watch_follows_the_guidance_at_once() {
    let (b, _turns, signs) = guided();
    let (_handle, stop) = carlink_core::ShutdownHandle::new();
    spawn_arrival_watch(b.nav.clone(), VehicleBus::new(5_000), stop);
    tokio::time::sleep(Duration::from_secs(1)).await;
    signs.send_replace(sign(NavApp::Waze, Sign::Fresh));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(b.nav.is_navigating());
}

#[test]
fn a_stop_goes_where_it_costs_least() {
    let car = Some(GeoPoint::new(30.0, -97.0));
    let end = Some(GeoPoint::new(31.0, -97.0));
    let stops = [at("a", 30.3, -97.0), at("b", 30.7, -97.0)];
    assert_eq!(place_in_route(car, &stops, end, &at("x", 30.1, -97.0)), 0);
    assert_eq!(place_in_route(car, &stops, end, &at("x", 30.5, -97.0)), 1);
    assert_eq!(place_in_route(car, &stops, end, &at("x", 30.9, -97.0)), 2);
    assert_eq!(place_in_route(car, &stops, end, &text("somewhere")), 2);
}

#[tokio::test(start_paused = true)]
async fn the_last_route_is_sent_only_when_waze_does_not_go_on_with_it() {
    for (goes_on, links) in [(true, 0), (false, 1)] {
        let b = bench(None);
        {
            let mut s = b.car.state();
            (s.page, s.driving) = (Page::Away, false);
            // A cold start: far longer than one look.
            s.opens = Duration::from_secs(40);
            s.wakes = Some((Duration::from_secs(6), goes_on));
        }
        let nav = b.nav.clone();
        let going = tokio::spawn(async move {
            let camp = at("Camp", 30.5, -97.5);
            nav.go_on(camp, NavApp::Waze).await
        });
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(b.nav.is_under_way() && !going.is_finished());
        let out = going.await.unwrap().unwrap();
        assert_eq!(out.status, NavDelivery::Started);
        assert_eq!(b.car.state().fired.len(), links);
        assert!(b.nav.is_navigating() && !b.nav.is_under_way());
        let status = b.nav.status().await.unwrap();
        assert_eq!(status.destination.unwrap().label, "Camp");
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_destination_wins_over_the_last_route() {
    let b = bench(None);
    {
        let mut s = b.car.state();
        (s.page, s.driving) = (Page::Away, false);
        s.opens = Duration::from_secs(40);
    }
    let nav = b.nav.clone();
    let camp = at("Camp", 30.5, -97.5);
    let going = tokio::spawn(async move { nav.go_on(camp, NavApp::Waze).await });
    tokio::time::sleep(Duration::from_secs(10)).await;
    b.drive(NavApp::Waze, at("Lake", 30.6, -97.6)).await;
    let out = going.await.unwrap().unwrap();
    assert_eq!(out.status, NavDelivery::Saved);
    assert_eq!(b.car.state().fired.len(), 1);
    let status = b.nav.status().await.unwrap();
    assert_eq!(status.destination.unwrap().label, "Lake");
}

#[tokio::test(start_paused = true)]
async fn a_link_that_a_starting_waze_forgot_is_sent_once_more() {
    let minutes = Duration::from_secs(300);
    let b = bench(None);
    b.car.state().driving = false;
    b.car.state().loses = 1;
    b.drive(NavApp::Waze, at("Lake", 30.5, -97.5)).await;
    // Waze loads for a while first.
    b.car.state().page = Page::Search;
    let loaded = tokio::time::Instant::now() + Duration::from_secs(20);
    b.car.state().comes = Some((loaded, Page::Map));
    tokio::time::sleep(Duration::from_secs(25)).await;
    assert_eq!(b.car.state().fired.len(), 1);
    tokio::time::sleep(minutes).await;
    let fired = b.car.state().fired.clone();
    assert_eq!(fired.len(), 2);
    assert!(fired[1].starts_with("waze://?"));
    let query = |uri: &str| uri.split_once('?').unwrap().1.to_owned();
    assert_eq!(query(&fired[0]), query(&fired[1]));
    assert!(b.nav.is_navigating());

    // One that began is left alone, also when it is over soon.
    b.car.state().driving = false;
    tokio::time::sleep(minutes).await;
    assert_eq!(b.car.state().fired.len(), 2);

    // It is never sent a third time, and then nothing says that a route runs.
    b.car.state().loses = 5;
    b.drive(NavApp::Waze, at("Park", 30.6, -97.6)).await;
    tokio::time::sleep(minutes).await;
    assert_eq!(b.car.state().fired.len(), 4);
    assert!(!b.nav.is_navigating());
}

#[tokio::test(start_paused = true)]
async fn a_link_is_not_sent_again_after_a_cancel_or_when_nobody_can_look() {
    for linked in [true, false] {
        let b = bench(None);
        b.car.state().driving = false;
        b.car.state().loses = 1;
        b.car.state().linked = linked;
        b.drive(NavApp::Waze, at("Lake", 30.5, -97.5)).await;
        if linked {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let _ = b.nav.cancel().await;
        }
        tokio::time::sleep(Duration::from_secs(300)).await;
        assert_eq!(b.car.state().fired.len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_route_of_google_maps_is_confirmed_too() {
    let b = bench(None);
    b.car.state().maps = vec!["Search here"];
    b.drive(NavApp::GoogleMaps, at("Lake", 30.5, -97.5)).await;
    tokio::time::sleep(Duration::from_secs(15)).await;
    assert_eq!(b.car.state().fired.len(), 2);
    b.car.state().lines = vec!["0.5 mi".into(), "15 min \u{b7} 2.4 mi".into()];
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert_eq!(b.car.state().fired.len(), 2);
    assert!(b.nav.is_navigating());
}

#[tokio::test(start_paused = true)]
async fn a_route_that_android_lost_is_offered_unless_there_is_a_newer_one() {
    let b = bench(None);
    b.car.state().driving = false;
    b.car.state().loses = 5;
    b.drive(NavApp::Waze, at("Lake", 30.5, -97.5)).await;
    let lost = b.nav.note_android_lost().unwrap();
    assert!(!b.nav.is_navigating() && b.nav.note_android_lost().is_none());
    // The old link is not sent again into the new Android.
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert_eq!(b.car.state().fired.len(), 1);
    b.nav.offer_lost(lost).await;
    assert_eq!(b.nav.pending_count(), 1);

    b.drive(NavApp::Waze, at("Park", 30.6, -97.6)).await;
    let lost = b.nav.note_android_lost().unwrap();
    b.drive(NavApp::Waze, at("Camp", 30.7, -97.7)).await;
    b.nav.offer_lost(lost).await;
    assert_eq!(b.nav.pending_count(), 1, "only the one from before");
}

#[tokio::test(start_paused = true)]
async fn whether_a_route_runs_is_seen_in_the_app_and_not_guessed() {
    let b = bench(None);
    b.car.state().driving = false;
    assert_eq!(b.nav.has_route(NavApp::Waze).await, Some(false));
    // Started by hand: the daemon does not know it.
    b.car.state().driving = true;
    assert_eq!(b.nav.has_route(NavApp::Waze).await, Some(true));
    b.car.state().page = Page::Away;
    assert_eq!(b.nav.has_route(NavApp::Waze).await, None);
    b.car.state().linked = false;
    assert_eq!(b.nav.has_route(NavApp::Waze).await, None);
}

#[tokio::test(start_paused = true)]
async fn only_a_plain_map_in_front_says_that_no_route_runs() {
    // Nothing has begun here: whatever Waze has, the driver started by hand.
    let b = bench(None);
    assert!(b.nav.may_have_route().await, "it is driven");
    b.car.state().driving = false;
    assert!(!b.nav.may_have_route().await);
    // Behind another app, and silent.
    b.car.state().page = Page::Away;
    assert!(b.nav.may_have_route().await);
    // In front, with something open over the map and no arrival time.
    for page in [Page::ReportMenu, Page::Search, Page::Place] {
        b.car.state().page = page;
        assert!(b.nav.may_have_route().await, "{page:?}");
    }
    // The map comes back with its trip bar a moment later.
    b.car.state().page = Page::Map;
    let (nav, car) = (b.nav.clone(), b.car.clone());
    let asked = tokio::spawn(async move { nav.may_have_route().await });
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    car.state().driving = true;
    assert!(asked.await.unwrap());
    // A notification says it too.
    b.car.state().driving = false;
    b.car.state().lines = vec!["0.4 mi".into(), "Turn right".into()];
    assert!(b.nav.may_have_route().await);
    assert!(b.pressed().is_empty(), "a look presses nothing");
}

#[tokio::test(start_paused = true)]
async fn over_the_map_in_front_the_other_app_counts_only_with_a_sign() {
    let b = bench(None);
    b.car.state().ran = [true, true];
    b.car.state().driving = false;
    b.car.state().maps = vec!["Search here"];
    for front in [NavApp::Waze, NavApp::GoogleMaps] {
        assert!(!b.nav.may_have_route_in(front).await, "{front:?}");
    }
    // Waze behind Google Maps shows nothing, and that is no route.
    b.car.state().page = Page::Away;
    assert!(!b.nav.may_have_route_in(NavApp::GoogleMaps).await);
    assert!(b.nav.may_have_route_in(NavApp::Waze).await);
    b.car.state().maps = vec!["Search here", "5:42 PM", "18 min"];
    assert!(b.nav.may_have_route_in(NavApp::GoogleMaps).await);
    // Its notification tells of one.
    b.car.state().maps = vec!["Search here"];
    b.car.state().lines = vec!["0.4 mi".into(), "Turn right".into()];
    assert!(b.nav.may_have_route_in(NavApp::GoogleMaps).await);
}

#[tokio::test(start_paused = true)]
async fn a_look_waits_for_another_one_but_not_for_an_app_that_is_operated() {
    let b = bench(None);
    b.car.state().driving = false;
    let turn = b.nav.turn.clone().lock_owned().await;
    let nav = b.nav.clone();
    let asked = tokio::spawn(async move { nav.may_have_route_in(NavApp::Waze).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(turn);
    assert!(!asked.await.unwrap());
    let _turn = b.nav.turn.lock().await;
    assert!(b.nav.may_have_route_in(NavApp::Waze).await);
}

#[tokio::test(start_paused = true)]
async fn a_route_in_google_maps_counts_until_its_search_box_is_seen() {
    let b = bench(None);
    b.car.state().driving = false;
    b.car.state().ran = [true, true];
    b.car.state().maps = vec!["Directions"];
    assert!(b.nav.may_have_route().await, "not known");
    b.car.state().maps = vec!["Search here", "5:42 PM", "18 min"];
    assert!(b.nav.may_have_route().await);
    b.car.state().maps = vec!["Search here"];
    assert!(!b.nav.may_have_route().await);
}

#[tokio::test(start_paused = true)]
async fn without_an_answer_of_android_an_app_that_ran_may_have_a_route() {
    let b = bench(None);
    b.car.state().driving = false;
    b.car.state().linked = false;
    b.car.state().hangs = true;
    assert!(b.nav.may_have_route().await);
    // In a new Android no app has one.
    b.car.state().ran = [false, false];
    assert!(!b.nav.may_have_route().await);
}

#[tokio::test(start_paused = true)]
async fn a_route_that_the_driver_ended_in_waze_is_over_for_the_colours_only() {
    let b = Bench::in_waze(None).await;
    assert!(b.nav.is_navigating());
    assert!(b.nav.may_have_route().await);
    b.car.state().driving = false;
    assert!(!b.nav.may_have_route().await);
    assert!(b.nav.is_navigating(), "the status stays");
    // It is not known behind another app.
    b.car.state().page = Page::Away;
    assert!(b.nav.may_have_route().await);
}

#[tokio::test(start_paused = true)]
async fn the_map_is_turned_whether_the_car_moves_or_not() {
    use carlink_core::vehicle::{DataSource, VehicleReading, VehicleSample};
    let bench = Bench::in_waze(None).await;
    let mut seen = bench.nav.events.subscribe();
    let speed = |mps| {
        let sample = VehicleSample::SpeedMps(mps);
        let reading = VehicleReading::now(DataSource::Iap2Location, sample);
        bench.nav.vehicle.apply(&reading);
    };
    for mps in [15.0, 0.0] {
        speed(mps);
        // This Waze has no such setting, so the driver hears how to do it.
        let e = bench.nav.turn_map_with_car().await.unwrap_err();
        assert!(e.message().contains("Keep map north up"), "{mps}: {e}");
        let mut told = std::iter::from_fn(|| seen.try_recv().ok());
        assert!(told.any(|event| matches!(
            event,
            CoreEvent::Toast { text, .. } if text.contains("opens its settings")
        )));
    }
}
