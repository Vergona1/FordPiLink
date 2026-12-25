//! The next turn, out of the notifications of Waze and Google Maps.
//!
//! Our app inside Android sends what these two show over [`crate::app_link`],
//! without being asked for each one:
//!
//! ```text
//! daemon: {"id":7,"op":"turns","on":true}
//! app:    {"id":7,"ok":{}}
//! app:    {"turns":{"listening":true}}
//! app:    {"turns":{"app":"com.waze","key":"<hash>","ongoing":true,"texts":[["title","..."]],
//!          "kinds":[],"icons":[["large","<hash>"]],"age_ms":3}}
//! app:    {"turns":{"app":"com.waze","key":"<hash>","gone":true,"age_ms":0}}
//! ```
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
use carlink_core::nav::{Guidance, NavApp};
use carlink_core::shutdown::Shutdown;
use carlink_core::time::Stamp;
use carlink_core::vehicle::VehicleBus;
use serde::Deserialize;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, sleep};

mod read;
mod shapes;

pub use read::{IconTable, Nothing, read};
use shapes::Shapes;

/// Pause between two states while a turn is shown.
const PACE: Duration = Duration::from_secs(1);

/// A speed older than this says nothing about the way since then, ms.
const SPEED_AGE_MS: u64 = 3_000;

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

/// One line of the app.
#[derive(Debug)]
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
    let key = Some(wire.key).filter(|k| !k.is_empty() && k.len() <= 64)?;
    if wire.gone {
        return Some(News::Gone { key, app });
    }
    let short = |t: String| t.chars().take(MAX_TEXT).collect::<String>();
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
        },
    })
}

/// The guidance of one notification.
struct Reading {
    guidance: Guidance,
    /// When the app posted it.
    at: Instant,
    /// The way since then, up to `counted_to`; `None` once it is not known.
    driven_m: Option<f64>,
    counted_to: Instant,
}

#[derive(Default)]
struct State {
    readings: HashMap<(NavApp, String), Reading>,
    listening: Option<bool>,
    shapes: Option<Shapes>,
}

/// Tells the app of the route in use, if it is known.
type RouteApp = Box<dyn Fn() -> Option<NavApp> + Send + Sync>;

/// The next turn of the navigation app.
pub struct Turns {
    vehicle: VehicleBus,
    route: OnceLock<RouteApp>,
    icons: IconTable,
    state: Mutex<State>,
    news: Notify,
    out: watch::Sender<Option<Guidance>>,
}

impl fmt::Debug for Turns {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Turns").finish_non_exhaustive()
    }
}

impl Turns {
    /// Reads turns until shutdown, with the icon table in `dir`. `diagnostic`
    /// also writes there what the notifications are made of, without their text.
    pub fn spawn(dir: &Path, diagnostic: bool, vehicle: VehicleBus, stop: Shutdown) -> Arc<Self> {
        let icons = IconTable::load(&dir.join(ICONS_FILE));
        let turns = Arc::new(Self::new(icons, diagnostic, vehicle));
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
            state: Mutex::new(State {
                shapes: diagnostic.then(Shapes::new),
                ..State::default()
            }),
            news: Notify::new(),
            out: watch::Sender::new(None),
        }
    }

    /// The guidance now; `None` without a route or with a reading that is too
    /// old. While there is one, it is sent again each second, also unchanged.
    pub fn watch(&self) -> watch::Receiver<Option<Guidance>> {
        self.out.subscribe()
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
                state.readings.clear();
            }
            News::Gone { key, app } => {
                if let Some(shapes) = &mut state.shapes {
                    shapes.end(app, &key);
                }
                state.readings.remove(&(app, key));
            }
            News::Shown { key, age, notice } => {
                let read = read(&notice, &self.icons);
                if let Some(shapes) = &mut state.shapes {
                    shapes.note(&key, &notice, &read);
                }
                let slot = (notice.app, key);
                let has_room =
                    state.readings.len() < MAX_NOTICES || state.readings.contains_key(&slot);
                match (read, now.checked_sub(age)) {
                    (Ok(guidance), Some(at)) if has_room => {
                        let reading = Reading {
                            guidance,
                            at,
                            driven_m: Some(0.0),
                            counted_to: at,
                        };
                        state.readings.insert(slot, reading);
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

    /// The link to the app began or ended: nobody told what went meanwhile.
    pub(crate) fn forget(&self) {
        let mut state = self.state();
        state.readings.clear();
        self.tell(&mut state);
    }

    /// Counts every reading down to now and hands out the newest that is still
    /// good. An old one stays until its notification goes: its app still has a
    /// route.
    fn tell(&self, state: &mut State) {
        let now = Instant::now();
        let speed = self.vehicle.read(|v| {
            let fresh = v
                .speed_mps
                .filter(|s| s.is_fresh(Stamp::now(), SPEED_AGE_MS));
            fresh.map(|s| f64::from(s.value))
        });
        let route = self.route.get().and_then(|app| app());
        let mut apps = state.readings.keys().map(|(app, _)| *app);
        let first = apps.next();
        let two = apps.any(|app| Some(app) != first);
        let counts = |app: NavApp| route.map_or(!two, |route| route == app);
        let mut newest: Option<(Instant, Guidance)> = None;
        for ((app, _), reading) in &mut state.readings {
            let passed = now.duration_since(reading.counted_to).as_secs_f64();
            reading.counted_to = now;
            let way = speed.map(|s| s * passed);
            reading.driven_m = reading.driven_m.zip(way).map(|(a, b)| a + b);
            let age = now.duration_since(reading.at);
            let left = reading.guidance.counted_down(age, reading.driven_m);
            if let Some(left) = left
                && counts(*app)
                && newest.as_ref().is_none_or(|(at, _)| reading.at > *at)
            {
                newest = Some((reading.at, left));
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
    use serde_json::json;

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
        // Waze says nothing at a light, but it still has a route.
        turns.hear(&shown("com.waze", "a", "500 m", 60_000));
        turns.hear(&shown(MAPS, "m", "900 m", 0));
        assert_eq!(metres(&turns), None);

        use_route(Some(NavApp::Waze));
        assert_eq!(both(), (None, Some(500)));
        turns.hear(&shown(MAPS, "m", "900 m", 0));
        assert_eq!(metres(&turns), Some(500));
        turns.hear(&gone("a"));
        assert_eq!(metres(&turns), None, "a route that was given up");
        use_route(Some(NavApp::GoogleMaps));
        assert_eq!(both(), (Some(900), Some(900)));
        use_route(None);
        turns.hear(&gone("a"));
        assert_eq!(metres(&turns), Some(900));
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
