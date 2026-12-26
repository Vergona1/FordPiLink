//! One USB host phase after another: iAP2 on the bulk pipe, CarPlay on the
//! network link, and what the car says over iAP2 (ARCHITECTURE 5.2 and 6).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use carlink_airplay::hid::CarHidDecoder;
use carlink_airplay::{CarPlayHandle, LinkStuck, LinkUp};
use carlink_core::config::{Iap2Config, Iap2StartStrategy};
use carlink_core::nav::Guidance;
use carlink_core::time::mono_ms;
use carlink_core::{
    BytePipe, CarPlayStartHint, Config, CoreEvent, DataSource, DisplayInfo, EventBus, InputEvent,
    LinkPhase, LinkStatus, NetLink, Shutdown, ShutdownHandle, VehicleBus,
};
use carlink_iap2::{Iap2Command, Iap2Event, LinkDownReason};
use carlink_usb::{HostEnd, HostSession};
use carlink_vehicle::VehicleHub;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{mpsc, oneshot, watch};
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
    /// The next turn of the navigation app, when it is read.
    pub turns: Option<watch::Receiver<Option<Guidance>>>,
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
    let mut trial = None;
    loop {
        let session = tokio::select! {
            () = shutdown.wait() => return,
            session = sessions.recv() => match session {
                Some(session) => session,
                None => return,
            },
        };
        host_phase(&link, session, &mut trial, &mut shutdown).await;
    }
}

/// The way to start iAP2 that was not used. Both end in a ready link on many
/// cars, but only one of them may bring up CarPlay.
fn other(used: Iap2StartStrategy) -> Iap2StartStrategy {
    match used {
        Iap2StartStrategy::Modern => Iap2StartStrategy::RejectStartSession,
        Iap2StartStrategy::RejectStartSession => Iap2StartStrategy::Modern,
    }
}

/// Serves one host phase. `trial` is the start strategy to use instead of the
/// stored one, since that one did not lead to a picture.
async fn host_phase(
    link: &Arc<Link>,
    mut session: HostSession,
    trial: &mut Option<Iap2StartStrategy>,
    shutdown: &mut Shutdown,
) {
    link.notes.add(format!("usb {:?}", session.car));
    // Only these two move out: dropping `session` at the end of this function
    // is what ends the host phase.
    let mut current = Attachment::start(link, session.iap2, session.net, *trial).await;
    let mut was_ready = false;
    let why = loop {
        tokio::select! {
            biased;
            () = shutdown.wait() => break "the daemon stops".to_owned(),
            () = phase_ended(&mut session.ended) => {
                break format!("the USB side ended it: {:?}", *session.ended.borrow());
            }
            next = session.reattached.recv() => match next {
                Some(again) => {
                    tracing::info!(generation = again.generation, "the car came back; starting over");
                    was_ready |= current.used().is_some();
                    current.finish().await;
                    current = Attachment::start(link, again.iap2, again.net, *trial).await;
                }
                None => break "the USB side is gone".to_owned(),
            },
            over = current.over() => match over {
                // The car left the bus. The USB side now either sends a new
                // attachment or ends the phase.
                Over::Iap2(Some(LinkDownReason::TransportClosed)) => {
                    tracing::info!("iAP2 ended: the USB pipe closed; waiting for the USB side");
                }
                Over::Iap2(reason) => {
                    break format!("iAP2 ended ({reason:?}); starting the USB phase again");
                }
                Over::Stuck(stuck) => {
                    if !stuck.streamed {
                        *trial = current.used().map(other);
                    }
                    break format!(
                        "CarPlay did not start: {}; starting the USB phase again, iAP2 start strategy for it: {trial:?}",
                        stuck.reason
                    );
                }
            },
        }
    };
    tracing::warn!("host phase over: {why}");
    link.notes.add(format!("host phase over: {why}"));
    was_ready |= current.used().is_some();
    if !was_ready && trial.take().is_some() {
        tracing::info!("the other iAP2 start strategy did not get ready; back to the stored one");
    }
    current.finish().await;
}

/// Resolves when the USB side ended the phase, or is gone.
async fn phase_ended(ended: &mut watch::Receiver<Option<HostEnd>>) {
    // The guard in the result must not live on: it blocks the USB side.
    let _ = ended.wait_for(Option::is_some).await;
}

/// What iAP2 tells the CarPlay side. The CarPlay side sees a closed hint as
/// "no more hints": this lives for as long as the attachment does.
struct Signals {
    hint: watch::Sender<Option<CarPlayStartHint>>,
    /// When iAP2 became ready.
    ready: watch::Sender<Option<u64>>,
    /// The start strategy of the last ready link.
    used: watch::Sender<Option<Iap2StartStrategy>>,
}

/// Why an attachment is over.
enum Over {
    Iap2(Option<LinkDownReason>),
    /// iAP2 runs, but CarPlay does not start.
    Stuck(LinkStuck),
}

/// One appearance of the car on the bus.
struct Attachment {
    ended: watch::Sender<bool>,
    stop: ShutdownHandle,
    iap2: Option<JoinHandle<Option<LinkDownReason>>>,
    stuck: Option<oneshot::Receiver<LinkStuck>>,
    signals: Arc<Signals>,
}

impl Attachment {
    async fn start(
        link: &Arc<Link>,
        pipe: BytePipe,
        net: NetLink,
        trial: Option<Iap2StartStrategy>,
    ) -> Self {
        let signals = Arc::new(Signals {
            hint: watch::Sender::new(None),
            ready: watch::Sender::new(None),
            used: watch::Sender::new(None),
        });
        let (ended, ended_rx) = watch::channel(false);
        let (stuck_tx, stuck) = oneshot::channel();
        let (stop, listener) = ShutdownHandle::new();
        let up = LinkUp {
            net,
            hint: signals.hint.subscribe(),
            ready: signals.ready.subscribe(),
            ended: ended_rx,
            stuck: stuck_tx,
        };
        if !matches!(
            tokio::time::timeout(PATIENCE, link.links.send(up)).await,
            Ok(Ok(()))
        ) {
            tracing::error!("the CarPlay service does not take the new link");
        }
        let iap2 = tokio::spawn(iap2(link.clone(), pipe, signals.clone(), trial, listener));
        Self {
            ended,
            stop,
            iap2: Some(iap2),
            stuck: Some(stuck),
            signals,
        }
    }

    /// The start strategy iAP2 got ready with, if it did.
    fn used(&self) -> Option<Iap2StartStrategy> {
        *self.signals.used.borrow()
    }

    /// Resolves when iAP2 ends by itself or CarPlay is stuck, once for each.
    /// Safe to cancel.
    async fn over(&mut self) -> Over {
        loop {
            tokio::select! {
                ended = async {
                    match self.iap2.as_mut() {
                        Some(task) => task.await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.iap2 = None;
                    return Over::Iap2(ended.unwrap_or_else(|e| {
                        tracing::error!(error = %e, "the iAP2 task failed");
                        None
                    }));
                }
                told = async {
                    match self.stuck.as_mut() {
                        Some(stuck) => stuck.await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.stuck = None;
                    if let Ok(stuck) = told {
                        return Over::Stuck(stuck);
                    }
                }
            }
        }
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

/// `[iap2]` for one attachment: with the serial the gadget presented as the
/// USB identifier, unless one is configured, and with the strategy on trial.
/// A trial is not stored before it has led to a picture.
async fn iap2_config(cfg: &Config, trial: Option<Iap2StartStrategy>) -> Iap2Config {
    let mut iap2 = cfg.iap2.clone();
    if iap2.usb_transport_identifier.is_none() {
        let identity = cfg.usb.identity.clone();
        iap2.usb_transport_identifier = tokio::task::spawn_blocking(move || {
            carlink_usb::identity::presented(identity.serial.as_deref(), &identity.serial_path)
        })
        .await
        .ok()
        .flatten();
    }
    let known = iap2
        .usb_transport_identifier
        .as_ref()
        .is_some_and(|id| !id.is_empty());
    tracing::info!(
        usb_identifier = known,
        ?trial,
        "starting iAP2 (usb_identifier: whether the car is told the USB serial)"
    );
    if let Some(strategy) = trial {
        iap2.start_strategy = strategy;
        iap2.persist_strategy = false;
    }
    iap2
}

/// Runs iAP2 on one pipe and everything the car says there.
async fn iap2(
    link: Arc<Link>,
    pipe: BytePipe,
    signals: Arc<Signals>,
    trial: Option<Iap2StartStrategy>,
    stop: Shutdown,
) -> Option<LinkDownReason> {
    let (events_tx, events) = mpsc::channel(64);
    let (commands, commands_rx) = mpsc::channel(16);
    let cfg = iap2_config(&link.cfg, trial).await;
    let driver = carlink_iap2::run(cfg, pipe, events_tx, commands_rx, stop);
    let on_trial = trial.is_some();
    let (ended, ()) = tokio::join!(driver, listen(&link, events, commands, &signals, on_trial));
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
    signals: &Signals,
    mut on_trial: bool,
) {
    let mut bus = link.events.subscribe();
    let display = link
        .carplay
        .display()
        .unwrap_or_else(|| DisplayInfo::new(1920, 720, 30));
    let mut hid = CarHidDecoder::new(link.cfg.carplay.voice, display);
    let mut reports: Option<JoinHandle<()>> = None;
    let turns_wanted = watch::Sender::new(false);
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(Iap2Event::Hid(message)) => forward(link, hid.on_message(&message, mono_ms())),
                Some(Iap2Event::Ready { used_strategy }) => {
                    tracing::info!(?used_strategy, "iAP2 is ready");
                    link.milestones.ready.store(true, Ordering::Relaxed);
                    note_ready(link);
                    if let Some(fixed) = &link.fixed_hint {
                        signals.hint.send_replace(Some(fixed.clone()));
                    }
                    signals.used.send_replace(Some(used_strategy));
                    signals.ready.send_replace(Some(mono_ms()));
                    if let Some(old) = reports.take() {
                        old.abort();
                    }
                    let report = report::run(link.hub.clone(), commands.clone());
                    let demo = link.cfg.iap2.guidance_demo.then(|| {
                        let bus = link.vehicle_bus.clone();
                        report::demo(bus, turns_wanted.subscribe(), commands.clone())
                    });
                    // Only one of the two may tell a route.
                    let real = link.cfg.iap2.guidance && demo.is_none();
                    let turns = link.turns.clone().filter(|_| real).map(|turns| {
                        report::turns(turns, turns_wanted.subscribe(), commands.clone())
                    });
                    reports = Some(tokio::spawn(async move {
                        let demo = async {
                            if let Some(demo) = demo {
                                demo.await;
                            }
                        };
                        let turns = async {
                            if let Some(turns) = turns {
                                turns.await;
                            }
                        };
                        tokio::join!(report, demo, turns);
                    }));
                }
                Some(Iap2Event::CarPlayStart(told)) => {
                    if link.fixed_hint.is_none() {
                        signals.hint.send_replace(Some(told));
                    }
                }
                Some(Iap2Event::RouteGuidance { wanted }) => {
                    turns_wanted.send_replace(wanted);
                }
                Some(Iap2Event::LinkRestarted) => {
                    turns_wanted.send_replace(false);
                    // The old address may be wrong now; the car tells it again.
                    signals.hint.send_replace(None);
                    signals.ready.send_replace(None);
                }
                Some(event) => on_event(link, event),
                None => break,
            },
            event = bus.recv() => match event {
                Ok(CoreEvent::Display(display)) => hid.set_display(display),
                Ok(CoreEvent::ScreenOwned(ours)) => {
                    forward(link, hid.set_touch_enabled(ours, mono_ms()));
                }
                // The strategy on trial led to a picture: now it is worth storing.
                Ok(CoreEvent::Link(status))
                    if on_trial && status.phase == LinkPhase::Streaming =>
                {
                    let used = *signals.used.borrow();
                    if let Some(used) = used {
                        on_trial = false;
                        let link = link.clone();
                        tokio::spawn(async move {
                            carlink_iap2::remember_strategy(&link.cfg.iap2, used).await;
                        });
                    }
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
        | Iap2Event::RouteGuidance { .. }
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

    /// A link whose CarPlay side is the test.
    struct Rig {
        link: Arc<Link>,
        links: mpsc::Receiver<LinkUp>,
        stop: ShutdownHandle,
        shutdown: Shutdown,
        dir: tempfile::TempDir,
        _input: mpsc::Receiver<InputEvent>,
    }

    async fn rig() -> Rig {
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
                pictures: Arc::default(),
            },
            shutdown.clone(),
        )
        .await
        .unwrap();
        let (input, input_rx) = mpsc::channel(8);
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
        let (links_tx, links) = mpsc::channel(1);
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
            turns: None,
            fixed_hint: Some(CarPlayStartHint::default()),
            milestones: Arc::default(),
            notes: Notes::start(&cfg),
            cfg,
        });
        Rig {
            link,
            links,
            stop,
            shutdown,
            dir,
            _input: input_rx,
        }
    }

    /// A host session on `iap2`, with the ends the USB side holds.
    fn session(
        iap2: BytePipe,
    ) -> (
        HostSession,
        watch::Sender<Option<HostEnd>>,
        mpsc::Sender<HostReattach>,
    ) {
        let (ended_tx, ended) = watch::channel(None);
        let (again, reattached) = mpsc::channel(1);
        let session = HostSession {
            iap2,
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
        (session, ended_tx, again)
    }

    #[tokio::test]
    async fn a_stuck_link_starts_over_with_the_other_strategy_and_keeps_it_once_it_works() {
        let mut rig = rig().await;
        let stored = rig.dir.path().join("strategy.json");
        let (sessions_tx, sessions) = mpsc::channel(1);
        let running = tokio::spawn(run(rig.link.clone(), sessions, rig.shutdown.clone()));
        let modern = || std::fs::read_to_string(&stored).is_ok_and(|t| t.contains("modern"));

        // Ready, but no picture: the host phase ends and nothing is stored yet.
        let (pipe, _car) = car();
        let (first, _ended, again) = session(pipe);
        sessions_tx.send(first).await.unwrap();
        let mut up = next(&mut rig.links).await;
        assert!(up.ready.borrow().is_none(), "iAP2 is only starting");
        hint_of(&mut up).await;
        up.ready.wait_for(Option::is_some).await.unwrap();
        up.stuck
            .send(LinkStuck {
                reason: "test".into(),
                streamed: false,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), again.closed())
            .await
            .unwrap();
        assert!(!modern());

        // The next phase uses the other strategy, stored once a picture is up.
        let (phone, far) = BytePipe::pair(BYTE_PIPE_DEPTH);
        let _car = tokio::spawn(
            FakeCar::new(FakeCarOptions {
                offer_carplay_start: true,
                ..FakeCarOptions::default()
            })
            .run(far, None),
        );
        let (second, _ended, _again) = session(phone);
        sessions_tx.send(second).await.unwrap();
        let mut up = next(&mut rig.links).await;
        up.ready.wait_for(Option::is_some).await.unwrap();
        assert!(!modern(), "ready alone proves nothing");
        rig.link.events.publish(CoreEvent::Link(LinkStatus {
            phase: LinkPhase::Streaming,
            detail: None,
            attempt: 0,
        }));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !modern() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        rig.stop.trigger();
        running.await.unwrap();
    }

    /// The first state the car's displays are told in a whole link, with the
    /// demo route on or a real one, and a car that stands still.
    async fn first_turns(
        guidance_demo: bool,
        real: Option<Guidance>,
    ) -> Option<carlink_iap2::csm::Message> {
        let mut rig = rig().await;
        let link = Arc::get_mut(&mut rig.link).unwrap();
        let iap2 = &mut Arc::make_mut(&mut link.cfg).iap2;
        iap2.guidance_demo = guidance_demo;
        iap2.guidance = real.is_some();
        let named = real.is_some();
        // Kept: the end of the source would be the end of the route.
        let (_source, turns) = watch::channel(real);
        link.turns = Some(turns);
        rig.link
            .vehicle_bus
            .apply(&carlink_core::VehicleReading::now(
                DataSource::Mock,
                carlink_core::VehicleSample::SpeedMps(0.0),
            ));
        let (phone, mut far) = BytePipe::pair(BYTE_PIPE_DEPTH);
        let (sessions_tx, sessions) = mpsc::channel(1);
        let running = tokio::spawn(run(rig.link.clone(), sessions, rig.shutdown.clone()));
        let (session, _ended, _again) = session(phone);
        sessions_tx.send(session).await.unwrap();
        let _up = next(&mut rig.links).await;

        // The location of the fake car has a speed; only ours counts here.
        let mut car = FakeCar::new(FakeCarOptions {
            route_guidance: true,
            location: false,
            ..FakeCarOptions::default()
        });
        for block in car.connect() {
            far.tx.send(block).await.unwrap();
        }
        let mut asked = false;
        let turns = async {
            loop {
                let block = far.rx.recv().await?;
                for reply in car.handle_bytes(&block) {
                    far.tx.send(reply).await.ok()?;
                }
                if car.authenticated && !asked {
                    asked = true;
                    car.ask_for_turns(&[1, 2]);
                    for block in car.take_output() {
                        far.tx.send(block).await.ok()?;
                    }
                }
                // With real turns the car is told first that there is no route yet.
                let shows = |m: &&carlink_iap2::csm::Message| {
                    m.id == 0x5201 && (!named || m.text_value(3).is_some())
                };
                let update = car.received.iter().find(shows);
                if update.is_some() {
                    return update.cloned();
                }
            }
        };
        let told = tokio::time::timeout(Duration::from_secs(2), turns).await;
        rig.stop.trigger();
        running.await.unwrap();
        told.ok().flatten()
    }

    #[tokio::test]
    async fn the_demo_route_reaches_the_car_only_when_it_is_on() {
        let told = first_turns(true, None).await.expect("the demo route");
        assert_eq!(told.u8_value(1), Some(1));
        assert_eq!(told.text_value(3).as_deref(), Some("TEST Start"));
        assert_eq!(first_turns(false, None).await, None);
    }

    #[tokio::test]
    async fn the_turn_of_the_navigation_app_reaches_the_car_unless_the_demo_runs() {
        let route = Guidance {
            road: Some("Main St".into()),
            turns: vec![carlink_core::nav::Turn {
                road: Some("Elm Ave".into()),
                ..carlink_core::nav::Turn::default()
            }],
            metres_to_turn: Some(300),
            ..Guidance::default()
        };
        let told = first_turns(false, Some(route.clone())).await.unwrap();
        assert_eq!(told.text_value(3).as_deref(), Some("Main St"));
        let told = first_turns(true, Some(route)).await.unwrap();
        assert_eq!(told.text_value(3).as_deref(), Some("TEST Start"));
    }

    #[tokio::test]
    async fn iap2_gets_the_presented_serial_and_a_trial_is_not_stored() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.usb.identity.serial_path = dir.path().join("serial");
        let plain = iap2_config(&cfg, None).await;
        assert_eq!(plain.usb_transport_identifier, None);
        assert_eq!(plain.persist_strategy, cfg.iap2.persist_strategy);
        std::fs::write(&cfg.usb.identity.serial_path, "ABC123\n").unwrap();
        let trial = iap2_config(&cfg, Some(Iap2StartStrategy::Modern)).await;
        assert_eq!(trial.usb_transport_identifier.as_deref(), Some("ABC123"));
        assert_eq!(trial.start_strategy, Iap2StartStrategy::Modern);
        assert!(!trial.persist_strategy);
        cfg.iap2.usb_transport_identifier = Some("MINE".into());
        let own = iap2_config(&cfg, None).await;
        assert_eq!(own.usb_transport_identifier.as_deref(), Some("MINE"));
    }

    #[tokio::test]
    async fn a_car_that_drops_off_the_bus_starts_over_in_the_same_host_phase() {
        let Rig {
            link,
            mut links,
            stop,
            shutdown,
            dir: _dir,
            _input,
        } = rig().await;
        let (sessions_tx, sessions) = mpsc::channel(1);
        let running = tokio::spawn(run(link, sessions, shutdown));

        let (pipe, first_car) = car();
        let (session, ended_tx, again) = session(pipe);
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
