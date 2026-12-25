//! The next turn, out of the notifications of Waze and Google Maps, and out of
//! Waze's own turn panel while Waze is in front.
//!
//! Our app inside Android sends what these two show over [`crate::app_link`],
//! without being asked for each one:
//!
//! ```text
//! daemon: {"id":7,"op":"turns","on":true,"panel":["navBarDistance"],"screen":false}
//! app:    {"id":7,"ok":{}}
//! app:    {"turns":{"listening":true}}
//! app:    {"turns":{"app":"com.waze","key":"<hash>","ongoing":true,"texts":[["title","..."]],
//!          "kinds":[],"icons":[["large","<hash>"]],
//!          "shapes":[["large","<256 digits>"]],"age_ms":3}}
//! app:    {"turns":{"app":"com.waze","key":"<hash>","gone":true,"age_ms":0}}
//! app:    {"turns":{"app":"com.waze","panel":"names","found":1,"nodes":[["<name>",
//!          "<class>","<text>","<description>"]],"age_ms":0}}
//! app:    {"turns":{"app":"com.waze","panel":"away","age_ms":0}}
//! app:    {"turns":{"app":"com.waze","screen":[["<name>","<class>","xxx","xxx"]],
//!          "visited":90,"with_text":12,"age_ms":0}}
//! ```
//!
//! `panel` is how the panel was found: by `names`, or by a `search` for its look.
//! `found` is another number for each find. `none` is no panel any more, `away`
//! another app in front of it. The last reading then counts on by the wheels for a
//! short way, see [`panel::Away`]. `screen` is for the diagnostic only and comes
//! only when it was asked for.
//!
//! [`Turns`] keeps the newest reading and hands it out as a [`Guidance`] with
//! the distance that is left now. An old reading goes, see
//! [`Guidance::counted_down`]. Only the app with the route in use counts, see
//! [`Turns::follow_route`]. Off unless `nav.control.turns` is set: reading
//! Waze this way probably conflicts with its terms.
//!
//! Texts of a notification, roads and distances never reach a log.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use carlink_core::fsutil;
use carlink_core::nav::{Guidance, GuidanceState, NavApp};
use carlink_core::shutdown::Shutdown;
use carlink_core::time::Stamp;
use carlink_core::vehicle::VehicleBus;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, sleep};

mod answer;
mod grid;
mod panel;
mod read;
mod shapes;

use crate::waze::TurnLabels;
pub(crate) use answer::{answer, from_memory};
use grid::Grid;
use panel::{Away, Piece, Trust, read_panel};
pub use read::{IconTable, Nothing, read};
use shapes::Shapes;

/// Pause between two states while a turn is shown.
const PACE: Duration = Duration::from_secs(1);

/// A speed older than this says nothing about the way since then, ms.
const SPEED_AGE_MS: u64 = 3_000;

/// Slower than this a heading says little, m/s.
const HEADING_MPS: f64 = 3.0;

/// The key of the panel of Waze among the notifications; theirs are hashes.
const PANEL: &str = "panel";

/// Most elements of the panel, and of a screen for the diagnostic.
const MAX_PIECES: usize = 150;

/// Most names of the panel that the app takes.
const MAX_NAMES: usize = 100;

/// Pause between two writes of the diagnostic.
const WRITE_EVERY: Duration = Duration::from_secs(10);

/// Most notifications kept; Android itself allows 50 for each app.
const MAX_NOTICES: usize = 100;

/// Most fields of each sort in a notification, as the app sends them.
const MAX_FIELDS: usize = 60;

/// Longest text of a field, characters.
const MAX_TEXT: usize = 200;

/// Name of the icon table in `general.data_dir`.
pub const ICONS_FILE: &str = "turn-icons.json";

/// Name of the diagnostic in `general.data_dir`.
pub const SHAPES_FILE: &str = "turn-shapes.txt";

/// A notification or panel older than this is no sign of a route any more. Waze is
/// not seen behind another app, and nobody tells when its route ends there.
const SIGN_FOR: Duration = Duration::from_secs(10 * 60);

/// Whether an app shows that a route runs in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sign {
    #[default]
    None,
    /// What it showed last still stands, but nothing new came for a while.
    Old,
    Fresh,
}

/// The apps with a route, whoever started it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Signs {
    pub waze: Sign,
    pub maps: Sign,
}

impl Signs {
    /// The sign of one app.
    pub fn of(self, app: NavApp) -> Sign {
        match app {
            NavApp::Waze => self.waze,
            NavApp::GoogleMaps => self.maps,
        }
    }

    /// The app that guides, when `known` is the one so far. An old sign begins
    /// nothing, and never wins over a fresh one.
    pub fn leader(self, known: Option<NavApp>) -> Option<NavApp> {
        match (self.waze, self.maps) {
            (Sign::Fresh, Sign::None | Sign::Old) => Some(NavApp::Waze),
            (Sign::None | Sign::Old, Sign::Fresh) => Some(NavApp::GoogleMaps),
            _ => known.filter(|app| self.of(*app) != Sign::None),
        }
    }
}

/// What a notification shows.
pub struct Notice {
    /// Whose it is.
    pub app: NavApp,
    /// It cannot be swiped away.
    pub ongoing: bool,
    /// Android's word for its purpose.
    pub category: Option<String>,
    /// The channel of the app it came on.
    pub channel: Option<String>,
    /// Field names with their texts, the most important first.
    pub texts: Vec<(String, String)>,
    /// Field names with the type of a value that is no text.
    pub kinds: Vec<(String, String)>,
    /// Places with the hash of the icon there.
    pub icons: Vec<(String, String)>,
    /// Places with the shape of the icon there.
    pub shapes: Vec<(String, Grid)>,
}

/// A notification holds places, so only its size reaches a log.
impl fmt::Debug for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Notice {{ app: {}, texts: {} }}",
            self.app.package(),
            self.texts.len()
        )
    }
}

/// What is known of Waze's turn panel. Its texts are places, so there is no
/// debug output.
enum PanelNews {
    /// Another app is in front.
    Away,
    /// Waze is in front and shows no panel.
    Missing,
    Shown {
        /// Found by its names and not only by its look.
        named: bool,
        /// The number of the find.
        found: u64,
        pieces: Vec<Piece>,
        age: Duration,
    },
}

/// One line of the app.
enum News {
    /// Whether Android lets the app read notifications.
    Listening(bool),
    /// A notification that is new or has changed.
    Shown {
        key: String,
        age: Duration,
        notice: Notice,
    },
    Gone {
        key: String,
        app: NavApp,
    },
    Panel(PanelNews),
    /// What the screen of Waze is made of: its elements, how many were looked at
    /// and how many of these have text.
    Screen(Vec<Piece>, u32, u32),
}

/// `None` when the line is not one of these.
fn news(line: &[u8]) -> Option<News> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Wire {
        listening: Option<bool>,
        app: String,
        key: String,
        gone: bool,
        age_ms: Option<u64>,
        ongoing: bool,
        category: Option<String>,
        channel: Option<String>,
        texts: Vec<(String, String)>,
        kinds: Vec<(String, String)>,
        icons: Vec<(String, String)>,
        shapes: Vec<(String, String)>,
        panel: Option<String>,
        found: u64,
        nodes: Vec<(String, String, String, String)>,
        screen: Option<Vec<(String, String, String, String)>>,
        visited: u32,
        with_text: u32,
    }
    #[derive(Deserialize)]
    struct Line {
        turns: Wire,
    }
    let wire = serde_json::from_slice::<Line>(line).ok()?.turns;
    if let Some(listening) = wire.listening {
        return Some(News::Listening(listening));
    }
    let app = [NavApp::Waze, NavApp::GoogleMaps]
        .into_iter()
        .find(|a| a.package() == wire.app)?;
    let short = |t: String| t.chars().take(MAX_TEXT).collect::<String>();
    let pieces = |nodes: Vec<(String, String, String, String)>| {
        let nodes = nodes.into_iter().take(MAX_PIECES);
        let piece = |(res, class, text, desc)| Piece {
            res: short(res),
            class: short(class),
            text: short(text),
            desc: short(desc),
        };
        nodes.map(piece).collect::<Vec<_>>()
    };
    if app == NavApp::Waze {
        if let Some(screen) = wire.screen {
            return Some(News::Screen(pieces(screen), wire.visited, wire.with_text));
        }
        if let Some(panel) = wire.panel {
            return Some(News::Panel(match panel.as_str() {
                "away" => PanelNews::Away,
                "none" => PanelNews::Missing,
                how @ ("names" | "search") => PanelNews::Shown {
                    named: how == "names",
                    found: wire.found,
                    pieces: pieces(wire.nodes),
                    age: Duration::from_millis(wire.age_ms?),
                },
                _ => return None,
            }));
        }
    }
    let key = Some(wire.key).filter(|k| !k.is_empty() && k.len() <= 64)?;
    if wire.gone {
        return Some(News::Gone { key, app });
    }
    let few = |pairs: Vec<(String, String)>| {
        let pairs = pairs.into_iter().take(MAX_FIELDS);
        pairs.map(|(n, t)| (short(n), short(t))).collect()
    };
    Some(News::Shown {
        key,
        age: Duration::from_millis(wire.age_ms?),
        notice: Notice {
            app,
            ongoing: wire.ongoing,
            category: wire.category.map(short),
            channel: wire.channel.map(short),
            texts: few(wire.texts),
            kinds: few(wire.kinds),
            icons: few(wire.icons),
            shapes: wire
                .shapes
                .into_iter()
                .take(MAX_FIELDS)
                .filter_map(|(place, cells)| Some((short(place), Grid::parse(&cells)?)))
                .collect(),
        },
    })
}

/// The guidance of one notification or of the panel.
struct Reading {
    guidance: Guidance,
    /// When the app posted it.
    at: Instant,
    /// The way since then, up to `counted_to`; `None` once it is not known.
    driven_m: Option<f64>,
    counted_to: Instant,
    /// Where the car pointed first, degrees, and how far it has turned from there
    /// at most.
    heading: Option<f32>,
    turned: Option<f32>,
}

impl Reading {
    fn new(guidance: Guidance, at: Instant) -> Self {
        Self {
            guidance,
            at,
            driven_m: Some(0.0),
            counted_to: at,
            heading: None,
            turned: None,
        }
    }

    /// The apps round: "0.4 mi" stands for a while, although we counted on. The
    /// distance to the same turn does not grow then, as long as the rounding
    /// explains the difference.
    fn steady(&self, next: &mut Guidance) {
        let same = !next.turns.is_empty() && next.turns.first() == self.guidance.turns.first();
        let (Some(from), Some(driven)) = (self.guidance.metres_to_turn, self.driven_m) else {
            return;
        };
        if let Some(told) = next.metres_to_turn.filter(|_| same) {
            // Tenths of a mile or a kilometre; below that 50 ft or 50 m.
            let step = if told >= 160 { 100 } else { 25 };
            let counted = (f64::from(from) - driven).max(0.0).round() as u32;
            if counted < told && told - counted <= 2 * step {
                next.metres_to_turn = Some(counted.max(told - step.min(told)));
            }
        }
    }

    /// Counts the way up to `now`.
    fn count(&mut self, now: Instant, speed: Option<f64>, heading: Option<f32>) {
        let passed = now.duration_since(self.counted_to).as_secs_f64();
        self.counted_to = now;
        let way = speed.map(|s| s * passed);
        self.driven_m = self.driven_m.zip(way).map(|(a, b)| a + b);
        if let Some(heading) = heading.filter(|_| speed.is_some_and(|s| s >= HEADING_MPS)) {
            let first = *self.heading.get_or_insert(heading);
            let off = ((heading - first + 540.0).rem_euclid(360.0) - 180.0).abs();
            self.turned = Some(self.turned.unwrap_or(0.0).max(off));
        }
    }
}

#[derive(Default)]
struct State {
    readings: HashMap<(NavApp, String), Reading>,
    listening: Option<bool>,
    trust: Trust,
    shapes: Option<Shapes>,
}

/// Tells the app of the route in use, if it is known.
type RouteApp = Box<dyn Fn() -> Option<NavApp> + Send + Sync>;

/// The next turn of the navigation app.
pub struct Turns {
    vehicle: VehicleBus,
    route: OnceLock<RouteApp>,
    icons: IconTable,
    labels: TurnLabels,
    state: Mutex<State>,
    news: Notify,
    out: watch::Sender<Option<Guidance>>,
    signs: watch::Sender<Signs>,
}

impl fmt::Debug for Turns {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Turns").finish_non_exhaustive()
    }
}

impl Turns {
    /// Reads turns until shutdown, with the icon table in `dir` and the names of
    /// Waze's panel corrected by `labels`. `diagnostic` also writes to `dir` what
    /// the notifications and the panel are made of, without their text.
    pub fn spawn(
        dir: &Path,
        labels: Option<&Path>,
        diagnostic: bool,
        vehicle: VehicleBus,
        stop: Shutdown,
    ) -> Arc<Self> {
        let icons = IconTable::load(&dir.join(ICONS_FILE));
        let mut turns = Self::new(icons, diagnostic, vehicle);
        turns.labels = TurnLabels::load(labels);
        let turns = Arc::new(turns);
        tokio::spawn(turns.clone().keep_pace(stop.clone()));
        if diagnostic {
            tokio::spawn(turns.clone().write_shapes(dir.join(SHAPES_FILE), stop));
        }
        turns
    }

    fn new(icons: IconTable, diagnostic: bool, vehicle: VehicleBus) -> Self {
        Self {
            vehicle,
            route: OnceLock::new(),
            icons,
            labels: TurnLabels::default(),
            state: Mutex::new(State {
                shapes: diagnostic.then(Shapes::new),
                ..State::default()
            }),
            news: Notify::new(),
            out: watch::Sender::new(None),
            signs: watch::Sender::new(Signs::default()),
        }
    }

    /// What the app is asked for, without the number of the request.
    pub(crate) fn wish(&self) -> Value {
        // One name the app refuses would cost all of it.
        let good = |name: &&String| {
            let sign = |c: char| c.is_ascii_alphanumeric() || c == '_';
            (1..=80).contains(&name.len()) && name.chars().all(sign)
        };
        let names: Vec<&String> = self.labels.all().filter(good).take(MAX_NAMES).collect();
        let screen = self.state().shapes.is_some();
        json!({"op": "turns", "on": true, "panel": names, "screen": screen})
    }

    /// The guidance now; `None` without a route or with a reading that is too
    /// old. While there is one, it is sent again each second, also unchanged.
    pub fn watch(&self) -> watch::Receiver<Option<Guidance>> {
        self.out.subscribe()
    }

    /// Which apps have a route. Unlike [`Self::watch`] this does not depend on
    /// [`Self::follow_route`], and an app that says nothing new at a light keeps its
    /// sign for as long as its notification is there.
    pub fn signs(&self) -> watch::Receiver<Signs> {
        self.signs.subscribe()
    }

    /// `app` tells whose route is in use; the turns of the other app are not
    /// handed out then. While it does not know, two apps with a route give no
    /// turn at all.
    pub fn follow_route(&self, app: impl Fn() -> Option<NavApp> + Send + Sync + 'static) {
        let _ = self.route.set(Box::new(app));
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes a line of the app. `false` when it cannot be read: what was known
    /// is given up then, because the line may have been the end of it.
    pub(crate) fn hear(&self, line: &[u8]) -> bool {
        let Some(news) = news(line) else {
            self.forget();
            return false;
        };
        let now = Instant::now();
        let mut state = self.state();
        match news {
            News::Listening(on) => {
                if state.listening.replace(on) != Some(on) {
                    if on {
                        tracing::info!("the next turn is read from notifications");
                    } else {
                        // At the first start the right comes some seconds later.
                        tracing::info!("the helper app may not read notifications (yet)");
                    }
                }
                // The panel does not come from the notifications.
                state.readings.retain(|(_, key), _| key == PANEL);
            }
            News::Gone { key, app } => {
                if let Some(shapes) = &mut state.shapes {
                    shapes.end(app, &key);
                }
                state.readings.remove(&(app, key));
                // It may have been the one of the route.
                state.readings.remove(&(app, PANEL.to_owned()));
            }
            News::Panel(panel) => self.hear_panel(&mut state, panel, now),
            News::Screen(pieces, visited, with_text) => {
                if let Some(shapes) = &mut state.shapes {
                    shapes.note_screen(&pieces, visited, with_text);
                }
            }
            News::Shown { key, age, notice } => {
                let read = read(&notice, &self.icons);
                if let Some(shapes) = &mut state.shapes {
                    shapes.note(&key, &notice, &read, &self.icons);
                }
                let slot = (notice.app, key);
                let has_room =
                    state.readings.len() < MAX_NOTICES || state.readings.contains_key(&slot);
                match (read, now.checked_sub(age)) {
                    (Ok(mut guidance), Some(at)) if has_room => {
                        if let Some(old) = state.readings.get(&slot) {
                            old.steady(&mut guidance);
                        }
                        state.readings.insert(slot, Reading::new(guidance, at));
                    }
                    // It has no turn any more, or nobody knows since when.
                    _ => {
                        state.readings.remove(&slot);
                    }
                }
            }
        }
        self.tell(&mut state);
        drop(state);
        self.news.notify_one();
        true
    }

    fn hear_panel(&self, state: &mut State, panel: PanelNews, now: Instant) {
        let slot = (NavApp::Waze, PANEL.to_owned());
        let mut keep = None;
        match panel {
            PanelNews::Away => {
                if let Some(shapes) = &mut state.shapes {
                    shapes.note_panel("another app in front", &[], None);
                }
                // The last reading counts on.
                return;
            }
            PanelNews::Missing => {
                state.trust = Trust::default();
                if let Some(shapes) = &mut state.shapes {
                    shapes.note_panel("Waze in front, no panel found", &[], None);
                }
            }
            PanelNews::Shown {
                named,
                found,
                pieces,
                age,
            } => {
                let read = read_panel(&pieces, &self.labels);
                if let Some(shapes) = &mut state.shapes {
                    let how = if named {
                        "found by names"
                    } else {
                        "found by its look"
                    };
                    shapes.note_panel(how, &pieces, Some(&read));
                }
                if let Ok(guidance) = read
                    && (named || state.trust.earns(found, &guidance))
                {
                    let at = now.checked_sub(age);
                    keep = at.map(|at| Reading::new(guidance, at));
                }
            }
        }
        match keep {
            Some(reading) => state.readings.insert(slot, reading),
            None => state.readings.remove(&slot),
        };
    }

    /// The link to the app began or ended: nobody told what went meanwhile.
    pub(crate) fn forget(&self) {
        let mut state = self.state();
        state.trust = Trust::default();
        state.readings.clear();
        self.tell(&mut state);
    }

    /// Counts every reading down to now and hands out the newest that is still
    /// good. An old one stays until its notification goes: its app still has a
    /// route.
    fn tell(&self, state: &mut State) {
        let now = Instant::now();
        let (speed, heading) = self.vehicle.read(|v| {
            let stamp = Stamp::now();
            let speed = v.speed_mps.filter(|s| s.is_fresh(stamp, SPEED_AGE_MS));
            let heading = v.heading_deg.filter(|h| h.is_fresh(stamp, SPEED_AGE_MS));
            (speed.map(|s| f64::from(s.value)), heading.map(|h| h.value))
        });
        let mut signs = Signs::default();
        for ((app, _), reading) in &state.readings {
            let age = now.duration_since(reading.at);
            if age >= SIGN_FOR || reading.guidance.state == GuidanceState::Arrived {
                continue;
            }
            let sign = match app {
                NavApp::Waze => &mut signs.waze,
                NavApp::GoogleMaps => &mut signs.maps,
            };
            if age <= Guidance::FRESH + Guidance::COUNT_DOWN {
                *sign = Sign::Fresh;
            } else if *sign == Sign::None {
                *sign = Sign::Old;
            }
        }
        self.signs
            .send_if_modified(|told| std::mem::replace(told, signs) != signs);
        let route = self.route.get().and_then(|app| app());
        let mut apps = state.readings.keys().map(|(app, _)| *app);
        let first = apps.next();
        let two = apps.any(|app| Some(app) != first);
        let counts = |app: NavApp| route.map_or(!two, |route| route == app);
        let mut newest: Option<(Instant, Guidance)> = None;
        for ((app, key), reading) in &mut state.readings {
            reading.count(now, speed, heading);
            let age = now.duration_since(reading.at);
            let left = if key == PANEL {
                Away::left(&reading.guidance, age, reading.driven_m, reading.turned)
            } else {
                reading.guidance.counted_down(age, reading.driven_m)
            };
            if let Some(left) = left
                && counts(*app)
                && newest.as_ref().is_none_or(|(at, _)| reading.at > *at)
            {
                let app = Some(*app);
                newest = Some((reading.at, Guidance { app, ..left }));
            }
        }
        let guidance = newest.map(|(_, guidance)| guidance);
        self.out.send_if_modified(|shown| {
            let tell = guidance.is_some() || shown.is_some();
            *shown = guidance;
            tell
        });
    }

    async fn keep_pace(self: Arc<Self>, mut stop: Shutdown) {
        loop {
            let idle = self.state().readings.is_empty();
            tokio::select! {
                () = stop.wait() => return,
                () = self.news.notified() => {}
                () = sleep(PACE), if !idle => self.tell(&mut self.state()),
            }
        }
    }

    async fn write_shapes(self: Arc<Self>, path: PathBuf, mut stop: Shutdown) {
        let mut first = true;
        let mut ends = false;
        while !ends {
            tokio::select! {
                () = stop.wait() => ends = true,
                () = sleep(WRITE_EVERY) => {}
            }
            let text = self.state().shapes.as_mut().and_then(Shapes::take);
            let Some(text) = text else { continue };
            let path = path.clone();
            // The file of the drive before is kept beside the new one.
            let keep = std::mem::take(&mut first);
            let write = move || {
                if keep {
                    let _ = std::fs::rename(&path, path.with_extension("old.txt"));
                }
                fsutil::write_atomic_private(&path, text.as_bytes())
            };
            match tokio::task::spawn_blocking(write).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!(error = %e, "the turn diagnostic was not written"),
                Err(_) => tracing::warn!("the turn diagnostic was not written"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::ShutdownHandle;
    use carlink_core::nav::TurnKind;
    use carlink_core::vehicle::{DataSource, VehicleReading, VehicleSample};

    fn shown(app: &str, key: &str, title: &str, age_ms: u64) -> Vec<u8> {
        let texts = json!([["title", title], ["text", "Turn right onto Main St"]]);
        let turns = json!({"app": app, "key": key, "ongoing": true, "texts": texts,
            "age_ms": age_ms});
        json!({"turns": turns}).to_string().into_bytes()
    }

    fn gone(key: &str) -> Vec<u8> {
        let turns = json!({"app": "com.waze", "key": key, "gone": true, "age_ms": 0});
        json!({"turns": turns}).to_string().into_bytes()
    }

    fn turns(speed: Option<f32>) -> Arc<Turns> {
        let vehicle = VehicleBus::new(5_000);
        if let Some(speed) = speed {
            let sample = VehicleSample::SpeedMps(speed);
            vehicle.apply(&VehicleReading::now(DataSource::Mock, sample));
        }
        Arc::new(Turns::new(IconTable::default(), false, vehicle))
    }

    fn panel(how: &str, texts: &[&str]) -> Vec<u8> {
        found(1, how, texts)
    }

    fn found(number: u64, how: &str, texts: &[&str]) -> Vec<u8> {
        let nodes: Vec<_> = texts.iter().map(|t| ["", "TextView", t, ""]).collect();
        let turns = json!({"app": "com.waze", "panel": how, "found": number,
            "nodes": nodes, "age_ms": 0});
        json!({"turns": turns}).to_string().into_bytes()
    }

    fn set(turns: &Turns, sample: VehicleSample) {
        let reading = VehicleReading::now(DataSource::Mock, sample);
        turns.vehicle.apply(&reading);
    }

    const HALF_A_MILE: [&str; 3] = ["0.5 miles", "Coventry St", "Haymarket"];

    #[tokio::test(start_paused = true)]
    async fn the_panel_of_waze_counts_on_while_another_app_is_in_front() {
        let turns = turns(Some(10.0));
        let (_handle, stop) = ShutdownHandle::new();
        tokio::spawn(turns.clone().keep_pace(stop));
        assert!(turns.hear(&panel("names", &HALF_A_MILE)));
        assert_eq!(metres(&turns), Some(805));
        let roads = turns.out.borrow().as_ref().unwrap().turns.len();
        assert_eq!(roads, 2);
        // The notifications say nothing about it.
        assert!(turns.hear(br#"{"turns":{"listening":true}}"#));
        assert!(turns.hear(&panel("away", &[])));
        assert_eq!(metres(&turns), Some(805));
        sleep(Duration::from_millis(30_500)).await;
        let left = metres(&turns).unwrap();
        assert!((495..=515).contains(&left), "{left}");
        // Up to the last 80 m of a reading in tenths of a mile, and not longer.
        sleep(Duration::from_secs(41)).await;
        assert!(metres(&turns).is_some());
        sleep(Duration::from_secs(4)).await;
        assert_eq!(metres(&turns), None);
        // Waze is back.
        turns.hear(&panel("names", &["400 ft", "Haymarket"]));
        assert_eq!(metres(&turns), Some(122));
        turns.hear(&panel("none", &[]));
        assert_eq!(metres(&turns), None, "a route that has ended");
    }

    #[tokio::test(start_paused = true)]
    async fn the_panel_does_not_count_on_after_another_turn_or_two_minutes() {
        let turns = turns(Some(5.0));
        let (_handle, stop) = ShutdownHandle::new();
        tokio::spawn(turns.clone().keep_pace(stop));
        for (heading, there) in [(40.0, true), (355.0, true), (301.0, false)] {
            set(&turns, VehicleSample::HeadingDeg(355.0));
            turns.hear(&panel("names", &HALF_A_MILE));
            sleep(PACE * 6).await;
            set(&turns, VehicleSample::HeadingDeg(heading));
            sleep(PACE * 2).await;
            assert_eq!(metres(&turns).is_some(), there, "{heading}");
        }
        // Standing: the time alone ends it.
        set(&turns, VehicleSample::SpeedMps(0.0));
        turns.hear(&panel("names", &HALF_A_MILE));
        sleep(PACE * 118).await;
        assert_eq!(metres(&turns), Some(805));
        sleep(PACE * 4).await;
        assert_eq!(metres(&turns), None);
        // The notification of the route goes.
        turns.hear(&panel("names", &HALF_A_MILE));
        turns.hear(&gone("a"));
        assert_eq!(metres(&turns), None);
        turns.hear(&panel("names", &HALF_A_MILE));
        turns.forget();
        assert_eq!(metres(&turns), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_panel_found_by_its_look_counts_once_it_counted_down() {
        let turns = turns(None);
        let near = ["0.4 miles", "Coventry St"];
        for _ in 0..3 {
            turns.hear(&panel("search", &HALF_A_MILE[..2]));
            assert_eq!(metres(&turns), None);
        }
        turns.hear(&panel("search", &near));
        assert_eq!(metres(&turns), Some(644));
        turns.hear(&panel("search", &["Proceed"]));
        assert_eq!(metres(&turns), None);
        turns.hear(&panel("search", &near));
        assert_eq!(metres(&turns), Some(644));
        // A place on the screen, found in the same way or shown in the same part.
        let place = ["0.3 mi", "Some Burger"];
        turns.hear(&found(2, "search", &place));
        assert_eq!(metres(&turns), None);
        for (left, there) in [("0.4 miles", false), ("0.3 miles", true)] {
            turns.hear(&found(3, "search", &[left, "Coventry St"]));
            assert_eq!(metres(&turns).is_some(), there, "{left}");
        }
        turns.hear(&found(3, "search", &place));
        assert_eq!(metres(&turns), None);
        turns.hear(&panel("none", &[]));
        turns.hear(&panel("search", &near));
        assert_eq!(metres(&turns), None);
        // Another form of the message is a mistake.
        assert!(!turns.hear(&panel("guess", &near)));
        let screen = br#"{"turns":{"app":"com.waze","screen":[["a","B","x","9"]],"age_ms":0}}"#;
        assert!(turns.hear(screen));
    }

    #[test]
    fn the_wish_holds_only_names_the_app_takes() {
        let vehicle = VehicleBus::new(5_000);
        let mut turns = Turns::new(IconTable::default(), false, vehicle);
        assert_eq!(turns.wish()["panel"][0], "navBarDistance");
        assert_eq!(turns.wish()["screen"], false);
        turns.labels.distance = vec!["not good".into(), String::new(), "good_1".into()];
        turns.labels.street = vec!["s".into(); 2 * MAX_NAMES];
        let wish = turns.wish();
        assert_eq!((&wish["op"], &wish["on"]), (&json!("turns"), &json!(true)));
        assert_eq!(wish["panel"][0], "good_1");
        assert_eq!(wish["panel"].as_array().unwrap().len(), MAX_NAMES);
    }

    fn metres(turns: &Turns) -> Option<u32> {
        turns
            .out
            .borrow()
            .as_ref()
            .map(|g| g.metres_to_turn.unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn a_reading_counts_down_and_goes() {
        let turns = turns(Some(10.0));
        let (_handle, stop) = ShutdownHandle::new();
        tokio::spawn(turns.clone().keep_pace(stop));
        let mut watch = turns.watch();
        assert!(turns.hear(&shown("com.waze", "a", "500 m", 0)));
        let first = watch.borrow_and_update().clone().unwrap();
        assert_eq!(first.turns[0].kind, TurnKind::Right);
        // Told again each second, so that a display does not give it up.
        let mut seen = Vec::new();
        for _ in 0..8 {
            watch.changed().await.unwrap();
            let shown = watch.borrow_and_update().clone();
            seen.push(shown.and_then(|g| g.metres_to_turn));
        }
        assert_eq!(seen[..2], [Some(500), Some(500)]);
        assert!(
            seen[4].is_some_and(|m| (440..=451).contains(&m)),
            "{seen:?}"
        );
        assert!(
            tokio::time::timeout(PACE * 3, async {
                while watch.borrow_and_update().is_some() {
                    watch.changed().await.unwrap();
                }
            })
            .await
            .is_ok()
        );
        // A new report brings it back.
        turns.hear(&shown("com.waze", "a", "300 m", 0));
        assert_eq!(metres(&turns), Some(300));
    }

    #[test]
    fn a_rounded_distance_does_not_make_the_turn_go_away_again() {
        let guidance = |road: &str, metres| Guidance {
            turns: vec![carlink_core::nav::Turn {
                kind: TurnKind::Right,
                road: Some(road.into()),
                metres: None,
            }],
            metres_to_turn: Some(metres),
            ..Guidance::default()
        };
        let mut old = Reading::new(guidance("Elm Ave", 644), Instant::now());
        old.driven_m = Some(62.0);
        let after = |road: &str, told| {
            let mut next = guidance(road, told);
            old.steady(&mut next);
            next.metres_to_turn.unwrap()
        };
        assert_eq!(after("Elm Ave", 644), 582);
        // More than the rounding explains, but not another way.
        assert_eq!(after("Elm Ave", 720), 620);
        // Nearer, a detour, and another turn: as the app says.
        assert_eq!(after("Elm Ave", 483), 483);
        assert_eq!(after("Elm Ave", 1_600), 1_600);
        assert_eq!(after("Oak St", 644), 644);
        old.driven_m = None;
        let mut next = guidance("Elm Ave", 644);
        old.steady(&mut next);
        assert_eq!(next.metres_to_turn, Some(644));
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_speed_only_a_fresh_reading_is_shown() {
        let turns = turns(None);
        turns.hear(&shown("com.waze", "a", "500 m", 2_900));
        assert_eq!(metres(&turns), Some(500));
        turns.hear(&shown("com.waze", "a", "500 m", 3_100));
        assert_eq!(metres(&turns), None);
        // One that was there long before the link.
        turns.hear(&shown("com.waze", "a", "500 m", 3_600_000));
        assert_eq!(metres(&turns), None);
        turns.hear(&shown("com.waze", "a", "500 m", u64::MAX));
        assert_eq!(metres(&turns), None);
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_of_the_notification_ends_the_turn_at_once() {
        let turns = turns(Some(0.0));
        turns.hear(&shown("com.waze", "b", "900 m", 1_000));
        turns.hear(&shown("com.waze", "a", "500 m", 0));
        assert_eq!(metres(&turns), Some(500), "the newest counts");
        turns.hear(&gone("other"));
        assert_eq!(metres(&turns), Some(500));
        turns.hear(&gone("a"));
        assert_eq!(metres(&turns), Some(900));
        // The same notification without a turn.
        turns.hear(&shown("com.waze", "b", "Hazard", 0));
        assert_eq!(metres(&turns), None);

        let news: [&[u8]; 4] = [
            br#"{"turns":{"listening":false}}"#,
            br#"{"turns":{"listening":true}}"#,
            b"{\"turns\":{",
            br#"{"turns":{"app":"com.example.mail","key":"a","age_ms":0}}"#,
        ];
        for (i, line) in news.into_iter().enumerate() {
            turns.hear(&shown("com.waze", "a", "500 m", 0));
            assert_eq!(metres(&turns), Some(500));
            assert_eq!(turns.hear(line), i < 2);
            assert_eq!(metres(&turns), None);
        }
        turns.hear(&shown("com.waze", "a", "500 m", 0));
        turns.forget();
        assert_eq!(metres(&turns), None);
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_app_with_the_route_in_use_counts() {
        const MAPS: &str = "com.google.android.apps.maps";
        let turns = turns(None);
        let route = Arc::new(Mutex::new(None));
        let asked = route.clone();
        turns.follow_route(move || *asked.lock().unwrap());
        let use_route = |app| *route.lock().unwrap() = app;
        let both = || {
            turns.hear(&shown(MAPS, "m", "900 m", 0));
            let first = metres(&turns);
            turns.hear(&shown("com.waze", "a", "500 m", 0));
            (first, metres(&turns))
        };
        // Whose route it is, is not known.
        assert_eq!(both(), (Some(900), None));
        // Each turn says whose it is.
        let from = || turns.out.borrow().as_ref().and_then(|g| g.app);
        // Waze says nothing at a light, but it still has a route.
        turns.hear(&shown("com.waze", "a", "500 m", 60_000));
        turns.hear(&shown(MAPS, "m", "900 m", 0));
        assert_eq!(metres(&turns), None);

        use_route(Some(NavApp::Waze));
        assert_eq!(both(), (None, Some(500)));
        assert_eq!(from(), Some(NavApp::Waze));
        turns.hear(&shown(MAPS, "m", "900 m", 0));
        assert_eq!(metres(&turns), Some(500));
        turns.hear(&gone("a"));
        assert_eq!(metres(&turns), None, "a route that was given up");
        use_route(Some(NavApp::GoogleMaps));
        assert_eq!(both(), (Some(900), Some(900)));
        use_route(None);
        turns.hear(&gone("a"));
        assert_eq!(metres(&turns), Some(900));
        assert_eq!(from(), Some(NavApp::GoogleMaps));
    }

    #[tokio::test(start_paused = true)]
    async fn an_app_with_a_route_shows_a_sign_until_its_notification_goes() {
        const MAPS: &str = "com.google.android.apps.maps";
        let turns = turns(None);
        let (_handle, stop) = ShutdownHandle::new();
        tokio::spawn(turns.clone().keep_pace(stop));
        let signs = turns.signs();
        let now = || *signs.borrow();
        assert_eq!(now(), Signs::default());
        // Also the app whose turns are not handed out.
        turns.follow_route(|| Some(NavApp::Waze));
        turns.hear(&shown(MAPS, "m", "900 m", 0));
        assert_eq!((now().maps, now().waze), (Sign::Fresh, Sign::None));
        assert_eq!(metres(&turns), None);
        // At a light nothing new comes.
        sleep(PACE * 60).await;
        assert_eq!(now().maps, Sign::Old);
        turns.hear(&panel("names", &HALF_A_MILE));
        assert_eq!((now().maps, now().waze), (Sign::Old, Sign::Fresh));
        turns.hear(&panel("away", &[]));
        sleep(PACE * 542).await;
        assert_eq!((now().maps, now().waze), (Sign::None, Sign::Old));
        turns.hear(&gone("a"));
        assert_eq!(now(), Signs::default());
        // One that was there long before the link.
        turns.hear(&shown(MAPS, "m", "900 m", 3_600_000));
        assert_eq!(now(), Signs::default());
        turns.hear(&shown(MAPS, "m", "900 m", 0));
        turns.forget();
        assert_eq!(now(), Signs::default());
    }

    #[test]
    fn a_stale_sign_begins_nothing_and_never_wins() {
        use NavApp::{GoogleMaps, Waze};
        use Sign::{Fresh, None as No, Old};
        for (waze, maps, known, leads) in [
            (No, No, Some(Waze), None),
            (Old, No, None, None),
            (Old, No, Some(Waze), Some(Waze)),
            (Old, No, Some(GoogleMaps), None),
            (Fresh, No, None, Some(Waze)),
            (Old, Fresh, Some(Waze), Some(GoogleMaps)),
            (Fresh, Old, Some(GoogleMaps), Some(Waze)),
            (Fresh, Fresh, None, None),
            (Fresh, Fresh, Some(GoogleMaps), Some(GoogleMaps)),
            (Old, Old, Some(Waze), Some(Waze)),
            (Old, Old, None, None),
        ] {
            assert_eq!(
                Signs { waze, maps }.leader(known),
                leads,
                "{waze:?} {maps:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_goes_once_the_car_has_passed_it() {
        let turns = turns(Some(13.0));
        let (_handle, stop) = ShutdownHandle::new();
        tokio::spawn(turns.clone().keep_pace(stop));
        let mut watch = turns.watch();
        turns.hear(&shown("com.waze", "a", "20 m", 0));
        let began = Instant::now();
        assert_eq!(metres(&turns), Some(20));
        while watch.borrow_and_update().is_some() {
            watch.changed().await.unwrap();
        }
        // 35 m at 13 m/s, and not only after the 8 s of an old reading.
        assert!(began.elapsed() <= PACE * 4, "{:?}", began.elapsed());
    }

    #[test]
    fn a_report_is_bounded_and_stays_out_of_debug_output() {
        let long = "y".repeat(1_000);
        let texts: Vec<_> = (0..500).map(|_| ("title", &long)).collect();
        let turns = json!({"app": "com.waze", "key": "a", "texts": texts, "age_ms": 0});
        let line = json!({"turns": turns}).to_string();
        let Some(News::Shown { notice, .. }) = news(line.as_bytes()) else {
            panic!("a notification");
        };
        assert_eq!(notice.texts.len(), MAX_FIELDS);
        assert_eq!(notice.texts[0].1.len(), MAX_TEXT);
        assert!(!format!("{notice:?}").contains("yy"));
        // Without an age it may be an old one.
        assert!(news(br#"{"turns":{"app":"com.waze","key":"a"}}"#).is_none());
    }

    #[tokio::test]
    async fn the_diagnostic_is_written_and_the_one_before_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SHAPES_FILE);
        std::fs::write(&path, "before").unwrap();
        let (handle, stop) = ShutdownHandle::new();
        let table = IconTable::default();
        let turns = Arc::new(Turns::new(table, true, VehicleBus::new(5_000)));
        assert_eq!(turns.wish()["screen"], true);
        turns.hear(&shown("com.waze", "a", "500 m", 0));
        let writing = tokio::spawn(turns.write_shapes(path.clone(), stop));
        handle.trigger();
        writing.await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("title = \"999 x\"") && !text.contains("Main"));
        let old = dir.path().join("turn-shapes.old.txt");
        assert_eq!(std::fs::read_to_string(old).unwrap(), "before");
    }
}
