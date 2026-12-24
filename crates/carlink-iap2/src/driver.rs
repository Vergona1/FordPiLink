//! Tokio driver: pumps an [`Iap2Session`] over a [`BytePipe`] until the link
//! goes down or shutdown is requested. All protocol logic lives in the
//! session; this file only moves bytes, events and timers, and keeps the
//! files of `[iap2]` (see `persist.rs`).

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use carlink_core::BytePipe;
use carlink_core::Shutdown;
use carlink_core::config::{Iap2Config, Iap2StartStrategy};
use tokio::sync::mpsc::{self, error::TrySendError};
use tracing::{info, warn};

use crate::persist::{self, StrategyStore};
use crate::session::{Iap2Session, SessionTunables};
use crate::{Iap2Command, Iap2Error, Iap2Event, LinkDownReason};

/// Longest the driver waits to hand the final `Down` event to a consumer.
const DOWN_DELIVERY_TIMEOUT: Duration = Duration::from_secs(1);
/// Longest the driver waits for a consumer to take one non-telemetry event.
const EVENT_DELIVERY_TIMEOUT: Duration = Duration::from_secs(1);
/// Longest the driver waits for the USB writer to take one block. While it
/// waits no acknowledgement leaves, so the car gives up on the link anyway.
const TRANSMIT_STALL_TIMEOUT: Duration = Duration::from_secs(5);
/// 2024-01-01T00:00:00Z. A system clock before this has not been set.
const CLOCK_PLAUSIBLE_AFTER_UNIX: u64 = 1_704_067_200;

/// Pumps a session over `pipe` until the link ends.
///
/// With `iap2.persist_strategy` the start strategy that worked last time is
/// used, and the one that works now (or `Modern`, when the car ignores our
/// rejection) is stored. Without `iap2.device_uuid` the UUID is generated once
/// and kept in `iap2.device_uuid_path`.
///
/// Returns the reason the link ended. Events are sent on `events`, and the
/// last one is `Iap2Event::Down(reason)` with the same reason, exactly once
/// (it is dropped only when the consumer does not take it within a second).
/// The call returns [`LinkDownReason::TransportClosed`] when the car side
/// closes and [`LinkDownReason::Shutdown`] on shutdown or when the consumer
/// stops taking events. The caller restarts the USB phase on any reason.
pub async fn run(
    cfg: Iap2Config,
    pipe: BytePipe,
    events: mpsc::Sender<Iap2Event>,
    commands: mpsc::Receiver<Iap2Command>,
    shutdown: Shutdown,
) -> Result<LinkDownReason, Iap2Error> {
    let tunables = SessionTunables::from_config(&cfg);
    run_with_tunables(cfg, tunables, pipe, events, commands, shutdown).await
}

/// Like [`run`], with explicit values for the UNCONFIRMED switches (send gate,
/// authentication first, advertised window, device UUID and so on).
///
/// With `send_time_update` on, the system clock (UTC, with the offsets of the
/// tunables) is given to the session for DeviceTimeUpdate, unless the clock is
/// plainly unset (before 2024).
pub async fn run_with_tunables(
    mut cfg: Iap2Config,
    mut tunables: SessionTunables,
    mut pipe: BytePipe,
    events: mpsc::Sender<Iap2Event>,
    mut commands: mpsc::Receiver<Iap2Command>,
    mut shutdown: Shutdown,
) -> Result<LinkDownReason, Iap2Error> {
    let loaded = persist::load(&cfg, tunables.needs_device_uuid()).await;
    let mut store = StrategyStore::new(&cfg, loaded.strategy);
    if let Some(strategy) = loaded.strategy {
        cfg.start_strategy = strategy;
    }
    if loaded.device_uuid.is_some() {
        tunables.device_uuid = loaded.device_uuid;
    }
    let clock = device_clock(&tunables, SystemTime::now());
    let (tz, dst) = (tunables.tz_offset_minutes, tunables.dst_offset_minutes);
    let mut session = Iap2Session::with_tunables(&cfg, tunables);
    session.start(Instant::now());
    if let Some(unix_seconds) = clock {
        session.set_device_clock(unix_seconds, tz, dst);
    }
    let mut dropped = 0u64;
    let mut commands_open = true;
    let reason = loop {
        if let Some(reason) = flush(
            &mut session,
            &mut pipe,
            &events,
            &mut shutdown,
            &mut dropped,
            &mut store,
        )
        .await
        {
            break reason;
        }
        let deadline = session.next_deadline();
        tokio::select! {
            biased;
            () = shutdown.wait() => break LinkDownReason::Shutdown,
            chunk = pipe.rx.recv() => match chunk {
                Some(bytes) => session.handle_bytes(&bytes, Instant::now()),
                None => break LinkDownReason::TransportClosed,
            },
            command = commands.recv(), if commands_open => match command {
                Some(command) => {
                    // The session stamps what it sends with the time of its
                    // last handle_* call, so refresh that first.
                    session.handle_timeout(Instant::now());
                    if let Err(e) = session.send(command) {
                        warn!(error = %e, "iap2: command refused");
                    }
                }
                None => commands_open = false,
            },
            () = sleep_until_opt(deadline) => session.handle_timeout(Instant::now()),
        }
    };
    if reason == LinkDownReason::Shutdown {
        stop_session(&mut session, &pipe);
    }
    if reason == LinkDownReason::RejectionNotHonoured {
        store.record(Iap2StartStrategy::Modern);
    }
    // Before Down: the next attempt may start as soon as the daemon sees it.
    store.settle().await;
    Ok(finish(&events, reason).await)
}

/// The clock for DeviceTimeUpdate: seconds since 1970 when the switch is on
/// and the system clock looks set.
fn device_clock(tunables: &SessionTunables, now: SystemTime) -> Option<u64> {
    if !tunables.send_time_update {
        return None;
    }
    let unix_seconds = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    if unix_seconds <= CLOCK_PLAUSIBLE_AFTER_UNIX {
        warn!("iap2: system clock is not set; DeviceTimeUpdate is not sent");
        return None;
    }
    Some(unix_seconds)
}

/// Stops the session on shutdown. Whatever it still has for the car is handed
/// over without waiting, and its own `Down(Requested)` is discarded: the
/// consumer gets exactly one `Down(Shutdown)` from [`finish`].
fn stop_session(session: &mut Iap2Session, pipe: &BytePipe) {
    session.handle_timeout(Instant::now());
    let _ = session.send(Iap2Command::RequestStop);
    while let Some(block) = session.poll_transmit() {
        if pipe.tx.try_send(block).is_err() {
            break;
        }
    }
    while session.poll_event().is_some() {}
}

/// Sleeps until `deadline`, or forever when there is none.
async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
        None => std::future::pending().await,
    }
}

/// Sends every queued block and event. Returns the end reason when the link
/// went down, the far side is gone, a peer stopped taking what we send, or
/// shutdown was requested while waiting. The `Down` event itself is left to
/// [`finish`].
async fn flush(
    session: &mut Iap2Session,
    pipe: &mut BytePipe,
    events: &mpsc::Sender<Iap2Event>,
    shutdown: &mut Shutdown,
    dropped: &mut u64,
    store: &mut StrategyStore,
) -> Option<LinkDownReason> {
    while let Some(block) = session.poll_transmit() {
        tokio::select! {
            biased;
            () = shutdown.wait() => return Some(LinkDownReason::Shutdown),
            sent = tokio::time::timeout(TRANSMIT_STALL_TIMEOUT, pipe.tx.send(block)) => match sent {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return Some(LinkDownReason::TransportClosed),
                Err(_) => {
                    warn!(
                        timeout_ms = TRANSMIT_STALL_TIMEOUT.as_millis(),
                        "iap2: the transport takes no more bytes; giving up on the link"
                    );
                    return Some(LinkDownReason::TransportClosed);
                }
            },
        }
    }
    // A car may answer the rejection by leaving or by cutting our power. The
    // next run then starts the other way; Ready stores what worked.
    if session.rejection_is_open() {
        store.record(Iap2StartStrategy::Modern);
    }
    while let Some(event) = session.poll_event() {
        match event {
            Iap2Event::Down(reason) => return Some(reason),
            // Telemetry is replaced by the next sample, so a consumer that is
            // behind loses samples, never the link. Warn at powers of two.
            Iap2Event::Nmea(_) | Iap2Event::VehicleStatus(_) => match events.try_send(event) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    *dropped += 1;
                    if dropped.is_power_of_two() {
                        warn!(
                            dropped = *dropped,
                            "iap2: consumer is behind; dropping location or vehicle samples"
                        );
                    }
                }
                Err(TrySendError::Closed(_)) => return Some(LinkDownReason::Shutdown),
            },
            other => {
                if let Iap2Event::Ready { used_strategy } = &other {
                    store.record(*used_strategy);
                }
                tokio::select! {
                    biased;
                    () = shutdown.wait() => return Some(LinkDownReason::Shutdown),
                    sent = tokio::time::timeout(EVENT_DELIVERY_TIMEOUT, events.send(other)) => match sent {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => return Some(LinkDownReason::Shutdown),
                        Err(_) => {
                            warn!(
                                timeout_ms = EVENT_DELIVERY_TIMEOUT.as_millis(),
                                "iap2: the event consumer is stalled; stopping the session"
                            );
                            return Some(LinkDownReason::Shutdown);
                        }
                    },
                }
            }
        }
    }
    None
}

/// Ends the run: delivers the one `Down(reason)`, bounded in time so a
/// stalled consumer cannot hold up shutdown.
async fn finish(events: &mpsc::Sender<Iap2Event>, reason: LinkDownReason) -> LinkDownReason {
    let delivery = events.send(Iap2Event::Down(reason));
    if tokio::time::timeout(DOWN_DELIVERY_TIMEOUT, delivery)
        .await
        .is_err()
    {
        warn!(
            ?reason,
            "iap2: the Down event was not taken by the consumer"
        );
    }
    info!(?reason, "iap2 driver finished");
    reason
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FakeCar, FakeCarOptions};
    use carlink_core::ShutdownHandle;

    /// The default configuration with its files in `dir`.
    fn cfg_in(dir: &tempfile::TempDir) -> Iap2Config {
        Iap2Config {
            strategy_path: dir.path().join("strategy.json"),
            device_uuid_path: dir.path().join("uuid"),
            ..Iap2Config::default()
        }
    }

    #[tokio::test]
    async fn driver_brings_up_a_fake_car_and_honours_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let (phone_end, mut car_end) = BytePipe::pair(64);
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let (_command_tx, command_rx) = mpsc::channel(16);
        let (handle, shutdown) = ShutdownHandle::new();
        let cfg = Iap2Config {
            start_strategy: Iap2StartStrategy::Modern,
            ..cfg_in(&dir)
        };
        let driver = tokio::spawn(run(cfg, phone_end, event_tx, command_rx, shutdown));

        let mut car = FakeCar::new(FakeCarOptions {
            offer_carplay_start: true,
            ..FakeCarOptions::default()
        });
        let car_task = tokio::spawn(async move {
            for block in car.connect() {
                if car_end.tx.send(block).await.is_err() {
                    return;
                }
            }
            while let Some(block) = car_end.rx.recv().await {
                for reply in car.handle_bytes(&block) {
                    if car_end.tx.send(reply).await.is_err() {
                        return;
                    }
                }
            }
        });

        let mut saw_start = false;
        let mut saw_ready = false;
        let waited = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = event_rx.recv().await {
                match event {
                    Iap2Event::CarPlayStart(_) => saw_start = true,
                    Iap2Event::Ready { .. } => saw_ready = true,
                    _ => {}
                }
                if saw_ready && saw_start {
                    break;
                }
            }
        })
        .await;
        assert!(waited.is_ok(), "bring-up did not finish in time");
        assert!(saw_ready);
        assert!(saw_start, "CarPlayStartSession arrives after availability");

        handle.trigger();
        let reason = tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("driver stops on shutdown")
            .expect("driver task joins")
            .expect("driver returns a reason");
        assert_eq!(reason, LinkDownReason::Shutdown);
        car_task.abort();
        // Exactly one Down reaches the consumer, with the returned reason.
        let mut downs = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let Iap2Event::Down(r) = event {
                downs.push(r);
            }
        }
        assert_eq!(downs, vec![LinkDownReason::Shutdown]);
    }

    /// Runs a fake car against the far end of the pipe.
    fn spawn_car(car: FakeCar, car_end: BytePipe) -> tokio::task::JoinHandle<FakeCar> {
        tokio::spawn(car.run(car_end, None))
    }

    /// Runs one attachment until `until` matches an event (then the car
    /// leaves the bus) or the run ends. Returns the events, the reason and
    /// the car.
    async fn attach(
        cfg: Iap2Config,
        car: FakeCar,
        until: fn(&Iap2Event) -> bool,
    ) -> (Vec<Iap2Event>, LinkDownReason, FakeCar) {
        let (phone_end, car_end) = BytePipe::pair(64);
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let (_command_tx, command_rx) = mpsc::channel(4);
        let (_handle, shutdown) = ShutdownHandle::new();
        let driver = tokio::spawn(run(cfg, phone_end, event_tx, command_rx, shutdown));
        let (gone_tx, gone_rx) = tokio::sync::oneshot::channel::<()>();
        let car_task = tokio::spawn(async move {
            let mut car = car;
            tokio::select! {
                () = car.drive(car_end, None) => {}
                _ = gone_rx => {}
            }
            car
        });
        let mut gone_tx = Some(gone_tx);
        let mut seen = Vec::new();
        let done = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = event_rx.recv().await {
                if until(&event)
                    && let Some(tx) = gone_tx.take()
                {
                    let _ = tx.send(());
                }
                seen.push(event);
            }
        });
        done.await.expect("the run ends");
        let reason = driver.await.expect("joins").expect("a reason");
        (seen, reason, car_task.await.expect("car joins"))
    }

    fn is_ready(event: &Iap2Event) -> bool {
        matches!(event, Iap2Event::Ready { .. })
    }

    fn announced_uuid(car: &FakeCar) -> Option<String> {
        car.received
            .iter()
            .rev()
            .find(|m| m.id == crate::csm::id::DEVICE_UUID_UPDATE)
            .and_then(|m| m.text_value(0))
    }

    #[tokio::test]
    async fn a_fresh_pipe_after_a_reattach_is_brought_up_again() {
        let dir = tempfile::tempdir().unwrap();
        let car = FakeCar::new(FakeCarOptions::default());
        let (events, reason, car) = attach(cfg_in(&dir), car, is_ready).await;
        assert_eq!(reason, LinkDownReason::TransportClosed);
        assert_eq!(
            events.last(),
            Some(&Iap2Event::Down(LinkDownReason::TransportClosed))
        );
        let first = announced_uuid(&car).expect("UUID announced");
        let stored = std::fs::read_to_string(dir.path().join("uuid")).unwrap();
        assert_eq!(first, stored, "the generated UUID, not a derived one");
        // The same car, the same configuration, the new pipe of a HostReattach.
        let (events, _, car) = attach(cfg_in(&dir), car, is_ready).await;
        assert!(events.iter().any(is_ready));
        assert!(!events.contains(&Iap2Event::LinkRestarted));
        assert_eq!(announced_uuid(&car), Some(first), "the same phone");
    }

    #[tokio::test]
    async fn a_link_restarted_on_the_same_pipe_is_brought_up_again() {
        let dir = tempfile::tempdir().unwrap();
        let (phone_end, mut car_end) = BytePipe::pair(64);
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let (_command_tx, command_rx) = mpsc::channel(4);
        let (handle, shutdown) = ShutdownHandle::new();
        let driver = tokio::spawn(run(cfg_in(&dir), phone_end, event_tx, command_rx, shutdown));
        let car_task = tokio::spawn(async move {
            let mut car = FakeCar::new(FakeCarOptions::default());
            for _ in 0..2 {
                for block in car.connect() {
                    car_end.tx.send(block).await.expect("driver runs");
                }
                while !car.saw_vehicle_status_request() {
                    let block = car_end.rx.recv().await.expect("driver runs");
                    for reply in car.handle_bytes(&block) {
                        car_end.tx.send(reply).await.expect("driver runs");
                    }
                }
            }
            car_end
        });
        let mut order = Vec::new();
        let waited = tokio::time::timeout(Duration::from_secs(10), async {
            while order != ["ready", "restarted", "ready"] {
                match event_rx.recv().await.expect("driver runs") {
                    Iap2Event::Ready { .. } => order.push("ready"),
                    Iap2Event::LinkRestarted => order.push("restarted"),
                    Iap2Event::Down(reason) => panic!("link went down: {reason:?}"),
                    _ => {}
                }
            }
        });
        waited.await.expect("the second bring-up finishes");
        handle.trigger();
        let _ = driver.await;
        drop(car_task.await);
    }

    #[tokio::test]
    async fn an_ignored_rejection_makes_the_next_attempt_modern() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Iap2Config {
            identification_deadline_ms: 200,
            ..cfg_in(&dir)
        };
        let options = FakeCarOptions {
            offer_carplay_start: true,
            ignore_rejection: true,
            ..FakeCarOptions::default()
        };
        let car = FakeCar::new(options.clone());
        let (_, reason, _) = attach(cfg.clone(), car, |_| false).await;
        assert_eq!(reason, LinkDownReason::RejectionNotHonoured);

        let car = FakeCar::new(options.clone());
        let (events, _, car) = attach(cfg.clone(), car, is_ready).await;
        assert!(events.contains(&Iap2Event::Ready {
            used_strategy: Iap2StartStrategy::Modern
        }));
        let rejected = |car: &FakeCar| {
            car.received
                .iter()
                .any(|m| m.id == crate::csm::id::IDENTIFICATION_REJECTED)
        };
        assert!(!rejected(&car), "accepted on the first 0x1D01");

        // With persistence off the file is neither used nor changed.
        let cfg = Iap2Config {
            persist_strategy: false,
            ..cfg
        };
        let before = std::fs::read(&cfg.strategy_path).unwrap();
        let car = FakeCar::new(options);
        let (_, reason, car) = attach(cfg.clone(), car, |_| false).await;
        assert_eq!(reason, LinkDownReason::RejectionNotHonoured);
        assert!(rejected(&car));
        assert_eq!(std::fs::read(&cfg.strategy_path).unwrap(), before);
    }

    #[tokio::test]
    async fn a_car_that_leaves_after_the_rejection_is_not_rejected_again() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_in(&dir);
        let options = FakeCarOptions {
            offer_carplay_start: true,
            ignore_rejection: true,
            ..FakeCarOptions::default()
        };
        let (pipe, far) = BytePipe::pair(64);
        let (events, _events) = mpsc::channel(64);
        let (_commands, commands) = mpsc::channel(1);
        let (_stop, shutdown) = ShutdownHandle::new();
        let run = tokio::spawn(run(cfg.clone(), pipe, events, commands, shutdown));
        let car = tokio::spawn(FakeCar::new(options.clone()).run(far, None));
        let stored = || std::fs::read_to_string(&cfg.strategy_path).unwrap_or_default();
        // Long before the five seconds after which the car counts as silent.
        tokio::time::timeout(Duration::from_secs(3), async {
            while !stored().contains("modern") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        car.abort();
        run.await.unwrap().unwrap();
        let (events, _, _) = attach(cfg.clone(), FakeCar::new(options), is_ready).await;
        assert!(events.contains(&Iap2Event::Ready {
            used_strategy: Iap2StartStrategy::Modern
        }));
    }

    #[tokio::test]
    async fn the_strategy_that_worked_is_stored_on_ready() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_in(&dir);
        let car = FakeCar::new(FakeCarOptions::default());
        let _ = attach(cfg.clone(), car, is_ready).await;
        let text = std::fs::read_to_string(&cfg.strategy_path).unwrap();
        assert!(
            text.contains(r#""strategy":"reject_start_session""#),
            "{text}"
        );
    }

    #[tokio::test]
    async fn stalled_event_consumer_does_not_block_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let (phone_end, car_end) = BytePipe::pair(64);
        // One slot and nobody reading: the second event cannot be delivered.
        let (event_tx, _event_rx) = mpsc::channel(1);
        let (_command_tx, command_rx) = mpsc::channel(4);
        let (handle, shutdown) = ShutdownHandle::new();
        let driver = tokio::spawn(run(cfg_in(&dir), phone_end, event_tx, command_rx, shutdown));
        let car_task = spawn_car(FakeCar::new(FakeCarOptions::default()), car_end);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let asked = Instant::now();
        handle.trigger();
        let reason = tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("driver stops although the consumer is stalled")
            .expect("driver task joins")
            .expect("driver returns a reason");
        assert_eq!(reason, LinkDownReason::Shutdown);
        // Only the bounded Down delivery may be waited for.
        assert!(asked.elapsed() < DOWN_DELIVERY_TIMEOUT + Duration::from_secs(1));
        car_task.abort();
    }

    #[tokio::test]
    async fn stalled_event_consumer_ends_the_run_without_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let (phone_end, car_end) = BytePipe::pair(64);
        let (event_tx, _event_rx) = mpsc::channel(1);
        let (_command_tx, command_rx) = mpsc::channel(4);
        let (_handle, shutdown) = ShutdownHandle::new();
        let driver = tokio::spawn(run(cfg_in(&dir), phone_end, event_tx, command_rx, shutdown));
        let car_task = spawn_car(FakeCar::new(FakeCarOptions::default()), car_end);
        let reason = tokio::time::timeout(Duration::from_secs(10), driver)
            .await
            .expect("driver gives up on a stalled consumer")
            .expect("driver task joins")
            .expect("driver returns a reason");
        assert_eq!(reason, LinkDownReason::Shutdown);
        car_task.abort();
    }

    #[tokio::test]
    async fn stalled_transport_writer_does_not_block_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        // One slot toward the car and nobody draining it.
        let (phone_end, car_end) = BytePipe::pair(1);
        let (event_tx, mut event_rx) = mpsc::channel(16);
        let (_command_tx, command_rx) = mpsc::channel(4);
        let (handle, shutdown) = ShutdownHandle::new();
        let driver = tokio::spawn(run(cfg_in(&dir), phone_end, event_tx, command_rx, shutdown));
        let mut car = FakeCar::new(FakeCarOptions::default());
        // Detect and SYN: the phone answers with two blocks, the second waits.
        for block in car.connect() {
            car_end.tx.send(block).await.expect("driver is reading");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!driver.is_finished());
        handle.trigger();
        let reason = tokio::time::timeout(Duration::from_secs(2), driver)
            .await
            .expect("driver stops although the writer is stalled")
            .expect("driver task joins")
            .expect("driver returns a reason");
        assert_eq!(reason, LinkDownReason::Shutdown);
        assert_eq!(
            event_rx.recv().await,
            Some(Iap2Event::Down(LinkDownReason::Shutdown))
        );
        drop(car_end);
    }

    #[tokio::test]
    async fn command_after_a_quiet_period_reaches_the_car() {
        let dir = tempfile::tempdir().unwrap();
        let (phone_end, car_end) = BytePipe::pair(64);
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let (command_tx, command_rx) = mpsc::channel(4);
        let (handle, shutdown) = ShutdownHandle::new();
        let driver = tokio::spawn(run(cfg_in(&dir), phone_end, event_tx, command_rx, shutdown));
        let car_task = spawn_car(FakeCar::new(FakeCarOptions::default()), car_end);
        let ready = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = event_rx.recv().await {
                if matches!(event, Iap2Event::Ready { .. }) {
                    return true;
                }
            }
            false
        })
        .await;
        assert_eq!(ready, Ok(true));
        // Longer than the Jaguar retransmission timeout (500 ms) of silence.
        tokio::time::sleep(Duration::from_millis(700)).await;
        command_tx
            .send(Iap2Command::NowPlaying(crate::NowPlayingUpdate {
                title: "Song".into(),
                playing: true,
                ..Default::default()
            }))
            .await
            .expect("driver takes commands");
        tokio::time::sleep(Duration::from_millis(300)).await;
        handle.trigger();
        let reason = tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("driver stops on shutdown")
            .expect("driver task joins")
            .expect("driver returns a reason");
        assert_eq!(reason, LinkDownReason::Shutdown);
        let car = tokio::time::timeout(Duration::from_secs(5), car_task)
            .await
            .expect("the car side ends when the pipe closes")
            .expect("car task joins");
        let titled = car
            .received
            .iter()
            .filter(|m| m.id == crate::csm::id::NOW_PLAYING_UPDATE && m.raw.len() > 6)
            .count();
        assert!(titled >= 1, "the update reached the car");
    }

    #[test]
    fn device_clock_needs_the_switch_and_a_set_clock() {
        let on = SessionTunables {
            send_time_update: true,
            ..SessionTunables::default()
        };
        let set = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let unset = UNIX_EPOCH + Duration::from_secs(86_400);
        assert_eq!(device_clock(&on, set), Some(1_800_000_000));
        assert_eq!(device_clock(&on, unset), None);
        assert_eq!(device_clock(&SessionTunables::default(), set), None);
    }

    #[tokio::test]
    async fn time_update_is_sent_when_switched_on() {
        let dir = tempfile::tempdir().unwrap();
        let (phone_end, car_end) = BytePipe::pair(64);
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let (_command_tx, command_rx) = mpsc::channel(4);
        let (handle, shutdown) = ShutdownHandle::new();
        let tunables = SessionTunables {
            send_time_update: true,
            tz_offset_minutes: -300,
            dst_offset_minutes: 60,
            ..SessionTunables::default()
        };
        let driver = tokio::spawn(run_with_tunables(
            cfg_in(&dir),
            tunables,
            phone_end,
            event_tx,
            command_rx,
            shutdown,
        ));
        let car_task = spawn_car(FakeCar::new(FakeCarOptions::default()), car_end);
        let ready = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = event_rx.recv().await {
                if matches!(event, Iap2Event::Ready { .. }) {
                    return true;
                }
            }
            false
        })
        .await;
        assert_eq!(ready, Ok(true));
        tokio::time::sleep(Duration::from_millis(100)).await;
        handle.trigger();
        let _ = tokio::time::timeout(Duration::from_secs(5), driver).await;
        let car = tokio::time::timeout(Duration::from_secs(5), car_task)
            .await
            .expect("the car side ends when the pipe closes")
            .expect("car task joins");
        let times: Vec<_> = car
            .received
            .iter()
            .filter(|m| m.id == crate::csm::id::DEVICE_TIME_UPDATE)
            .collect();
        assert_eq!(times.len(), 1);
        assert_eq!(
            times[0].param(1).and_then(crate::csm::Param::as_i16),
            Some(-300)
        );
        assert_eq!(times[0].u8_value(2), Some(60));
    }

    #[tokio::test]
    async fn driver_reports_transport_closed() {
        let dir = tempfile::tempdir().unwrap();
        let (phone_end, car_end) = BytePipe::pair(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (_command_tx, command_rx) = mpsc::channel(8);
        let (_handle, shutdown) = ShutdownHandle::new();
        drop(car_end);
        let reason = run(cfg_in(&dir), phone_end, event_tx, command_rx, shutdown)
            .await
            .expect("no protocol error");
        assert_eq!(reason, LinkDownReason::TransportClosed);
        let mut downs = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let Iap2Event::Down(r) = event {
                downs.push(r);
            }
        }
        assert_eq!(downs, vec![LinkDownReason::TransportClosed]);
    }
}
