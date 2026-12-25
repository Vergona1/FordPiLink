//! Mock GPS for the Android container (spec 06 1.3.7).
//!
//! Google Maps shows "Searching for GPS" and Waze cannot route until Android
//! has a location. The car's own position (CarPlay iAP2 or gpsd, in the
//! vehicle state) is fed to Android on one of two routes:
//!
//! - **Companion** (option L1): our helper app in the container reads the
//!   position from [`crate::location_feed`], with speed and course.
//! - **Shell** (option L2): `cmd location` through the root helper, once a second;
//!   position and accuracy only.
//!
//! `apps.waydroid.mock_location_method` picks the route. `auto` takes the
//! companion when it is installed and falls back to the shell when the app
//! does not connect. Only one route feeds Android at a time: both would own
//! the same `gps` test provider.
//!
//! The car reports every 0.6 s, unevenly, and each position is almost a second
//! old. So Android gets positions computed for the moment they are sent, at an
//! even pace (see [`smooth`]). With `apps.waydroid.smooth_location` off it gets
//! each report as it comes, and for a short while the last one again when no new
//! one comes.
//!
//! The car tells its course only while it moves. A position without one gets the
//! direction of the last move, and backing up does not turn it round (see `heading.rs`).
//!
//! The positions, the look at the container and the calls of the shell route are
//! tasks of their own: a container that answers slowly holds up no position.

mod heading;
pub mod smooth;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use carlink_core::ServiceError;
use carlink_core::config::{Config, MockLocationMethod};
use carlink_core::nav::GeoPoint;
use carlink_core::shutdown::Shutdown;
use carlink_core::time::{Stamp, mono_ms};
use carlink_core::vehicle::{DataSource, Epoch, EpochReceiver, VehicleBus, VehicleState};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::MissedTickBehavior;

use crate::app_link::AppLink;
use crate::app_screen::AppScreen;
use crate::location_feed::{self, Feed, FeedClock, Motion, Serving, tpv_line};
use crate::waydroid::{AndroidHost, CompanionStart};
use heading::HeldHeading;
use smooth::Smoother;

/// An older gear is not believed: the car may have been shifted since.
const GEAR_MAX_AGE_MS: u64 = 3_000;
/// Time between two looks at the container, and between two fixes when the car
/// reports no new one and nothing is smoothed.
pub const FIX_INTERVAL: Duration = Duration::from_secs(1);

/// The last fix is repeated for this long when the car reports nothing new.
pub const REPEAT_FOR: Duration = Duration::from_secs(30);

/// The shell gets the first position after this pause. That is one a second at
/// every pace, although the positions come a few milliseconds early or late.
const SHELL_EVERY: Duration = Duration::from_millis(900);

/// The fastest report of this long tells how far the reports are behind.
const PUNCTUAL_OVER_MS: u64 = 60_000;

/// When the GPS time and our clock move apart by more than this, one was set.
const CLOCK_SET_MS: u128 = 5_000;

/// Accuracy used when the car does not report one, metres.
pub const DEFAULT_ACCURACY_M: f64 = 10.0;

/// Without a position from the car a bend of the road stays unseen, so the
/// accuracy gets worse by this part of the way driven.
const BLIND_ERROR: f64 = 0.2;

/// With `auto`, the shell takes over when the app has not been connected for
/// this long. Its own longest pause between two attempts is 15 s.
pub const COMPANION_GRACE: Duration = Duration::from_secs(45);

/// Pause between two attempts to start the app's service.
const START_EVERY: Duration = Duration::from_secs(30);

/// The pauses after the first attempts that failed. While Android starts, it takes
/// no service yet.
const START_AGAIN: [Duration; 4] = [
    Duration::from_secs(3),
    Duration::from_secs(3),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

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
/// container has been ready without a connected app; `None` when no app has been
/// connected since it started. Then nothing is lost by using the shell until one is.
pub fn route(
    method: MockLocationMethod,
    installed: bool,
    connected: Option<bool>,
    alone_for: Option<Duration>,
) -> Route {
    match method {
        MockLocationMethod::Shell => Route::Shell,
        MockLocationMethod::Companion => Route::Companion,
        MockLocationMethod::Auto if !installed => Route::Shell,
        MockLocationMethod::Auto => match connected {
            Some(false) if alone_for.is_none_or(|t| t >= COMPANION_GRACE) => Route::Shell,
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
    /// Starts that failed since the last one that worked.
    failures: usize,
    /// An app was connected since the container started.
    seen: bool,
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
            failures: 0,
            seen: false,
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
        self.failures = 0;
        self.seen = false;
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
                self.failures = 0;
                self.cannot_link = start == CompanionStart::NoScreenService;
                tracing::info!("started the Android location helper");
            }
            Ok(Answer::Started(Err(e))) => {
                self.failures += 1;
                // Counted from the answer: a call can take longer than the pause.
                self.started = Some(Instant::now());
                if !self.failure_logged {
                    self.failure_logged = true;
                    tracing::warn!(
                        kind = e.kind(),
                        detail = e.message(),
                        "the Android location helper did not start"
                    );
                }
            }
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
            self.seen = true;
        } else {
            let alone = self.alone_since.get_or_insert_with(Instant::now);
            tracing::trace!(alone_s = alone.elapsed().as_secs(), "no location helper");
        }
        let start_every = match self.failures {
            0 => START_EVERY,
            n => START_AGAIN.get(n - 1).copied().unwrap_or(START_EVERY),
        };
        // Behind a foreign gpsd one successful start has to do.
        let wants_start = match connected {
            Some(connected) => !connected && due(self.started, start_every),
            None if self.failures > 0 => due(self.started, start_every),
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
        let alone = self.alone_since.map(|t| t.elapsed()).unwrap_or_default();
        let alone_for = self.seen.then_some(alone);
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

/// How the positions are computed between the reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Smooth {
    /// Positions per second.
    pub hz: u8,
    /// How old a position of the car is when it reaches us, ms.
    pub car_delay_ms: u32,
}

/// What the feed takes from the configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// The way into Android.
    pub method: MockLocationMethod,
    /// A value older than this is not sent; only without `smooth`.
    pub max_age_ms: u64,
    /// `None` sends each report as it comes.
    pub smooth: Option<Smooth>,
}

impl Options {
    /// The options in `cfg`.
    pub fn from_config(cfg: &Config) -> Self {
        let android = &cfg.apps.waydroid;
        Self {
            method: android.mock_location_method,
            max_age_ms: cfg.vehicle.max_age_ms,
            smooth: android.smooth_location.then_some(Smooth {
                hz: android.location_hz,
                car_delay_ms: android.car_position_delay_ms,
            }),
        }
    }
}

/// Starts the feed. It stops at shutdown. The app gets the token of `link` when it
/// is started. With [`MockLocationMethod::Shell`] the app is never started, so it
/// never links. `heading_file` keeps the direction of the car over a start.
pub fn spawn(
    host: Arc<dyn AndroidHost>,
    vehicle: VehicleBus,
    options: Options,
    link: Option<Arc<AppLink>>,
    heading_file: Option<PathBuf>,
    stop: Shutdown,
) {
    let feed = (options.method != MockLocationMethod::Shell).then(|| {
        Feed::spawn(
            location_feed::bridge_address,
            location_feed::FEED_PORT,
            stop.clone(),
        )
    });
    let companion = Companion::new(options.method, host.clone(), link);
    tokio::spawn(async move {
        let read = tokio::task::spawn_blocking(|| HeldHeading::new(heading_file)).await;
        let held = read.unwrap_or_default();
        run(host, vehicle, options, companion, feed, held, stop).await;
    });
}

async fn run(
    host: Arc<dyn AndroidHost>,
    vehicle: VehicleBus,
    options: Options,
    companion: Companion,
    feed: Option<Feed>,
    held: HeldHeading,
    mut stop: Shutdown,
) {
    let feed = feed.map(Arc::new);
    let (fixes, new_fixes) = watch::channel(None);
    let (route, routes) = watch::channel(None);
    let output = Output {
        feed: feed.clone(),
        fixes,
        clock: FeedClock::start(),
        held,
        vehicle: vehicle.clone(),
    };
    // Dropped at the end of this function, and the tasks with it.
    let mut parts = JoinSet::new();
    match options.smooth {
        Some(smooth) => parts.spawn(send_evenly(vehicle.epochs(), smooth, output)),
        None => parts.spawn(send_reports(vehicle, options.max_age_ms, output)),
    };
    parts.spawn(feed_shell(host.clone(), new_fixes, routes));
    parts.spawn(watch_container(host, companion, feed, route));
    stop.wait().await;
}

/// Where the positions go.
struct Output {
    /// The helper app.
    feed: Option<Arc<Feed>>,
    /// The shell route.
    fixes: watch::Sender<Option<Motion>>,
    clock: FeedClock,
    held: HeldHeading,
    /// Knows the gear.
    vehicle: VehicleBus,
}

impl Output {
    fn send(&mut self, mut fix: Option<Motion>) {
        if let Some(fix) = &mut fix {
            let now = Stamp::now();
            let gear = self
                .vehicle
                .read(|s| s.gear.filter(|g| g.is_fresh(now, GEAR_MAX_AGE_MS)));
            self.held.fill(fix, gear.map(|g| g.value));
            if let Some((file, heading)) = self.held.take_due(fix) {
                tokio::task::spawn_blocking(move || heading::write(&file, heading));
            }
        }
        // A connected app gets its line whatever the container state says.
        if let Some(feed) = &self.feed {
            feed.send(tpv_line(fix.as_ref(), self.clock.now_ms()));
        }
        self.fixes.send_replace(fix);
    }
}

/// Sends the position of the present moment at an even pace.
async fn send_evenly(mut epochs: EpochReceiver, smooth: Smooth, mut output: Output) {
    // The clock of the reports, counted by the timer that paces the positions.
    let (began, began_ms) = (tokio::time::Instant::now(), mono_ms());
    let mut track = LiveTrack::new(smooth.car_delay_ms);
    let every = Duration::from_secs(1) / u32::from(smooth.hz.clamp(1, 5));
    let mut tick = tokio::time::interval(every);
    // After a pause the pace goes on; what was missed is not sent in a burst.
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        while let Some(epoch) = epochs.try_next() {
            track.take(&epoch);
        }
        let passed = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
        output.send(track.position_at(began_ms.saturating_add(passed)));
    }
}

/// Sends each report as it comes, and once a second the last one.
async fn send_reports(vehicle: VehicleBus, max_age_ms: u64, mut output: Output) {
    let mut last: Option<(Motion, Instant)> = None;
    let mut news = vehicle.subscribe();
    let mut sent = None;
    let mut tick = tokio::time::interval(FIX_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            // The app gets a new position at once: a second is 30 m on a highway,
            // which is the difference between before and after a turn.
            Ok(()) = news.changed(), if output.feed.is_some() => {
                let now = Stamp::now();
                let (at, fresh) = {
                    let state = news.borrow_and_update();
                    (state.position.map(|p| p.at), motion_of(&state, now, max_age_ms))
                };
                if let Some(fresh) = fresh
                    && sent != Some((at, fresh))
                {
                    sent = Some((at, fresh));
                    last = Some((fresh, Instant::now()));
                    output.send(Some(fresh));
                }
                continue;
            }
        }
        let now = Stamp::now();
        let fresh = vehicle.read(|s| motion_of(s, now, max_age_ms));
        if let Some(fresh) = fresh {
            last = Some((fresh, Instant::now()));
        }
        output.send(fix_to_send(fresh, last, Instant::now()));
    }
}

/// Once a second: is the container up, is the app there, which route is used.
async fn watch_container(
    host: Arc<dyn AndroidHost>,
    mut companion: Companion,
    feed: Option<Arc<Feed>>,
    current: watch::Sender<Option<Route>>,
) {
    let mut used: Option<Route> = None;
    let mut tick = tokio::time::interval(FIX_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if !host.is_ready().await {
            companion.container_gone();
            current.send_replace(None);
            continue;
        }
        let (serving, watching) = feed
            .as_ref()
            .map_or((Serving::Down, 0), |f| (f.serving(), f.watching()));
        let next = companion.step(serving, watching).await;
        current.send_replace(next);
        if let Some(route) = next
            && used.replace(route) != next
        {
            tracing::info!(?route, "mock location route");
        }
    }
}

/// Gives the shell the newest position once a second while it is the route. A
/// slow call delays only the next one.
async fn feed_shell(
    host: Arc<dyn AndroidHost>,
    mut fixes: watch::Receiver<Option<Motion>>,
    route: watch::Receiver<Option<Route>>,
) {
    let mut shell = ShellRoute {
        host,
        reply_logged: false,
        error_logged: false,
    };
    let mut sent: Option<tokio::time::Instant> = None;
    while fixes.changed().await.is_ok() {
        let fix = *fixes.borrow_and_update();
        let wanted = *route.borrow() == Some(Route::Shell);
        if let Some(fix) = fix
            && wanted
            && sent.is_none_or(|at| at.elapsed() >= SHELL_EVERY)
        {
            sent = Some(tokio::time::Instant::now());
            shell.send(&fix).await;
        }
    }
}

/// How far the GPS time of a source is behind our clock when its report arrives.
/// The fastest report counts: the others were held up on the way.
#[derive(Debug, Default)]
struct Lag {
    /// Arrival, and arrival minus GPS time.
    seen: VecDeque<(u64, i128)>,
}

impl Lag {
    fn add(&mut self, epoch: &Epoch) {
        let arrived = epoch.arrived.mono_ms;
        let lag = i128::from(arrived) - i128::from(epoch.gps_ms);
        if self
            .lowest()
            .is_some_and(|low| low.abs_diff(lag) > CLOCK_SET_MS)
        {
            self.seen.clear();
        }
        self.seen
            .retain(|(at, _)| arrived.saturating_sub(*at) <= PUNCTUAL_OVER_MS);
        self.seen.push_back((arrived, lag));
    }

    fn lowest(&self) -> Option<i128> {
        self.seen.iter().map(|(_, lag)| *lag).min()
    }
}

/// The smoothed position on our own clock.
#[derive(Debug)]
struct LiveTrack {
    smoother: Smoother,
    car_delay_ms: u32,
    car: Lag,
    gpsd: Lag,
    /// Who reported the last position.
    source: Option<DataSource>,
}

impl LiveTrack {
    fn new(car_delay_ms: u32) -> Self {
        Self {
            smoother: Smoother::new(),
            car_delay_ms,
            car: Lag::default(),
            gpsd: Lag::default(),
            source: None,
        }
    }

    fn take(&mut self, epoch: &Epoch) {
        if epoch.position.is_some() {
            self.source = Some(epoch.source);
        }
        match epoch.source {
            DataSource::Gpsd => self.gpsd.add(epoch),
            _ => self.car.add(epoch),
        }
        self.smoother.update(epoch);
    }

    /// Where the car is at `now_ms` of the process clock.
    fn position_at(&self, now_ms: u64) -> Option<Motion> {
        // gpsd passes a position on at once; the car holds it back.
        let (lag, delay_ms) = match self.source? {
            DataSource::Gpsd => (&self.gpsd, 0),
            _ => (&self.car, self.car_delay_ms),
        };
        let gps_ms = i128::from(now_ms) - lag.lowest()? + i128::from(delay_ms);
        let now = self.smoother.predict(u64::try_from(gps_ms).ok()?)?;
        Some(Motion {
            lat: now.point.lat,
            lon: now.point.lon,
            accuracy_m: accuracy_or_default(now.accuracy_m) + BLIND_ERROR * now.blind_m,
            altitude_m: now.altitude_m.map(f64::from),
            speed_mps: now.speed_mps,
            heading_deg: now.heading_deg,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_link::LinkToken;
    use crate::testkit::RecordingHost;
    use crate::waydroid::AndroidKey;
    use carlink_core::ShutdownHandle;
    use carlink_core::nav::NavApp;
    use carlink_core::vehicle::{
        DataSource, FixQuality, GeoFix, Sourced, VehicleReading, VehicleSample,
    };
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// Each report as it comes.
    const AS_REPORTED: Options = Options {
        method: MockLocationMethod::Auto,
        max_age_ms: 60_000,
        smooth: None,
    };

    /// So many positions per second.
    const fn smoothed(hz: u8) -> Options {
        Options {
            smooth: Some(Smooth {
                hz,
                car_delay_ms: 800,
            }),
            ..AS_REPORTED
        }
    }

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

    #[tokio::test]
    async fn every_position_has_a_direction_once_the_car_has_moved() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("heading");
        let output = |held| {
            let (fixes, seen) = watch::channel(None);
            let clock = FeedClock::start();
            let feed = None;
            (
                Output {
                    feed,
                    fixes,
                    clock,
                    held,
                    vehicle: VehicleBus::new(5_000),
                },
                seen,
            )
        };
        let heading = |seen: &watch::Receiver<Option<Motion>>| {
            let fix = *seen.borrow();
            fix.and_then(|f| f.heading_deg)
        };
        let (mut out, seen) = output(HeldHeading::new(Some(file.clone())));
        out.send(Some(fix(30.0)));
        assert_eq!(heading(&seen), None);
        let moves = Motion {
            speed_mps: Some(20.0),
            heading_deg: Some(90.0),
            ..fix(30.0)
        };
        out.send(Some(moves));
        // A gap, a position without motion, and a stop.
        out.send(None);
        out.send(Some(fix(30.1)));
        assert_eq!(heading(&seen), Some(90.0));
        out.send(Some(Motion {
            speed_mps: Some(0.0),
            ..fix(30.1)
        }));
        until("the direction is stored", || file.exists()).await;
        // The next start of the daemon.
        let (mut out, seen) = output(HeldHeading::new(Some(file.clone())));
        out.send(Some(fix(30.1)));
        assert_eq!(heading(&seen), Some(90.0));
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
        let (zero, long) = (Some(Duration::ZERO), Some(COMPANION_GRACE));
        assert_eq!(route(Auto, true, Some(false), None), Route::Shell);
        assert_eq!(route(Auto, true, Some(true), None), Route::Companion);
        assert_eq!(route(Auto, true, None, None), Route::Companion);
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
        tokio::spawn(run(
            host.clone(),
            vehicle.clone(),
            AS_REPORTED,
            helper,
            Some(feed),
            HeldHeading::default(),
            stop,
        ));
        until("the app is started", || !host.companion_starts().is_empty()).await;
        assert_eq!(host.companion_starts()[0], Ipv4Addr::LOCALHOST);
        // Until it connects, the shell gives the position.
        until("the shell is used", || !host.located().is_empty()).await;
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
        // From then on the app alone: the route is looked at once a second.
        tokio::time::sleep(FIX_INTERVAL * 5 / 4).await;
        vehicle.apply(&reading_at(40.0));
        while !line.contains("\"lat\":40.0") {
            line.clear();
            let read = tokio::time::timeout(Duration::from_secs(5), app.read_line(&mut line));
            assert!(read.await.unwrap().unwrap() > 0);
        }
        tokio::time::sleep(SHELL_EVERY * 3 / 2).await;
        assert!(host.located().iter().all(|p| p.lat == 30.0));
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
            AS_REPORTED,
            helper,
            Some(feed),
            HeldHeading::default(),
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
        let link = AppLink::spawn(bridge, 0, None, link_stop);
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
            AS_REPORTED,
            helper,
            Some(feed),
            HeldHeading::default(),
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
        let link = AppLink::spawn(move || Some((Ipv4Addr::LOCALHOST, mask)), 0, None, stop);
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
        // The app is started, and the shell goes on until it connects.
        assert_eq!(app.step(serving, 0).await, Some(Route::Shell));
        answered(&app).await;
        assert_eq!(host.companion_starts().len(), 1);
        assert_eq!(app.look_at, None);
        assert_eq!(app.step(serving, 1).await, Some(Route::Companion));
        // A short gap is not filled by the shell.
        assert_eq!(app.step(serving, 0).await, Some(Route::Companion));
        app.container_gone();
        assert_eq!(app.step(serving, 0).await, Some(Route::Shell));
    }

    #[tokio::test]
    async fn an_app_that_did_not_start_is_started_again_soon() {
        let host = Arc::new(RecordingHost::with_companion());
        host.fail_companion(2);
        let mut app = Companion::new(MockLocationMethod::Auto, host.clone(), None);
        let serving = Serving::On("127.0.0.1:2947".parse().unwrap());
        for _ in 0..2 {
            app.step(serving, 0).await;
            answered(&app).await;
        }
        for (starts, pause) in [(1, START_AGAIN[0]), (2, START_AGAIN[1]), (3, START_EVERY)] {
            // Not at once, and then after the pause.
            app.step(serving, 0).await;
            assert_eq!(host.companion_starts().len(), starts);
            if starts < 3 {
                app.started = Instant::now().checked_sub(pause);
                app.step(serving, 0).await;
                answered(&app).await;
            }
        }
        // The third worked: from now on there is time to connect.
        app.started = Instant::now().checked_sub(START_AGAIN[3]);
        app.step(serving, 0).await;
        assert_eq!(host.companion_starts().len(), 3);
    }

    #[tokio::test]
    async fn an_app_that_has_its_position_still_gets_the_token() {
        let (_handle, stop) = ShutdownHandle::new();
        let mask = Ipv4Addr::new(255, 0, 0, 0);
        let link = AppLink::spawn(move || Some((Ipv4Addr::LOCALHOST, mask)), 0, None, stop);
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
        tokio::spawn(run(
            host.clone(),
            vehicle,
            AS_REPORTED,
            helper,
            None,
            HeldHeading::default(),
            stop,
        ));
        until("the shell is used", || !host.located().is_empty()).await;
        assert_eq!(host.located()[0].lat, 31.0);
        assert!(host.companion_starts().is_empty());
    }

    /// 2026-09-21T00:00:00Z
    const GPS_START: u64 = 1_789_948_800_000;
    /// Open water.
    const ORIGIN: GeoPoint = GeoPoint::new(10.0, -140.0);
    const SPEED_MPS: f64 = 20.0;

    fn metres_north(lat: f64) -> f64 {
        (lat - ORIGIN.lat).to_radians() * GeoPoint::EARTH_RADIUS_M
    }

    /// A car that has driven north for `gps_ms`; the report arrives at `mono_ms`.
    fn epoch(source: DataSource, gps_ms: u64, mono_ms: u64) -> Epoch {
        let north = SPEED_MPS * gps_ms as f64 / 1000.0;
        let lat = ORIGIN.lat + (north / GeoPoint::EARTH_RADIUS_M).to_degrees();
        let point = GeoPoint::new(lat, ORIGIN.lon);
        Epoch {
            source,
            arrived: Stamp::new(mono_ms, 0),
            gps_ms: GPS_START + gps_ms,
            position: Some(GeoFix::new(point, FixQuality::Gps)),
            course_deg: Some(0.0),
            gps_speed_mps: Some(SPEED_MPS as f32),
            wheel: Vec::new(),
        }
    }

    #[test]
    fn the_options_follow_the_configuration() {
        let mut cfg = Config::default();
        cfg.apps.waydroid.location_hz = 4;
        cfg.apps.waydroid.car_position_delay_ms = 650;
        let smooth = Smooth {
            hz: 4,
            car_delay_ms: 650,
        };
        assert_eq!(Options::from_config(&cfg).smooth, Some(smooth));
        cfg.apps.waydroid.smooth_location = false;
        assert_eq!(Options::from_config(&cfg).smooth, None);
    }

    #[test]
    fn the_fastest_report_of_a_minute_tells_the_lag() {
        const DAY_MS: i64 = 86_400_000;
        let mut lag = Lag::default();
        assert_eq!(lag.lowest(), None);
        // Arrival, GPS time, and the lag that counts then.
        for (mono_ms, gps_ms, lowest) in [
            (30, 0, 30),
            (605, 600, 5),
            (1_245, 1_200, 5),
            (60_020, 60_000, 5),
            // The report with 5 ms is older than a minute now.
            (61_040, 61_000, 20),
            // The date was wrong until here.
            (61_640, 61_600 + DAY_MS, 40 - DAY_MS),
            // And is set back.
            (62_235, 62_200, 35),
        ] {
            let gps_ms = u64::try_from(gps_ms).unwrap();
            lag.add(&epoch(DataSource::Iap2Location, gps_ms, mono_ms));
            let expected = i128::from(lowest) - i128::from(GPS_START);
            assert_eq!(lag.lowest(), Some(expected), "at {mono_ms}");
        }
    }

    #[test]
    fn the_delay_of_the_car_is_made_up_for_and_gpsd_has_none() {
        for (source, delay_ms) in [(DataSource::Iap2Location, 800), (DataSource::Gpsd, 0)] {
            let mut track = LiveTrack::new(800);
            assert_eq!(track.position_at(5_000), None);
            for i in 0..20 {
                // Every third report is held up on the way.
                let held = if i % 3 == 1 { 150 } else { 0 };
                track.take(&epoch(source, i * 600, 5_000 + i * 600 + delay_ms + held));
            }
            let since_last = 250 + delay_ms;
            let got = track.position_at(5_000 + 19 * 600 + since_last).unwrap();
            let expected = SPEED_MPS * (19 * 600 + since_last) as f64 / 1000.0;
            let is = metres_north(got.lat);
            assert!((is - expected).abs() < 0.5, "{source:?}: {is}, {expected}");
            assert!((got.speed_mps.unwrap() - SPEED_MPS).abs() < 0.1);
            assert!(got.heading_deg.is_some());
        }
    }

    #[test]
    fn a_position_from_the_wheels_alone_gets_less_accurate() {
        let mut track = LiveTrack::new(800);
        let mut take = |i: u64, with_position: bool| {
            let mut epoch = epoch(DataSource::Iap2Location, i * 600, 5_000 + i * 600);
            if !with_position {
                epoch.position = None;
            }
            track.take(&epoch);
            track.position_at(5_000 + i * 600).unwrap().accuracy_m
        };
        for i in 0..10 {
            assert_eq!(take(i, true), DEFAULT_ACCURACY_M);
        }
        // Ten seconds in a tunnel: about 200 m.
        let blind = (10..27).map(|i| take(i, false)).last().unwrap();
        assert!((blind - 50.0).abs() < 2.0, "{blind}");
        assert_eq!(take(27, true), DEFAULT_ACCURACY_M);
    }

    /// A container that takes a long time for some calls.
    #[derive(Debug, Default)]
    struct SlowHost {
        /// Only the calls that send a position are slow.
        ready_at_once: bool,
        located: AtomicUsize,
    }

    const SLOW: Duration = Duration::from_secs(8);

    #[async_trait::async_trait]
    impl AndroidHost for SlowHost {
        async fn is_ready(&self) -> bool {
            if !self.ready_at_once {
                tokio::time::sleep(SLOW).await;
            }
            true
        }

        async fn launch(&self, _: &str) -> Result<(), ServiceError> {
            Ok(())
        }

        async fn force_stop(&self, _: &str) -> Result<(), ServiceError> {
            Ok(())
        }

        async fn fire_intent(&self, _: NavApp, _: &str) -> Result<(), ServiceError> {
            Ok(())
        }

        async fn type_text(&self, _: &str) -> Result<(), ServiceError> {
            Ok(())
        }

        async fn press(&self, _: AndroidKey) -> Result<(), ServiceError> {
            Ok(())
        }

        async fn set_location(&self, _: GeoPoint, _: f64) -> Result<String, ServiceError> {
            self.located.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(SLOW).await;
            Ok("ok".into())
        }

        async fn companion_installed(&self) -> Result<bool, ServiceError> {
            Ok(false)
        }

        async fn start_companion(
            &self,
            _: Ipv4Addr,
            _: Option<&LinkToken>,
        ) -> Result<CompanionStart, ServiceError> {
            Ok(CompanionStart::Started)
        }
    }

    /// A driving car: a report every 0.6 s, up to 40 ms late.
    async fn drive(vehicle: VehicleBus, reports: u64) {
        let (began, began_ms) = (tokio::time::Instant::now(), mono_ms());
        for i in 0..reports {
            let arrives = i * 600 + (i * 17) % 41;
            tokio::time::sleep_until(began + Duration::from_millis(arrives)).await;
            let mono_ms = began_ms + arrives;
            vehicle.publish_epoch(epoch(DataSource::Iap2Location, i * 600, mono_ms));
        }
    }

    /// Starts the even feed of `hz` positions per second without an app.
    fn even_feed(vehicle: &VehicleBus, hz: u8) -> (JoinSet<()>, watch::Receiver<Option<Motion>>) {
        let (fixes, seen) = watch::channel(None);
        let output = Output {
            held: HeldHeading::default(),
            vehicle: vehicle.clone(),
            feed: None,
            fixes,
            clock: FeedClock::start(),
        };
        let mut parts = JoinSet::new();
        let smooth = smoothed(hz).smooth.unwrap();
        parts.spawn(send_evenly(vehicle.epochs(), smooth, output));
        (parts, seen)
    }

    #[tokio::test(start_paused = true)]
    async fn uneven_reports_become_even_positions() {
        for hz in [1, 2, 5] {
            let vehicle = VehicleBus::new(5_000);
            let (mut parts, mut seen) = even_feed(&vehicle, hz);
            parts.spawn(drive(vehicle, 40));
            // Between two positions.
            tokio::time::sleep(Duration::from_millis(5_050)).await;
            seen.mark_unchanged();
            let end = tokio::time::Instant::now() + Duration::from_secs(10);
            let mut got = Vec::new();
            while let Ok(changed) = tokio::time::timeout_at(end, seen.changed()).await {
                changed.unwrap();
                let fix = seen.borrow_and_update().expect("a position");
                got.push((tokio::time::Instant::now(), metres_north(fix.lat)));
            }
            assert_eq!(got.len(), 10 * usize::from(hz));
            let step = 1.0 / f64::from(hz);
            let mut squares = 0.0;
            for pair in got.windows(2) {
                let passed = (pair[1].0 - pair[0].0).as_secs_f64();
                assert!((passed - step).abs() < 0.005, "{passed}");
                squares += (pair[1].1 - pair[0].1 - SPEED_MPS * step).powi(2);
            }
            let rms = (squares / (got.len() - 1) as f64).sqrt();
            assert!(rms < 0.4, "{rms}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn without_reports_the_position_ends_and_is_not_repeated() {
        let vehicle = VehicleBus::new(5_000);
        let (_parts, mut seen) = even_feed(&vehicle, 2);
        // The last report of this drive is 0.6 s old at its end.
        drive(vehicle, 10).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(seen.borrow_and_update().is_some());
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(*seen.borrow_and_update(), None);
        // That there is none is still said.
        assert!(seen.changed().await.is_ok());
    }

    /// The first `count` positions the app gets, with the time of each.
    async fn app_lines(addr: SocketAddr, count: usize) -> Vec<(Instant, String)> {
        let mut app = BufReader::new(tokio::net::TcpStream::connect(addr).await.unwrap());
        app.get_mut()
            .write_all(b"?WATCH={\"enable\":true,\"json\":true}\n")
            .await
            .unwrap();
        let mut out = Vec::new();
        while out.len() < count {
            let mut line = String::new();
            let read = tokio::time::timeout(Duration::from_secs(5), app.read_line(&mut line));
            assert!(read.await.unwrap().unwrap() > 0);
            if line.contains("\"lat\"") {
                out.push((Instant::now(), line));
            }
        }
        out
    }

    #[tokio::test]
    async fn a_slow_container_does_not_hold_up_the_app() {
        for ready_at_once in [false, true] {
            let host = Arc::new(SlowHost {
                ready_at_once,
                ..SlowHost::default()
            });
            let (feed, _handle) = loopback_feed();
            until("the server listens", || feed.serving() != Serving::Down).await;
            let Serving::On(addr) = feed.serving() else {
                panic!("not listening");
            };
            let vehicle = VehicleBus::new(5_000);
            let (_run_handle, stop) = ShutdownHandle::new();
            // The app is not installed, so the slow shell is the route.
            let helper = Companion::new(MockLocationMethod::Auto, host.clone(), None);
            let (bus, options) = (vehicle.clone(), smoothed(2));
            tokio::spawn(run(
                host.clone(),
                bus,
                options,
                helper,
                Some(feed),
                HeldHeading::default(),
                stop,
            ));
            tokio::spawn(drive(vehicle, 20));
            let lines = app_lines(addr, 8).await;
            for pair in lines.windows(2) {
                let gap = pair[1].0 - pair[0].0;
                assert!(gap < Duration::from_millis(700), "{gap:?}");
            }
            let last = &lines[7].1;
            assert!(last.contains("\"speed\"") && last.contains("\"track\""));
            // One call at a time.
            let calls = host.located.load(Ordering::SeqCst);
            assert_eq!(calls, usize::from(ready_at_once));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_shell_gets_one_position_a_second() {
        for hz in 1..=5 {
            let host = Arc::new(RecordingHost::ready());
            let vehicle = VehicleBus::new(5_000);
            let (_handle, stop) = ShutdownHandle::new();
            let helper = Companion::new(MockLocationMethod::Shell, host.clone(), None);
            let (bus, options) = (vehicle.clone(), smoothed(hz));
            tokio::spawn(run(
                host.clone(),
                bus,
                options,
                helper,
                None,
                HeldHeading::default(),
                stop,
            ));
            tokio::spawn(drive(vehicle, 40));
            tokio::time::sleep(Duration::from_millis(5_050)).await;
            let before = host.located().len();
            tokio::time::sleep(Duration::from_secs(10)).await;
            assert_eq!(host.located().len() - before, 10, "{hz} positions a second");
        }
    }
}
