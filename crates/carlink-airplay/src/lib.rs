//! CarPlay (AirPlay) session, phone role: RTSP control, pairing, modes, screen,
//! audio, HID input and the voice button, over the USB NCM link to the car.
//!
//! Public contract: `docs/ARCHITECTURE.md` section 5.3. Sans-IO building blocks
//! (`bplist`, `rtsp`, `pairing`, `modes`, `screen`, `audio`, `hid`, `voice`,
//! `timing`) are public and unit-tested against the spec's vectors.

pub mod audio;
mod audio_task;
pub mod bplist;
mod channel;
mod crypto;
pub mod discovery;
mod first_contact;
pub mod hid;
pub mod modes;
pub mod pairing;
pub mod rtsp;
pub mod screen;
mod session;
pub mod testing;
pub mod timing;
pub mod voice;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::config::Config;
use carlink_core::error::{ServiceError, ServiceResult};
use carlink_core::event::{CoreEvent, EventBus, LinkPhase, LinkStatus};
use carlink_core::input::InputEvent;
use carlink_core::media::{DisplayInfo, EncodedVideo, PcmChunk, VideoRequest};
use carlink_core::services::{SpeechAudio, SpeechKind, SpeechRequest, SpeechStream};
use carlink_core::shutdown::Shutdown;
use carlink_core::time::mono_ms;
use carlink_core::transport::{CarPlayStartHint, NetLink};
use carlink_core::vehicle::{CarInfo, VehicleBus};
use tokio::sync::{mpsc, oneshot, watch};

use crate::audio_task::{AudioCmd, AudioInputs};
use crate::discovery::Discovery;

/// A link without a CarPlay picture this long after iAP2 became ready is given
/// up. Long on purpose: the car may be starting, or show a question to the
/// driver.
const STUCK_AFTER_MS: u64 = 120_000;
/// Time a pair-setup still gets after a pause has ended.
const AFTER_PAIRING_PAUSE_MS: u64 = 60_000;

/// Longest wait for a session to take a command of the handle.
const COMMAND_WAIT: Duration = Duration::from_secs(2);

/// The car has this long to show our screen in another view area.
const VIEW_AREA_LIMIT: Duration = Duration::from_secs(2);

/// Errors of the CarPlay session. Carries no key material.
#[derive(Debug, thiserror::Error)]
pub enum AirPlayError {
    /// Socket failure.
    #[error("network I/O: {0}")]
    Io(#[from] std::io::Error),
    /// Framing failure on the control channel.
    #[error("RTSP framing: {0}")]
    Rtsp(#[from] rtsp::RtspError),
    /// Plist failure.
    #[error("plist: {0}")]
    Bplist(#[from] bplist::BplistError),
    /// Pairing failure.
    #[error("pairing: {0}")]
    Pairing(#[from] pairing::PairingError),
    /// The car sent something the protocol does not allow.
    #[error("protocol: {0}")]
    Protocol(String),
    /// The car closed the connection.
    #[error("car closed the connection")]
    Closed,
    /// No reply in time.
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
    /// The car answered with a non-2xx status.
    #[error("car refused {0} with status {1}")]
    Refused(&'static str, u16),
    /// The start hint carried no usable address.
    #[error("the car offered no usable address")]
    NoAddress,
}

/// Commands from [`CarPlayHandle`] to the running session.
#[derive(Debug)]
pub(crate) enum Command {
    /// Take the screen back from the car and force a keyframe. The reply says
    /// whether the change was sent.
    RequestUi { reply: oneshot::Sender<bool> },
    /// A phone call started or ended.
    PhoneCall(bool),
    /// Turn-by-turn guidance started or ended.
    TurnByTurn(bool),
    /// Ask the car for the other view area. The reply comes with the car's answer.
    RequestViewArea {
        reply: oneshot::Sender<ServiceResult<()>>,
    },
}

/// Live state the handle reads without asking the session.
#[derive(Debug, Default)]
pub(crate) struct Shared {
    pub(crate) streaming: AtomicBool,
    display: Mutex<Option<DisplayInfo>>,
    car: Mutex<Option<Arc<CarInfo>>>,
    /// How often the driver has used the car's screen, a button or the knob.
    pub(crate) uses: AtomicU64,
    /// The car plays its own sound through MainAudio.
    pub(crate) audio_is_cars: AtomicBool,
    /// What the players were told about that.
    told: Mutex<ToldSound>,
    /// What the daemon last asked for; a new session starts from these.
    phone_call: AtomicBool,
    turn_by_turn: AtomicBool,
    /// The car lists a usable duplex format for the assistant / for calls.
    pub(crate) speech_ok: AtomicBool,
    pub(crate) telephony_ok: AtomicBool,
    /// Failed sessions in a row in which we asked for view areas.
    pub(crate) area_failures: AtomicU32,
    /// Pauses between refused pair-setups.
    pairing: Mutex<pairing::PairingGate>,
    /// The audio task of the live session.
    audio: Mutex<Option<mpsc::Sender<AudioCmd>>>,
}

#[derive(Debug, Default)]
struct ToldSound {
    /// Changes with every change of the owner.
    turn: u64,
    cars: bool,
}

/// The car may borrow MainAudio for a chime. The players stop only for what
/// lasts longer: going on again costs them more than a second.
const BORROWED: Duration = Duration::from_millis(1_000);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shared {
    pub(crate) fn set_display(&self, display: Option<DisplayInfo>) {
        *lock(&self.display) = display;
    }

    pub(crate) fn set_car(&self, car: Option<CarInfo>) {
        *lock(&self.car) = car.map(Arc::new);
    }

    pub(crate) fn set_audio(&self, audio: Option<mpsc::Sender<AudioCmd>>) {
        *lock(&self.audio) = audio;
    }

    pub(crate) fn phone_call(&self) -> bool {
        self.phone_call.load(Ordering::SeqCst)
    }

    /// A session begins: the players are told at once who has the sound.
    pub(crate) fn begin_sound(&self, events: &EventBus, cars: bool) {
        let mut told = lock(&self.told);
        self.audio_is_cars.store(cars, Ordering::SeqCst);
        told.turn += 1;
        told.cars = cars;
        events.publish(CoreEvent::CarSound(cars));
    }

    /// Who has the sound now. The players hear of it when that changed.
    pub(crate) fn note_sound(self: &Arc<Self>, events: &EventBus, cars: bool) {
        let mut told = lock(&self.told);
        if self.audio_is_cars.swap(cars, Ordering::SeqCst) == cars {
            return;
        }
        told.turn += 1;
        if !cars {
            if std::mem::take(&mut told.cars) {
                events.publish(CoreEvent::CarSound(false));
            }
            return;
        }
        let (shared, events, turn) = (Arc::clone(self), events.clone(), told.turn);
        tokio::spawn(async move {
            tokio::time::sleep(BORROWED).await;
            let mut told = lock(&shared.told);
            if told.turn == turn {
                told.cars = true;
                events.publish(CoreEvent::CarSound(true));
            }
        });
    }

    pub(crate) fn turn_by_turn(&self) -> bool {
        self.turn_by_turn.load(Ordering::SeqCst)
    }

    /// The session is over: nothing of it stays visible through the handle.
    pub(crate) fn end_session(&self) {
        self.streaming.store(false, Ordering::SeqCst);
        self.speech_ok.store(false, Ordering::SeqCst);
        self.telephony_ok.store(false, Ordering::SeqCst);
        lock(&self.told).turn += 1;
        self.audio_is_cars.store(false, Ordering::SeqCst);
        self.set_audio(None);
        self.set_display(None);
        self.set_car(None);
    }
}

/// Everything a session reads and writes, owned by the service.
#[derive(Debug)]
pub(crate) struct Ports {
    pub(crate) config: Arc<Config>,
    pub(crate) video: mpsc::Receiver<EncodedVideo>,
    pub(crate) video_requests: mpsc::Sender<VideoRequest>,
    pub(crate) input: mpsc::Sender<InputEvent>,
    pub(crate) events: EventBus,
    pub(crate) vehicle: VehicleBus,
    pub(crate) commands: mpsc::Receiver<Command>,
    pub(crate) shared: Arc<Shared>,
    /// The PCM inputs; the audio task of each session borrows them.
    pub(crate) audio: Arc<tokio::sync::Mutex<AudioInputs>>,
    /// Where the audio task runs; `None` is where the session runs.
    pub(crate) audio_runtime: Option<tokio::runtime::Handle>,
}

/// Everything the session exchanges with the rest of the daemon.
#[derive(Debug)]
pub struct SessionIo {
    /// From media; bounded by `carplay.video.queue_frames`.
    pub video: mpsc::Receiver<EncodedVideo>,
    /// To media.
    pub video_requests: mpsc::Sender<VideoRequest>,
    /// 48 kHz stereo from the media sink, sent on the MainAudio `media` stream.
    pub media_audio: mpsc::Receiver<PcmChunk>,
    /// Prompts: the AltAudio stream when the car has one and
    /// `carplay.audio.alt_audio_enabled` is set, else mixed into media.
    pub nav_audio: mpsc::Receiver<PcmChunk>,
    /// Ringtone, sent on the MainAudio `alert` stream while it flows.
    pub alert_audio: mpsc::Receiver<PcmChunk>,
    /// Touch, buttons, knob and voice, to the input layer.
    pub input: mpsc::Sender<InputEvent>,
    /// Link, display, night mode, screen ownership, media interruption.
    pub events: EventBus,
    /// Car information and vehicle samples.
    pub vehicle: VehicleBus,
}

/// Owns the session runner. Build with [`CarPlayService::new`], then spawn [`CarPlayService::run`].
#[derive(Debug)]
pub struct CarPlayService {
    ports: Ports,
    pub(crate) stuck_after_ms: u64,
    /// Links given up in a row.
    given_up: u32,
}

/// Cheap handle for the rest of the daemon.
#[derive(Debug, Clone)]
pub struct CarPlayHandle {
    commands: mpsc::Sender<Command>,
    shared: Arc<Shared>,
    /// Longest wait for a speech stream to open.
    open_wait: Duration,
}

/// One link to the car, handed over by the iAP2 side.
#[derive(Debug)]
pub struct LinkUp {
    /// The NCM netif on the car link.
    pub net: NetLink,
    /// Filled when iAP2 delivers `CarPlayStartSession` (0x4301).
    pub hint: watch::Receiver<Option<CarPlayStartHint>>,
    /// When iAP2 became ready (`mono_ms`); `None` before that and while it
    /// starts again. Until then only the car starts the session.
    pub ready: watch::Receiver<Option<u64>>,
    /// True when the USB host phase is over.
    pub ended: watch::Receiver<bool>,
    /// Told once when CarPlay does not start on this link. The service is done
    /// with the link then; only a new USB host phase can help.
    pub stuck: oneshot::Sender<LinkStuck>,
}

/// CarPlay did not start although USB and iAP2 work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkStuck {
    /// For the log.
    pub reason: String,
    /// A picture was up on this link before, so the way iAP2 started was fine.
    pub streamed: bool,
}

/// When a link counts as stuck: `patience_ms` after iAP2 became ready or the
/// last picture ended, and never during a long pause between pair-setups.
fn stuck_at(
    ready_ms: Option<u64>,
    streamed_ms: Option<u64>,
    pairing_hold_ms: u64,
    patience_ms: u64,
) -> Option<u64> {
    let since = ready_ms?.max(streamed_ms.unwrap_or(0));
    let after_pairing = match pairing_hold_ms {
        0 => 0,
        hold => hold.saturating_add(AFTER_PAIRING_PAUSE_MS),
    };
    Some(since.saturating_add(patience_ms).max(after_pairing))
}

/// Watches one link for [`stuck_at`].
struct StuckWatch {
    shared: Arc<Shared>,
    ready: watch::Receiver<Option<u64>>,
    ready_closed: bool,
    /// When the last picture on this link ended.
    streamed_ms: Option<u64>,
    patience_ms: u64,
}

impl StuckWatch {
    /// Resolves when the link is stuck. Safe to cancel.
    async fn expired(&mut self) {
        loop {
            let ready = *self.ready.borrow_and_update();
            let hold = lock(&self.shared.pairing).long_hold_until_ms();
            let due = stuck_at(ready, self.streamed_ms, hold, self.patience_ms);
            let now = mono_ms();
            if due.is_some_and(|at| at <= now) {
                return;
            }
            let wait = async {
                match due {
                    Some(at) => tokio::time::sleep(Duration::from_millis(at - now)).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = wait => {}
                changed = self.ready.changed(), if !self.ready_closed => {
                    self.ready_closed = changed.is_err();
                }
            }
        }
    }
}

impl CarPlayService {
    /// Builds the service and the handle the daemon keeps.
    pub fn new(cfg: Arc<Config>, io: SessionIo) -> (CarPlayService, CarPlayHandle) {
        let (command_tx, command_rx) = mpsc::channel(32);
        let shared = Arc::new(Shared::default());
        let carplay = &cfg.carplay;
        // TEARDOWN, modesChanged and SETUP each get the request timeout, the
        // SETUP also its late window; one more second for the hand-over.
        let open_wait = Duration::from_millis(
            carplay
                .request_timeout_ms
                .saturating_mul(3)
                .saturating_add(carplay.voice.late_setup_window_ms)
                .saturating_add(1_000),
        );
        let ports = Ports {
            config: cfg,
            video: io.video,
            video_requests: io.video_requests,
            input: io.input,
            events: io.events,
            vehicle: io.vehicle,
            commands: command_rx,
            shared: Arc::clone(&shared),
            audio: Arc::new(tokio::sync::Mutex::new(AudioInputs {
                media: io.media_audio,
                nav: io.nav_audio,
                alert: io.alert_audio,
            })),
            audio_runtime: None,
        };
        let service = CarPlayService {
            ports,
            stuck_after_ms: STUCK_AFTER_MS,
            given_up: 0,
        };
        let handle = CarPlayHandle {
            commands: command_tx,
            shared,
            open_wait,
        };
        (service, handle)
    }

    /// Sends the sound from `runtime`, which must outlive the service. Its timers are
    /// not held up by the rest of the daemon there.
    #[must_use]
    pub fn audio_on(mut self, runtime: tokio::runtime::Handle) -> Self {
        self.ports.audio_runtime = Some(runtime);
        self
    }

    /// Runs one session after another. Each `LinkUp` is served until its
    /// `ended` flag is set: discovery, dial, session, and after a failure a
    /// back-off and the next dial on the same link.
    pub async fn run(
        mut self,
        mut links: mpsc::Receiver<LinkUp>,
        mut shutdown: Shutdown,
    ) -> Result<(), AirPlayError> {
        loop {
            let link = tokio::select! {
                () = shutdown.wait() => return Ok(()),
                link = links.recv() => match link {
                    Some(link) => link,
                    None => return Ok(()),
                },
            };
            self.serve_link(link, &mut shutdown).await;
            // The next link may be hours away.
            self.drain_commands();
            if shutdown.is_triggered() {
                return Ok(());
            }
            self.publish_link(LinkPhase::Idle, None, 0);
        }
    }

    fn publish_link(&self, phase: LinkPhase, detail: Option<String>, attempt: u32) {
        self.ports.events.publish(CoreEvent::Link(LinkStatus {
            phase,
            detail,
            attempt,
        }));
    }

    /// Commands queued while no session was live are answered now, so no
    /// caller waits for a session that does not exist.
    fn drain_commands(&mut self) {
        while let Ok(command) = self.ports.commands.try_recv() {
            if let Command::RequestUi { reply } = command {
                let _ = reply.send(false);
            }
        }
    }

    /// Serves one link until it ends or the daemon shuts down.
    async fn serve_link(&mut self, link: LinkUp, shutdown: &mut Shutdown) {
        let LinkUp {
            net,
            mut hint,
            mut ready,
            mut ended,
            stuck,
        } = link;
        let mut stuck = Some(stuck);
        let cfg = self.ports.config.carplay.clone();
        let backoff = Duration::from_millis(cfg.backoff_ms.max(1));
        let shared = Arc::clone(&self.ports.shared);
        lock(&shared.pairing).new_link(mono_ms());
        let mut watch = StuckWatch {
            shared: Arc::clone(&shared),
            ready: ready.clone(),
            ready_closed: false,
            streamed_ms: None,
            // Less often each time, when nothing seems to help.
            patience_ms: self
                .stuck_after_ms
                .saturating_mul(1 << self.given_up.saturating_sub(1).min(2)),
        };
        self.publish_link(LinkPhase::NetworkUp, None, 0);
        let events = self.ports.events.clone();
        let mut discovery = Discovery::start(&cfg, &net, events, &mut ended, shutdown).await;
        let mut attempt = 0u32;
        let mut last = "never dialled".to_owned();
        loop {
            self.drain_commands();
            let target = tokio::select! {
                biased;
                () = watch.expired(), if stuck.is_some() => {
                    let reason = format!(
                        "no CarPlay picture {} s after iAP2 was ready; {attempt} failed dials, last: {last}; {}",
                        watch.patience_ms / 1_000,
                        discovery.known(),
                    );
                    tracing::warn!("CarPlay is stuck on this link: {reason}");
                    let told = LinkStuck { reason, streamed: watch.streamed_ms.is_some() };
                    if stuck.take().is_some_and(|tx| tx.send(told).is_ok()) {
                        self.given_up = self.given_up.saturating_add(1);
                        return;
                    }
                    // Nobody can restart the link: keep trying on this one.
                    continue;
                }
                target = discovery.next_dial(&mut hint, &mut ready, &mut ended, shutdown) => match target {
                    Some(target) => target,
                    None => {
                        tracing::info!("CarPlay stopped waiting for the car: the USB link ended");
                        return;
                    }
                },
            };
            self.drain_commands();
            let finished = tokio::select! {
                finished = session::run(&mut self.ports, &net, &target, attempt, &mut ended, shutdown) => finished,
                // Queries are still answered and invites refused meanwhile.
                () = discovery.serve_during_session(&shared.streaming) => return,
            };
            if finished.streamed {
                attempt = 0;
                self.given_up = 0;
                watch.streamed_ms = Some(mono_ms());
            }
            match finished.end {
                session::End::Shutdown | session::End::LinkGone => {
                    tracing::info!(end = ?finished.end, after = %finished.reached, "CarPlay session ended with the USB link");
                    return;
                }
                session::End::Failed(error) => {
                    attempt = attempt.saturating_add(1);
                    last = format!("{error} (after {})", finished.reached);
                    tracing::warn!(
                        %error, after = %finished.reached, addr = %target.addr, port = target.port,
                        attempt, "CarPlay session ended; backing off"
                    );
                    self.publish_link(LinkPhase::Backoff, Some(error.to_string()), attempt);
                    tokio::select! {
                        () = shutdown.wait() => return,
                        () = session::wait_ended(&mut ended) => return,
                        () = tokio::time::sleep(backoff) => {}
                    }
                    discovery.back_to_advertising();
                }
            }
        }
    }
}

impl CarPlayHandle {
    /// True while a screen stream is live.
    pub fn is_streaming(&self) -> bool {
        self.shared.streaming.load(Ordering::SeqCst)
    }

    /// How often the driver has used the car's screen, a button, the knob or the
    /// voice button since the daemon started.
    pub fn uses(&self) -> u64 {
        self.shared.uses.load(Ordering::SeqCst)
    }

    /// The car plays its own sound (the radio, say) and ours would end that.
    pub fn audio_is_cars(&self) -> bool {
        self.shared.audio_is_cars.load(Ordering::SeqCst)
    }

    /// The negotiated display, once a session has reached `Negotiated`.
    pub fn display(&self) -> Option<DisplayInfo> {
        *lock(&self.shared.display)
    }

    /// The car's identity from `/info`, once negotiated.
    pub fn car_info(&self) -> Option<Arc<CarInfo>> {
        lock(&self.shared.car).clone()
    }

    fn command(&self, command: Command) -> ServiceResult<()> {
        if !self.is_streaming() {
            return Err(ServiceError::unavailable("CarPlay session is not running"));
        }
        self.commands
            .try_send(command)
            .map_err(|_| ServiceError::unavailable("CarPlay session is busy or ending"))
    }

    /// Takes the screen back from the car and shows our UI. Fails at once
    /// when no session is streaming.
    pub async fn request_ui(&self) -> ServiceResult<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.command(Command::RequestUi { reply: reply_tx })?;
        // Limited: a command sent just as the session ends may find nobody.
        match tokio::time::timeout(COMMAND_WAIT, reply_rx).await {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err(ServiceError::unavailable("no CarPlay screen to take back")),
            Ok(Err(_)) => Err(ServiceError::unavailable("CarPlay session ended")),
            Err(_) => Err(ServiceError::timeout("the CarPlay session did not answer")),
        }
    }

    /// Asks the car to show our screen in the other view area
    /// (`DisplayInfo::other_area`). The size changes only when the car says so, with a
    /// [`CoreEvent::Display`]; an error means that everything stays as it is. While one
    /// request is on its way another one does nothing.
    pub async fn request_view_area(&self) -> ServiceResult<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.command(Command::RequestViewArea { reply: reply_tx })?;
        // The session answers in time; the rest is for a command that finds nobody.
        match tokio::time::timeout(VIEW_AREA_LIMIT + COMMAND_WAIT, reply_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ServiceError::unavailable("CarPlay session ended")),
            Err(_) => Err(ServiceError::timeout("the CarPlay session did not answer")),
        }
    }

    /// Tells the car a phone call is active (the phoneCall app state). The
    /// wish is remembered: a session that starts later announces it too. The
    /// error only says that no session could be told right now.
    pub async fn set_phone_call_active(&self, active: bool) -> ServiceResult<()> {
        self.shared.phone_call.store(active, Ordering::SeqCst);
        self.command(Command::PhoneCall(active))
    }

    /// Tells the car turn-by-turn guidance is active. Remembered like
    /// [`CarPlayHandle::set_phone_call_active`].
    pub async fn set_turn_by_turn_active(&self, active: bool) -> ServiceResult<()> {
        self.shared.turn_by_turn.store(active, Ordering::SeqCst);
        self.command(Command::TurnByTurn(active))
    }
}

#[async_trait]
impl SpeechAudio for CarPlayHandle {
    /// A session is streaming and the car lists a PCM format it both plays
    /// and records for this kind.
    fn is_available(&self, kind: SpeechKind) -> bool {
        let usable = match kind {
            SpeechKind::Assistant => &self.shared.speech_ok,
            SpeechKind::Telephony => &self.shared.telephony_ok,
        };
        self.is_streaming() && usable.load(Ordering::SeqCst)
    }

    fn car_has_sound(&self) -> bool {
        self.is_streaming() && self.audio_is_cars()
    }

    /// Opens the car's microphone and speakers (spec 07 §4.4): TEARDOWN
    /// media, `modesChanged`, SETUP with `input: true`. `Denied` when a
    /// stream of equal or higher priority is active or the car borrowed
    /// MainAudio, `NotSupported` when the car lists no usable format.
    async fn open(&self, request: SpeechRequest) -> ServiceResult<SpeechStream> {
        if !self.is_streaming() {
            return Err(ServiceError::unavailable("CarPlay session is not running"));
        }
        let audio = lock(&self.shared.audio)
            .clone()
            .ok_or_else(|| ServiceError::unavailable("CarPlay audio is not running"))?;
        let (reply, opened) = oneshot::channel();
        audio
            .try_send(AudioCmd::Open { request, reply })
            .map_err(|_| ServiceError::unavailable("CarPlay audio is busy or ending"))?;
        match tokio::time::timeout(self.open_wait, opened).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ServiceError::unavailable("CarPlay session ended")),
            Err(_) => Err(ServiceError::timeout(
                "the car did not open the audio stream",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_is_stuck_only_after_ready_and_never_during_a_pairing_pause() {
        assert_eq!(stuck_at(None, Some(5), 0, 100), None, "iAP2 is not ready");
        assert_eq!(stuck_at(Some(1_000), None, 0, 100), Some(1_100));
        assert_eq!(stuck_at(Some(1_000), Some(9_000), 0, 100), Some(9_100));
        assert_eq!(
            stuck_at(Some(1_000), None, 600_000, 100),
            Some(600_000 + AFTER_PAIRING_PAUSE_MS)
        );
    }
}
