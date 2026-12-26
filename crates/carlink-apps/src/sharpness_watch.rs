//! Tells [`crate::sharpness`] what is on the screen, and changes the scale while a
//! route runs.
//!
//! Another scale is another density for Android, and an app builds its screen anew for
//! it. A switch between the two parts of the car screen is not the same: there the
//! density stays. Whether a route survives a new density was never seen on the Pi. Waze
//! kept its route even when it was ended and started again; of Google Maps nothing is
//! known. So the first change in each app is a trial: its screen has to show the route
//! before, and is looked at afterwards, a route that is gone is started again, and an app that lost one keeps
//! its scale from then on until no route runs.

use std::sync::Arc;
use std::time::Duration;

use carlink_core::apps::{AssistantPhase, CallStatus};
use carlink_core::event::CoreEvent;
use carlink_core::nav::NavApp;
use carlink_core::shutdown::Shutdown;
use carlink_core::task::keep_running;
use carlink_core::time::Stamp;
use carlink_core::{AndroidPhase, AppId};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;

use crate::AppsDeps;
use crate::launcher::Launcher;
use crate::navigation::NavigationService;
use crate::sharpness::{Decision, Key, Look};
use crate::waydroid::{AndroidHost, Waydroid};

/// The controller counts in seconds.
const TICK: Duration = Duration::from_secs(1);
/// Temperature and clock are read every so many ticks.
const HEALTH_EVERY: u32 = 10;
/// A slower car hardly moves its map.
const DRIVING_MPS: f32 = 3.0;
/// An older speed says nothing.
const SPEED_FRESH_MS: u64 = 3_000;
/// This near to a turn the map stays as it is.
const NEAR_TURN_M: u32 = 500;
/// After a change with a route the app is looked at so often, with this pause ...
const LOOKS: u32 = 12;
const PAUSE: Duration = Duration::from_secs(2);
/// ... and has lost it when so many looks in a row show the plain map.
const PLAIN: u32 = 5;

const TEMPERATURE: &str = "/sys/class/thermal/thermal_zone0/temp";
const CLOCK_LIMIT: &str = "/sys/devices/system/cpu/cpu0/cpufreq/scaling_max_freq";

fn number(file: &str) -> Option<u32> {
    std::fs::read_to_string(file).ok()?.trim().parse().ok()
}

const fn map_of(app: &AppId) -> Option<NavApp> {
    match app {
        AppId::Waze => Some(NavApp::Waze),
        AppId::GoogleMaps => Some(NavApp::GoogleMaps),
        _ => None,
    }
}

/// What the events say that keeps the picture from being judged.
#[derive(Debug, Default)]
struct Busy {
    call: bool,
    assistant: bool,
    lent: bool,
}

impl Busy {
    fn note(&mut self, event: &CoreEvent) {
        match event {
            CoreEvent::Call(call) => self.call = call.status != CallStatus::Idle,
            CoreEvent::Assistant(now) => self.assistant = now.phase != AssistantPhase::Idle,
            CoreEvent::ScreenOwned(ours) => self.lent = !ours,
            _ => {}
        }
    }

    const fn any(&self) -> bool {
        self.call || self.assistant || self.lent
    }
}

/// Looks once a second, and tells whether the picture is calm.
pub(crate) fn spawn(
    android: &Arc<Waydroid>,
    launcher: &Arc<Launcher>,
    deps: &AppsDeps,
    shutdown: &Shutdown,
) -> watch::Receiver<bool> {
    let (calm, told) = watch::channel(false);
    let (android, launcher) = (android.clone(), launcher.clone());
    let (deps, stop) = (deps.clone(), shutdown.clone());
    tokio::spawn(keep_running("map sharpness", shutdown.clone(), move || {
        watch_maps(
            android.clone(),
            launcher.clone(),
            deps.clone(),
            calm.clone(),
            stop.clone(),
        )
    }));
    told
}

async fn watch_maps(
    android: Arc<Waydroid>,
    launcher: Arc<Launcher>,
    deps: AppsDeps,
    calm: watch::Sender<bool>,
    mut stop: Shutdown,
) {
    let mut events = deps.events.subscribe();
    let mut busy = Busy::default();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (mut ticks, mut temperature_c, mut cpu_khz) = (0_u32, None, None);
    loop {
        tokio::select! {
            () = stop.wait() => return,
            event = events.recv() => {
                match event {
                    Ok(event) => busy.note(&event),
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                }
                continue;
            }
            _ = tick.tick() => {}
        }
        if ticks.is_multiple_of(HEALTH_EVERY) {
            // Millidegrees below 200 C.
            #[allow(clippy::cast_precision_loss)]
            let degrees = |milli: u32| milli as f32 / 1000.0;
            temperature_c = number(TEMPERATURE).map(degrees);
            cpu_khz = number(CLOCK_LIMIT);
        }
        ticks = ticks.wrapping_add(1);
        let pictures = deps.pictures.take();
        let status = android.shown_status();
        let front = launcher.android_in_front();
        let changes = status.opening.is_some()
            || status.drawing.is_some()
            || status.fitting.is_some()
            || launcher.is_opening();
        let quiet = status.phase == AndroidPhase::Up && !changes && !busy.any();
        calm.send_if_modified(|now| std::mem::replace(now, quiet) != quiet);
        if !android.is_automatic() {
            continue;
        }
        let now = Stamp::now();
        let speed = deps.vehicle.read(|v| v.speed_mps);
        let speed = speed.filter(|s| s.is_fresh(now, SPEED_FRESH_MS));
        let app = front.as_ref().and_then(map_of);
        let look = Look {
            key: app.map(|app| Key {
                app,
                wide: android.is_wide(),
            }),
            scale: android.map_scale(),
            calm: quiet,
            driving: speed.is_some_and(|s| s.value >= DRIVING_MPS),
            temperature_c,
            cpu_khz,
            pictures,
        };
        if let Some(decision) = android.judge(&look) {
            write_down(&decision, &look);
        }
    }
}

/// The next drive is judged by these lines.
fn write_down(d: &Decision, look: &Look) {
    let one = |fps: Option<f64>| fps.map(|fps| (fps * 10.0).round() / 10.0);
    tracing::info!(
        map = d.key.name(),
        from = d.from,
        to = d.to,
        why = d.why.text(),
        fps = ?one(d.fps),
        fps_before = ?one(d.fps_before),
        seconds = d.seconds,
        replaced = d.replaced,
        temperature_c = ?look.temperature_c,
        clock_mhz = ?look.cpu_khz.map(|khz| khz / 1000),
        "map sharpness"
    );
}

/// Changes the scale although a route runs.
pub(crate) struct Ride {
    android: Arc<Waydroid>,
    launcher: Arc<Launcher>,
    nav: Arc<NavigationService>,
    calm: watch::Receiver<bool>,
}

/// What counts for a change now.
#[derive(Debug, Clone, Copy)]
struct Now {
    /// The app the route runs in, and the map in front.
    route: Option<NavApp>,
    front: Option<NavApp>,
    /// A destination is just being sent.
    under_way: bool,
    calm: bool,
    can_look: bool,
    metres_to_turn: Option<u32>,
    /// The app has lost a route for this before.
    loses: bool,
    /// The destination is known, so the route can be started again.
    known: bool,
}

/// The map whose scale may change now although it has a route.
fn may_change(now: Now) -> Option<NavApp> {
    let app = now.route.filter(|_| now.route == now.front)?;
    let near = now.metres_to_turn.is_some_and(|m| m < NEAR_TURN_M);
    // Waze goes on with a route by itself, Google Maps needs the destination.
    let restores = now.known || app == NavApp::Waze;
    let may = now.calm && now.can_look && restores && !(now.under_way || near || now.loses);
    may.then_some(app)
}

/// What became of the route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    Runs,
    Lost,
    Unknown,
}

async fn after_change<F: Future<Output = Option<bool>>>(mut look: impl FnMut() -> F) -> After {
    let mut plain = 0;
    for _ in 0..LOOKS {
        tokio::time::sleep(PAUSE).await;
        match look().await {
            Some(true) => return After::Runs,
            Some(false) => plain += 1,
            None => plain = 0,
        }
        if plain >= PLAIN {
            return After::Lost;
        }
    }
    After::Unknown
}

impl Ride {
    pub(crate) fn new(
        android: &Arc<Waydroid>,
        launcher: &Arc<Launcher>,
        nav: &Arc<NavigationService>,
        calm: watch::Receiver<bool>,
    ) -> Self {
        Self {
            android: android.clone(),
            launcher: launcher.clone(),
            nav: nav.clone(),
            calm,
        }
    }

    fn front(&self) -> Option<NavApp> {
        self.launcher.android_in_front().as_ref().and_then(map_of)
    }

    /// Changes the scale when a route runs and that may be done now, and brings the
    /// route back if the app lost it. `false` when nothing was changed.
    pub(crate) async fn changes_now(&self) -> bool {
        let Some(route) = self.nav.route_in() else {
            return false;
        };
        let Some(copy) = self.nav.copy_route(route) else {
            return false;
        };
        let now = || Now {
            route: self.nav.route_in(),
            front: self.front(),
            under_way: self.nav.is_under_way(),
            calm: *self.calm.borrow(),
            can_look: self.nav.can_look(),
            metres_to_turn: self.nav.metres_to_turn(),
            loses: self.android.loses_route(route),
            known: copy.is_known(),
        };
        let Some(app) = may_change(now()) else {
            copy.runs_on();
            return false;
        };
        // That a route runs is only believed: the driver may have ended it in the app.
        // Then the plain map afterwards would look like a lost route, and the route
        // would be started against his will. He may also be typing something there.
        let before = self.nav.shows_route(app).await;
        let ended = before == Some(false) && !self.nav.may_have_route().await;
        // The looks took a while.
        let still = may_change(now()) == Some(app);
        if !still || !(before == Some(true) || ended) {
            copy.runs_on();
            return false;
        }
        if ended {
            copy.runs_on();
            tracing::info!(
                ?app,
                "the route was ended in the app: Android takes its new scale"
            );
            self.android.take_scale_covered().await;
            return true;
        }
        let from = self.android.map_scale();
        self.android.take_scale_covered().await;
        let after = after_change(|| async {
            if self.nav.is_under_way() || self.front() != Some(app) {
                return None;
            }
            self.nav.shows_route(app).await
        })
        .await;
        tracing::info!(
            ?app,
            ?from,
            to = ?self.android.map_scale(),
            route = ?after,
            "the scale of a map changed while a route ran"
        );
        if after != After::Lost {
            copy.runs_on();
            return true;
        }
        self.android.note_lost_route(app);
        // Without a route here somebody has noticed already: then the copy is dropped,
        // and the driver is asked whether it goes on.
        if let Some(route) = self.nav.take_route(app) {
            copy.runs_on();
            if let Err(error) = self.nav.bring_back(route).await {
                tracing::warn!(%error, "the route did not come back");
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_screen::{Action, AppScreen, Node, Screen};
    use crate::launcher::tests::launcher_on;
    use crate::nav_control::NavControl;
    use crate::testkit::RecordingHost;
    use crate::waydroid::tests::Fakes;
    use crate::waze::WazeOptions;
    use carlink_core::apps::{AssistantUiState, CallState};
    use carlink_core::config::MapQuality;
    use carlink_core::event::EventBus;
    use carlink_core::services::AppLauncher;
    use carlink_core::{ServiceError, VehicleBus};

    const FREE: Now = Now {
        route: Some(NavApp::Waze),
        front: Some(NavApp::Waze),
        under_way: false,
        calm: true,
        can_look: true,
        metres_to_turn: Some(2_000),
        loses: false,
        known: true,
    };

    #[test]
    fn a_route_is_put_at_risk_only_when_it_can_be_brought_back() {
        assert_eq!(may_change(FREE), Some(NavApp::Waze));
        let maps = Some(NavApp::GoogleMaps);
        for no in [
            Now {
                route: None,
                ..FREE
            },
            // The route runs behind the other map, or behind our own screens.
            Now {
                front: maps,
                ..FREE
            },
            Now {
                front: None,
                ..FREE
            },
            Now {
                under_way: true,
                ..FREE
            },
            Now {
                calm: false,
                ..FREE
            },
            Now {
                can_look: false,
                ..FREE
            },
            Now {
                metres_to_turn: Some(300),
                ..FREE
            },
            Now {
                loses: true,
                ..FREE
            },
        ] {
            assert_eq!(may_change(no), None, "{no:?}");
        }
        let by_hand = Now {
            known: false,
            metres_to_turn: None,
            ..FREE
        };
        assert_eq!(may_change(by_hand), Some(NavApp::Waze));
        let in_maps = Now {
            route: maps,
            front: maps,
            ..by_hand
        };
        assert_eq!(may_change(in_maps), None);
        let known = Now {
            known: true,
            ..in_maps
        };
        assert_eq!(may_change(known), maps);
    }

    /// Waze with these elements (resource name, text), and Google Maps with a plain map.
    #[derive(Debug)]
    struct Shown(Vec<(&'static str, &'static str)>);
    #[async_trait::async_trait]
    impl AppScreen for Shown {
        fn is_ready(&self) -> bool {
            true
        }
        async fn look(&self, app: NavApp) -> Result<Screen, ServiceError> {
            let shown = match app {
                NavApp::Waze => self.0.clone(),
                NavApp::GoogleMaps => vec![("", "Search here")],
            };
            let node = |(id, (res, text)): (u32, (&str, &str))| Node {
                id,
                res: res.into(),
                text: text.into(),
                clickable: true,
                enabled: true,
                bounds: [0, 0, 100, 50],
                ..Node::default()
            };
            let nodes = (0..).zip(shown).map(node).collect();
            Ok(Screen { look: 1, nodes })
        }
        async fn act(&self, app: NavApp, _: u64, _: Action) -> Result<Screen, ServiceError> {
            self.look(app).await
        }
        async fn guidance(&self, _: NavApp) -> Result<Vec<String>, ServiceError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn a_route_that_the_driver_ended_in_the_app_is_not_started_again() {
        const REPORT: (&str, &str) = ("mapReportButtonView", "Report");
        const ARRIVAL: (&str, &str) = ("lblArrivalTime", "9:02 PM");
        // What Waze shows, and whether the scale changes.
        for (shown, changes) in [
            (vec![REPORT, ARRIVAL], true),
            (vec![REPORT], true),
            // The driver is about to report something.
            (vec![("", "What do you see?"), ("", "Police")], false),
        ] {
            let f = Fakes::new();
            f.android.set_map_quality(MapQuality::Automatic).await;
            f.android.set_screen((1920, 882), Some((1920, 882)));
            f.android.launch("com.waze").await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let events = EventBus::new(64);
            let host = Arc::new(RecordingHost::ready());
            let launcher = launcher_on(dir.path(), &events, host.clone());
            launcher.launch(AppId::Waze).await.unwrap();
            let nav = NavigationService::new(
                Arc::new(crate::testkit::config_in(dir.path())),
                VehicleBus::new(5_000),
                events.clone(),
                host.clone(),
                Arc::new(crate::geocode::GeocoderChain::new(Vec::new(), 3)),
                None,
            );
            let screen = Arc::new(Shown(shown.clone()));
            let nav = Arc::new(nav.with_control(NavControl::new(screen, WazeOptions::default())));
            nav.saw_waze_guide();
            let (_calm, calm) = watch::channel(true);
            let ride = Ride::new(&f.android, &launcher, &nav, calm);
            // Another scale is wanted.
            f.android.set_map_quality(MapQuality::Smooth).await;
            let steps = host.steps();
            assert_eq!(ride.changes_now().await, changes, "{shown:?}");
            assert_eq!(f.android.has_other_scale(), !changes, "{shown:?}");
            assert!(!f.android.loses_route(NavApp::Waze), "{shown:?}");
            assert_eq!(host.steps(), steps, "nothing is opened again");
            assert!(host.fired().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_map_that_stays_plain_has_lost_its_route() {
        let after = async |looks: &[Option<bool>]| {
            let mut looks = looks.iter().copied();
            after_change(|| std::future::ready(looks.next().flatten())).await
        };
        let (route, plain) = (Some(true), Some(false));
        assert_eq!(after(&[None, plain, plain, route]).await, After::Runs);
        assert_eq!(after(&[plain; 5]).await, After::Lost);
        assert_eq!(after(&[plain, plain, None, plain]).await, After::Unknown);
        assert_eq!(after(&[]).await, After::Unknown);
    }

    #[test]
    fn calls_and_the_assistant_keep_the_picture_from_being_judged() {
        let mut busy = Busy::default();
        let call = |status| {
            CoreEvent::Call(CallState {
                status,
                ..CallState::default()
            })
        };
        let assistant = |phase| {
            CoreEvent::Assistant(Arc::new(AssistantUiState {
                phase,
                ..AssistantUiState::default()
            }))
        };
        for (starts, ends) in [
            (call(CallStatus::Incoming), call(CallStatus::Idle)),
            (
                assistant(AssistantPhase::Listening),
                assistant(AssistantPhase::Idle),
            ),
            (CoreEvent::ScreenOwned(false), CoreEvent::ScreenOwned(true)),
        ] {
            busy.note(&starts);
            assert!(busy.any());
            busy.note(&CoreEvent::NightMode(true));
            busy.note(&ends);
            assert!(!busy.any());
        }
    }
}
