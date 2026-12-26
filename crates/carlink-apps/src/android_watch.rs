//! Keeps Android running, and brings back the app that was in front when Android had
//! to start again.

use std::sync::Arc;
use std::time::Duration;

use carlink_core::ToastLevel;
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::nav::NavApp;
use carlink_core::shutdown::Shutdown;
use carlink_core::task::keep_running;
use tokio::sync::watch;

use crate::android_health::Phase;
use crate::launcher::Launcher;
use crate::navigation::NavigationService;
use crate::sharpness_watch::Ride;
use crate::waydroid::Waydroid;

/// How often Android and its screen are looked after.
const TICK: Duration = Duration::from_secs(1);
/// After a switch between the two parts of the screen the map app is looked at so
/// often, with this pause ...
const ROUTE_LOOKS: u32 = 8;
const ROUTE_PAUSE: Duration = Duration::from_secs(2);
/// ... and has no route when so many looks in a row say so.
const PLAIN_LOOKS: u32 = 3;
/// Pause after looks that found a route, or could not tell.
const ROUTE_AGAIN: Duration = Duration::from_secs(20);

/// Whether Android may take another scale now, which can end a route.
#[derive(Debug, PartialEq, Eq)]
enum Turn {
    /// No route runs.
    Now,
    /// One runs.
    Route,
    /// Only the screen of one of these can tell.
    Look(Vec<NavApp>),
    /// Nobody can tell: the app that reads the screens is not linked.
    Blind,
}

fn turn(maps: Vec<NavApp>, route: bool, can_look: bool) -> Turn {
    if route {
        Turn::Route
    } else if !can_look {
        Turn::Blind
    } else if maps.is_empty() {
        // A route behind another app would be known from its notification.
        Turn::Now
    } else {
        Turn::Look(maps)
    }
}

/// Starts the tasks.
pub fn spawn(
    android: &Arc<Waydroid>,
    launcher: &Arc<Launcher>,
    nav: &Arc<NavigationService>,
    ride: Ride,
    events: &EventBus,
    shutdown: &Shutdown,
) {
    let (beat, stop) = (android.clone(), shutdown.clone());
    tokio::spawn(keep_running("Android watch", shutdown.clone(), move || {
        let (beat, mut stop) = (beat.clone(), stop.clone());
        async move {
            let mut tick = tokio::time::interval(TICK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            for n in 1_u32.. {
                tokio::select! {
                    () = stop.wait() => return,
                    _ = tick.tick() => {}
                }
                tokio::select! {
                    () = stop.wait() => return,
                    () = beat.watch(n.is_multiple_of(10)) => {}
                }
            }
        }
    }));
    let task = follow(
        android.phase(),
        launcher.clone(),
        nav.clone(),
        events.clone(),
        shutdown.clone(),
    );
    tokio::spawn(task);
    let scale = fit_scale(android.clone(), nav.clone(), Some(ride), events.clone());
    let mut stop = shutdown.clone();
    tokio::spawn(async move {
        tokio::select! {
            () = stop.wait() => {}
            () = scale => {}
        }
    });
}

/// With an app open Android keeps its scale when the driver switches to the other
/// part of the screen or chooses another map quality, because another scale may end a
/// route. As soon as there surely is none, Android takes it. After a choice of the driver
/// he is told what it waits for.
///
/// With "Automatic" it need not wait for the end of the route, see [`Ride`].
async fn fit_scale(
    android: Arc<Waydroid>,
    nav: Arc<NavigationService>,
    ride: Option<Ride>,
    events: EventBus,
) {
    let (mut place, mut quality) = (android.window_place(), android.quality_news());
    let mut scale = android.scale_news();
    // The driver chose, and was not told anything yet.
    let mut chosen = false;
    let mut pause = ROUTE_AGAIN;
    loop {
        let wait = std::mem::replace(&mut pause, ROUTE_AGAIN);
        tokio::select! {
            changed = place.changed() => if changed.is_err() { return },
            changed = quality.changed() => {
                if changed.is_err() {
                    return;
                }
                chosen = true;
            }
            changed = scale.changed() => if changed.is_err() { return },
            () = tokio::time::sleep(wait), if android.has_other_scale() => {}
        }
        if !android.has_other_scale() {
            chosen = false;
            continue;
        }
        if let Some(ride) = ride.as_ref().filter(|_| android.is_automatic()) {
            // The driver is not told: he did not ask for this one.
            chosen = false;
            if ride.changes_now().await {
                continue;
            }
        }
        let route = nav.is_navigating() || nav.is_under_way();
        let now = match turn(android.maps_in_front(), route, nav.can_look()) {
            Turn::Look(maps) => {
                let maps = &maps;
                let looked = no_route(|| async {
                    for app in maps {
                        let found = nav.has_route(*app).await;
                        if found.is_some() {
                            return found;
                        }
                    }
                    None
                });
                match looked.await {
                    Some(true) => Turn::Now,
                    Some(false) => Turn::Route,
                    None => continue,
                }
            }
            known => known,
        };
        let waits_for = match now {
            Turn::Now if nav.has_question() => {
                // The new scale would take away what the driver reads. His answer may
                // start a route, so all is looked at again.
                nav.question_gone().await;
                pause = Duration::ZERO;
                continue;
            }
            Turn::Now => {
                chosen = false;
                if android.has_other_scale() {
                    tracing::info!("no route runs: Android takes its new scale");
                    android.take_scale_covered().await;
                }
                continue;
            }
            Turn::Route => "The map changes when your route ends",
            _ => "The map changes after Restart all apps, in Settings under Apps",
        };
        if std::mem::take(&mut chosen) {
            events.toast(ToastLevel::Info, waits_for);
        }
    }
}

/// `true` only when a restart of Waze surely costs no route.
pub(crate) async fn surely_no_route(android: &Waydroid, nav: &NavigationService) -> bool {
    nav.question_gone().await;
    let maps = android.maps_in_front();
    let maps = maps.into_iter().filter(|app| *app == NavApp::Waze);
    let route = nav.is_navigating() || nav.is_under_way();
    match turn(maps.collect(), route, nav.can_look()) {
        Turn::Now => true,
        Turn::Look(_) => no_route(|| nav.has_route(NavApp::Waze)).await == Some(true),
        Turn::Route | Turn::Blind => false,
    }
}

/// `Some(true)` when some looks in a row say that no route runs, `Some(false)` when one
/// shows a route.
async fn no_route<F: Future<Output = Option<bool>>>(mut look: impl FnMut() -> F) -> Option<bool> {
    let mut plain = 0;
    for _ in 0..ROUTE_LOOKS {
        tokio::time::sleep(ROUTE_PAUSE).await;
        match look().await {
            Some(true) => return Some(false),
            Some(false) => plain += 1,
            None => plain = 0,
        }
        if plain >= PLAIN_LOOKS {
            return Some(true);
        }
    }
    None
}

/// Tells the driver when Android starts again, by us or by itself. An app of it that
/// was in front is opened again by the shell, as if it was tapped: then its opening
/// picture is there meanwhile, and another tap or Home calls it off. A route that
/// went with it is offered again.
async fn follow(
    mut phase: watch::Receiver<Phase>,
    launcher: Arc<Launcher>,
    nav: Arc<NavigationService>,
    events: EventBus,
    mut stop: Shutdown,
) {
    // It was told already, and Android has not been up since.
    let mut told = false;
    let mut route = None;
    let mut was = *phase.borrow_and_update();
    loop {
        tokio::select! {
            () = stop.wait() => return,
            changed = phase.changed() => if changed.is_err() { return },
        }
        let now = *phase.borrow_and_update();
        let anew = was == Phase::Up && now == Phase::Booting;
        if was == Phase::Up && now != Phase::Up {
            route = nav.note_android_lost().or(route);
        }
        was = now;
        match now {
            Phase::Up => {
                told = false;
                if let Some(route) = route.take() {
                    nav.offer_lost(route).await;
                }
            }
            Phase::Restarting | Phase::Booting if !told && (anew || now == Phase::Restarting) => {
                if let Some(app) = launcher.android_in_front() {
                    told = true;
                    events.publish(CoreEvent::Foreground(carlink_core::AppId::Home));
                    // An app that was tapped meanwhile comes by itself.
                    if !launcher.is_opening() {
                        events.publish(CoreEvent::OpenAgain(app));
                    }
                } else if !anew {
                    // Without an app in front it may only take a new size.
                    told = true;
                    events.toast(ToastLevel::Info, "Apps are starting again");
                }
            }
            Phase::GaveUp => events.toast(
                ToastLevel::Warning,
                "Apps can't start. Tap one to try again",
            ),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_screen::{Action, AppScreen, Screen};
    use crate::launcher::tests::launcher_on;
    use crate::testkit::RecordingHost;
    use carlink_core::nav::{
        Destination, DestinationSource, GeoPoint, NavAction, NavApp, NavRequest,
    };
    use carlink_core::services::{AppLauncher, Navigator};
    use carlink_core::shutdown::ShutdownHandle;
    use carlink_core::{AppId, ServiceError};
    use tokio::sync::broadcast::Receiver;

    async fn next(events: &mut Receiver<CoreEvent>) -> Option<CoreEvent> {
        let next = tokio::time::timeout(Duration::from_millis(300), events.recv());
        next.await.ok().and_then(Result::ok)
    }

    /// The task with an Android that is up, and with Waze in front.
    struct Bench {
        launcher: Arc<Launcher>,
        nav: Arc<NavigationService>,
        host: Arc<RecordingHost>,
        phase: watch::Sender<Phase>,
        seen: Receiver<CoreEvent>,
        _stop: ShutdownHandle,
        _dir: tempfile::TempDir,
    }

    async fn bench() -> Bench {
        let dir = tempfile::tempdir().unwrap();
        let events = EventBus::new(64);
        let host = Arc::new(RecordingHost::ready());
        let launcher = launcher_on(dir.path(), &events, host.clone());
        let nav = launcher.nav().clone();
        launcher.launch(AppId::Waze).await.unwrap();
        let (phase, rx) = watch::channel(Phase::Up);
        let (_stop, stop) = ShutdownHandle::new();
        let seen = events.subscribe();
        tokio::spawn(follow(rx, launcher.clone(), nav.clone(), events, stop));
        tokio::task::yield_now().await;
        Bench {
            launcher,
            nav,
            host,
            phase,
            seen,
            _stop,
            _dir: dir,
        }
    }

    async fn opens_again(seen: &mut Receiver<CoreEvent>) {
        assert!(matches!(
            next(seen).await,
            Some(CoreEvent::Foreground(AppId::Home))
        ));
        assert!(matches!(
            next(seen).await,
            Some(CoreEvent::OpenAgain(AppId::Waze))
        ));
    }

    #[tokio::test]
    async fn the_app_in_front_is_opened_again_once() {
        let mut b = bench().await;
        b.phase.send_replace(Phase::Restarting);
        opens_again(&mut b.seen).await;
        // Another try of the same restart says nothing new.
        for again in [Phase::Booting, Phase::Restarting] {
            b.phase.send_replace(again);
            assert!(next(&mut b.seen).await.is_none());
        }
        // The next one finds our own screen in front: a line is enough.
        b.phase.send_replace(Phase::Up);
        assert!(next(&mut b.seen).await.is_none());
        b.launcher.go_home().await.unwrap();
        next(&mut b.seen).await;
        b.phase.send_replace(Phase::Restarting);
        assert!(matches!(
            next(&mut b.seen).await,
            Some(CoreEvent::Toast { .. })
        ));
        b.phase.send_replace(Phase::GaveUp);
        assert!(matches!(
            next(&mut b.seen).await,
            Some(CoreEvent::Toast {
                level: ToastLevel::Warning,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn an_android_that_starts_anew_by_itself_counts_too() {
        let mut b = bench().await;
        b.phase.send_replace(Phase::Booting);
        opens_again(&mut b.seen).await;
        for quiet in [Phase::Restarting, Phase::Booting, Phase::Up] {
            b.phase.send_replace(quiet);
            assert!(next(&mut b.seen).await.is_none());
        }
        // With our own screen in front there is nothing to say.
        b.launcher.go_home().await.unwrap();
        next(&mut b.seen).await;
        b.phase.send_replace(Phase::Booting);
        assert!(next(&mut b.seen).await.is_none());
    }

    #[tokio::test]
    async fn an_app_that_was_tapped_meanwhile_is_not_overtaken() {
        let mut b = bench().await;
        b.host.hold_launches(true);
        let launcher = b.launcher.clone();
        let maps = tokio::spawn(async move { launcher.launch(AppId::GoogleMaps).await });
        while !b.launcher.is_opening() {
            tokio::task::yield_now().await;
        }
        b.phase.send_replace(Phase::Booting);
        assert!(matches!(
            next(&mut b.seen).await,
            Some(CoreEvent::Foreground(AppId::Home))
        ));
        assert!(next(&mut b.seen).await.is_none());
        b.host.hold_launches(false);
        maps.await.unwrap().unwrap();
        assert!(!b.launcher.is_opening());
    }

    #[tokio::test]
    async fn a_route_that_went_with_android_is_ended_and_offered_again() {
        for lost in [Phase::Restarting, Phase::Booting, Phase::Off] {
            let mut b = bench().await;
            b.launcher.go_home().await.unwrap();
            let lake = Destination::from_coords(
                "Lake",
                GeoPoint::new(30.5, -97.5),
                DestinationSource::Screen,
            );
            let drive = NavRequest {
                destination: lake,
                app: Some(NavApp::Waze),
                action: NavAction::Navigate,
                replace_active: false,
            };
            b.nav.navigate(drive).await.unwrap();
            assert!(b.nav.is_navigating());
            b.phase.send_replace(lost);
            b.phase.send_replace(lost);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!b.nav.is_navigating());
            b.phase.send_replace(Phase::Up);
            let mut offered = 0;
            while let Some(event) = next(&mut b.seen).await {
                if let CoreEvent::ContinueRoute(to) = event {
                    assert_eq!(to.label, "Lake");
                    offered += 1;
                }
            }
            assert_eq!(offered, 1, "{lost:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_map_that_stays_plain_has_no_route() {
        let free = async |looks: &[Option<bool>]| {
            let mut looks = looks.iter().copied();
            no_route(|| std::future::ready(looks.next().flatten())).await
        };
        let (route, plain) = (Some(true), Some(false));
        let seen = free(&[None, plain, None, plain, plain, plain]).await;
        assert_eq!(seen, Some(true));
        let seen = free(&[plain, plain, route, plain, plain, plain]).await;
        assert_eq!(seen, Some(false));
        assert_eq!(free(&[plain, plain, None, plain, plain]).await, None);
        assert_eq!(free(&[]).await, None);
    }

    #[test]
    fn a_new_scale_waits_only_for_what_can_be_lost() {
        let waze = vec![NavApp::Waze];
        assert_eq!(turn(waze.clone(), true, true), Turn::Route);
        assert_eq!(turn(Vec::new(), true, false), Turn::Route);
        assert_eq!(turn(waze.clone(), false, true), Turn::Look(waze.clone()));
        // Another app of Android was opened last.
        assert_eq!(turn(Vec::new(), false, true), Turn::Now);
        for maps in [waze, Vec::new()] {
            assert_eq!(turn(maps, false, false), Turn::Blind);
        }
    }

    /// Linked, but another app than the maps is in front.
    #[derive(Debug)]
    struct Linked;
    #[async_trait::async_trait]
    impl AppScreen for Linked {
        fn is_ready(&self) -> bool {
            true
        }
        async fn look(&self, _: NavApp) -> Result<Screen, ServiceError> {
            Err(ServiceError::NotFound("another app is in front".into()))
        }
        async fn act(&self, _: NavApp, _: u64, _: Action) -> Result<Screen, ServiceError> {
            Err(ServiceError::NotFound("another app is in front".into()))
        }
        async fn guidance(&self, _: NavApp) -> Result<Vec<String>, ServiceError> {
            Ok(Vec::new())
        }
    }

    /// Automatic: the other map has a scale of its own, and nothing else wakes the task.
    #[tokio::test]
    async fn the_scale_of_another_map_comes_when_no_route_runs() {
        use crate::nav_control::NavControl;
        use crate::waydroid::tests::Fakes;
        use crate::waze::WazeOptions;
        use carlink_core::VehicleBus;
        use carlink_core::config::MapQuality;

        let f = Fakes::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sharp.json");
        let found = r#"{"found":{"waze usual":{"scale":65},"google_maps usual":{"scale":85}}}"#;
        std::fs::write(&file, found).unwrap();
        f.android.remember_scales_in(file, NavApp::Waze);
        f.android.set_map_quality(MapQuality::Automatic).await;
        f.android.set_screen((1334, 882), Some((1920, 882)));
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(f.android.map_scale(), Some(65));
        let events = EventBus::new(64);
        let nav = NavigationService::new(
            Arc::new(crate::testkit::config_in(dir.path())),
            VehicleBus::new(5_000),
            events.clone(),
            Arc::new(RecordingHost::ready()),
            Arc::new(crate::geocode::GeocoderChain::new(Vec::new(), 3)),
            None,
        );
        let nav = nav.with_control(NavControl::new(Arc::new(Linked), WazeOptions::default()));
        let task = tokio::spawn(fit_scale(f.android.clone(), Arc::new(nav), None, events));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let maps = NavApp::GoogleMaps.package();
        f.android.launch_behind(maps).await.unwrap();
        // With another app in front there is no screen that could hide a route.
        f.android.launch_behind("com.spotify.music").await.unwrap();
        let taken = async {
            while f.android.map_scale() != Some(85) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let within = Duration::from_secs(45);
        tokio::time::timeout(within, taken)
            .await
            .expect("it is taken");
        task.abort();
    }

    /// The Spotify app of Android was opened last.
    #[tokio::test]
    async fn the_driver_is_told_what_a_new_map_quality_waits_for() {
        use crate::nav_control::NavControl;
        use crate::waydroid::tests::Fakes;
        use crate::waze::WazeOptions;
        use carlink_core::VehicleBus;
        use carlink_core::config::MapQuality;

        for (linked, route, told) in [
            (true, false, None),
            (false, false, Some("after Restart all apps")),
            (true, true, Some("when your route ends")),
            (false, true, Some("when your route ends")),
        ] {
            let f = Fakes::new();
            f.android.set_screen((1334, 882), Some((1920, 882)));
            f.android.launch("com.spotify.music").await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let events = EventBus::new(64);
            let cfg = crate::testkit::config_in(dir.path());
            let nav = NavigationService::new(
                Arc::new(cfg),
                VehicleBus::new(5_000),
                events.clone(),
                Arc::new(RecordingHost::ready()),
                Arc::new(crate::geocode::GeocoderChain::new(Vec::new(), 3)),
                None,
            );
            if route {
                let lake = Destination::from_coords(
                    "Lake",
                    GeoPoint::new(30.5, -97.5),
                    DestinationSource::Screen,
                );
                let drive = NavRequest {
                    destination: lake,
                    app: Some(NavApp::GoogleMaps),
                    action: NavAction::Navigate,
                    replace_active: false,
                };
                nav.navigate(drive).await.unwrap();
            }
            let nav = if linked {
                let screen = Arc::new(Linked);
                nav.with_control(NavControl::new(screen, WazeOptions::default()))
            } else {
                nav
            };
            let mut seen = events.subscribe();
            let nav = Arc::new(nav);
            // A card that asks something over the map keeps the new one away.
            nav.note_question(true);
            let scale = fit_scale(f.android.clone(), nav.clone(), None, events);
            let task = tokio::spawn(scale);
            tokio::task::yield_now().await;
            f.android.set_map_quality(MapQuality::Smooth).await;
            if let Some(told) = told {
                let Some(CoreEvent::Toast { text, .. }) = next(&mut seen).await else {
                    panic!("nothing was told");
                };
                assert!(text.contains(told), "{text}");
                assert!(f.android.has_other_scale());
            } else {
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert!(f.android.has_other_scale(), "not under the card");
                nav.note_question(false);
                let taken = async {
                    while f.android.has_other_scale() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(10), taken)
                    .await
                    .expect("it is taken at once");
                assert!(next(&mut seen).await.is_none(), "nothing to wait for");
            }
            task.abort();
        }
    }
}
