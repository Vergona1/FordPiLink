//! When Android starts after power-on, how much of the Pi it gets then, and what the
//! car screen is told of it.
//!
//! The link to the car comes first: Android needs about 30 s of all processors, and
//! a car that is not answered in time stops asking. That was once a pause of 40 s
//! before Android. Now it starts early and only gets what is left over, until the car
//! shows our picture, or until Android is there and no car is being connected.

use std::sync::Arc;
use std::time::Duration;

use carlink_core::event::{CoreEvent, EventBus, LinkPhase};
use carlink_core::shutdown::Shutdown;
use carlink_core::{AndroidPhase, AndroidStatus, AppId};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::android_health::Phase;
use crate::waydroid::Waydroid;

/// With `start_at_boot`, how long Android waits for the car to show our picture. The
/// compositor and the sound are up by then, and the car has begun to ask.
const START_AFTER: Duration = Duration::from_secs(12);

/// Android is not held back for longer than this at one start.
const HELD_BACK: Duration = Duration::from_secs(60);

/// Pause between two tries to change its share.
const PACE_RETRY: Duration = Duration::from_secs(2);

/// Starts the tasks. Returns whether the car shows our picture.
pub fn spawn(
    android: &Arc<Waydroid>,
    events: &EventBus,
    shutdown: &Shutdown,
) -> watch::Receiver<bool> {
    let (streams, shown) = watch::channel(false);
    let (link, links) = watch::channel(LinkPhase::Idle);
    let mut stop = shutdown.clone();
    let follow = follow_car(events.clone(), streams, link);
    let share = {
        let android = android.clone();
        async move {
            let phase = android.phase();
            hold_back(phase, links, |low| {
                let android = android.clone();
                async move { android.set_pace(low).await.unwrap_or(false) }
            })
            .await;
        }
    };
    let tell = tell(android.clone(), events.clone());
    let android = android.clone();
    tokio::spawn(async move {
        tokio::select! {
            () = stop.wait() => {}
            _ = async { tokio::join!(follow, share, tell, android.follow_drawing()) } => {}
        }
    });
    shown
}

/// The moment to start Android: at once when the car shows our picture, else a little
/// after the start.
pub async fn moment(mut streams: watch::Receiver<bool>) {
    let shown = async {
        if streams.wait_for(|on| *on).await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        () = shown => {}
        () = tokio::time::sleep(START_AFTER) => {}
    }
}

async fn follow_car(
    events: EventBus,
    streams: watch::Sender<bool>,
    phase: watch::Sender<LinkPhase>,
) {
    let mut events = events.subscribe();
    loop {
        match events.recv().await {
            Ok(CoreEvent::Link(link)) => {
                let on = link.phase == LinkPhase::Streaming;
                streams.send_if_modified(|was| std::mem::replace(was, on) != on);
                phase.send_if_modified(|was| std::mem::replace(was, link.phase) != link.phase);
            }
            Err(RecvError::Closed) => return,
            _ => {}
        }
    }
}

/// The car has begun to talk to us, and its answers must not come late.
const fn connects(link: LinkPhase) -> bool {
    !matches!(
        link,
        LinkPhase::Idle | LinkPhase::GadgetPresented | LinkPhase::Backoff | LinkPhase::Streaming
    )
}

/// Keeps the share of Android small while it starts and the car does not show our
/// picture yet. When Android is there before the car is connected it stays small until
/// then: its apps start now and want everything. `set` answers `false` when that has to
/// be tried again.
async fn hold_back<F: Future<Output = bool>>(
    mut phase: watch::Receiver<Phase>,
    mut link: watch::Receiver<LinkPhase>,
    set: impl Fn(bool) -> F,
) {
    // What the container has. A new one has the usual share.
    let mut has = None;
    let mut began = Instant::now();
    let mut was = Phase::Off;
    loop {
        let now = *phase.borrow_and_update();
        let car = *link.borrow_and_update();
        if now != was {
            if now == Phase::Booting {
                (has, began) = (None, Instant::now());
            }
            was = now;
        }
        let left = HELD_BACK.saturating_sub(began.elapsed());
        let first = match now {
            Phase::Booting => car != LinkPhase::Streaming,
            Phase::Up => connects(car),
            _ => false,
        };
        let low = first && !left.is_zero();
        // Without an Android there is nothing to set.
        let wants = matches!(now, Phase::Booting | Phase::Up) && has != Some(low);
        if wants && set(low).await {
            has = Some(low);
            tracing::info!(low, "the share of Android");
        }
        let pause = if wants && has != Some(low) {
            Some(PACE_RETRY)
        } else {
            low.then_some(left)
        };
        let again = async {
            match pause {
                Some(pause) => tokio::time::sleep(pause).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            changed = phase.changed() => if changed.is_err() { return },
            changed = link.changed() => if changed.is_err() { return },
            () = again => {}
        }
    }
}

/// How far Android is in the words of the car screen. `before` is the last answer.
const fn shown_phase(phase: Phase, before: AndroidPhase) -> AndroidPhase {
    match (phase, before) {
        (Phase::Off, _) => AndroidPhase::Off,
        (Phase::Up, _) => AndroidPhase::Up,
        (Phase::GaveUp, _) => AndroidPhase::Stuck,
        (Phase::Restarting, _)
        | (Phase::Booting, AndroidPhase::Up | AndroidPhase::Restarting | AndroidPhase::Stuck) => {
            AndroidPhase::Restarting
        }
        (Phase::Booting, AndroidPhase::Off | AndroidPhase::Starting) => AndroidPhase::Starting,
    }
}

/// Tells the car screen how far Android is and which app opens, also when the
/// assistant, the phone page or the last drive asked for it.
async fn tell(android: Arc<Waydroid>, events: EventBus) {
    let (mut phase, mut opening, mut drawing) =
        (android.phase(), android.opening(), android.drawing());
    let mut fitting = android.refitting();
    let mut told = AndroidStatus::default();
    loop {
        let now = AndroidStatus {
            phase: shown_phase(*phase.borrow_and_update(), told.phase),
            opening: opening
                .borrow_and_update()
                .as_ref()
                .map(|(_, p)| AppId::from_package(p)),
            drawing: drawing
                .borrow_and_update()
                .as_ref()
                .map(|(_, p)| AppId::from_package(p)),
            fitting: fitting
                .borrow_and_update()
                .as_ref()
                .map(|(_, p)| AppId::from_package(p)),
        };
        if now != told {
            told = now;
            android.note_shown(told.clone());
            events.publish(CoreEvent::Android(told.clone()));
        }
        let changed = tokio::select! {
            changed = phase.changed() => changed,
            changed = opening.changed() => changed,
            changed = drawing.changed() => changed,
            changed = fitting.changed() => changed,
        };
        if changed.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::ChildEnv;
    use crate::waydroid::AndroidHost;
    use carlink_core::event::LinkStatus;
    use std::sync::Mutex;

    #[tokio::test(start_paused = true)]
    async fn android_starts_with_the_picture_of_the_car_or_soon_after() {
        let (streams, shown) = watch::channel(false);
        let start = Instant::now();
        moment(shown.clone()).await;
        assert_eq!(start.elapsed(), START_AFTER);
        let start = Instant::now();
        let ((), ()) = tokio::join!(moment(shown.clone()), async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            streams.send_replace(true);
        });
        assert_eq!(start.elapsed(), Duration::from_secs(3));
        // Without anybody who tells it the time counts.
        streams.send_replace(false);
        drop(streams);
        moment(shown).await;
        assert_eq!(start.elapsed(), Duration::from_secs(3) + START_AFTER);
    }

    #[tokio::test(start_paused = true)]
    async fn android_is_held_back_until_the_car_shows_our_picture_or_it_is_there() {
        let (phase, phases) = watch::channel(Phase::Off);
        let (link, links) = watch::channel(LinkPhase::Idle);
        let set = Arc::new(Mutex::new((Vec::new(), true)));
        let sets = set.clone();
        tokio::spawn(hold_back(phases, links, move |low| {
            let mut sets = sets.lock().unwrap();
            sets.0.push(low);
            std::future::ready(sets.1)
        }));
        let after = |s: u64| {
            let set = set.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(s)).await;
                std::mem::take(&mut set.lock().unwrap().0)
            }
        };
        assert!(after(5).await.is_empty(), "there is none");
        phase.send_replace(Phase::Booting);
        assert_eq!(after(5).await, [true]);
        link.send_replace(LinkPhase::Streaming);
        assert_eq!(after(5).await, [false]);
        phase.send_replace(Phase::Up);
        assert!(after(5).await.is_empty());
        // A new container has the usual share, and gets it all the same.
        phase.send_replace(Phase::Restarting);
        assert!(after(5).await.is_empty());
        phase.send_replace(Phase::Booting);
        assert_eq!(after(5).await, [false]);
        // Without a car, Android that is there is not held back.
        link.send_replace(LinkPhase::Idle);
        phase.send_replace(Phase::Restarting);
        after(1).await;
        phase.send_replace(Phase::Booting);
        assert_eq!(after(1).await, [true]);
        phase.send_replace(Phase::Up);
        assert_eq!(after(1).await, [false]);
        // While a car is being connected it is, until our picture is there.
        phase.send_replace(Phase::Restarting);
        after(1).await;
        phase.send_replace(Phase::Booting);
        after(1).await;
        link.send_replace(LinkPhase::Iap2Negotiating);
        phase.send_replace(Phase::Up);
        assert!(after(5).await.is_empty(), "the share stays small");
        link.send_replace(LinkPhase::Streaming);
        assert_eq!(after(1).await, [false]);
        // A car that comes back much later finds the usual share.
        after(HELD_BACK.as_secs()).await;
        link.send_replace(LinkPhase::Connecting);
        assert!(after(5).await.is_empty());
        link.send_replace(LinkPhase::Idle);
        // Nor one that takes for ever.
        phase.send_replace(Phase::Restarting);
        after(1).await;
        phase.send_replace(Phase::Booting);
        assert_eq!(after(HELD_BACK.as_secs() - 1).await, [true]);
        assert_eq!(after(2).await, [false]);
        // What did not work is tried again.
        set.lock().unwrap().1 = false;
        phase.send_replace(Phase::Up);
        phase.send_replace(Phase::Restarting);
        after(1).await;
        phase.send_replace(Phase::Booting);
        assert_eq!(after(5).await, [true, true, true]);
    }

    #[test]
    fn a_start_is_told_from_a_new_start() {
        use AndroidPhase as A;
        let mut shown = A::default();
        for (phase, wanted) in [
            (Phase::Booting, A::Starting),
            (Phase::Up, A::Up),
            // By itself.
            (Phase::Booting, A::Restarting),
            (Phase::Up, A::Up),
            (Phase::Restarting, A::Restarting),
            (Phase::Booting, A::Restarting),
            (Phase::GaveUp, A::Stuck),
            (Phase::Booting, A::Restarting),
            (Phase::Off, A::Off),
            (Phase::Booting, A::Starting),
        ] {
            shown = shown_phase(phase, shown);
            assert_eq!(shown, wanted);
        }
        assert!(A::Starting.is_starting() && !A::Up.is_starting() && !A::Stuck.is_starting());
    }

    #[tokio::test]
    async fn only_the_picture_on_the_car_counts_as_shown() {
        let android = Waydroid::new(
            carlink_core::Config::default().apps.waydroid,
            ChildEnv::inherit(),
        );
        let events = EventBus::new(16);
        let (_handle, stop) = carlink_core::ShutdownHandle::new();
        let mut shown = spawn(&android, &events, &stop);
        tokio::task::yield_now().await;
        for (phase, on) in [
            (LinkPhase::Negotiated, false),
            (LinkPhase::Streaming, true),
            (LinkPhase::Backoff, false),
        ] {
            events.publish(CoreEvent::Link(LinkStatus {
                phase,
                ..LinkStatus::default()
            }));
            let seen = tokio::time::timeout(Duration::from_secs(2), shown.wait_for(|s| *s == on));
            assert!(seen.await.is_ok(), "{phase:?}");
        }
    }

    #[tokio::test]
    async fn the_screen_is_told_of_every_app_that_opens() {
        let f = crate::waydroid::tests::Fakes::new();
        let events = EventBus::new(16);
        let mut seen = events.subscribe();
        tokio::spawn(tell(f.android.clone(), events));
        f.android.launch("com.waze").await.unwrap();
        let mut all = Vec::new();
        while let Ok(Ok(event)) =
            tokio::time::timeout(Duration::from_millis(300), seen.recv()).await
        {
            if let CoreEvent::Android(status) = event {
                all.push(status);
            }
        }
        assert!(all.iter().any(|s| s.opening == Some(AppId::Waze)));
        let last = all.last().unwrap();
        assert_eq!((last.phase, &last.opening), (AndroidPhase::Up, &None));
        // For a screen that has missed it.
        assert_eq!(AndroidHost::shown_status(&*f.android), *last);
    }
}
