//! Keeps Android running, and brings back the app that was in front when Android had
//! to start again.

use std::sync::Arc;
use std::time::Duration;

use carlink_core::ToastLevel;
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::shutdown::Shutdown;
use carlink_core::task::keep_running;
use tokio::sync::watch;

use crate::android_health::Phase;
use crate::launcher::Launcher;
use crate::navigation::NavigationService;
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

/// Starts the tasks.
pub fn spawn(
    android: &Arc<Waydroid>,
    launcher: &Arc<Launcher>,
    nav: &Arc<NavigationService>,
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
    let scale = fit_scale(android.clone(), nav.clone());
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
/// route. As soon as the map app in front surely has none, Android takes it.
async fn fit_scale(android: Arc<Waydroid>, nav: Arc<NavigationService>) {
    let (mut place, mut quality) = (android.window_place(), android.quality_news());
    loop {
        tokio::select! {
            changed = place.changed() => if changed.is_err() { return },
            changed = quality.changed() => if changed.is_err() { return },
            () = tokio::time::sleep(ROUTE_AGAIN), if android.has_other_scale() => {}
        }
        if !android.has_other_scale() {
            continue;
        }
        let free = no_route(|| {
            let (android, nav) = (android.clone(), nav.clone());
            async move {
                for app in android.maps_in_front() {
                    let found = nav.has_route(app).await;
                    if found.is_some() {
                        return found;
                    }
                }
                None
            }
        });
        if free.await && android.has_other_scale() {
            tracing::info!("no route runs: Android takes its new scale");
            android.take_scale().await;
        }
    }
}

/// `true` when some looks in a row say that no route runs.
async fn no_route<F: Future<Output = Option<bool>>>(mut look: impl FnMut() -> F) -> bool {
    let mut plain = 0;
    for _ in 0..ROUTE_LOOKS {
        tokio::time::sleep(ROUTE_PAUSE).await;
        match look().await {
            Some(true) => return false,
            Some(false) => plain += 1,
            None => plain = 0,
        }
        if plain >= PLAIN_LOOKS {
            return true;
        }
    }
    false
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
    use crate::launcher::tests::launcher_on;
    use crate::testkit::RecordingHost;
    use carlink_core::AppId;
    use carlink_core::nav::{
        Destination, DestinationSource, GeoPoint, NavAction, NavApp, NavRequest,
    };
    use carlink_core::services::{AppLauncher, Navigator};
    use carlink_core::shutdown::ShutdownHandle;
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
        assert!(free(&[None, plain, None, plain, plain, plain]).await);
        assert!(!free(&[plain, plain, route, plain, plain, plain]).await);
        assert!(!free(&[plain, plain, None, plain, plain]).await);
        assert!(!free(&[]).await);
    }
}
