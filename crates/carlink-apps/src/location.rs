//! Mock GPS for the Android container (spec 06 1.3.7).
//!
//! Google Maps shows "Searching for GPS" and Waze cannot route until Android
//! has a location. The car's own position (CarPlay iAP2 or gpsd, in the
//! vehicle state) is fed to Android on one of two routes:
//!
//! - **Companion** (option L1): our helper app in the container reads the
//!   position from [`crate::location_feed`], with speed and course, the moment
//!   the car reports it.
//! - **Shell** (option L2): `cmd location` through the root helper, once a second;
//!   position and accuracy only.
//!
//! `apps.waydroid.mock_location_method` picks the route. `auto` takes the
//! companion when it is installed and falls back to the shell when the app
//! does not connect. Only one route feeds Android at a time: both would own
//! the same `gps` test provider.
//!
//! When the car reports no fresh position for a moment, the last fix is
//! repeated for a short while, so a stationary car keeps its marker.

use std::sync::Arc;
use std::time::{Duration, Instant};

use carlink_core::ServiceError;
use carlink_core::config::MockLocationMethod;
use carlink_core::nav::GeoPoint;
use carlink_core::shutdown::Shutdown;
use carlink_core::time::Stamp;
use carlink_core::vehicle::{VehicleBus, VehicleState};

use crate::location_feed::{self, Feed, FeedClock, Motion, Serving, tpv_line};
use crate::waydroid::AndroidHost;

/// Time between two fixes when the car reports no new one.
pub const FIX_INTERVAL: Duration = Duration::from_secs(1);

/// The last fix is repeated for this long when the car reports nothing new.
pub const REPEAT_FOR: Duration = Duration::from_secs(30);

/// Accuracy used when the car does not report one, metres.
pub const DEFAULT_ACCURACY_M: f64 = 10.0;

/// With `auto`, the shell takes over when the app has not been connected for
/// this long. Its own longest pause between two attempts is 15 s.
pub const COMPANION_GRACE: Duration = Duration::from_secs(45);

/// Pause between two attempts to start the app's service.
const START_EVERY: Duration = Duration::from_secs(30);

/// How often a container without the app is asked for it again.
const INSTALLED_EVERY: Duration = Duration::from_secs(300);

/// Pause after the container could not say which apps it has: it reports
/// itself as running well before Android has started.
const INSTALLED_RETRY: Duration = Duration::from_secs(10);

/// What to send this second. A fresh car position wins; otherwise the last
/// fix repeats for [`REPEAT_FOR`], without the motion that was measured then;
/// otherwise nothing is sent.
pub fn fix_to_send(
    fresh: Option<Motion>,
    last: Option<(Motion, Instant)>,
    now: Instant,
) -> Option<Motion> {
    if fresh.is_some() {
        return fresh;
    }
    last.filter(|(_, at)| now.duration_since(*at) < REPEAT_FOR)
        .map(|(fix, _)| Motion {
            speed_mps: None,
            heading_deg: None,
            ..fix
        })
}

/// Accuracy for a fix, falling back to [`DEFAULT_ACCURACY_M`].
pub fn accuracy_or_default(accuracy_m: Option<f32>) -> f64 {
    accuracy_m
        .filter(|a| a.is_finite() && *a > 0.0)
        .map(f64::from)
        .unwrap_or(DEFAULT_ACCURACY_M)
}

/// The car's position and motion, as far as each is fresh.
fn motion_of(s: &VehicleState, now: Stamp, max_age_ms: u64) -> Option<Motion> {
    let fix = s
        .position
        .filter(|p| p.is_fresh(now, max_age_ms) && p.value.quality.is_valid())?
        .value;
    Some(Motion {
        lat: fix.point.lat,
        lon: fix.point.lon,
        accuracy_m: accuracy_or_default(fix.accuracy_m),
        altitude_m: fix.altitude_m.map(f64::from),
        speed_mps: s
            .speed_mps
            .filter(|v| v.is_fresh(now, max_age_ms))
            .map(|v| f64::from(v.value)),
        heading_deg: s
            .heading_deg
            .filter(|v| v.is_fresh(now, max_age_ms))
            .map(|v| f64::from(v.value)),
    })
}

/// Who feeds Android.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// The helper app.
    Companion,
    /// `cmd location` through the root helper.
    Shell,
}

/// Picks the route. `connected` is `None` when that cannot be known, because
/// another program (gpsd) serves the app. `alone_for` is how long the
/// container has been ready without a connected app.
pub fn route(
    method: MockLocationMethod,
    installed: bool,
    connected: Option<bool>,
    alone_for: Duration,
) -> Route {
    match method {
        MockLocationMethod::Shell => Route::Shell,
        MockLocationMethod::Companion => Route::Companion,
        MockLocationMethod::Auto if !installed => Route::Shell,
        MockLocationMethod::Auto => match connected {
            Some(false) if alone_for >= COMPANION_GRACE => Route::Shell,
            _ => Route::Companion,
        },
    }
}

/// The helper app's side of the feed: is it there, was it started.
struct Companion {
    method: MockLocationMethod,
    host: Arc<dyn AndroidHost>,
    installed: bool,
    /// When to look for the app; `None` once it was found.
    look_at: Option<Instant>,
    started: Option<Instant>,
    /// Since when the container is ready and no app is connected.
    alone_since: Option<Instant>,
    failure_logged: bool,
}

impl Companion {
    fn new(method: MockLocationMethod, host: Arc<dyn AndroidHost>) -> Self {
        Self {
            method,
            host,
            installed: false,
            look_at: Some(Instant::now()),
            started: None,
            alone_since: None,
            failure_logged: false,
        }
    }

    /// The container is down: whatever was known about the app is void.
    fn container_gone(&mut self) {
        self.look_at = Some(Instant::now());
        self.started = None;
        self.alone_since = None;
    }

    /// Looks for the app, starts its service when it is not connected, and
    /// returns the route for this second.
    async fn step(&mut self, serving: Serving, watching: usize) -> Route {
        if self.method == MockLocationMethod::Shell {
            return Route::Shell;
        }
        let due = |at: Option<Instant>, every: Duration| at.is_none_or(|t| t.elapsed() >= every);
        if self.look_at.is_some_and(|at| at <= Instant::now()) {
            let answer = self.host.companion_installed().await;
            self.look_at = match answer {
                Ok(true) => None,
                Ok(false) => Some(Instant::now() + INSTALLED_EVERY),
                Err(_) => Some(Instant::now() + INSTALLED_RETRY),
            };
            match answer {
                Ok(installed) => {
                    self.installed = installed;
                    if !installed && self.method == MockLocationMethod::Companion {
                        tracing::warn!("the Android location helper is not installed");
                    }
                }
                Err(e) => tracing::debug!(kind = e.kind(), "Android app list not read"),
            }
        }
        let connected = match serving {
            Serving::Taken(_) => None,
            _ => Some(watching > 0),
        };
        if connected == Some(true) {
            self.alone_since = None;
        } else {
            let alone = self.alone_since.get_or_insert_with(Instant::now);
            tracing::trace!(alone_s = alone.elapsed().as_secs(), "no location helper");
        }
        // Behind a foreign gpsd one successful start has to do.
        let wants_start = match connected {
            Some(connected) => !connected && due(self.started, START_EVERY),
            None => self.started.is_none(),
        };
        if self.installed
            && wants_start
            && let Some(ip) = serving.host()
        {
            self.started = Some(Instant::now());
            match self.host.start_companion(ip).await {
                Ok(()) => {
                    self.failure_logged = false;
                    tracing::info!(%ip, "started the Android location helper");
                }
                Err(e) if !self.failure_logged => {
                    self.failure_logged = true;
                    tracing::warn!(
                        kind = e.kind(),
                        detail = e.message(),
                        "the Android location helper did not start"
                    );
                }
                Err(_) => {}
            }
        }
        let alone_for = self.alone_since.map(|t| t.elapsed()).unwrap_or_default();
        route(self.method, self.installed, connected, alone_for)
    }
}

/// Sends fixes with `cmd location` and logs the first answer of each kind.
struct ShellRoute {
    host: Arc<dyn AndroidHost>,
    reply_logged: bool,
    error_logged: bool,
}

impl ShellRoute {
    async fn send(&mut self, fix: &Motion) {
        let point = GeoPoint::new(fix.lat, fix.lon);
        match self.host.set_location(point, fix.accuracy_m).await {
            Ok(reply) => {
                // A later refusal (session restart) is logged again.
                self.error_logged = false;
                if !self.reply_logged {
                    self.reply_logged = true;
                    let first = reply.lines().next().unwrap_or("").trim();
                    tracing::info!(reply = first, "Android accepted the mock location");
                }
            }
            // First contact: the `cmd location` syntax is UNCONFIRMED, so
            // Android's own reply goes to the log once at `warn`.
            Err(e) if !self.error_logged && matches!(e, ServiceError::Backend(_)) => {
                self.error_logged = true;
                tracing::warn!(
                    kind = e.kind(),
                    detail = e.message(),
                    "Android refused the mock location"
                );
            }
            Err(e) => tracing::debug!(kind = e.kind(), "mock location not sent"),
        }
    }
}

/// Starts the once-a-second feed. Stops at shutdown.
pub fn spawn(
    host: Arc<dyn AndroidHost>,
    vehicle: VehicleBus,
    max_age_ms: u64,
    method: MockLocationMethod,
    stop: Shutdown,
) {
    let feed = (method != MockLocationMethod::Shell).then(|| {
        Feed::spawn(
            location_feed::bridge_address,
            location_feed::FEED_PORT,
            stop.clone(),
        )
    });
    tokio::spawn(run(host, vehicle, max_age_ms, method, feed, stop));
}

async fn run(
    host: Arc<dyn AndroidHost>,
    vehicle: VehicleBus,
    max_age_ms: u64,
    method: MockLocationMethod,
    feed: Option<Feed>,
    mut stop: Shutdown,
) {
    let clock = FeedClock::start();
    let mut companion = Companion::new(method, host.clone());
    let mut shell = ShellRoute {
        host: host.clone(),
        reply_logged: false,
        error_logged: false,
    };
    let mut last: Option<(Motion, Instant)> = None;
    let mut used: Option<Route> = None;
    let mut news = vehicle.subscribe();
    let mut sent = None;
    let mut tick = tokio::time::interval(FIX_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.wait() => break,
            _ = tick.tick() => {}
            // The app gets a new position at once: a second is 30 m on a highway,
            // which is the difference between before and after a turn.
            Ok(()) = news.changed(), if feed.is_some() => {
                let now = Stamp::now();
                let (at, fresh) = {
                    let state = news.borrow_and_update();
                    (state.position.map(|p| p.at), motion_of(&state, now, max_age_ms))
                };
                if let (Some(feed), Some(fresh)) = (&feed, fresh)
                    && sent != Some((at, fresh))
                {
                    sent = Some((at, fresh));
                    last = Some((fresh, Instant::now()));
                    feed.send(tpv_line(Some(&fresh), clock.now_ms()));
                }
                continue;
            }
        }
        let now = Stamp::now();
        let fresh = vehicle.read(|s| motion_of(s, now, max_age_ms));
        if let Some(fresh) = fresh {
            last = Some((fresh, Instant::now()));
        }
        let fix = fix_to_send(fresh, last, Instant::now());
        // A connected app gets its line whatever the container state says.
        if let Some(feed) = &feed {
            feed.send(tpv_line(fix.as_ref(), clock.now_ms()));
        }
        if !host.is_ready().await {
            companion.container_gone();
            continue;
        }
        let (serving, watching) = feed
            .as_ref()
            .map_or((Serving::Down, 0), |f| (f.serving(), f.watching()));
        let route = companion.step(serving, watching).await;
        if used.replace(route) != Some(route) {
            tracing::info!(?route, "mock location route");
        }
        if route == Route::Shell
            && let Some(fix) = &fix
        {
            shell.send(fix).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::RecordingHost;
    use carlink_core::ShutdownHandle;
    use carlink_core::vehicle::{
        DataSource, FixQuality, GeoFix, Sourced, VehicleReading, VehicleSample,
    };
    use std::net::Ipv4Addr;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn fix(lat: f64) -> Motion {
        Motion {
            lat,
            lon: -97.0,
            accuracy_m: 5.0,
            altitude_m: None,
            speed_mps: None,
            heading_deg: None,
        }
    }

    #[test]
    fn fresh_fix_wins_and_is_sent() {
        let t0 = Instant::now();
        assert_eq!(fix_to_send(Some(fix(30.0)), None, t0), Some(fix(30.0)));
        assert_eq!(
            fix_to_send(Some(fix(31.0)), Some((fix(30.0), t0)), t0),
            Some(fix(31.0))
        );
    }

    #[test]
    fn last_fix_repeats_then_stops() {
        let t0 = Instant::now();
        let moving = Motion {
            speed_mps: Some(20.0),
            heading_deg: Some(90.0),
            ..fix(30.0)
        };
        let last = Some((moving, t0));
        // A repeated position does not claim a speed that is no longer known.
        assert_eq!(
            fix_to_send(None, last, t0 + Duration::from_secs(10)),
            Some(fix(30.0))
        );
        assert_eq!(fix_to_send(None, last, t0 + REPEAT_FOR), None);
        assert_eq!(fix_to_send(None, None, t0), None);
    }

    #[test]
    fn accuracy_falls_back_when_missing_or_bad() {
        assert_eq!(accuracy_or_default(None), DEFAULT_ACCURACY_M);
        assert_eq!(accuracy_or_default(Some(0.0)), DEFAULT_ACCURACY_M);
        assert_eq!(accuracy_or_default(Some(f32::NAN)), DEFAULT_ACCURACY_M);
        assert_eq!(accuracy_or_default(Some(3.5)), 3.5);
    }

    fn parked_at(lat: f64, now: Stamp) -> VehicleState {
        let point = GeoPoint::new(lat, -97.0);
        VehicleState {
            position: Some(Sourced::new(
                GeoFix::new(point, FixQuality::Gps),
                DataSource::Gpsd,
                now,
            )),
            speed_mps: Some(Sourced::new(3.0, DataSource::Gpsd, now)),
            ..VehicleState::default()
        }
    }

    #[test]
    fn only_fresh_values_are_reported() {
        let then = Stamp::new(10_000, 0);
        let mut state = parked_at(30.0, then);
        state.heading_deg = Some(Sourced::new(90.0, DataSource::Gpsd, Stamp::new(1, 0)));
        let motion = motion_of(&state, then, 5_000).unwrap();
        assert_eq!(motion.speed_mps, Some(3.0));
        assert_eq!(motion.heading_deg, None, "the old course is left out");
        assert_eq!(motion_of(&state, Stamp::new(20_000, 0), 5_000), None);
        if let Some(p) = state.position.as_mut() {
            p.value.quality = FixQuality::None;
        }
        assert_eq!(motion_of(&state, then, 5_000), None);
    }

    #[test]
    fn auto_prefers_the_app_and_falls_back_to_the_shell() {
        use MockLocationMethod::{Auto, Companion, Shell};
        let (zero, long) = (Duration::ZERO, COMPANION_GRACE);
        assert_eq!(route(Auto, false, Some(false), zero), Route::Shell);
        assert_eq!(route(Auto, true, Some(false), zero), Route::Companion);
        assert_eq!(route(Auto, true, Some(false), long), Route::Shell);
        assert_eq!(route(Auto, true, Some(true), long), Route::Companion);
        assert_eq!(route(Auto, true, None, long), Route::Companion);
        // A fixed method is never left.
        assert_eq!(route(Companion, false, Some(false), long), Route::Companion);
        assert_eq!(route(Shell, true, Some(true), zero), Route::Shell);
    }

    /// A loopback position server, and the handle that keeps it running.
    fn loopback_feed() -> (Feed, ShutdownHandle) {
        let (handle, stop) = ShutdownHandle::new();
        let mask = Ipv4Addr::new(255, 0, 0, 0);
        let feed = Feed::spawn(move || Some((Ipv4Addr::LOCALHOST, mask)), 0, stop);
        (feed, handle)
    }

    /// The bus of a car that stands at `lat`.
    fn bus_at(lat: f64) -> VehicleBus {
        let bus = VehicleBus::new(5_000);
        bus.apply(&reading_at(lat));
        bus
    }

    fn reading_at(lat: f64) -> VehicleReading {
        let fix = GeoFix::new(GeoPoint::new(lat, -97.0), FixQuality::Gps);
        VehicleReading::now(DataSource::Gpsd, VehicleSample::Position(fix))
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        for _ in 0..800 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out: {what}");
    }

    #[tokio::test]
    async fn an_installed_app_is_started_and_fed_instead_of_the_shell() {
        let host = Arc::new(RecordingHost::with_companion());
        let (feed, _handle) = loopback_feed();
        until("the server listens", || feed.serving() != Serving::Down).await;
        let Serving::On(addr) = feed.serving() else {
            panic!("not listening");
        };
        let vehicle = bus_at(30.0);
        let (_run_handle, stop) = ShutdownHandle::new();
        tokio::spawn(run(
            host.clone(),
            vehicle,
            60_000,
            MockLocationMethod::Auto,
            Some(feed),
            stop,
        ));
        until("the app is started", || !host.companion_starts().is_empty()).await;
        assert_eq!(host.companion_starts()[0], Ipv4Addr::LOCALHOST);
        // The app connects and gets the position; the shell stays unused.
        let mut app = BufReader::new(tokio::net::TcpStream::connect(addr).await.unwrap());
        app.get_mut()
            .write_all(b"?WATCH={\"enable\":true,\"json\":true}\n")
            .await
            .unwrap();
        let mut line = String::new();
        while !line.contains("\"TPV\"") {
            line.clear();
            let read = tokio::time::timeout(Duration::from_secs(5), app.read_line(&mut line));
            assert!(read.await.unwrap().unwrap() > 0);
        }
        assert!(line.contains("\"lat\":30.0"), "{line}");
        assert!(host.located().is_empty());
    }

    #[tokio::test]
    async fn a_new_position_reaches_the_app_at_once() {
        let (feed, _handle) = loopback_feed();
        until("the server listens", || feed.serving() != Serving::Down).await;
        let Serving::On(addr) = feed.serving() else {
            panic!("not listening");
        };
        let vehicle = bus_at(30.0);
        let (_run_handle, stop) = ShutdownHandle::new();
        tokio::spawn(run(
            Arc::new(RecordingHost::with_companion()),
            vehicle.clone(),
            60_000,
            MockLocationMethod::Auto,
            Some(feed),
            stop,
        ));
        let mut app = BufReader::new(tokio::net::TcpStream::connect(addr).await.unwrap());
        app.get_mut()
            .write_all(b"?WATCH={\"enable\":true,\"json\":true}\n")
            .await
            .unwrap();
        let mut line = String::new();
        while !line.contains("\"lat\":30.0") {
            line.clear();
            assert!(app.read_line(&mut line).await.unwrap() > 0);
        }
        // Three positions within one interval all arrive.
        let started = Instant::now();
        for lat in [40.0, 41.0, 42.0] {
            vehicle.apply(&reading_at(lat));
            while !line.contains(&format!("\"lat\":{lat:.1}")) {
                line.clear();
                assert!(app.read_line(&mut line).await.unwrap() > 0);
            }
        }
        assert!(started.elapsed() < FIX_INTERVAL, "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn the_app_is_looked_for_again_soon_while_android_starts() {
        let host = Arc::new(RecordingHost::with_companion());
        host.fail_app_list(1);
        let mut app = Companion::new(MockLocationMethod::Auto, host.clone());
        let serving = Serving::On("127.0.0.1:2947".parse().unwrap());
        assert_eq!(app.step(serving, 0).await, Route::Shell);
        let again = app.look_at.expect("another look is planned");
        assert!(again <= Instant::now() + INSTALLED_RETRY);
        app.look_at = Some(Instant::now());
        assert_eq!(app.step(serving, 0).await, Route::Companion);
        assert_eq!(host.companion_starts().len(), 1);
        assert_eq!(app.look_at, None);
    }

    #[tokio::test]
    async fn without_the_app_the_shell_feeds_android() {
        let host = Arc::new(RecordingHost::ready());
        let vehicle = bus_at(31.0);
        let (_handle, stop) = ShutdownHandle::new();
        tokio::spawn(run(
            host.clone(),
            vehicle,
            60_000,
            MockLocationMethod::Auto,
            None,
            stop,
        ));
        until("the shell is used", || !host.located().is_empty()).await;
        assert_eq!(host.located()[0].lat, 31.0);
        assert!(host.companion_starts().is_empty());
    }
}
