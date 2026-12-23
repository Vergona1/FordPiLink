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

use std::sync::atomic::{AtomicBool, Ordering};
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
use carlink_core::transport::{CarPlayStartHint, NetLink};
use carlink_core::vehicle::{CarInfo, VehicleBus};
use tokio::sync::{mpsc, oneshot, watch};

use crate::audio_task::{AudioCmd, AudioInputs};
use crate::discovery::Discovery;

/// Interim switch for `Content-Length: 0` on body-less requests (spec 03
/// §4.1 allows both forms): set this environment variable to `1` or `true`.
/// `CarPlayConfig` has no field for it yet (see the crate report, REQUESTS).
pub const ALWAYS_CONTENT_LENGTH_ENV: &str = "CARLINK_CARPLAY_ALWAYS_CONTENT_LENGTH";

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
}

/// Live state the handle reads without asking the session.
#[derive(Debug, Default)]
pub(crate) struct Shared {
    pub(crate) streaming: AtomicBool,
    display: Mutex<Option<DisplayInfo>>,
    car: Mutex<Option<Arc<CarInfo>>>,
    /// What the daemon last asked for; a new session starts from these.
    phone_call: AtomicBool,
    turn_by_turn: AtomicBool,
    /// The car lists a usable duplex format for the assistant / for calls.
    pub(crate) speech_ok: AtomicBool,
    pub(crate) telephony_ok: AtomicBool,
    /// The audio task of the live session.
    audio: Mutex<Option<mpsc::Sender<AudioCmd>>>,
}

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

    pub(crate) fn turn_by_turn(&self) -> bool {
        self.turn_by_turn.load(Ordering::SeqCst)
    }

    /// The session is over: nothing of it stays visible through the handle.
    pub(crate) fn end_session(&self) {
        self.streaming.store(false, Ordering::SeqCst);
        self.speech_ok.store(false, Ordering::SeqCst);
        self.telephony_ok.store(false, Ordering::SeqCst);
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
    /// Send `Content-Length: 0` on body-less requests.
    pub(crate) always_length: bool,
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
    /// True when the USB host phase is over.
    pub ended: watch::Receiver<bool>,
}

fn always_length_from_env() -> bool {
    std::env::var(ALWAYS_CONTENT_LENGTH_ENV)
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false)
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
            always_length: always_length_from_env(),
        };
        let service = CarPlayService { ports };
        let handle = CarPlayHandle {
            commands: command_tx,
            shared,
            open_wait,
        };
        (service, handle)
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
            mut ended,
        } = link;
        let cfg = self.ports.config.carplay.clone();
        let backoff = Duration::from_millis(cfg.backoff_ms.max(1));
        self.publish_link(LinkPhase::NetworkUp, None, 0);
        let mut discovery = Discovery::start(&cfg, &net, &mut ended, shutdown).await;
        let mut attempt = 0u32;
        loop {
            self.drain_commands();
            let Some(target) = discovery.next_dial(&mut hint, &mut ended, shutdown).await else {
                return;
            };
            self.drain_commands();
            let shared = Arc::clone(&self.ports.shared);
            let finished = tokio::select! {
                finished = session::run(&mut self.ports, &net, &target, attempt, &mut ended, shutdown) => finished,
                // Queries are still answered and invites refused meanwhile.
                () = discovery.serve_during_session(&shared.streaming) => return,
            };
            if finished.streamed {
                attempt = 0;
            }
            match finished.end {
                session::End::Shutdown | session::End::LinkGone => return,
                session::End::Failed(error) => {
                    attempt = attempt.saturating_add(1);
                    tracing::warn!(%error, attempt, "CarPlay session ended; backing off");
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
        match reply_rx.await {
            Ok(true) => Ok(()),
            Ok(false) => Err(ServiceError::unavailable("no CarPlay screen to take back")),
            Err(_) => Err(ServiceError::unavailable("CarPlay session ended")),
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
