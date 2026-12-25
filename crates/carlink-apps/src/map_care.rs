//! Finds a damaged map while Waze runs, and mends it when that costs no route.
//!
//! A power cut is mended at the start already (`waydroid/files.rs`). This is for what
//! that did not find, and for a card that fails later. The sign is the file itself, which
//! fails SQLite's own check: a slow internet, a hidden map or a line in a log is none.

use std::sync::Arc;
use std::time::Duration;

use carlink_core::event::EventBus;
use carlink_core::nav::NavApp;
use carlink_core::services::AppLauncher;
use carlink_core::shutdown::Shutdown;
use carlink_core::{AppId, ToastLevel};

use crate::android_watch::surely_no_route;
use crate::launcher::Launcher;
use crate::navigation::NavigationService;
use crate::waydroid::Waydroid;

/// The first look comes this long after the start, then one every ten minutes.
const FIRST: Duration = Duration::from_secs(90);
const EVERY: Duration = Duration::from_secs(600);
/// One look may have met Waze in the middle of its writing.
const AGAIN: Duration = Duration::from_secs(30);
/// While a route runs, it is looked so often whether it still does.
const WAIT: Duration = Duration::from_secs(60);
/// A map that breaks again and again is not mended for ever.
const CURES: u32 = 2;

const WAS_DAMAGED: &str = "Waze's map was damaged. It loads again";
const STARTS_AGAIN: &str = "Waze starts again to repair its map";
const OFFER: &str = "Waze's map is damaged. Restart Waze in Settings";

/// Starts the tasks.
pub fn spawn(
    android: &Arc<Waydroid>,
    launcher: &Arc<Launcher>,
    nav: &Arc<NavigationService>,
    events: &EventBus,
    shutdown: &Shutdown,
) {
    let (mut cures, bus) = (android.cures(), events.clone());
    let told = async move {
        while cures.changed().await.is_ok() {
            // A warning, because only those are shown over an app.
            bus.toast(ToastLevel::Warning, WAS_DAMAGED);
        }
    };
    let (a, b, c) = (android.clone(), android.clone(), android.clone());
    let (nav, launcher) = (nav.clone(), launcher.clone());
    let (bus, offers) = (events.clone(), events.clone());
    let mut stop = shutdown.clone();
    tokio::spawn(async move {
        let looks = care(
            || a.map_is_damaged(),
            || surely_no_route(&b, &nav),
            || cure(&c, &launcher, &bus),
            || offers.toast(ToastLevel::Warning, OFFER),
        );
        tokio::select! {
            () = stop.wait() => {}
            _ = async { tokio::join!(told, looks) } => {}
        }
    });
}

/// Before Waze opens again its files are checked once more, and only then the damaged
/// one is removed.
async fn cure(android: &Waydroid, launcher: &Launcher, events: &EventBus) {
    tracing::warn!("the map of Waze is damaged: Waze starts anew");
    let done = if launcher.android_in_front() == Some(AppId::Waze) {
        events.toast(ToastLevel::Warning, STARTS_AGAIN);
        launcher.restart(AppId::Waze).await
    } else {
        // Nobody sees it now. It is mended when it is opened.
        android.force_stop(NavApp::Waze.package()).await
    };
    if let Err(e) = done {
        tracing::warn!(error = %e, "Waze did not start anew");
    }
}

/// `damaged` looks at the file, `free` says whether a restart surely costs no route.
async fn care<D, F, C>(
    damaged: impl Fn() -> D,
    free: impl Fn() -> F,
    cure: impl Fn() -> C,
    offer: impl Fn(),
) where
    D: Future<Output = Option<bool>>,
    F: Future<Output = bool>,
    C: Future<Output = ()>,
{
    let mut cures = 0;
    let mut pause = FIRST;
    while cures < CURES {
        tokio::time::sleep(std::mem::replace(&mut pause, EVERY)).await;
        if damaged().await != Some(true) {
            continue;
        }
        tokio::time::sleep(AGAIN).await;
        if damaged().await != Some(true) {
            continue;
        }
        let mut told = false;
        loop {
            if free().await {
                cure().await;
                cures += 1;
                break;
            }
            if !std::mem::replace(&mut told, true) {
                tracing::warn!("the map of Waze is damaged, and a route may run");
                offer();
            }
            tokio::time::sleep(WAIT).await;
            if damaged().await == Some(false) {
                // The driver did it.
                break;
            }
        }
    }
    tracing::warn!("the map of Waze was mended {CURES} times: the card may be failing");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
    use tokio::time::sleep;

    #[derive(Default)]
    struct Truck {
        damaged: AtomicBool,
        busy: AtomicBool,
        route: AtomicBool,
        looks: AtomicU32,
        cures: AtomicU32,
        offers: AtomicU32,
    }

    fn drive(truck: &Arc<Truck>, heals: bool) {
        let t = truck.clone();
        tokio::spawn(async move {
            care(
                || {
                    t.looks.fetch_add(1, SeqCst);
                    let known = !t.busy.load(SeqCst);
                    std::future::ready(known.then(|| t.damaged.load(SeqCst)))
                },
                || std::future::ready(!t.route.load(SeqCst)),
                || {
                    t.cures.fetch_add(1, SeqCst);
                    t.damaged.store(!heals, SeqCst);
                    std::future::ready(())
                },
                || {
                    t.offers.fetch_add(1, SeqCst);
                },
            )
            .await;
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_damaged_map_is_mended_when_no_route_runs() {
        let truck = Arc::new(Truck::default());
        drive(&truck, true);
        sleep(FIRST + 3 * EVERY).await;
        assert_eq!(truck.cures.load(SeqCst), 0);
        assert!(truck.looks.load(SeqCst) <= 4, "it costs next to nothing");
        // Nobody can tell: nothing happens.
        truck.damaged.store(true, SeqCst);
        truck.busy.store(true, SeqCst);
        sleep(2 * EVERY).await;
        assert_eq!(truck.cures.load(SeqCst), 0);
        truck.busy.store(false, SeqCst);
        sleep(EVERY + 2 * AGAIN).await;
        assert_eq!(truck.cures.load(SeqCst), 1);
        assert_eq!(truck.offers.load(SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn with_a_route_it_is_only_said_once() {
        let truck = Arc::new(Truck::default());
        truck.damaged.store(true, SeqCst);
        truck.route.store(true, SeqCst);
        drive(&truck, true);
        sleep(FIRST + 5 * EVERY).await;
        assert_eq!(truck.offers.load(SeqCst), 1);
        assert_eq!(truck.cures.load(SeqCst), 0);
        truck.route.store(false, SeqCst);
        sleep(2 * WAIT).await;
        assert_eq!(truck.cures.load(SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_card_that_fails_does_not_restart_waze_for_ever() {
        let truck = Arc::new(Truck::default());
        truck.damaged.store(true, SeqCst);
        drive(&truck, false);
        sleep(20 * EVERY).await;
        assert_eq!(truck.cures.load(SeqCst), CURES);
    }
}
