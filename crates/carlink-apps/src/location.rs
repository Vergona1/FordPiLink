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
use tokio::task::JoinHandle;

use crate::app_link::AppLink;
use crate::app_screen::AppScreen;
use crate::location_feed::{self, Feed, FeedClock, Motion, Serving, tpv_line};
use crate::waydroid::{AndroidHost, CompanionStart};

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

/// The longest pause between two attempts to link an app that has its position.
/// An older app never links, and each attempt is a call into the container.
const LINK_EVERY_MAX: Duration = Duration::from_secs(300);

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

/// What a call into the container has answered.
enum Answer {
    Installed(Result<bool, ServiceError>),
    Started(Result<CompanionStart, ServiceError>),
}

/// The helper app's side of the feed: is it there, was it started.
struct Companion {
    method: MockLocationMethod,
    host: Arc<dyn AndroidHost>,
    /// Where the app also has to connect; it gets the token when it is started.
    link: Option<Arc<AppLink>>,
    /// Pause before the token is handed over again.
    link_every: Duration,
    /// This version of the app never links.
    cannot_link: bool,
    /// The one call that is going on. It can take many seconds, and the
    /// positions must not wait for it.
    call: Option<JoinHandle<Answer>>,
    /// `None` until the container has answered once.
    installed: Option<bool>,
    /// When to look for the app; `None` once it was found.
    look_at: Option<Instant>,
    started: Option<Instant>,
    /// Since when the container is ready and no app is connected.
    alone_since: Option<Instant>,
    failure_logged: bool,
}

impl Companion {
    fn new(
        method: MockLocationMethod,
        host: Arc<dyn AndroidHost>,
        link: Option<Arc<AppLink>>,
    ) -> Self {
        Self {
            method,
            host,
            link,
            link_every: START_EVERY,
            cannot_link: false,
            call: None,
            installed: None,
            look_at: Some(Instant::now()),
            started: None,
            alone_since: None,
            failure_logged: false,
        }
    }

    /// The container is down: whatever was known about the app is void.
    fn container_gone(&mut self) {
        if let Some(call) = self.call.take() {
            call.abort();
        }
        self.look_at = Some(Instant::now());
        self.started = None;
        self.link_every = START_EVERY;
        self.cannot_link = false;
        self.alone_since = None;
    }

    /// Takes the answer of the last call, if it is there.
    async fn hear(&mut self) {
        let Some(call) = self.call.take_if(|c| c.is_finished()) else {
            return;
        };
        match call.await {
            Ok(Answer::Installed(answer)) => {
                self.look_at = match answer {
                    Ok(true) => None,
                    Ok(false) => Some(Instant::now() + INSTALLED_EVERY),
                    Err(_) => Some(Instant::now() + INSTALLED_RETRY),
                };
                match answer {
                    Ok(installed) => {
                        self.installed = Some(installed);
                        if !installed && self.method == MockLocationMethod::Companion {
                            tracing::warn!("the Android location helper is not installed");
                        }
                    }
                    Err(e) => {
                        self.installed.get_or_insert(false);
                        tracing::debug!(kind = e.kind(), "Android app list not read");
                    }
                }
            }
            Ok(Answer::Started(Ok(start))) => {
                self.failure_logged = false;
                self.cannot_link = start == CompanionStart::NoScreenService;
                tracing::info!("started the Android location helper");
            }
            Ok(Answer::Started(Err(e))) if !self.failure_logged => {
                self.failure_logged = true;
                tracing::warn!(
                    kind = e.kind(),
                    detail = e.message(),
                    "the Android location helper did not start"
                );
            }
            Ok(Answer::Started(Err(_))) => {}
            Err(_) => tracing::warn!("a call into the container broke off"),
        }
    }

    /// Looks for the app, starts its service when it is not connected, and
    /// returns the route for this second; `None` while it is not known whether
    /// the app is there. Never waits for the container.
    async fn step(&mut self, serving: Serving, watching: usize) -> Option<Route> {
        if self.method == MockLocationMethod::Shell {
            return Some(Route::Shell);
        }
        self.hear().await;
        let due = |at: Option<Instant>, every: Duration| at.is_none_or(|t| t.elapsed() >= every);
        if self.call.is_none() && self.look_at.is_some_and(|at| at <= Instant::now()) {
            let host = self.host.clone();
            self.call = Some(tokio::spawn(async move {
                Answer::Installed(host.companion_installed().await)
            }));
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
        // After a restart of the daemon the app finds the position by itself,
        // but its token is an old one. An app that cannot link is not asked
        // again until it was away: an update of it ends its connection.
        let linked = self.link.as_ref().is_none_or(|l| l.is_ready());
        if linked {
            self.link_every = START_EVERY;
        }
        let wants_token = !linked && !self.cannot_link && due(self.started, self.link_every);
        if self.installed == Some(true)
            && self.call.is_none()
            && (wants_start || wants_token)
            && let Some(ip) = serving.host()
        {
            if wants_token && self.started.is_some() {
                self.link_every = (self.link_every * 2).min(LINK_EVERY_MAX);
            }
            self.started = Some(Instant::now());
            let (host, link) = (self.host.clone(), self.link.clone());
            self.call = Some(tokio::spawn(async move {
                let token = link.as_ref().map(|l| l.token());
                Answer::Started(host.start_companion(ip, token).await)
            }));
        }
        let installed = self.installed?;
        let alone_for = self.alone_since.map(|t| t.elapsed()).unwrap_or_default();
        Some(route(self.method, installed, connected, alone_for))
    }
}

impl Drop for Companion {
    fn drop(&mut self) {
        if let Some(call) = &self.call {
            call.abort();
        }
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
    spawn_linked(host, vehicle, max_age_ms, method, None, stop);
}

/// [`spawn`], and the app gets the token of `link` when it is started. With
/// [`MockLocationMethod::Shell`] the app is never started, so it never links.
pub fn spawn_linked(
    host: Arc<dyn AndroidHost>,
    vehicle: VehicleBus,
    max_age_ms: u64,
    method: MockLocationMethod,
    link: Option<Arc<AppLink>>,
    stop: Shutdown,
) {
    let feed = (method != MockLocationMethod::Shell).then(|| {
        Feed::spawn(
            location_feed::bridge_address,
            location_feed::FEED_PORT,
            stop.clone(),
        )
    });
    let companion = Companion::new(method, host.clone(), link);
    tokio::spawn(run(host, vehicle, max_age_ms, companion, feed, stop));
}

async fn run(
    host: Arc<dyn AndroidHost>,
    vehicle: VehicleBus,
    max_age_ms: u64,
    mut companion: Companion,
    feed: Option<Feed>,
    mut stop: Shutdown,
) {
    let clock = FeedClock::start();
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
        let Some(route) = companion.step(serving, watching).await else {
            continue;
        };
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
        let helper = Companion::new(MockLocationMethod::Auto, host.clone(), None);
        tokio::spawn(run(host.clone(), vehicle, 60_000, helper, Some(feed), stop));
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
        let host = Arc::new(RecordingHost::with_companion());
        let helper = Companion::new(MockLocationMethod::Auto, host.clone(), None);
        tokio::spawn(run(
            host.clone(),
            vehicle.clone(),
            60_000,
            helper,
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

    /// Waits for the call that is going on.
    async fn answered(app: &Companion) {
        until("the container answers", || {
            app.call.as_ref().is_none_or(|c| c.is_finished())
        })
        .await;
    }

    #[tokio::test]
    async fn positions_go_on_while_the_app_is_started() {
        let (_link_handle, link_stop) = ShutdownHandle::new();
        let mask = Ipv4Addr::new(255, 0, 0, 0);
        let bridge = move || Some((Ipv4Addr::LOCALHOST, mask));
        // The app has its position, but it never links.
        let link = AppLink::spawn(bridge, 0, link_stop);
        let (feed, _handle) = loopback_feed();
        until("the server listens", || feed.serving() != Serving::Down).await;
        let Serving::On(addr) = feed.serving() else {
            panic!("not listening");
        };
        let mut app = BufReader::new(tokio::net::TcpStream::connect(addr).await.unwrap());
        app.get_mut()
            .write_all(b"?WATCH={\"enable\":true,\"json\":true}\n")
            .await
            .unwrap();
        until("the app watches", || feed.watching() > 0).await;
        let host = Arc::new(RecordingHost::with_companion());
        host.hang_companion();
        let vehicle = bus_at(30.0);
        let (_run_handle, stop) = ShutdownHandle::new();
        let helper = Companion::new(MockLocationMethod::Auto, host.clone(), Some(link));
        let feeding = run(
            host.clone(),
            vehicle.clone(),
            60_000,
            helper,
            Some(feed),
            stop,
        );
        tokio::spawn(feeding);
        until("the app is started", || !host.companion_starts().is_empty()).await;
        vehicle.apply(&reading_at(45.0));
        let mut line = String::new();
        while !line.contains("\"lat\":45.0") {
            line.clear();
            let read = tokio::time::timeout(Duration::from_secs(3), app.read_line(&mut line));
            assert!(read.await.unwrap().unwrap() > 0);
        }
        // The call still hangs, and there is only the one.
        assert_eq!(host.companion_starts().len(), 1);
    }

    #[tokio::test]
    async fn an_app_that_cannot_link_is_not_asked_again() {
        let (_handle, stop) = ShutdownHandle::new();
        let mask = Ipv4Addr::new(255, 0, 0, 0);
        let link = AppLink::spawn(move || Some((Ipv4Addr::LOCALHOST, mask)), 0, stop);
        let host = Arc::new(RecordingHost::with_companion());
        host.old_companion();
        let mut app = Companion::new(MockLocationMethod::Auto, host.clone(), Some(link));
        let serving = Serving::On("127.0.0.1:2947".parse().unwrap());
        for _ in 0..4 {
            app.step(serving, 1).await;
            answered(&app).await;
        }
        assert_eq!(host.companion_starts().len(), 1);
        app.started = Instant::now().checked_sub(LINK_EVERY_MAX);
        app.step(serving, 1).await;
        answered(&app).await;
        assert_eq!(host.companion_starts().len(), 1);
        // An update of the app ends its connection.
        app.step(serving, 0).await;
        answered(&app).await;
        assert_eq!(host.companion_starts().len(), 2);
        // Another container may have another version.
        app.container_gone();
        assert!(!app.cannot_link);
    }

    #[tokio::test]
    async fn the_app_is_looked_for_again_soon_while_android_starts() {
        let host = Arc::new(RecordingHost::with_companion());
        host.fail_app_list(1);
        let mut app = Companion::new(MockLocationMethod::Auto, host.clone(), None);
        let serving = Serving::On("127.0.0.1:2947".parse().unwrap());
        // The shell must not begin while the app may be there.
        assert_eq!(app.step(serving, 0).await, None);
        answered(&app).await;
        assert_eq!(app.step(serving, 0).await, Some(Route::Shell));
        let again = app.look_at.expect("another look is planned");
        assert!(again <= Instant::now() + INSTALLED_RETRY);
        app.look_at = Some(Instant::now());
        app.step(serving, 0).await;
        answered(&app).await;
        assert_eq!(app.step(serving, 0).await, Some(Route::Companion));
        answered(&app).await;
        assert_eq!(host.companion_starts().len(), 1);
        assert_eq!(app.look_at, None);
    }

    #[tokio::test]
    async fn an_app_that_has_its_position_still_gets_the_token() {
        let (_handle, stop) = ShutdownHandle::new();
        let mask = Ipv4Addr::new(255, 0, 0, 0);
        let link = AppLink::spawn(move || Some((Ipv4Addr::LOCALHOST, mask)), 0, stop);
        until("the link listens", || link.serving() != Serving::Down).await;
        let host = Arc::new(RecordingHost::with_companion());
        let mut app = Companion::new(MockLocationMethod::Auto, host.clone(), Some(link.clone()));
        let serving = Serving::On("127.0.0.1:2947".parse().unwrap());
        for _ in 0..3 {
            app.step(serving, 1).await;
            answered(&app).await;
        }
        let token = link.token().reveal().to_owned();
        assert_eq!(host.companion_tokens(), [Some(token.clone())]);
        // An app that does not link is asked less and less often.
        for pause in [60, 120, 240, 300, 300] {
            app.started = Instant::now().checked_sub(app.link_every);
            app.step(serving, 1).await;
            answered(&app).await;
            assert_eq!(app.link_every, Duration::from_secs(pause));
        }
        let starts = host.companion_starts().len();
        assert_eq!(starts, 6);
        // One that has linked is left alone.
        let Serving::On(addr) = link.serving() else {
            panic!("not listening");
        };
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let hello = format!("{{\"hello\":1,\"token\":\"{token}\"}}\n");
        stream.write_all(hello.as_bytes()).await.unwrap();
        until("the app is linked", || link.is_ready()).await;
        app.started = Instant::now().checked_sub(app.link_every);
        app.step(serving, 1).await;
        assert_eq!(host.companion_starts().len(), starts);
        assert_eq!(app.link_every, START_EVERY);
    }

    #[tokio::test]
    async fn without_the_app_the_shell_feeds_android() {
        let host = Arc::new(RecordingHost::ready());
        let vehicle = bus_at(31.0);
        let (_handle, stop) = ShutdownHandle::new();
        let helper = Companion::new(MockLocationMethod::Auto, host.clone(), None);
        tokio::spawn(run(host.clone(), vehicle, 60_000, helper, None, stop));
        until("the shell is used", || !host.located().is_empty()).await;
        assert_eq!(host.located()[0].lat, 31.0);
        assert!(host.companion_starts().is_empty());
    }
}
