//! The driver against a scripted Waze: landscape screens put together from the
//! help pages and other projects, not from the real app.

use std::collections::{HashMap, VecDeque};
use std::sync::MutexGuard;

use async_trait::async_trait;
use carlink_core::nav::NavApp;

use super::*;
use crate::app_screen::{Action, Node, Screen};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Map,
    ReportMenu,
    /// The second report screen.
    Sheet,
    Thanks,
    Trip,
    StopRow,
    Search,
    Destination,
    DriveOrStop,
    GoNow,
    Routes,
    RouteChosen,
    MainMenu,
    Settings,
    Navigation,
    MapDisplay,
    /// Something the driver does not know.
    Strange,
    /// Another app is in front.
    Away,
}

/// What goes wrong with a press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// Refused as stale; nothing is pressed.
    Stale,
    /// Pressed, but no answer comes.
    Lost,
    /// Not pressed, and no answer ever comes.
    Hangs,
    /// Pressed, and Waze is changing windows when it is read again.
    Between,
}

struct State {
    page: Page,
    /// Where Back leads.
    behind: Vec<Page>,
    look: u64,
    /// The keys of the elements of the last look.
    keys: HashMap<u32, String>,
    log: Vec<String>,
    sent: Vec<String>,
    kind: String,
    sheet_since: Option<Instant>,
    faults: VecDeque<(String, Fault)>,
    // How this Waze is made.
    driving: bool,
    stop: bool,
    countdown: Option<Duration>,
    /// The sheet shows this kind, whatever was pressed.
    sheet_shows: Option<String>,
    /// "Report" does nothing.
    dead_report: bool,
    /// Cancel comes too late.
    dead_cancel: bool,
    thanks: bool,
    tip: Option<&'static str>,
    extra_text: Option<&'static str>,
    two_police: bool,
    no_police: bool,
    map_report: &'static str,
    go_now: &'static str,
    more_tiles: bool,
    scrolled: bool,
    typed: String,
    results: Vec<Vec<&'static str>>,
    place_asks: bool,
    routes: Vec<(&'static str, &'static str)>,
    switches: [bool; 3],
    north_up: bool,
    /// The map was moved away from the car.
    moved: bool,
    /// The switches do not say their state.
    blind_switches: bool,
    frozen: bool,
    /// Every look and every act takes this much longer.
    slow: Duration,
    /// The list of results does not scroll and has this class.
    short_list: Option<&'static str>,
    /// The map is shown for this long before the second report screen.
    sheet_after: Duration,
    /// The map stays in the tree behind that screen, and Cancel has another name.
    sheet_over_map: bool,
    /// Waze asks about the new drive from then on.
    asks_at: Option<Instant>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            page: Page::Map,
            behind: Vec::new(),
            look: 0,
            keys: HashMap::new(),
            log: Vec::new(),
            sent: Vec::new(),
            kind: String::new(),
            sheet_since: None,
            faults: VecDeque::new(),
            driving: true,
            stop: false,
            countdown: Some(Duration::from_secs(5)),
            sheet_shows: None,
            dead_report: false,
            dead_cancel: false,
            thanks: true,
            tip: None,
            extra_text: None,
            two_police: false,
            no_police: false,
            map_report: "Report",
            go_now: "Go now",
            more_tiles: false,
            scrolled: false,
            typed: String::new(),
            results: vec![
                vec!["Lake Park", "1 Lake Rd", "2.3 mi"],
                vec!["Joe's Diner", "12 Oak St", "4 mi"],
                vec!["Joe's Diner", "400 Elm Ave", "9 mi"],
                vec!["Ad", "River Mall", "1 mi"],
            ],
            place_asks: true,
            routes: vec![("via I-35 N", "18 min"), ("via Oak St", "25 min")],
            switches: [false, true, false],
            north_up: false,
            moved: false,
            blind_switches: false,
            frozen: false,
            slow: Duration::ZERO,
            short_list: None,
            sheet_after: Duration::ZERO,
            sheet_over_map: false,
            asks_at: None,
        }
    }
}

/// Puts a screen together.
#[derive(Default)]
struct Draw {
    nodes: Vec<Node>,
    keys: HashMap<u32, String>,
}

impl Draw {
    fn add(&mut self, parent: Option<u32>, node: Node, key: &str) -> u32 {
        let id = self.nodes.len() as u32;
        if !key.is_empty() {
            self.keys.insert(id, key.to_owned());
        }
        self.nodes.push(Node {
            id,
            parent,
            enabled: true,
            clickable: !key.is_empty(),
            bounds: [0, 0, 100, 50],
            class: if node.class.is_empty() {
                "View".into()
            } else {
                node.class.clone()
            },
            ..node
        });
        id
    }

    fn text(&mut self, parent: u32, text: &str) -> u32 {
        self.named(parent, "", text)
    }

    fn named(&mut self, parent: u32, res: &str, text: &str) -> u32 {
        let (text, res) = (text.to_owned(), res.to_owned());
        self.add(
            Some(parent),
            Node {
                text,
                res,
                ..Node::default()
            },
            "",
        )
    }

    /// A Compose button: it takes the press, a child has the text.
    fn button(&mut self, parent: u32, text: &str, key: &str) -> u32 {
        let button = self.add(Some(parent), Node::default(), key);
        self.text(button, text);
        button
    }
}

const TILES: [&str; 7] = [
    "Traffic",
    "Police",
    "Crash",
    "Hazard",
    "Bad weather",
    "Blocked lane",
    "Closure",
];

impl State {
    fn go(&mut self, page: Page) {
        self.behind.push(self.page);
        self.page = page;
    }

    fn home(&mut self) {
        self.behind.clear();
        self.page = Page::Map;
    }

    fn send(&mut self) {
        self.sent.push(self.kind.clone());
        self.home();
        if self.thanks {
            self.page = Page::Thanks;
        }
    }

    /// What Waze does by itself.
    fn tick(&mut self) {
        if self.page == Page::Sheet
            && let (Some(since), Some(countdown)) = (self.sheet_since, self.countdown)
            && since.elapsed() >= countdown
        {
            self.send();
        }
        if self.asks_at.is_some_and(|at| at <= Instant::now()) {
            self.asks_at = None;
            self.page = Page::DriveOrStop;
        }
    }

    fn sheet_is_late(&self) -> bool {
        let shown = self.sheet_since.map_or(Duration::ZERO, |s| s.elapsed());
        self.page == Page::Sheet && shown < self.sheet_after
    }

    fn map(&self, d: &mut Draw, root: u32) {
        let node = |res: &str, desc: &str| Node {
            res: res.into(),
            desc: desc.into(),
            ..Node::default()
        };
        d.add(
            Some(root),
            node("mapReportButtonView", self.map_report),
            "map_report",
        );
        d.add(Some(root), node("", "Talk to report"), "microphone");
        d.add(Some(root), node("", "Menu"), "main_menu");
        d.add(Some(root), node("", "Compass"), "compass");
        if self.moved {
            d.button(root, "Re-center", "recenter");
        }
        // An alert of another driver, with public votes.
        let alert = d.add(Some(root), node("genTakeOverPanel", ""), "alert");
        d.named(alert, "genTakeOverLine1", "Police");
        d.button(alert, "Not there", "vote");
        if self.driving {
            d.named(root, "navBarDistance", "0.4 mi");
            d.named(root, "navBarStreetLine", "Main St");
            d.named(root, "navBarTowardStreetLine", "(Springfield)");
            let bar = d.add(Some(root), Node::default(), "trip");
            d.named(bar, "lblArrivalTime", "9:02 PM");
            d.named(bar, "lblTimeToDestination", "18 min");
            d.named(bar, "lblDistanceToDestination", "12 mi");
            d.add(Some(bar), node("", "Alternate routes"), "alternate_routes");
        }
    }

    fn draw(&self) -> Draw {
        let mut d = Draw::default();
        let root = d.add(None, Node::default(), "");
        let list = |d: &mut Draw| {
            let node = Node {
                scrollable: true,
                ..Node::default()
            };
            d.add(Some(root), node, "")
        };
        if self.page == Page::Sheet && self.sheet_over_map {
            self.map(&mut d, root);
        }
        match self.page {
            Page::Map => self.map(&mut d, root),
            Page::Sheet if self.sheet_is_late() => self.map(&mut d, root),
            Page::Thanks => {
                self.map(&mut d, root);
                d.named(root, "alerterTitle", "Thanks!");
            }
            Page::ReportMenu => {
                d.text(root, "What do you see?");
                let list = list(&mut d);
                for tile in TILES {
                    let below = self.more_tiles && tile == "Closure" && !self.scrolled;
                    if below || (self.no_police && tile == "Police") {
                        continue;
                    }
                    d.button(list, tile, &format!("tile:{tile}"));
                }
                d.button(list, "Gas prices", "gas");
                if self.two_police {
                    d.button(list, "Police", "tile:Police");
                }
            }
            Page::Sheet => {
                let kind = self.sheet_shows.as_ref().unwrap_or(&self.kind);
                d.text(root, kind);
                d.button(root, kind, "choice");
                let choices: &[&str] = match kind.as_str() {
                    "Police" => &["Mobile camera", "Hidden", "Other side"],
                    "Crash" => &["Pile-up", "Other side"],
                    "Traffic" => &["Heavy", "Standstill"],
                    _ => &[],
                };
                for choice in choices {
                    d.button(root, choice, "choice");
                }
                let cancel = if self.sheet_over_map {
                    "Close"
                } else {
                    "Cancel"
                };
                d.button(root, cancel, "cancel");
                let left = self
                    .sheet_since
                    .map_or(0, |s| 5 - s.elapsed().as_secs().min(5));
                d.button(root, &format!("Report ({left})"), "report");
            }
            Page::Trip => {
                self.map(&mut d, root);
                let panel = d.add(Some(root), Node::default(), "");
                if self.stop {
                    let row = Node {
                        res: "andThenContainer".into(),
                        ..Node::default()
                    };
                    let row = d.add(Some(panel), row, "stop_row");
                    d.text(row, "Some Place");
                } else {
                    d.button(panel, "Add a stop", "add_stop");
                }
                d.button(panel, "Share drive", "share");
                d.button(panel, "Stop", "stop");
            }
            Page::StopRow => {
                d.text(root, "Some Place");
                d.button(root, "Remove", "remove");
                d.button(root, "Call", "call");
            }
            Page::Search => {
                let field = Node {
                    editable: true,
                    text: self.typed.clone(),
                    class: "EditText".into(),
                    ..Node::default()
                };
                d.add(Some(root), field, "field");
                let list = match self.short_list {
                    None => list(&mut d),
                    Some(class) => {
                        let class = class.to_owned();
                        let node = Node {
                            class,
                            ..Node::default()
                        };
                        d.button(root, "Categories", "categories");
                        d.add(Some(root), node, "")
                    }
                };
                if !self.typed.is_empty() {
                    for (i, texts) in self.results.iter().enumerate() {
                        let row = d.add(Some(list), Node::default(), &format!("result:{i}"));
                        for text in texts {
                            d.text(row, text);
                        }
                    }
                }
            }
            Page::Destination => {
                d.text(root, "Lake Park");
                d.button(root, "Go", "go");
                d.button(root, "Call", "call");
            }
            Page::DriveOrStop => {
                d.button(root, "New drive", "new_drive");
                if !self.stop {
                    d.button(root, "Add a stop", "add_stop_here");
                }
            }
            Page::GoNow => {
                d.button(root, self.go_now, "go_now");
                d.button(root, "Leave later", "later");
            }
            Page::Routes | Page::RouteChosen => {
                let list = list(&mut d);
                for (i, (via, time)) in self.routes.iter().enumerate() {
                    let row = d.add(Some(list), Node::default(), &format!("route:{i}"));
                    d.text(row, if i == 0 { "Best" } else { "Has tolls" });
                    d.text(row, time);
                    d.text(row, "12 mi");
                    d.text(row, via);
                }
                if self.page == Page::RouteChosen {
                    d.button(root, self.go_now, "go_now");
                }
            }
            Page::MainMenu => {
                d.button(root, "Sign in", "sign_in");
                d.button(root, "Settings", "settings");
            }
            Page::Settings => {
                let list = list(&mut d);
                d.button(list, "Privacy", "privacy");
                d.button(list, "Navigation", "navigation");
                d.button(list, "Map display", "map_display");
            }
            Page::MapDisplay => {
                let list = list(&mut d);
                let rows = [("Auto zoom", true), ("Keep map north up", self.north_up)];
                for (label, on) in rows {
                    let row = d.add(Some(list), Node::default(), label);
                    d.text(row, label);
                    let class = if self.blind_switches {
                        "View"
                    } else {
                        "SwitchCompat"
                    };
                    let switch = Node {
                        class: class.into(),
                        checked: on && !self.blind_switches,
                        ..Node::default()
                    };
                    d.add(Some(row), switch, "");
                }
            }
            Page::Navigation => {
                let list = list(&mut d);
                let rows = ["Avoid toll roads", "Avoid freeways", "Avoid ferries"];
                for (i, label) in rows.into_iter().enumerate() {
                    if i == 2 && !self.scrolled {
                        continue;
                    }
                    let row = d.add(Some(list), Node::default(), &format!("switch:{i}"));
                    d.named(row, "settingsViewKey", label);
                    let switch = Node {
                        res: "settingsViewRightDecor".into(),
                        class: if self.blind_switches {
                            "View"
                        } else {
                            "SwitchCompat"
                        }
                        .into(),
                        checked: self.switches[i] && !self.blind_switches,
                        ..Node::default()
                    };
                    d.add(Some(row), switch, "");
                }
            }
            Page::Strange => {
                d.named(root, "bigOffer", "Secret Street 5");
                d.button(root, "Buy", "buy");
            }
            Page::Away => {}
        }
        if let Some(tip) = self.tip {
            let card = d.add(Some(root), Node::default(), "");
            d.text(card, "Did you know?");
            d.button(card, tip, "tip");
        }
        if let Some(text) = self.extra_text {
            d.text(root, text);
        }
        d
    }

    fn press(&mut self, key: &str) {
        self.log.push(key.to_owned());
        if self.frozen {
            return;
        }
        let page = match key {
            "map_report" => Page::ReportMenu,
            "main_menu" => Page::MainMenu,
            "settings" => Page::Settings,
            "navigation" => Page::Navigation,
            "map_display" => Page::MapDisplay,
            "trip" => Page::Trip,
            "alternate_routes" => Page::Routes,
            "stop_row" => Page::StopRow,
            "add_stop" => Page::Search,
            "result:0" | "result:1" | "result:2" => Page::Destination,
            "go" if self.place_asks => Page::DriveOrStop,
            "go" | "add_stop_here" | "new_drive" => Page::GoNow,
            "route:0" | "route:1" => Page::RouteChosen,
            _ => {
                match key {
                    "report" if !self.dead_report => self.send(),
                    "cancel" if !self.dead_cancel => self.home(),
                    "cancel" => self.send(),
                    "go_now" => {
                        self.driving = true;
                        self.home();
                    }
                    "remove" => {
                        self.stop = false;
                        self.page = Page::Trip;
                    }
                    "stop" => {
                        self.driving = false;
                        self.home();
                    }
                    "tip" => self.tip = None,
                    "recenter" => self.moved = false,
                    "compass" | "Keep map north up" => self.north_up = !self.north_up,
                    _ => {
                        if let Some(tile) = key.strip_prefix("tile:") {
                            self.kind = tile.to_owned();
                            self.sheet_since = Some(Instant::now());
                            self.go(Page::Sheet);
                        } else if let Some(i) = key.strip_prefix("switch:") {
                            let i: usize = i.parse().unwrap();
                            self.switches[i] = !self.switches[i];
                        }
                    }
                }
                return;
            }
        };
        self.go(page);
    }
}

#[derive(Default)]
struct FakeWaze(Mutex<State>);

impl fmt::Debug for FakeWaze {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FakeWaze")
    }
}

impl FakeWaze {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    fn screen(state: &mut State) -> Result<Screen, ServiceError> {
        state.tick();
        if state.page == Page::Away {
            return Err(ServiceError::NotFound("the app is not in front".into()));
        }
        state.look += 1;
        let drawn = state.draw();
        state.keys = drawn.keys;
        Ok(Screen {
            look: state.look,
            nodes: drawn.nodes,
        })
    }
}

#[async_trait]
impl AppScreen for FakeWaze {
    fn is_ready(&self) -> bool {
        true
    }

    async fn look(&self, app: NavApp) -> Result<Screen, ServiceError> {
        assert_eq!(app, NavApp::Waze);
        let slow = self.state().slow;
        tokio::time::sleep(Duration::from_millis(40) + slow / 4).await;
        Self::screen(&mut self.state())
    }

    async fn act(&self, _: NavApp, look: u64, action: Action) -> Result<Screen, ServiceError> {
        let stale = || ServiceError::NotFound("the screen has changed".into());
        let mut lost = false;
        let mut hangs = false;
        {
            let mut state = self.state();
            state.tick();
            if look != state.look || state.page == Page::Away {
                return Err(stale());
            }
            match action {
                Action::Press { node } => {
                    let drawn = state.draw();
                    let mut at = Some(node);
                    let key = loop {
                        let Some(id) = at else {
                            return Err(ServiceError::invalid("the element takes no press"));
                        };
                        if let Some(key) = drawn.keys.get(&id) {
                            break key.clone();
                        }
                        at = drawn.nodes[id as usize].parent;
                    };
                    let fault = state.faults.front().filter(|f| f.0 == key).map(|f| f.1);
                    if fault.is_some() {
                        state.faults.pop_front();
                    }
                    if fault == Some(Fault::Stale) {
                        state.log.push(format!("stale {key}"));
                        return Err(stale());
                    }
                    hangs = fault == Some(Fault::Hangs);
                    if !hangs {
                        state.press(&key);
                    }
                    lost = fault == Some(Fault::Lost);
                    if fault == Some(Fault::Between) {
                        return Err(ServiceError::NotFound("the app is not in front".into()));
                    }
                }
                Action::SetText { text, .. } => state.typed = text,
                Action::Scroll { .. } => {
                    state.log.push("scroll".into());
                    state.scrolled = true;
                }
                Action::Back => {
                    state.log.push("back".into());
                    state.page = state.behind.pop().unwrap_or(Page::Away);
                }
            }
        }
        if hangs {
            std::future::pending::<()>().await;
        }
        let slow = self.state().slow;
        tokio::time::sleep(Duration::from_millis(150) + slow).await;
        if lost {
            return Err(ServiceError::Timeout("no answer".into()));
        }
        Self::screen(&mut self.state())
    }

    async fn guidance(&self, _: NavApp) -> Result<Vec<String>, ServiceError> {
        Ok(vec!["Waze".into(), "Running. Tap to open.".into()])
    }
}

/// No task may take longer, closing included.
const LONGEST: Duration = Duration::from_secs(16 + 15);

fn waze(change: impl FnOnce(&mut State)) -> (Waze, Arc<FakeWaze>) {
    waze_with(WazeOptions::default(), change)
}

fn waze_with(options: WazeOptions, change: impl FnOnce(&mut State)) -> (Waze, Arc<FakeWaze>) {
    let fake = Arc::new(FakeWaze::default());
    change(&mut fake.state());
    (Waze::new(fake.clone(), options), fake)
}

impl FakeWaze {
    fn log(&self) -> Vec<String> {
        self.state().log.clone()
    }

    fn sent(&self) -> Vec<String> {
        self.state().sent.clone()
    }

    fn page(&self) -> Page {
        self.state().page
    }

    fn pressed(&self, key: &str) -> usize {
        self.log().iter().filter(|k| *k == key).count()
    }
}

fn is_unsure(error: &ServiceError) -> bool {
    error.to_string().contains("not known whether")
}

// ---- reports ----

#[tokio::test(start_paused = true)]
async fn a_report_goes_out_once() {
    for (kind, name) in [
        (ReportKind::Police, "Police"),
        (ReportKind::Traffic, "Traffic"),
        (ReportKind::Crash, "Crash"),
        (ReportKind::BadWeather, "Bad weather"),
        (ReportKind::Closure, "Closure"),
    ] {
        let (waze, fake) = waze(|_| {});
        waze.report(kind).await.unwrap();
        assert_eq!(fake.sent(), [name]);
        let tile = format!("tile:{name}");
        assert_eq!(fake.log(), ["map_report", &tile, "report"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_tile_below_the_edge_is_scrolled_to() {
    let (waze, fake) = waze(|s| s.more_tiles = true);
    waze.report(ReportKind::Closure).await.unwrap();
    assert_eq!(
        fake.log(),
        ["map_report", "scroll", "tile:Closure", "report"]
    );
}

#[tokio::test(start_paused = true)]
async fn one_report_a_minute() {
    let (waze, fake) = waze(|_| {});
    waze.report(ReportKind::Police).await.unwrap();
    fake.state().page = Page::Map;
    let error = waze.report(ReportKind::Police).await.unwrap_err();
    assert_eq!(error.kind(), "denied");
    assert_eq!(fake.sent().len(), 1);
    tokio::time::sleep(REPORT_PAUSE).await;
    waze.report(ReportKind::Police).await.unwrap();
    assert_eq!(fake.sent().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_missing_kind_is_not_found_and_the_menu_is_closed() {
    let (waze, fake) = waze(|s| s.no_police = true);
    let error = waze.report(ReportKind::Police).await.unwrap_err();
    assert_eq!(error.kind(), "not_found");
    assert_eq!(fake.page(), Page::Map);
    assert_eq!(fake.log(), ["map_report", "scroll", "back"]);
    // Nothing went out, so the next one need not wait.
    waze.report(ReportKind::Crash).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn two_equal_tiles_are_not_pressed() {
    let (waze, fake) = waze(|s| s.two_police = true);
    let error = waze.report(ReportKind::Police).await.unwrap_err();
    assert!(error.to_string().contains("more than one"), "{error}");
    assert_eq!(fake.pressed("tile:Police"), 0);
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn the_sheet_of_another_kind_is_cancelled() {
    let (waze, fake) = waze(|s| s.sheet_shows = Some("Crash".into()));
    let error = waze.report(ReportKind::Police).await.unwrap_err();
    assert!(
        error.to_string().contains("nothing was reported"),
        "{error}"
    );
    assert_eq!(fake.log(), ["map_report", "tile:Police", "cancel"]);
    assert!(fake.sent().is_empty());
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn a_cancel_that_comes_too_late_is_not_called_a_cancel() {
    let (waze, fake) = waze(|s| {
        s.sheet_shows = Some("Crash".into());
        s.dead_cancel = true;
    });
    let error = waze.report(ReportKind::Police).await.unwrap_err();
    assert!(is_unsure(&error), "{error}");
    assert_eq!(fake.sent().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_sheet_that_sends_itself_counts_as_sent() {
    // It is gone before "Report" can be pressed.
    let (waze, fake) = waze(|s| s.countdown = Some(Duration::from_millis(100)));
    waze.report(ReportKind::Police).await.unwrap();
    assert_eq!(fake.sent().len(), 1);
    assert_eq!(fake.pressed("report"), 0);
}

#[tokio::test(start_paused = true)]
async fn a_sheet_that_goes_without_a_word_is_unsure() {
    let (waze, fake) = waze(|s| {
        s.countdown = Some(Duration::from_millis(100));
        s.thanks = false;
    });
    let error = waze.report(ReportKind::Police).await.unwrap_err();
    assert!(is_unsure(&error), "{error}");
    assert_eq!(fake.pressed("report"), 0);
    // It may have gone out, so the minute counts.
    let error = waze.report(ReportKind::Police).await.unwrap_err();
    assert_eq!(error.kind(), "denied");
}

#[tokio::test(start_paused = true)]
async fn a_lost_answer_never_leads_to_a_second_press() {
    for fault in [Fault::Lost, Fault::Between] {
        let (waze, fake) = waze(|s| s.faults.push_back(("report".into(), fault)));
        waze.report(ReportKind::Police).await.unwrap();
        assert_eq!((fake.sent().len(), fake.pressed("report")), (1, 1));

        let (waze, fake) = self::waze(|s| {
            s.faults.push_back(("report".into(), fault));
            s.thanks = false;
        });
        let error = waze.report(ReportKind::Police).await.unwrap_err();
        assert!(is_unsure(&error), "{error}");
        assert_eq!((fake.sent().len(), fake.pressed("report")), (1, 1));
    }
}

#[tokio::test(start_paused = true)]
async fn a_stale_look_is_repeated() {
    let (waze, fake) = waze(|s| {
        for key in ["map_report", "tile:Police", "report"] {
            s.faults.push_back((key.into(), Fault::Stale));
        }
    });
    waze.report(ReportKind::Police).await.unwrap();
    assert_eq!((fake.sent().len(), fake.pressed("report")), (1, 1));
    assert_eq!(fake.pressed("tile:Police"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_report_button_that_does_nothing_ends_cancelled_and_unsure() {
    let (waze, fake) = waze(|s| {
        s.dead_report = true;
        s.countdown = None;
    });
    let error = waze.report(ReportKind::Closure).await.unwrap_err();
    assert!(is_unsure(&error), "{error}");
    assert_eq!((fake.pressed("report"), fake.pressed("cancel")), (1, 1));
    assert!(fake.sent().is_empty());
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn a_report_goes_on_when_the_caller_gives_up() {
    let (waze, fake) = waze(|s| s.sheet_shows = Some("Crash".into()));
    let gave_up = timeout(Duration::from_millis(900), waze.report(ReportKind::Police)).await;
    assert!(gave_up.is_err());
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert!(fake.sent().is_empty());
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn an_open_report_of_the_driver_is_left_alone() {
    let (waze, fake) = waze(|s| {
        s.kind = "Crash".into();
        s.countdown = None;
        s.page = Page::Sheet;
    });
    let error = waze.report(ReportKind::Crash).await.unwrap_err();
    assert_eq!(error.kind(), "unavailable");
    assert!(fake.log().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_card_beside_an_open_sheet_proves_nothing() {
    // The dead sheet stays open while a card with that name is shown.
    let (waze, fake) = waze(|s| {
        s.dead_report = true;
        s.countdown = None;
        s.extra_text = Some("Report sent");
    });
    let error = waze.report(ReportKind::Police).await.unwrap_err();
    assert!(is_unsure(&error), "{error}");
    assert_eq!(fake.pressed("report"), 1);
    assert_eq!(fake.page(), Page::Map);
}

// ---- tips, other wording, unknown screens ----

#[tokio::test(start_paused = true)]
async fn a_harmless_tip_is_closed() {
    let (waze, fake) = waze(|s| {
        s.page = Page::Strange;
        s.behind = vec![Page::Map];
        s.tip = Some("Got it");
        s.extra_text = None;
    });
    // "Buy" is on this screen, so not even the tip is pressed.
    assert!(waze.report(ReportKind::Police).await.is_err());
    assert!(fake.log().is_empty());

    let (waze, fake) = self::waze(|s| {
        s.tip = Some("Got it");
        s.no_police = true;
    });
    assert!(waze.report(ReportKind::Police).await.is_err());
    assert_eq!(fake.pressed("tip"), 1);

    let (waze, fake) = self::waze(|s| {
        s.tip = Some("Got it");
        s.no_police = true;
        s.extra_text = Some("By going on you accept the new terms");
    });
    assert!(waze.report(ReportKind::Police).await.is_err());
    assert_eq!(fake.pressed("tip"), 0);
}

#[tokio::test(start_paused = true)]
async fn an_override_file_corrects_the_wording() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("waze-labels.toml");
    let options = WazeOptions {
        labels: Some(path.clone()),
        diagnostic: None,
    };
    let (waze, fake) = waze_with(options, |s| s.go_now = "Start drive");
    assert!(waze.choose_route(2).await.is_err());
    fake.state().home();
    // It is read again for the next task.
    std::fs::write(&path, "[go_now]\ntext = [\"Go now\", \"Start drive\"]\n").unwrap();
    waze.choose_route(2).await.unwrap();
    assert_eq!(fake.pressed("go_now"), 1);
}

#[tokio::test(start_paused = true)]
async fn an_unknown_screen_is_left_alone_and_written_down_without_texts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("waze-screen.txt");
    let options = WazeOptions {
        labels: None,
        diagnostic: Some(path.clone()),
    };
    let (waze, fake) = waze_with(options, |s| {
        s.page = Page::Strange;
        s.extra_text = Some("Report");
    });
    let error = waze.report(ReportKind::Police).await.unwrap_err();
    assert!(!error.to_string().contains("Secret"));
    assert!(fake.log().is_empty());
    let note = std::fs::read_to_string(&path).unwrap();
    assert!(note.contains("res=bigOffer text=(other)"), "{note}");
    assert!(note.contains("text=report"), "{note}");
    assert!(!note.contains("Secret") && !note.contains("Buy"), "{note}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test(start_paused = true)]
async fn waze_has_to_be_in_front() {
    let (waze, fake) = waze(|s| s.page = Page::Away);
    let error = waze.report(ReportKind::Police).await.unwrap_err();
    assert_eq!(error.kind(), "unavailable");
    assert!(fake.log().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_frozen_waze_ends_in_time() {
    let (waze, fake) = waze(|s| s.frozen = true);
    let started = Instant::now();
    assert!(waze.report(ReportKind::Police).await.is_err());
    assert!(started.elapsed() <= LONGEST);
    let started = Instant::now();
    assert!(waze.add_stop("Lake Park", None).await.is_err());
    assert!(started.elapsed() <= LONGEST);
    assert!(fake.sent().is_empty());
    // The map was there all the time: no Back that would leave Waze.
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn a_link_that_hangs_ends_in_time() {
    let hangs = |key: &str| (key.to_owned(), Fault::Hangs);
    for (key, unsure) in [
        ("map_report", false),
        ("tile:Police", true),
        ("report", true),
    ] {
        let (waze, fake) = waze(|s| {
            s.faults.push_back(hangs(key));
            s.countdown = None;
        });
        let started = Instant::now();
        let error = waze.report(ReportKind::Police).await.unwrap_err();
        assert!(started.elapsed() <= LONGEST);
        assert_eq!(is_unsure(&error), unsure, "{key}: {error}");
        assert!(fake.sent().is_empty());
        assert_eq!(fake.page(), Page::Map, "{key}");
    }
    let (waze, _) = waze(|s| s.faults.push_back(hangs("go")));
    let started = Instant::now();
    assert!(waze.add_stop("Lake Park", None).await.is_err());
    assert!(started.elapsed() <= LONGEST);
}

// ---- stops ----

#[tokio::test(start_paused = true)]
async fn a_clear_result_becomes_the_stop() {
    let (waze, fake) = waze(|_| {});
    let added = waze.add_stop("lake park", None).await.unwrap();
    assert_eq!(added, StopOutcome::Added);
    assert_eq!(
        fake.log(),
        [
            "trip",
            "add_stop",
            "result:0",
            "go",
            "add_stop_here",
            "go_now"
        ]
    );
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn several_results_come_back_as_choices() {
    let (waze, fake) = waze(|_| {});
    let StopOutcome::Choices(choices) = waze.add_stop("Joe's Diner", None).await.unwrap() else {
        panic!("not clear");
    };
    // The paid result is not among them.
    assert_eq!(choices.len(), 3);
    assert_eq!(choices[1], "Joe's Diner, 12 Oak St");
    assert_eq!(fake.page(), Page::Map);

    let added = waze
        .add_stop("Joe's Diner", Some("400 Elm Ave, Springfield"))
        .await;
    assert_eq!(added.unwrap(), StopOutcome::Added);
    assert_eq!(fake.pressed("result:2"), 1);
}

#[tokio::test(start_paused = true)]
async fn an_opened_place_becomes_the_stop() {
    let (waze, fake) = waze(|s| {
        s.behind = vec![Page::Map];
        s.page = Page::Destination;
    });
    waze.add_opened_stop(async { Ok(()) }).await.unwrap();
    assert_eq!(fake.log(), ["go", "add_stop_here", "go_now"]);
}

#[tokio::test(start_paused = true)]
async fn a_place_that_would_replace_the_destination_is_not_started() {
    let (waze, fake) = waze(|s| {
        s.behind = vec![Page::Map];
        s.page = Page::Destination;
        s.place_asks = false;
    });
    assert!(waze.add_opened_stop(async { Ok(()) }).await.is_err());
    assert_eq!(fake.log(), ["go", "back", "back"]);
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn a_second_stop_is_refused() {
    let (waze, fake) = waze(|s| {
        s.behind = vec![Page::Map];
        s.page = Page::Destination;
        s.stop = true;
    });
    let error = waze.add_opened_stop(async { Ok(()) }).await.unwrap_err();
    assert_eq!(error.kind(), "invalid_argument");
    assert_eq!(fake.page(), Page::Map);
    assert_eq!(fake.pressed("new_drive"), 0);
}

#[tokio::test(start_paused = true)]
async fn a_stop_is_removed() {
    let (waze, fake) = waze(|s| s.stop = true);
    waze.remove_stops().await.unwrap();
    assert!(!fake.state().stop);
    assert_eq!(fake.page(), Page::Map);
    let error = waze.remove_stops().await.unwrap_err();
    assert_eq!(error.kind(), "not_found");
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn stops_and_routes_need_a_drive() {
    let (waze, fake) = waze(|s| s.driving = false);
    for error in [
        waze.add_stop("Lake Park", None).await.unwrap_err(),
        waze.remove_stops().await.unwrap_err(),
        waze.route_options().await.unwrap_err(),
        waze.progress().await.unwrap_err(),
    ] {
        assert_eq!(error.kind(), "not_found");
    }
    let error = waze.stop_guidance().await.unwrap_err();
    assert!(no_route_in(&error));
    assert!(fake.log().is_empty());
}

// ---- routes ----

#[tokio::test(start_paused = true)]
async fn routes_are_listed_and_the_list_is_closed() {
    let (waze, fake) = waze(|_| {});
    let routes = waze.route_options().await.unwrap();
    assert_eq!(routes.len(), 2);
    assert_eq!(routes[0].via.as_deref(), Some("I-35 N"));
    assert_eq!((routes[0].minutes, routes[0].toll), (Some(18), false));
    assert_eq!(routes[1].distance.as_deref(), Some("12 mi"));
    assert_eq!((routes[1].number, routes[1].toll), (2, true));
    assert_eq!(fake.log(), ["alternate_routes", "back"]);
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn the_only_other_route_is_a_list_too() {
    let (waze, fake) = waze(|s| s.routes.truncate(1));
    assert_eq!(waze.route_options().await.unwrap().len(), 1);
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn the_route_the_driver_was_told_is_taken() {
    let (waze, fake) = waze(|_| {});
    waze.route_options().await.unwrap();
    fake.state().routes.reverse();
    let route = waze.choose_route(2).await.unwrap();
    assert_eq!(route.via.as_deref(), Some("Oak St"));
    assert!(route.active);
    assert_eq!((fake.pressed("route:0"), fake.pressed("go_now")), (1, 1));

    waze.route_options().await.unwrap();
    fake.state().routes = vec![("via Elm Ave", "20 min"), ("via Pine Rd", "21 min")];
    let error = waze.choose_route(1).await.unwrap_err();
    assert_eq!(error.kind(), "not_found");
    assert_eq!(fake.page(), Page::Map);
    assert_eq!(waze.choose_route(9).await.unwrap_err().kind(), "not_found");
    assert_eq!(fake.pressed("go_now"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_new_destination_is_started() {
    let (waze, fake) = waze(|s| s.page = Page::DriveOrStop);
    waze.start_opened_drive(None).await.unwrap();
    assert_eq!(fake.log(), ["new_drive", "go_now"]);
    // Waze has started by itself: the drive is another one.
    let before = |minutes, distance: &str| RouteProgress {
        minutes_left: Some(minutes),
        distance_left: Some(distance.into()),
        ..RouteProgress::default()
    };
    let started = Instant::now();
    let far = Some(before(18, "40 mi"));
    waze.start_opened_drive(far).await.unwrap();
    let long = Some(before(50, "12 mi"));
    waze.start_opened_drive(long).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    // The old one a moment later is no proof of a new one.
    let same = Some(before(19, "12.3 mi"));
    assert!(waze.start_opened_drive(same).await.is_err());
    assert_eq!(fake.log().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_late_question_about_the_new_drive_is_answered() {
    let (waze, fake) = waze(|s| s.asks_at = Some(Instant::now() + Duration::from_secs(5)));
    let before = waze.glance().await;
    assert_eq!(before.as_ref().and_then(|b| b.minutes_left), Some(18));
    waze.start_opened_drive(before).await.unwrap();
    assert_eq!(fake.log(), ["new_drive", "go_now"]);
}

// ---- ending early, slow answers ----

/// Lets `work` go on until `page` is open.
async fn until_open<T>(fake: &FakeWaze, page: Page, work: impl Future<Output = T>) {
    let mut work = std::pin::pin!(work);
    while fake.page() != page {
        let step = timeout(Duration::from_millis(50), &mut work).await;
        assert!(step.is_err(), "it ended before {page:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_slow_waze_is_left_as_it_was() {
    let slow = Duration::from_secs(1);
    let (waze, fake) = waze(|s| s.slow = slow);
    let asked = waze.add_stop("Joe's Diner", None).await.unwrap();
    assert!(matches!(asked, StopOutcome::Choices(_)));
    assert_eq!(fake.page(), Page::Map);

    let (waze, fake) = self::waze(|s| {
        s.slow = slow;
        s.blind_switches = true;
    });
    let roads = RoutePreferences {
        avoid_tolls: Some(true),
        ..RoutePreferences::default()
    };
    assert!(waze.set_route_preferences(roads).await.is_err());
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn a_task_that_is_wound_down_closes_its_screens() {
    let (waze, fake) = waze(|_| {});
    until_open(&fake, Page::Search, waze.add_stop("Lake Park", None)).await;
    waze.wind_down();
    let next = waze.renewed();
    next.idle().await.unwrap();
    assert_eq!(fake.page(), Page::Map);
    assert!(!fake.log().iter().any(|k| k.starts_with("result")));
    // The order was for the task before.
    next.route_options().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_place_that_opens_after_the_caller_left_is_closed() {
    let (waze, fake) = waze(|_| {});
    let page = fake.clone();
    let open = async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        page.state().go(Page::Destination);
        Ok(())
    };
    let gave_up = timeout(Duration::from_secs(1), waze.add_opened_stop(open)).await;
    assert!(gave_up.is_err());
    waze.wind_down();
    waze.idle().await.unwrap();
    assert_eq!(fake.log(), ["back"]);
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn nothing_is_pressed_once_another_screen_comes() {
    let (waze, fake) = waze(|_| {});
    until_open(&fake, Page::Search, waze.add_stop("Lake Park", None)).await;
    let started = Instant::now();
    waze.leave();
    waze.idle().await.unwrap();
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(fake.log(), ["trip", "add_stop"]);

    // The menu of a report sends nothing, so that ends too.
    let (waze, fake) = self::waze(|_| {});
    until_open(&fake, Page::ReportMenu, waze.report(ReportKind::Police)).await;
    waze.leave();
    waze.idle().await.unwrap();
    assert_eq!(fake.log(), ["map_report"]);
}

#[tokio::test(start_paused = true)]
async fn an_open_report_goes_to_its_end_in_time() {
    let (waze, fake) = waze(|_| {});
    until_open(&fake, Page::Sheet, waze.report(ReportKind::Police)).await;
    waze.leave();
    waze.idle().await.unwrap();
    assert_eq!(fake.sent(), ["Police"]);

    // At its longest: nothing sends it, and it has to be cancelled.
    let (waze, fake) = self::waze(|s| {
        s.dead_report = true;
        s.countdown = None;
        s.slow = Duration::from_millis(500);
    });
    until_open(&fake, Page::Sheet, waze.report(ReportKind::Police)).await;
    let started = Instant::now();
    waze.leave();
    waze.idle().await.unwrap();
    assert!(started.elapsed() < REPORT_REST);
    assert!(fake.sent().is_empty());
    assert_eq!(fake.page(), Page::Map);

    let (waze, fake) = self::waze(|s| s.countdown = None);
    until_open(&fake, Page::Sheet, waze.report(ReportKind::Police)).await;
    waze.shut_out();
    waze.idle().await.unwrap();
    assert_eq!(fake.log(), ["map_report", "tile:Police"]);
}

#[tokio::test(start_paused = true)]
async fn a_report_that_comes_too_late_is_not_opened() {
    let (waze, fake) = waze(|s| s.slow = Duration::from_secs(1));
    let latest = Instant::now() + Duration::from_secs(1);
    let error = waze.report_by(ReportKind::Police, latest).await;
    let error = error.unwrap_err();
    assert_eq!(error.kind(), "unavailable");
    assert!(
        error.to_string().contains("nothing was reported"),
        "{error}"
    );
    assert_eq!(fake.pressed("tile:Police"), 0);
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn the_map_for_a_moment_is_not_the_end_of_a_report() {
    let (waze, fake) = waze(|s| s.sheet_after = Duration::from_millis(600));
    waze.report(ReportKind::Police).await.unwrap();
    assert_eq!(fake.sent(), ["Police"]);
}

#[tokio::test(start_paused = true)]
async fn an_unknown_sheet_over_the_map_is_closed() {
    let (waze, fake) = waze(|s| s.sheet_over_map = true);
    let error = waze.report(ReportKind::Crash).await.unwrap_err();
    assert!(
        error.to_string().contains("nothing was reported"),
        "{error}"
    );
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(fake.sent().is_empty());
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn a_list_too_short_to_scroll_is_read_too() {
    for class in ["RecyclerView", "View"] {
        let (waze, fake) = waze(|s| s.short_list = Some(class));
        let added = waze.add_stop("Lake Park", None).await.unwrap();
        assert_eq!(added, StopOutcome::Added, "{class}");
        assert_eq!(fake.pressed("result:0"), 1);
    }
    let (waze, fake) = waze(|s| s.results.clear());
    let none = waze.add_stop("Lake Park", None).await.unwrap();
    assert_eq!(none, StopOutcome::Choices(Vec::new()));
    assert_eq!(fake.page(), Page::Map);
}

// ---- settings and guidance ----

#[tokio::test(start_paused = true)]
async fn only_switches_in_the_wrong_position_are_pressed() {
    let (waze, fake) = waze(|_| {});
    let roads = RoutePreferences {
        avoid_tolls: Some(true),
        avoid_highways: Some(true),
        avoid_ferries: Some(true),
    };
    waze.set_route_preferences(roads).await.unwrap();
    assert_eq!(fake.state().switches, [true, true, true]);
    assert_eq!(fake.pressed("switch:1"), 0);
    assert_eq!(fake.page(), Page::Map);
    let nothing = waze
        .set_route_preferences(RoutePreferences::default())
        .await;
    assert_eq!(nothing.unwrap_err().kind(), "invalid_argument");
}

#[tokio::test(start_paused = true)]
async fn the_map_turns_with_the_car_again() {
    let (waze, fake) = waze(|s| (s.north_up, s.moved) = (true, true));
    // Back to the car is a step of its own, and opens nothing.
    assert!(waze.recenter().await.unwrap());
    assert!(fake.state().north_up && !fake.state().moved);
    assert_eq!(fake.log(), ["recenter"]);
    assert!(!waze.recenter().await.unwrap());
    waze.north_up_off().await.unwrap();
    assert!(!fake.state().north_up);
    assert_eq!(fake.pressed("Keep map north up"), 1);
    assert_eq!(fake.page(), Page::Map, "the route is on the screen again");
    // It does already: nothing is turned over.
    waze.north_up_off().await.unwrap();
    assert!(!fake.state().north_up);
    assert_eq!(fake.pressed("Keep map north up"), 1);
    assert_eq!(fake.pressed("compass"), 0);
    assert_eq!(fake.pressed("Auto zoom"), 0);
    // A switch that does not say its state is left alone.
    fake.state().blind_switches = true;
    fake.state().north_up = true;
    assert!(waze.north_up_off().await.is_err());
    assert!(fake.state().north_up);
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn a_switch_without_a_state_is_not_touched() {
    let (waze, fake) = waze(|s| s.blind_switches = true);
    let roads = RoutePreferences {
        avoid_tolls: Some(true),
        ..RoutePreferences::default()
    };
    assert!(waze.set_route_preferences(roads).await.is_err());
    assert_eq!(fake.pressed("switch:0"), 0);
    assert_eq!(fake.page(), Page::Map);
}

#[tokio::test(start_paused = true)]
async fn the_drive_is_read_without_a_press() {
    let (waze, fake) = waze(|_| {});
    let progress = waze.progress().await.unwrap();
    assert_eq!(progress.arrival.as_deref(), Some("9:02 PM"));
    assert_eq!(progress.minutes_left, Some(18));
    assert_eq!(progress.distance_left.as_deref(), Some("12 mi"));
    let turn = progress.next_turn.as_deref();
    assert_eq!(turn, Some("Main St, toward Springfield"));
    assert_eq!(progress.next_turn_distance.as_deref(), Some("0.4 mi"));
    assert!(fake.log().is_empty());
}

#[tokio::test(start_paused = true)]
async fn guidance_is_stopped_with_the_button_of_waze() {
    let (waze, fake) = waze(|_| {});
    waze.stop_guidance().await.unwrap();
    assert_eq!(fake.log(), ["trip", "stop"]);
    assert!(!fake.state().driving);
}
