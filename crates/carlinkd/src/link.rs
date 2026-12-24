//! One USB host phase after another: iAP2 on the bulk pipe, CarPlay on the
//! network link, and what the car says over iAP2 (ARCHITECTURE 5.2 and 6).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use carlink_airplay::hid::CarHidDecoder;
use carlink_airplay::{CarPlayHandle, LinkUp};
use carlink_core::time::mono_ms;
use carlink_core::{
    BytePipe, CarPlayStartHint, Config, CoreEvent, DataSource, DisplayInfo, EventBus, InputEvent,
    LinkPhase, LinkStatus, NetLink, Shutdown, ShutdownHandle, VehicleBus,
};
use carlink_iap2::{Iap2Command, Iap2Event, LinkDownReason};
use carlink_usb::{HostEnd, HostSession};
use carlink_vehicle::VehicleHub;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::calls::Request;
use crate::hub::Hub;
use crate::media::Media;
use crate::report;

/// Longest wait for a task of the link to take over or to end.
const PATIENCE: Duration = Duration::from_secs(3);

/// The first-contact file stops growing here.
const NOTES_LIMIT: u64 = 1024 * 1024;

/// What a simulated session must have shown (`--simulate-for`).
#[derive(Debug, Default)]
pub struct Milestones {
    pub ready: AtomicBool,
    pub nmea: AtomicBool,
    pub vehicle_status: AtomicBool,
}

/// Everything a host phase talks to.
pub struct Link {
    pub cfg: Arc<Config>,
    pub hub: Arc<Hub>,
    pub events: EventBus,
    /// To the CarPlay service.
    pub links: mpsc::Sender<LinkUp>,
    pub carplay: CarPlayHandle,
    /// To the touch layer.
    pub input: mpsc::Sender<InputEvent>,
    pub vehicle: VehicleHub,
    pub vehicle_bus: VehicleBus,
    pub calls: mpsc::Sender<Request>,
    pub media: Media,
    /// Replaces the car's own hint once iAP2 is ready (`--simulate`).
    pub fixed_hint: Option<CarPlayStartHint>,
    pub milestones: Arc<Milestones>,
    pub notes: Notes,
}

/// Serves host phases until shutdown.
pub async fn run(
    link: Arc<Link>,
    mut sessions: mpsc::Receiver<HostSession>,
    mut shutdown: Shutdown,
) {
    loop {
        let session = tokio::select! {
            () = shutdown.wait() => return,
            session = sessions.recv() => match session {
                Some(session) => session,
                None => return,
            },
        };
        host_phase(&link, session, &mut shutdown).await;
    }
}

async fn host_phase(link: &Arc<Link>, mut session: HostSession, shutdown: &mut Shutdown) {
    link.notes.add(format!("usb {:?}", session.car));
    // Only these two move out: dropping `session` at the end of this function
    // is what ends the host phase.
    let mut current = Attachment::start(link, session.iap2, session.net).await;
    loop {
        tokio::select! {
            biased;
            () = shutdown.wait() => break,
            () = phase_ended(&mut session.ended) => break,
            next = session.reattached.recv() => match next {
                Some(again) => {
                    tracing::info!(generation = again.generation, "the car came back; starting over");
                    current.finish().await;
                    current = Attachment::start(link, again.iap2, again.net).await;
                }
                None => break,
            },
            reason = current.iap2_ended() => match reason {
                // The car left the bus. The USB side now either sends a new
                // attachment or ends the phase.
                Some(LinkDownReason::TransportClosed) => {}
                reason => {
                    tracing::warn!(?reason, "iAP2 ended; starting the USB phase again");
                    break;
                }
            },
        }
    }
    current.finish().await;
}

/// Resolves when the USB side ended the phase, or is gone.
async fn phase_ended(ended: &mut watch::Receiver<Option<HostEnd>>) {
    // The guard in the result must not live on: it blocks the USB side.
    let _ = ended.wait_for(Option::is_some).await;
}

/// One appearance of the car on the bus.
struct Attachment {
    ended: watch::Sender<bool>,
    stop: ShutdownHandle,
    iap2: Option<JoinHandle<Option<LinkDownReason>>>,
    /// The CarPlay side sees a closed hint as "no more hints": it stays open
    /// for as long as the attachment lasts.
    _hint: Arc<watch::Sender<Option<CarPlayStartHint>>>,
}

impl Attachment {
    async fn start(link: &Arc<Link>, pipe: BytePipe, net: NetLink) -> Self {
        let (hint_tx, hint) = watch::channel(None);
        let hint_tx = Arc::new(hint_tx);
        let (ended, ended_rx) = watch::channel(false);
        let (stop, listener) = ShutdownHandle::new();
        let up = LinkUp {
            net,
            hint,
            ended: ended_rx,
        };
        if !matches!(
            tokio::time::timeout(PATIENCE, link.links.send(up)).await,
            Ok(Ok(()))
        ) {
            tracing::error!("the CarPlay service does not take the new link");
        }
        let iap2 = tokio::spawn(iap2(link.clone(), pipe, hint_tx.clone(), listener));
        Self {
            ended,
            stop,
            iap2: Some(iap2),
            _hint: hint_tx,
        }
    }

    /// Resolves once, when iAP2 ends by itself. Safe to cancel.
    async fn iap2_ended(&mut self) -> Option<LinkDownReason> {
        let Some(task) = self.iap2.as_mut() else {
            return std::future::pending().await;
        };
        let reason = task.await.unwrap_or_else(|e| {
            tracing::error!(error = %e, "the iAP2 task failed");
            None
        });
        self.iap2 = None;
        reason
    }

    async fn finish(mut self) {
        self.ended.send_replace(true);
        self.stop.trigger();
        if let Some(mut task) = self.iap2.take()
            && tokio::time::timeout(PATIENCE, &mut task).await.is_err()
        {
            tracing::warn!("iAP2 did not stop in time");
            task.abort();
        }
    }
}

/// Runs iAP2 on one pipe and everything the car says there.
async fn iap2(
    link: Arc<Link>,
    pipe: BytePipe,
    hint: Arc<watch::Sender<Option<CarPlayStartHint>>>,
    stop: Shutdown,
) -> Option<LinkDownReason> {
    let (events_tx, events) = mpsc::channel(64);
    let (commands, commands_rx) = mpsc::channel(16);
    let driver = carlink_iap2::run(link.cfg.iap2.clone(), pipe, events_tx, commands_rx, stop);
    let (ended, ()) = tokio::join!(driver, listen(&link, events, commands, &hint));
    ended
        .inspect_err(|e| tracing::error!(error = %e, "iAP2 failed"))
        .ok()
}

async fn sleep_until_mono(deadline: Option<u64>) {
    match deadline {
        Some(at) => tokio::time::sleep(Duration::from_millis(at.saturating_sub(mono_ms()))).await,
        None => std::future::pending().await,
    }
}

async fn listen(
    link: &Arc<Link>,
    mut events: mpsc::Receiver<Iap2Event>,
    commands: mpsc::Sender<Iap2Command>,
    hint: &watch::Sender<Option<CarPlayStartHint>>,
) {
    let mut bus = link.events.subscribe();
    let display = link
        .carplay
        .display()
        .unwrap_or_else(|| DisplayInfo::new(1920, 720, 30));
    let mut hid = CarHidDecoder::new(link.cfg.carplay.voice, display);
    let mut reports: Option<JoinHandle<()>> = None;
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(Iap2Event::Hid(message)) => forward(link, hid.on_message(&message, mono_ms())),
                Some(Iap2Event::Ready { used_strategy }) => {
                    tracing::info!(?used_strategy, "iAP2 is ready");
                    link.milestones.ready.store(true, Ordering::Relaxed);
                    note_ready(link);
                    if let Some(fixed) = &link.fixed_hint {
                        hint.send_replace(Some(fixed.clone()));
                    }
                    if let Some(old) = reports.take() {
                        old.abort();
                    }
                    reports = Some(tokio::spawn(report::run(link.hub.clone(), commands.clone())));
                }
                Some(Iap2Event::CarPlayStart(told)) => {
                    if link.fixed_hint.is_none() {
                        hint.send_replace(Some(told));
                    }
                }
                Some(Iap2Event::LinkRestarted) => {
                    // The old address may be wrong now; the car tells it again.
                    hint.send_replace(None);
                }
                Some(event) => on_event(link, event),
                None => break,
            },
            event = bus.recv() => match event {
                Ok(CoreEvent::Display(display)) => hid.set_display(display),
                Ok(CoreEvent::ScreenOwned(ours)) => {
                    forward(link, hid.set_touch_enabled(ours, mono_ms()));
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            },
            () = sleep_until_mono(hid.next_deadline()) => forward(link, hid.tick(mono_ms())),
        }
    }
    forward(link, hid.release_all(mono_ms()));
    // After the last event of this link, so nothing revives the old position.
    link.vehicle.source_lost(DataSource::Iap2Location);
    if let Some(task) = reports {
        task.abort();
    }
}

/// The phase, unless the CarPlay side is already further.
fn note_ready(link: &Link) {
    let now = link.hub.read(|s| s.link.clone());
    if matches!(
        now.phase,
        LinkPhase::HostAttached | LinkPhase::Iap2Negotiating
    ) {
        link.events.publish(CoreEvent::Link(LinkStatus {
            phase: LinkPhase::Iap2Ready,
            detail: None,
            attempt: now.attempt,
        }));
    }
}

fn forward(link: &Link, events: Vec<InputEvent>) {
    for event in events {
        if let InputEvent::Voice { trigger } = &event {
            link.events.publish(CoreEvent::Voice(*trigger));
        }
        if link.input.try_send(event).is_err() {
            tracing::warn!("input from the car dropped: the touch layer is behind");
        }
    }
}

fn on_event(link: &Arc<Link>, event: Iap2Event) {
    match event {
        Iap2Event::Nmea(sentence) => {
            link.milestones.nmea.store(true, Ordering::Relaxed);
            link.vehicle
                .ingest_nmea(&sentence, DataSource::Iap2Location);
        }
        Iap2Event::VehicleStatus(status) => {
            link.milestones
                .vehicle_status
                .store(true, Ordering::Relaxed);
            link.vehicle.ingest_iap2_status(&status);
        }
        Iap2Event::Identified(car) => {
            link.notes.add(format!("iap2 {car:?}"));
            link.vehicle_bus.set_car_info(car.to_car_info());
        }
        Iap2Event::CallControl(command) => {
            if link.calls.try_send(Request::Car(command)).is_err() {
                tracing::warn!("call request of the car dropped: the phone is busy");
            }
        }
        Iap2Event::Seek(to) => {
            let media = link.media.clone();
            tokio::spawn(async move {
                if let Err(e) = media.seek(to).await {
                    tracing::warn!(error = %e, "seek from the car failed");
                }
            });
        }
        Iap2Event::PowerOffered { max_current_ma } => {
            tracing::info!(max_current_ma, "the car offers power");
            link.notes.add(format!("power offered {max_current_ma} mA"));
        }
        Iap2Event::Unhandled { id, payload } => {
            tracing::info!(id = format_args!("{id:#06x}"), "unknown iAP2 message");
            let shown: String = payload
                .iter()
                .take(512)
                .map(|b| format!("{b:02x}"))
                .collect();
            link.notes.add(format!("iap2 message {id:#06x}: {shown}"));
        }
        Iap2Event::LinkUp { max_payload } => tracing::info!(max_payload, "iAP2 link is up"),
        Iap2Event::Down(reason) => tracing::info!(?reason, "iAP2 link is down"),
        // Handled where the hint, the decoder and the commands are.
        Iap2Event::Ready { .. }
        | Iap2Event::CarPlayStart(_)
        | Iap2Event::LinkRestarted
        | Iap2Event::Hid(_) => {}
    }
}

/// The first-contact file of the USB and iAP2 side, written on its own task.
#[derive(Clone)]
pub struct Notes(Option<mpsc::Sender<String>>);

impl Notes {
    /// Writes to `<log_dir>/first-contact-link.log` when
    /// `carplay.first_contact_dump` is on.
    pub fn start(cfg: &Config) -> Self {
        if !cfg.carplay.first_contact_dump {
            return Self(None);
        }
        let path = cfg.general.log_dir.join("first-contact-link.log");
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(write_notes(path, rx));
        Self(Some(tx))
    }

    fn add(&self, line: String) {
        if let Some(tx) = &self.0
            && tx.try_send(line).is_err()
        {
            tracing::debug!("first-contact note dropped");
        }
    }
}

async fn write_notes(path: PathBuf, mut lines: mpsc::Receiver<String>) {
    while let Some(line) = lines.recv().await {
        let path = path.clone();
        let line = format!("{} {line}", carlink_core::time::unix_ms());
        let done = tokio::task::spawn_blocking(move || {
            let full = std::fs::metadata(&path).is_ok_and(|m| m.len() > NOTES_LIMIT);
            if full {
                return Ok(());
            }
            carlink_core::fsutil::append_line_synced(&path, &line)
        })
        .await;
        if let Ok(Err(e)) = done {
            tracing::warn!(error = %e, "first-contact file not writable; no more notes");
            return;
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use carlink_airplay::{CarPlayService, SessionIo};
    use carlink_core::HostReattach;
    use carlink_core::transport::BYTE_PIPE_DEPTH;
    use carlink_iap2::testing::{FakeCar, FakeCarOptions};
    use carlink_usb::{CarShape, CarUsbInfo};

    fn net() -> NetLink {
        NetLink {
            ifname: "sim0".into(),
            ifindex: 0,
            mac: [2, 0, 0, 0, 0, 1],
        }
    }

    /// The car's end of a new pipe, answering until the task is aborted.
    fn car() -> (BytePipe, JoinHandle<FakeCar>) {
        let (phone, car) = BytePipe::pair(BYTE_PIPE_DEPTH);
        let task = FakeCar::new(FakeCarOptions::default()).run(car, None);
        (phone, tokio::spawn(task))
    }

    async fn hint_of(up: &mut LinkUp) {
        let told = up.hint.wait_for(Option::is_some);
        tokio::time::timeout(Duration::from_secs(20), told)
            .await
            .unwrap()
            .unwrap();
    }

    async fn next(links: &mut mpsc::Receiver<LinkUp>) -> LinkUp {
        tokio::time::timeout(Duration::from_secs(20), links.recv())
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn a_car_that_drops_off_the_bus_starts_over_in_the_same_host_phase() {
        crate::tls::install();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.general.log_dir = dir.path().join("log");
        cfg.general.data_dir = dir.path().to_path_buf();
        cfg.iap2.strategy_path = dir.path().join("strategy.json");
        cfg.iap2.device_uuid_path = dir.path().join("uuid");
        cfg.nav.recents_path = dir.path().join("recents.json");
        cfg.http.enabled = false;
        cfg.apps.waydroid.enabled = false;
        cfg.apps.spotify.enabled = false;
        let cfg = Arc::new(cfg);
        let (stop, shutdown) = ShutdownHandle::new();
        let events = EventBus::default();
        let vehicle_bus = VehicleBus::new(5_000);
        let hub = Hub::new(20);
        let apps = carlink_apps::start(
            cfg.clone(),
            carlink_apps::AppsDeps {
                vehicle: vehicle_bus.clone(),
                events: events.clone(),
            },
            shutdown.clone(),
        )
        .await
        .unwrap();
        let (input, _input_rx) = mpsc::channel(8);
        let io = SessionIo {
            video: mpsc::channel(1).1,
            video_requests: mpsc::channel(1).0,
            media_audio: mpsc::channel(1).1,
            nav_audio: mpsc::channel(1).1,
            alert_audio: mpsc::channel(1).1,
            input: input.clone(),
            events: events.clone(),
            vehicle: vehicle_bus.clone(),
        };
        // Only its handle is needed: the test is the CarPlay side.
        let (_service, carplay) = CarPlayService::new(cfg.clone(), io);
        let (links_tx, mut links) = mpsc::channel(1);
        let link = Arc::new(Link {
            hub: hub.clone(),
            events: events.clone(),
            links: links_tx,
            carplay,
            input,
            vehicle: VehicleHub::new(cfg.clone(), vehicle_bus.clone(), events),
            vehicle_bus,
            calls: mpsc::channel(1).0,
            media: Media {
                hub,
                music: apps.music,
                video: apps.video,
            },
            fixed_hint: Some(CarPlayStartHint::default()),
            milestones: Arc::default(),
            notes: Notes::start(&cfg),
            cfg,
        });
        let (sessions_tx, sessions) = mpsc::channel(1);
        let running = tokio::spawn(run(link, sessions, shutdown));

        let (pipe, first_car) = car();
        let (ended_tx, ended) = watch::channel(None);
        let (again, reattached) = mpsc::channel(1);
        let session = HostSession {
            iap2: pipe,
            net: net(),
            car: CarUsbInfo {
                vid: 0,
                pid: 0,
                interfaces: Vec::new(),
                speed: None,
                shape: CarShape {
                    iap2: None,
                    ncm: None,
                },
                sysfs_path: String::new(),
            },
            ended,
            reattached,
        };
        sessions_tx.send(session).await.unwrap();
        let mut first = next(&mut links).await;
        hint_of(&mut first).await;

        // Gone from the bus: the phase goes on until the USB side decides.
        first_car.abort();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!again.is_closed(), "the host phase was given up");

        let (pipe, _second_car) = car();
        let new = HostReattach {
            generation: 1,
            iap2: pipe,
            net: net(),
        };
        again.send(new).await.unwrap();
        let mut second = next(&mut links).await;
        assert!(*first.ended.borrow(), "the old link is over");
        assert!(second.hint.borrow().is_none(), "no hint of the old link");
        hint_of(&mut second).await;
        assert!(!*second.ended.borrow());

        ended_tx.send_replace(Some(HostEnd::Disconnected));
        let over = second.ended.wait_for(|over| *over);
        tokio::time::timeout(Duration::from_secs(5), over)
            .await
            .unwrap()
            .unwrap();
        // Dropping the session is what lets the USB side revert the role.
        tokio::time::timeout(Duration::from_secs(5), again.closed())
            .await
            .unwrap();
        stop.trigger();
        running.await.unwrap();
    }
}
