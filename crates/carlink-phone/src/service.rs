//! The telephony service: one actor that owns the call tracker, the phone book,
//! the call audio bridge and the ringtone, and implements [`Telephony`].
//!
//! Everything that talks to the phone goes through [`CallBackend`], so the
//! actor is tested with a scripted backend and the Linux D-Bus code stays a
//! thin adapter.
//!
//! Flow (spec 06 section 4.5 and 4.6):
//! * backend events -> [`CallTracker`] -> [`CoreEvent::Call`] on the bus and
//!   the `watch` channel behind `Telephony::watch_calls`;
//! * incoming ring (and `ringtone = true`, no call audio yet) -> ringtone on the
//!   local alert sink;
//! * a call that is dialing, alerting, active or held -> the bridge task opens
//!   the HFP nodes, then the car stream, and links them;
//! * the bridge and ringtone run in their own tasks and report back through a
//!   channel; the actor never waits for them.
//!
//! Media is not paused here. Opening the car telephony stream (the bridge) and
//! playing on the alert sink (the ringtone) make the `AudioStreamManager` in the
//! airplay crate interrupt media on its own.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use carlink_core::config::PhoneConfig;
use carlink_core::task::{catch, keep_running};
use carlink_core::{
    AudioFormat, CallState, CallStatus, Contact, ContactsRead, CoreEvent, EventBus, LocalAudio,
    PhoneLists, ServiceError, ServiceResult, Shutdown, SpeechAudio, SpeechCloseReason, SpeechKind,
    SpeechRequest, SpeechStream, Telephony, ToastLevel,
};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};

use crate::PhoneDeps;
use crate::audio::{self, BridgeEnd, BridgeIo, HFP_RATE, RingTone};
use crate::call::CallTracker;
use crate::call_log::{CallLog, Ended};
use crate::contacts::ContactBook;
use crate::hfp::HfpEvent;
use crate::line::BACK_LIMIT;
use crate::number;
use crate::route::{KitNews, KitSeen, NOBODY_HEARS, OtherKit, Route, Seen, Step};

/// Longest any single call to the phone may take.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest the reject of a waiting call may hold up ending the other calls.
/// Well inside [`COMMAND_TIMEOUT`], which covers both steps.
const REJECT_TIMEOUT: Duration = Duration::from_secs(2);
/// A connected call is not heard in the car for this long before that is said. Longer
/// than the phone is asked for its sound.
const CAR_AUDIO_DEADLINE: Duration = Duration::from_secs(9);
/// How long a call stays on the screen after the link to its phone was lost.
const AWAY_LIMIT: Duration = Duration::from_secs(60);
/// Longest a call stays on the screen that the phone does not list although its audio
/// link is up. The link says that it goes on, but one that hangs must not hold it for ever.
const UNLISTED_LIMIT: Duration = Duration::from_secs(600);
/// Longest wait for the answer to a request for the call audio. Below [`COMMAND_TIMEOUT`],
/// so that a missing answer is noticed here.
const ASK_ANSWER: Duration = Duration::from_secs(4);
/// Why the phone is not asked for its call audio. The shell knows these words.
pub(crate) const NOT_OPENED: &str = "the phone has not opened call audio yet";
/// Pause between attempts to open the call audio bridge.
const BRIDGE_RETRY: Duration = Duration::from_secs(2);
/// Pause before the bridge is reopened after the car preempted it. The car
/// took the stream for something of its own, so asking again at once would
/// only be preempted again.
const BRIDGE_RETRY_PREEMPTED: Duration = Duration::from_secs(10);
/// Pause before a ringtone is tried again after a failure.
const RING_RETRY: Duration = Duration::from_secs(30);
/// Period of the actor's housekeeping tick.
const TICK: Duration = Duration::from_millis(250);
/// Ringtone frame length.
const RING_FRAME: Duration = Duration::from_millis(20);
/// Ringtone sample rate on the alert sink (the sink is 48 kHz).
const RING_RATE: u32 = 48_000;

/// The telephony implementation the daemon talks to. One call-control
/// backend (PipeWire telephony or oFono) sits behind it.
#[async_trait]
pub trait CallBackend: Send + Sync + 'static {
    /// Runs until `shutdown` fires, sending every change into `events`. It
    /// reconnects by itself and reports problems through tracing.
    async fn run(&self, events: mpsc::Sender<HfpEvent>, shutdown: Shutdown);
    /// Dials a validated dial string.
    async fn dial(&self, number: &str) -> ServiceResult<()>;
    /// Answers the ringing call `call_id`.
    async fn answer(&self, call_id: &str) -> ServiceResult<()>;
    /// Ends the call `call_id` (or rejects it while ringing).
    async fn hang_up(&self, call_id: &str) -> ServiceResult<()>;
    /// Answers the waiting call `waiting_id` after releasing or holding the
    /// connected call.
    async fn answer_waiting(&self, waiting_id: &str) -> ServiceResult<()>;
    /// Swaps the active and the held call; with one call, holds or resumes it.
    async fn swap_calls(&self) -> ServiceResult<()>;
    /// Ends every call, including the waiting call `waiting_id`.
    async fn hang_up_all(&self, waiting_id: Option<&str>) -> ServiceResult<()>;
    /// Sends DTMF tones (validated digits).
    async fn send_tones(&self, digits: &str) -> ServiceResult<()>;
    /// Asks the phone for the call audio link.
    async fn bring_audio(&self) -> ServiceResult<()> {
        Err(ServiceError::not_supported(
            "this phone link cannot ask for the call audio",
        ))
    }
    /// While `refuse` is set the phone may not bring its audio here.
    async fn refuse_audio(&self, _refuse: bool) -> ServiceResult<()> {
        Err(ServiceError::not_supported(
            "this phone link cannot send the call audio away",
        ))
    }
    /// `true` when the audio can be moved both ways.
    fn moves_audio(&self) -> bool {
        false
    }
    /// Reads contacts, favourites and calls of the phone again soon.
    fn read_lists(&self) {}
    /// `true` when `swap_calls` also holds and resumes a single call. PipeWire
    /// refuses that.
    fn holds_one_call(&self) -> bool {
        false
    }
    /// `true` when `dial` also works during a connected call, which the phone then
    /// puts on hold.
    fn adds_call(&self) -> bool {
        false
    }
}

/// Rejects a waiting call and then ends the others, for the backends whose
/// "hang up all" leaves a call behind. The others end even when the reject
/// fails or never answers; its error is reported if they ended.
pub async fn reject_then_end(
    reject: impl Future<Output = ServiceResult<()>>,
    end_others: impl Future<Output = ServiceResult<()>>,
) -> ServiceResult<()> {
    let rejected = timeout(REJECT_TIMEOUT, reject).await.unwrap_or_else(|_| {
        Err(ServiceError::timeout(
            "the phone did not confirm the rejected call",
        ))
    });
    end_others.await.and(rejected)
}

/// Commands from the [`Telephony`] handle to the actor.
enum Command {
    Dial {
        number: String,
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    Answer {
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    HangUp {
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    RejectWaiting {
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    Swap {
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    HangUpAll {
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    Dtmf {
        digits: String,
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    SetMuted {
        muted: bool,
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    SetAudio {
        in_car: bool,
        reply: oneshot::Sender<ServiceResult<()>>,
    },
    Contacts {
        query: String,
        limit: usize,
        reply: oneshot::Sender<ServiceResult<Vec<Contact>>>,
    },
    AllContacts {
        reply: oneshot::Sender<ServiceResult<ContactBook>>,
    },
    ReadLists {
        reply: oneshot::Sender<ServiceResult<()>>,
    },
}

/// Messages from the audio tasks to the actor.
#[derive(Debug)]
enum TaskMsg {
    HangUpFailed,
    /// The phone was asked for the call audio and nobody answered.
    AskLost,
    BridgeStarted,
    BridgeFailed(String),
    BridgeEnded(BridgeEnd),
    RingStarted,
    RingFailed(String),
    RingEnded,
}

/// Handle to the running telephony service. Cheap to clone.
#[derive(Clone)]
pub struct PhoneTelephony {
    cmd: mpsc::Sender<Command>,
    calls: watch::Receiver<CallState>,
    lists: watch::Receiver<Arc<PhoneLists>>,
}

impl std::fmt::Debug for PhoneTelephony {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhoneTelephony").finish_non_exhaustive()
    }
}

impl PhoneTelephony {
    async fn request<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<ServiceResult<T>>) -> Command,
    ) -> ServiceResult<T> {
        let (tx, rx) = oneshot::channel();
        self.cmd
            .send(make(tx))
            .await
            .map_err(|_| ServiceError::unavailable("phone service stopped"))?;
        rx.await
            .map_err(|_| ServiceError::unavailable("phone service stopped"))?
    }
}

#[async_trait]
impl Telephony for PhoneTelephony {
    async fn dial(&self, number: &str) -> ServiceResult<()> {
        let number =
            number::dial_string(number).map_err(|e| ServiceError::invalid(e.to_string()))?;
        self.request(|reply| Command::Dial { number, reply }).await
    }

    async fn answer(&self) -> ServiceResult<()> {
        self.request(|reply| Command::Answer { reply }).await
    }

    async fn hang_up(&self) -> ServiceResult<()> {
        self.request(|reply| Command::HangUp { reply }).await
    }

    async fn reject_waiting(&self) -> ServiceResult<()> {
        self.request(|reply| Command::RejectWaiting { reply }).await
    }

    async fn swap_calls(&self) -> ServiceResult<()> {
        self.request(|reply| Command::Swap { reply }).await
    }

    async fn hang_up_all(&self) -> ServiceResult<()> {
        self.request(|reply| Command::HangUpAll { reply }).await
    }

    async fn send_dtmf(&self, digits: &str) -> ServiceResult<()> {
        let digits =
            number::dtmf_string(digits).map_err(|e| ServiceError::invalid(e.to_string()))?;
        self.request(|reply| Command::Dtmf { digits, reply }).await
    }

    async fn set_muted(&self, muted: bool) -> ServiceResult<()> {
        self.request(|reply| Command::SetMuted { muted, reply })
            .await
    }

    async fn set_audio_in_car(&self, in_car: bool) -> ServiceResult<()> {
        self.request(|reply| Command::SetAudio { in_car, reply })
            .await
    }

    async fn call_state(&self) -> ServiceResult<CallState> {
        Ok(self.calls.borrow().clone())
    }

    fn watch_calls(&self) -> watch::Receiver<CallState> {
        self.calls.clone()
    }

    async fn find_contacts(&self, query: &str, limit: usize) -> ServiceResult<Vec<Contact>> {
        let query = query.to_owned();
        self.request(|reply| Command::Contacts {
            query,
            limit,
            reply,
        })
        .await
    }

    async fn all_contacts(&self) -> ServiceResult<Vec<Contact>> {
        let book = self.request(|reply| Command::AllContacts { reply }).await?;
        // Sorting takes a moment; a call must not wait for it.
        tokio::task::spawn_blocking(move || book.all())
            .await
            .map_err(|_| ServiceError::backend("the contacts could not be sorted"))
    }

    fn phone_lists(&self) -> Arc<PhoneLists> {
        Arc::clone(&self.lists.borrow())
    }

    async fn read_lists(&self) -> ServiceResult<()> {
        self.request(|reply| Command::ReadLists { reply }).await
    }
}

/// A running bridge or ringtone task as the actor sees it.
struct Slot {
    stop: watch::Sender<bool>,
    /// Mute state for the bridge; `None` for the ringtone.
    muted: Option<watch::Sender<bool>>,
    /// Audio link of the phone, for the log of the bridge; `None` for the ringtone.
    link: Option<watch::Sender<bool>>,
    /// The car stream is open and media is held.
    running: bool,
    /// Stop has been requested; the slot is removed when the task reports.
    stopping: bool,
}

impl Slot {
    fn request_stop(&mut self) {
        if !self.stopping {
            self.stopping = true;
            self.stop.send_replace(true);
        }
    }
}

/// Why the call audio bridge is not being started although a call wants it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BridgeBlock {
    /// The phone's Bluetooth address is not known, so its nodes cannot be found.
    NoAddress,
    /// The CarPlay session offers no telephony stream (or there is no session).
    NoCarStream,
}

/// A call that was lost with its phone, since when.
#[derive(Default)]
struct LostCall {
    since: Option<Instant>,
    /// The phone is away.
    away: Option<Instant>,
    /// The phone is back.
    back: Option<Instant>,
    /// The phone is back, and its audio link is down.
    quiet: Option<Instant>,
    /// Since when the audio link is up. Nothing plays it here.
    unheard: Option<Instant>,
    /// The phone was told to take the sound back, so its link says nothing of the call.
    sent_away: bool,
}

/// The actor's state.
struct Actor {
    cfg: PhoneConfig,
    events: EventBus,
    speech: Arc<dyn SpeechAudio>,
    audio: Arc<dyn LocalAudio>,
    backend: Arc<dyn CallBackend>,
    tracker: CallTracker,
    book: ContactBook,
    book_path: PathBuf,
    calls_tx: watch::Sender<CallState>,
    cmd_rx: mpsc::Receiver<Command>,
    hfp_rx: mpsc::Receiver<HfpEvent>,
    task_tx: mpsc::Sender<TaskMsg>,
    task_rx: mpsc::Receiver<TaskMsg>,
    bridge: Option<Slot>,
    ring: Option<Slot>,
    next_bridge_try: Option<Instant>,
    ring_retry_at: Option<Instant>,
    /// Since when a connected call is not heard in the car.
    unheard_since: Option<Instant>,
    toast_shown: bool,
    /// The audio link to the phone is up, when the backend reports it.
    link: Option<bool>,
    /// The phone has not opened call audio since it connected: it must not be asked.
    unopened: bool,
    /// The truck's own Bluetooth may have the call.
    other_kit: OtherKit,
    /// What the phone was last asked for from here, and when. For the log.
    asked_here: Option<(&'static str, Instant)>,
    /// How the last read of the contacts ended, and when contacts came last.
    contacts: (ContactsRead, Option<u64>),
    /// Favourites and calls of the phone, in memory only.
    lists: watch::Sender<Arc<PhoneLists>>,
    /// The phone they are from, by its address if that is known. `None` before the
    /// first one.
    lists_of: Option<Option<String>>,
    /// `CallState::phone`.
    phone: u64,
    route: Route,
    lost_call: LostCall,
    call_log: CallLog,
    /// The first bridge failure of the current call has been logged at info.
    bridge_failure_logged: bool,
    /// The precondition that last kept the bridge from starting during the
    /// current call and has been logged; each reason is logged once per call.
    bridge_block_logged: Option<BridgeBlock>,
    /// "The car took the call audio" has been shown for the current call.
    preempt_toast_shown: bool,
    /// The PipeWire node list of the current call has been logged.
    node_dump_logged: Arc<AtomicBool>,
    /// The local sink the ringtone plays on (`media.alert_sink`).
    alert_sink: String,
}

/// Starts the telephony service. Returns the handle; the actor and the backend
/// run as tasks until `shutdown` fires. `alert_sink` is the local PipeWire sink
/// the ringtone plays on.
pub fn spawn(
    cfg: PhoneConfig,
    alert_sink: String,
    deps: PhoneDeps,
    backend: Arc<dyn CallBackend>,
    book: ContactBook,
    shutdown: Shutdown,
) -> PhoneTelephony {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let (hfp_tx, hfp_rx) = mpsc::channel(64);
    let (task_tx, task_rx) = mpsc::channel(16);
    let (calls_tx, calls_rx) = watch::channel(CallTracker::new().snapshot());
    let (lists_tx, lists_rx) = watch::channel(Arc::default());

    let runner = Arc::clone(&backend);
    let backend_shutdown = shutdown.clone();
    let mut again = false;
    let run_backend = move || {
        let (runner, events) = (Arc::clone(&runner), hfp_tx.clone());
        let shutdown = backend_shutdown.clone();
        let restarted = std::mem::replace(&mut again, true);
        async move {
            // The new run reports everything afresh. A call is kept for a moment:
            // the new run tells whether it is still there.
            if restarted && events.send(HfpEvent::PhoneDisconnected).await.is_err() {
                return;
            }
            runner.run(events, shutdown).await;
        }
    };
    tokio::spawn(keep_running("hands-free", shutdown.clone(), run_backend));

    let book_path = cfg.contacts_cache_path.clone();
    let actor = Actor {
        cfg,
        events: deps.events,
        speech: deps.speech,
        audio: deps.audio,
        backend,
        tracker: CallTracker::new(),
        book,
        book_path,
        calls_tx,
        cmd_rx,
        hfp_rx,
        task_tx,
        task_rx,
        bridge: None,
        ring: None,
        next_bridge_try: None,
        ring_retry_at: None,
        unheard_since: None,
        toast_shown: false,
        link: None,
        unopened: false,
        other_kit: OtherKit::default(),
        asked_here: None,
        contacts: (ContactsRead::NotYet, None),
        lists: lists_tx,
        lists_of: None,
        phone: 0,
        route: Route::default(),
        lost_call: LostCall::default(),
        call_log: CallLog::default(),
        bridge_failure_logged: false,
        bridge_block_logged: None,
        preempt_toast_shown: false,
        node_dump_logged: Arc::new(AtomicBool::new(false)),
        alert_sink,
    };
    // The actor outlives a panic: its queues exist once, and the call goes on.
    let actor = Arc::new(Mutex::new(actor));
    let stop = shutdown.clone();
    tokio::spawn(keep_running("phone service", shutdown, move || {
        let (actor, stop) = (Arc::clone(&actor), stop.clone());
        async move { actor.lock().await.run(stop).await }
    }));
    PhoneTelephony {
        cmd: cmd_tx,
        calls: calls_rx,
        lists: lists_rx,
    }
}

/// Takes in how a read of a list ended. What was there stays when the phone did not
/// answer, and goes when the phone says that there is nothing.
fn take_list<T>(list: &mut Vec<T>, how: &mut ContactsRead, read: Result<Vec<T>, ContactsRead>) {
    match read {
        Ok(entries) => (*list, *how) = (entries, ContactsRead::Read),
        Err(why) => {
            if matches!(why, ContactsRead::Empty | ContactsRead::SwitchOff) {
                list.clear();
            }
            *how = why;
        }
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

impl Actor {
    async fn run(&mut self, mut shutdown: Shutdown) {
        let mut tick = interval(TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        self.reconcile();
        loop {
            tokio::select! {
                biased;
                _ = shutdown.wait() => break,
                Some(cmd) = self.cmd_rx.recv() => self.command(cmd),
                Some(ev) = self.hfp_rx.recv() => self.hfp(ev),
                Some(msg) = self.task_rx.recv() => self.task_msg(msg),
                _ = tick.tick() => self.on_tick(),
            }
            self.reconcile();
        }
        if let Some(slot) = self.bridge.as_mut() {
            slot.request_stop();
        }
        if let Some(slot) = self.ring.as_mut() {
            slot.request_stop();
        }
        tracing::info!("phone service stopped");
    }

    fn command(&mut self, cmd: Command) {
        match cmd {
            Command::Dial { number, reply } => {
                if self.tracker.phone().is_none() {
                    let _ = reply.send(Err(ServiceError::unavailable("no phone connected")));
                } else if self.tracker.has_calls() && !self.may_add_call() {
                    let _ = reply.send(Err(ServiceError::denied("a call is already in progress")));
                } else {
                    self.note_asked("dial");
                    self.call_backend(reply, move |b| async move { b.dial(&number).await });
                }
            }
            Command::Answer { reply } => {
                // With a call connected, a second call is the waiting one. The
                // service reports it as Incoming or as Waiting (PipeWire and oFono
                // use "waiting"), so both are looked at.
                let target = self
                    .tracker
                    .waiting_id()
                    .or_else(|| self.tracker.ringing_id())
                    .map(str::to_owned);
                let Some(target) = target else {
                    let _ = reply.send(Err(ServiceError::not_found("no incoming call")));
                    return;
                };
                self.note_asked("answer");
                if self.tracker.has_active_or_held() {
                    self.call_backend(
                        reply,
                        move |b| async move { b.answer_waiting(&target).await },
                    );
                } else {
                    self.call_backend(reply, move |b| async move { b.answer(&target).await });
                }
            }
            Command::HangUp { reply } => self.hang_up(reply),
            Command::RejectWaiting { reply } => {
                let Some(id) = self.tracker.waiting_id().map(str::to_owned) else {
                    let _ = reply.send(Err(ServiceError::not_found("no waiting call")));
                    return;
                };
                self.call_backend(reply, move |b| async move { b.hang_up(&id).await });
            }
            Command::Swap { reply } => {
                if !self.tracker.has_active_or_held() {
                    let _ = reply.send(Err(ServiceError::not_found("no connected call")));
                } else if self.tracker.waiting_id().is_some() {
                    // On the phone link a swap would answer the waiting call.
                    let _ = reply.send(Err(ServiceError::denied(
                        "a call is waiting: answer or reject it first",
                    )));
                } else if self.tracker.held_behind_id().is_none() && !self.backend.holds_one_call()
                {
                    let _ = reply.send(Err(ServiceError::not_supported(
                        "a single call can only be held on the phone",
                    )));
                } else {
                    self.call_backend(reply, |b| async move { b.swap_calls().await });
                }
            }
            Command::HangUpAll { reply } => {
                if self.tracker.call_count() <= 1 {
                    self.hang_up(reply);
                    return;
                }
                let waiting = self.tracker.waiting_id().map(str::to_owned);
                self.end_calls(self.tracker.ids(), reply, move |b| async move {
                    b.hang_up_all(waiting.as_deref()).await
                });
            }
            Command::Dtmf { digits, reply } => {
                if !self.tracker.has_active_or_held() {
                    let _ = reply.send(Err(ServiceError::not_found("no connected call")));
                } else {
                    self.call_backend(reply, move |b| async move { b.send_tones(&digits).await });
                }
            }
            // Only the car's microphone is ours to mute.
            Command::SetMuted { muted: true, reply } if self.sound_is_elsewhere() => {
                let _ = reply.send(Err(ServiceError::denied(
                    "the call is not heard here, mute it on the phone",
                )));
            }
            Command::SetMuted { muted, reply } => {
                self.tracker.set_muted(muted);
                if let Some(muted_tx) = self.bridge.as_ref().and_then(|s| s.muted.as_ref()) {
                    muted_tx.send_replace(muted);
                }
                let _ = reply.send(Ok(()));
            }
            Command::SetAudio { in_car, reply } => self.set_audio(in_car, reply),
            Command::Contacts {
                query,
                limit,
                reply,
            } => {
                let _ = reply.send(Ok(self.book.find(&query, limit)));
            }
            Command::AllContacts { reply } => {
                let _ = reply.send(Ok(self.book.clone()));
            }
            Command::ReadLists { reply } => {
                let connected = self.tracker.phone().is_some();
                if connected {
                    self.backend.read_lists();
                    self.change_lists(|lists| lists.set_asked(true));
                }
                let _ = reply.send(if connected {
                    Ok(())
                } else {
                    Err(ServiceError::unavailable("no phone connected"))
                });
            }
        }
    }

    /// A second call can be dialled: one call is there, and it is connected. The phone
    /// puts it on hold by itself.
    fn may_add_call(&self) -> bool {
        self.tracker.call_count() == 1
            && self.tracker.snapshot().status == CallStatus::Active
            && self.backend.adds_call()
    }

    /// The call goes on without the car: its audio was left on the phone.
    fn audio_on_phone(&self) -> bool {
        self.route.on_phone() || (self.toast_shown && !self.car_audio_up())
    }

    /// `CallState::audio_in_car`.
    fn audio_in_car(&self) -> Option<bool> {
        let known = self.tracker.snapshot().status == CallStatus::Active
            && !self.tracker.is_away()
            && self.cfg.bridge_audio
            && self.backend.moves_audio();
        known.then(|| self.link_up() && !self.route.on_phone())
    }

    /// Another microphone than the car's is heard in the call, and nothing here can mute
    /// that one.
    fn sound_is_elsewhere(&self) -> bool {
        self.tracker.is_away() || self.audio_in_car() == Some(false) || self.audio_on_phone()
    }

    /// Without the phone nothing can be done to its call from here. The red button
    /// takes it off the screen.
    fn leave_lost_call(&mut self) -> bool {
        let lost = self.tracker.is_away();
        if lost {
            tracing::info!("a call whose phone is away was closed by hand");
            self.call_log.give_up(Ended::ClosedWhileLost);
            self.tracker.drop_away();
        }
        lost
    }

    /// A call whose phone went away is over when the phone is back without it, and
    /// is not waited for longer than [`AWAY_LIMIT`]. While the audio link is up it is
    /// not over, whatever the phone lists: a telephony service that started again does
    /// not know of a call that was there before.
    fn follow_lost_call(&mut self, now: Instant) {
        if !self.tracker.is_away() {
            let lost = self.forget_lost_call();
            if lost.since.is_some() && self.tracker.has_calls() {
                let ms = |at: Instant| now.saturating_duration_since(at).as_millis() as u64;
                tracing::info!(
                    after_ms = lost.back.map_or(0, ms),
                    "the phone is back and lists its call"
                );
            }
            return;
        }
        // Only the phone that had the call knows what became of it.
        let back = self.tracker.phone_is_back();
        let heard = back && self.link == Some(true);
        let lost = &mut self.lost_call;
        let since = *lost.since.get_or_insert(now);
        if heard && lost.quiet.is_none() && lost.back.is_none() {
            tracing::info!("the phone lists no call, but its audio link is up: it goes on");
        }
        lost.back = back.then(|| lost.back.unwrap_or(now));
        lost.quiet = (back && !heard).then(|| lost.quiet.unwrap_or(now));
        lost.unheard = heard.then(|| lost.unheard.unwrap_or(now));
        if heard {
            lost.away = Some(now);
        }
        let away = *lost.away.get_or_insert(now);
        // It gets a moment, because the phone may still list its call. With bridging off
        // the sound is not ours to move.
        let nobody = lost.unheard.is_some_and(|at| now >= at + NOBODY_HEARS);
        let send = nobody && !lost.sent_away && self.cfg.bridge_audio;
        let silent = !lost.sent_away && lost.quiet.is_some_and(|at| now >= at + BACK_LIMIT);
        if silent || now >= away + AWAY_LIMIT || now >= since + UNLISTED_LIMIT {
            tracing::info!(phone_is_back = back, "nothing more is heard of the call");
            if silent {
                self.call_log.give_up(Ended::OverWhenLinkWasBack);
            }
            self.tracker.drop_away();
            self.forget_lost_call();
        } else if send && self.backend.moves_audio() {
            tracing::info!("nobody hears the call that is not listed; the phone gets its sound");
            self.lost_call.sent_away = true;
            self.note_asked("sound to the phone");
            self.tell_backend(|b| async move { b.refuse_audio(true).await });
        }
    }

    /// The call is over or listed again: the phone may bring its sound here again.
    fn forget_lost_call(&mut self) -> LostCall {
        let lost = std::mem::take(&mut self.lost_call);
        if lost.sent_away {
            self.tell_backend(|b| async move { b.refuse_audio(false).await });
        }
        lost
    }

    /// The phone is back, and its audio link is up although it does not list the call.
    fn unlisted_link_is_up(&self) -> bool {
        self.tracker.is_away() && self.tracker.phone_is_back() && self.link == Some(true)
    }

    fn car_audio_up(&self) -> bool {
        self.bridge.as_ref().is_some_and(|s| s.running)
    }

    /// Whether the audio comes here. A backend that does not report the link shows
    /// it by the open bridge.
    fn link_up(&self) -> bool {
        self.link.unwrap_or_else(|| self.car_audio_up())
    }

    fn car_ready(&self) -> bool {
        self.cfg.bridge_audio
            && self.tracker.phone().is_some_and(|p| p.address.is_some())
            && self.speech.is_available(SpeechKind::Telephony)
    }

    /// Moves the sound of the connected call.
    fn set_audio(&mut self, in_car: bool, reply: oneshot::Sender<ServiceResult<()>>) {
        let not_yet = in_car && self.unopened && !self.link_up();
        let unlisted = self.unlisted_link_is_up() && self.backend.moves_audio();
        if unlisted && !in_car {
            tracing::info!("the sound of a call that is not listed is sent to the phone");
            // It stays there when the call is listed again.
            self.route.choose_phone(Instant::now());
            self.lost_call.sent_away = true;
            self.note_asked("sound to the phone");
            self.call_backend(reply, |b| async move { b.refuse_audio(true).await });
            return;
        }
        let refusal = if self.tracker.is_away() && self.tracker.phone_is_back() {
            Some(ServiceError::denied("the phone does not list its call"))
        } else if self.tracker.is_away() {
            Some(ServiceError::unavailable("no phone connected"))
        } else if self.tracker.snapshot().status != CallStatus::Active {
            Some(ServiceError::not_found("no connected call"))
        } else if !self.backend.moves_audio() {
            Some(ServiceError::not_supported(
                "this phone link cannot move the call audio",
            ))
        } else if in_car && !self.car_ready() {
            Some(ServiceError::unavailable("the car takes no call audio now"))
        } else if not_yet {
            // Only the phone can open it the first time. It may.
            tracing::info!("call audio wanted by hand, but the phone has not opened it yet");
            self.tell_backend(|b| async move { b.refuse_audio(false).await });
            Some(ServiceError::denied(NOT_OPENED))
        } else {
            None
        };
        if let Some(refusal) = refusal {
            let _ = reply.send(Err(refusal));
            return;
        }
        let now = Instant::now();
        tracing::info!(in_car, "call audio moved by hand");
        if in_car {
            self.route.choose_car(now);
            self.other_kit.overrule();
            self.next_bridge_try = None;
            self.unheard_since = None;
            self.toast_shown = false;
            if self.link_up() {
                self.call_backend(reply, |b| async move { b.refuse_audio(false).await });
            } else {
                self.request_audio(reply);
            }
        } else {
            // The link ends once nothing plays from it any more.
            self.route.choose_phone(now);
            self.note_asked("sound to the phone");
            self.call_backend(reply, |b| async move { b.refuse_audio(true).await });
        }
    }

    /// Asks the phone for the call audio. A request that nobody answers is the last one of
    /// the call: the telephony service may have died of it.
    fn request_audio(&mut self, reply: oneshot::Sender<ServiceResult<()>>) {
        self.note_asked("sound to the car");
        let done = self.task_tx.clone();
        self.call_backend(reply, move |b| async move {
            let asked = timeout(ASK_ANSWER, b.bring_audio())
                .await
                .unwrap_or_else(|_| {
                    Err(ServiceError::timeout("the phone did not respond in time"))
                });
            if asked.as_ref().is_err_and(ServiceError::is_retryable) {
                let _ = done.send(TaskMsg::AskLost).await;
            }
            asked
        });
    }

    /// Something the phone does now may be the answer to this. No numbers here.
    fn note_asked(&mut self, what: &'static str) {
        self.asked_here = Some((what, Instant::now()));
        tracing::info!(what, "asked of the phone from here");
    }

    /// Who has the car's main sound. `None` without a CarPlay session, because the next
    /// one starts with whatever the car plays then.
    fn car_has_sound(&self) -> Option<bool> {
        let session = self.speech.is_available(SpeechKind::Telephony);
        session.then(|| self.speech.car_has_sound())
    }

    /// Notices when the truck's own Bluetooth has the call.
    fn follow_other_kit(&mut self) {
        let seen = KitSeen {
            in_call: self.tracker.has_calls() || self.tracker.is_away(),
            active: self.tracker.snapshot().status == CallStatus::Active,
            car_has_sound: self.car_has_sound(),
            ours: self.car_audio_up(),
        };
        match self.other_kit.see(Instant::now(), seen) {
            None => {}
            Some(KitNews::Has) => {
                tracing::info!("the car took its sound in a call: its own kit may have the call");
            }
            Some(KitNews::Over) => tracing::info!("no other kit has the call any more"),
            Some(KitNews::LetGo) => {
                // The driver may want to talk in private: not to be pulled in here.
                tracing::info!("the car gave the sound back in the call; it stays on the phone");
                self.route.moved_elsewhere();
            }
        }
    }

    /// Keeps the audio of a connected call where it belongs.
    fn follow_audio(&mut self) {
        if self.tracker.is_away() {
            // Where the driver wants the sound is still known when the call is back.
            return;
        }
        let in_call = self.tracker.has_active_or_held();
        let car_ready = in_call && self.car_ready();
        let seen = Seen {
            in_call,
            active: self.tracker.snapshot().status == CallStatus::Active,
            link: self.link_up(),
            car_ready,
            car_away: in_call
                && !car_ready
                && self.cfg.bridge_audio
                && self.backend.moves_audio()
                && !self.speech.is_available(SpeechKind::Telephony),
            may_ask: !self.unopened && !self.other_kit.has_call(),
        };
        match self.route.step(Instant::now(), seen) {
            None => {}
            Some(Step::Ask) => {
                tracing::info!("asking the phone for the call audio");
                self.call_log.audio_asked();
                let (reply, answer) = oneshot::channel();
                self.request_audio(reply);
                log_refusal(answer);
            }
            Some(Step::Park) => {
                tracing::info!("the car plays no call audio now; the phone gets it for the time");
                self.tell_backend(|b| async move { b.refuse_audio(true).await });
            }
            Some(Step::GiveUp) => tracing::info!("the phone keeps the call audio"),
            Some(Step::Taken) => {
                tracing::info!("call audio taken away on the phone; it stays there");
            }
            Some(Step::Welcome) => {
                self.tell_backend(|b| async move { b.refuse_audio(false).await });
            }
            Some(Step::Stuck) => {
                self.tell_backend(|b| async move { b.refuse_audio(false).await });
                self.events.toast(
                    ToastLevel::Warning,
                    "The call is still in the car. Move it on the phone",
                );
            }
        }
        // The driver talks at the phone now: a wish from before counts no more. After a
        // short loss it does, and the button says so again.
        if in_call && self.tracker.muted() && !seen.link && self.route.phone_has_it() {
            self.tracker.set_muted(false);
        }
    }

    /// A request nobody waits for; a failure is logged.
    fn tell_backend<F, Fut>(&self, f: F)
    where
        F: FnOnce(Arc<dyn CallBackend>) -> Fut + Send + 'static,
        Fut: Future<Output = ServiceResult<()>> + Send + 'static,
    {
        let (reply, answer) = oneshot::channel();
        self.call_backend(reply, f);
        log_refusal(answer);
    }

    /// Ends the foreground call.
    fn hang_up(&mut self, reply: oneshot::Sender<ServiceResult<()>>) {
        if self.leave_lost_call() {
            let _ = reply.send(Ok(()));
            return;
        }
        let Some(id) = self.tracker.primary_id().map(str::to_owned) else {
            let _ = reply.send(Err(ServiceError::not_found("no call")));
            return;
        };
        if self.tracker.only_held() {
            // PipeWire refuses to end a held call through the call itself.
            self.end_calls(
                vec![id],
                reply,
                |b| async move { b.hang_up_all(None).await },
            );
        } else {
            self.end_calls(vec![id.clone()], reply, move |b| async move {
                b.hang_up(&id).await
            });
        }
    }

    /// Tells the phone to end these calls, and notes that it was done from here.
    fn end_calls<F, Fut>(
        &mut self,
        ids: Vec<String>,
        reply: oneshot::Sender<ServiceResult<()>>,
        f: F,
    ) where
        F: FnOnce(Arc<dyn CallBackend>) -> Fut + Send + 'static,
        Fut: Future<Output = ServiceResult<()>> + Send + 'static,
    {
        self.note_asked("hang up");
        self.call_log.hung_up(ids, Instant::now());
        let done = self.task_tx.clone();
        self.call_backend(reply, move |b| async move {
            let ended = f(b).await;
            if ended.is_err() {
                let _ = done.send(TaskMsg::HangUpFailed).await;
            }
            ended
        });
    }

    /// Runs one backend call in its own task, bounded by [`COMMAND_TIMEOUT`].
    fn call_backend<T, F, Fut>(&self, reply: oneshot::Sender<ServiceResult<T>>, f: F)
    where
        F: FnOnce(Arc<dyn CallBackend>) -> Fut + Send + 'static,
        Fut: Future<Output = ServiceResult<T>> + Send + 'static,
        T: Send + 'static,
    {
        let backend = Arc::clone(&self.backend);
        tokio::spawn(async move {
            let result = match timeout(COMMAND_TIMEOUT, f(backend)).await {
                Ok(r) => r,
                Err(_) => Err(ServiceError::timeout("the phone did not respond in time")),
            };
            let _ = reply.send(result);
        });
    }

    fn hfp(&mut self, ev: HfpEvent) {
        let ev = match ev {
            // Taken by value: the list moves into the book, it is not copied.
            // The call tracker has no use for it.
            HfpEvent::PhoneBook(contacts) => {
                // The count is logged; the names never are.
                tracing::info!(count = contacts.len(), "phone book downloaded");
                self.contacts = (ContactsRead::Read, Some(unix_ms()));
                self.book = ContactBook::from_contacts(contacts);
                self.save_book();
                self.fill_names();
                self.change_lists(|lists| lists.contacts_asked = false);
                return;
            }
            HfpEvent::Favourites(read) => {
                self.change_lists(|lists| {
                    lists.favourites_asked = false;
                    take_list(&mut lists.favourites, &mut lists.favourites_read, read);
                });
                self.fill_names();
                return;
            }
            HfpEvent::Calls(read) => {
                self.change_lists(|lists| {
                    lists.calls_asked = false;
                    take_list(&mut lists.calls, &mut lists.calls_read, read);
                });
                return;
            }
            HfpEvent::NoPhoneBook(why) => {
                self.contacts.0 = why;
                self.change_lists(|lists| lists.contacts_asked = false);
                return;
            }
            // Again, if another read ended meanwhile.
            HfpEvent::ListsAsked => {
                self.change_lists(|lists| lists.set_asked(true));
                return;
            }
            other => other,
        };
        if let HfpEvent::Together(events) = &ev {
            for event in events {
                self.note(event);
            }
        } else {
            self.note(&ev);
        }
        self.tracker.apply(&ev, unix_ms());
        self.fill_names();
        self.follow_lost_call(Instant::now());
    }

    /// What an event means beside the calls themselves.
    fn note(&mut self, ev: &HfpEvent) {
        match ev {
            HfpEvent::PhoneConnected { address, .. } => {
                tracing::info!("phone connected");
                // The calls of one phone are not for the owner of another.
                if self.lists_of.as_ref() != Some(address) {
                    self.lists_of = Some(address.clone());
                    // The time, so that it is another one after a restart too.
                    self.phone = unix_ms().max(self.phone + 1);
                    self.change_lists(|lists| *lists = PhoneLists::default());
                }
            }
            HfpEvent::AudioFailed => {
                tracing::info!("the call audio link broke");
                self.route.broke();
            }
            HfpEvent::AudioUnopened(unopened) => {
                self.unopened = *unopened;
                tracing::info!(opened = !unopened, "call audio opened by the phone");
            }
            HfpEvent::PhoneDisconnected => {
                self.route.broke();
                self.link = None;
                self.unopened = false;
                // The next link to the phone refuses nothing.
                (self.lost_call.unheard, self.lost_call.sent_away) = (None, false);
                self.contacts.0 = ContactsRead::NotYet;
                self.change_lists(|lists| {
                    lists.favourites_read = ContactsRead::NotYet;
                    lists.calls_read = ContactsRead::NotYet;
                    lists.set_asked(false);
                });
                tracing::info!("phone disconnected");
            }
            HfpEvent::AudioLink(up) => {
                if self.link == Some(true) && !up && self.tracker.has_active_or_held() {
                    self.call_log.audio_lost();
                }
                self.link = Some(*up);
                if let Some(link) = self.bridge.as_ref().and_then(|s| s.link.as_ref()) {
                    link.send_replace(*up);
                }
                let ms = |at: Instant| at.elapsed().as_millis() as u64;
                tracing::info!(
                    up,
                    last_asked = self.asked_here.map(|(what, _)| what),
                    asked_ms_ago = self.asked_here.map(|(_, at)| ms(at)),
                    in_call = self.tracker.has_active_or_held(),
                    car_takes_it = self.speech.is_available(SpeechKind::Telephony),
                    "call audio link"
                );
                if *up && self.bridge.is_none() {
                    self.next_bridge_try = None;
                }
            }
            _ => {}
        }
    }

    fn fill_names(&mut self) {
        for (id, number) in self.tracker.unnamed_numbers() {
            if let Some(name) = self.name_of(&number) {
                self.tracker.set_name(&id, name);
            }
        }
    }

    /// Who has this number. The favourites know some names also when the phone does
    /// not share its contacts.
    fn name_of(&self, number: &str) -> Option<String> {
        self.name_among(&self.lists.borrow().favourites, number)
    }

    fn name_among(&self, favourites: &[Contact], number: &str) -> Option<String> {
        self.book.name_for_number(number).or_else(|| {
            let key = number::match_key(number)?;
            let has = |c: &&Contact| {
                let mut keys = c.numbers.iter().map(|n| number::match_key(&n.number));
                keys.any(|k| k.as_ref() == Some(&key))
            };
            favourites.iter().find(has).map(|c| c.name.clone())
        })
    }

    /// Changes the lists, names the calls that have only a number, and tells the
    /// screen when something is new.
    fn change_lists(&self, change: impl FnOnce(&mut PhoneLists)) {
        let mut lists = PhoneLists::clone(&self.lists.borrow());
        change(&mut lists);
        let PhoneLists {
            favourites, calls, ..
        } = &mut lists;
        for call in calls.iter_mut().filter(|c| c.name.is_none()) {
            let number = call.number.as_deref();
            call.name = number.and_then(|n| self.name_among(favourites, n));
        }
        if **self.lists.borrow() == lists {
            return;
        }
        let lists = Arc::new(lists);
        self.lists.send_replace(Arc::clone(&lists));
        self.events.publish(CoreEvent::PhoneLists(lists));
    }

    fn save_book(&self) {
        let book = self.book.clone();
        let path = self.book_path.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = book.save(&path) {
                tracing::warn!(error = %e, "phone book cache not saved");
            }
        });
    }

    fn task_msg(&mut self, msg: TaskMsg) {
        let now = Instant::now();
        match msg {
            TaskMsg::HangUpFailed => self.call_log.hang_up_failed(),
            TaskMsg::AskLost => {
                tracing::info!("nobody answered; the phone is not asked again in this call");
                self.route.stop_asking();
            }
            TaskMsg::BridgeStarted => {
                if let Some(slot) = self.bridge.as_mut() {
                    slot.running = true;
                }
                self.call_log.car_opened();
                self.route.playing();
                tracing::info!("call audio bridge open");
            }
            TaskMsg::BridgeFailed(reason) => {
                // Retried every few seconds for the whole call, so only the
                // first failure of a call is news.
                if self.bridge_failure_logged {
                    tracing::debug!(%reason, "call audio not available yet");
                } else {
                    self.bridge_failure_logged = true;
                    tracing::info!(%reason, "call audio not available yet");
                }
                self.bridge = None;
                self.next_bridge_try = Some(now + BRIDGE_RETRY);
            }
            TaskMsg::BridgeEnded(end) => {
                tracing::info!(?end, "call audio bridge closed");
                if self.car_audio_up() {
                    let car = self.car_has_sound();
                    self.other_kit.ours_ended(car);
                }
                self.bridge = None;
                if let BridgeEnd::CarClosed(Some(SpeechCloseReason::Preempted)) = end {
                    // That is said below, and the next try takes a while.
                    self.unheard_since = Some(now + BRIDGE_RETRY_PREEMPTED);
                }
                if let BridgeEnd::CarClosed(_) = end {
                    self.call_log.car_closed();
                    self.route.closed_by_car(now + BRIDGE_RETRY_PREEMPTED);
                }
                self.next_bridge_try = match end {
                    // Stopped by this actor (the call ended): nothing failed,
                    // so the next call gets its audio at once.
                    BridgeEnd::Stopped => None,
                    BridgeEnd::CarClosed(Some(SpeechCloseReason::Preempted)) => {
                        Some(now + BRIDGE_RETRY_PREEMPTED)
                    }
                    BridgeEnd::CarClosed(_) | BridgeEnd::PhoneEnded => Some(now + BRIDGE_RETRY),
                };
                if let BridgeEnd::CarClosed(Some(SpeechCloseReason::Preempted)) = end
                    && !self.preempt_toast_shown
                {
                    // Once per call: the car may preempt every reopened stream.
                    self.preempt_toast_shown = true;
                    self.events
                        .toast(ToastLevel::Warning, "The car took the call audio");
                }
            }
            TaskMsg::RingStarted => tracing::debug!("ringtone playing"),
            TaskMsg::RingFailed(reason) => {
                tracing::info!(%reason, "ringtone not available");
                self.ring = None;
                self.ring_retry_at = Some(now + RING_RETRY);
            }
            TaskMsg::RingEnded => self.ring = None,
        }
    }

    fn on_tick(&mut self) {
        let now = Instant::now();
        if !self.tracker.audio_wanted() {
            self.bridge_failure_logged = false;
            self.bridge_block_logged = None;
            self.preempt_toast_shown = false;
            self.node_dump_logged.store(false, Ordering::SeqCst);
        }
        self.follow_lost_call(now);
        self.follow_other_kit();
        self.follow_audio();
        if !self.tracker.has_active_or_held() && !self.tracker.is_away() {
            self.unheard_since = None;
            self.toast_shown = false;
            return;
        }
        // Spec 4.6: this counts from the moment the call is connected, not from dialing
        // or ring-back, and again from each moment its sound is lost. On hold there is
        // nothing to hear.
        let talks = self.tracker.snapshot().status == CallStatus::Active;
        if !talks || self.tracker.is_away() || self.car_audio_up() {
            self.unheard_since = None;
            return;
        }
        let since = *self.unheard_since.get_or_insert(now);
        // With bridging switched off the phone keeps the audio by configuration, and
        // somebody may have chosen that: neither is worth a warning. What is still being
        // tried is none yet.
        if self.cfg.bridge_audio
            && !self.toast_shown
            && !self.route.on_phone()
            && !self.route.is_moving()
            && !self.other_kit.has_call()
            && now.saturating_duration_since(since) >= CAR_AUDIO_DEADLINE
        {
            self.toast_shown = true;
            let text = if self.link == Some(true) && self.backend.moves_audio() {
                "The car plays no call sound. Tap Sound to phone"
            } else {
                "The sound of the call is not coming through here"
            };
            self.events.toast(ToastLevel::Warning, text);
        }
    }

    /// Brings the audio tasks in line with the call state. Never blocks.
    fn reconcile(&mut self) {
        let over = !self.tracker.has_calls() && !self.tracker.is_away();
        if over && self.tracker.muted() {
            self.tracker.set_muted(false);
        }
        self.publish();

        let now = Instant::now();
        let ring_wanted = self.cfg.ringtone && self.tracker.ring_wanted();
        let audio_wanted =
            self.cfg.bridge_audio && self.tracker.audio_wanted() && !self.route.on_phone();

        // Ringtone: on the local alert sink while ringing. It never opens a car
        // telephony stream, so the car stays in media mode until the call.
        if let Some(slot) = self.ring.as_mut() {
            if !ring_wanted || self.bridge.is_some() {
                slot.request_stop();
            }
        } else if ring_wanted
            && self.bridge.is_none()
            && self.ring_retry_at.is_none_or(|t| now >= t)
        {
            let (stop, stop_rx) = watch::channel(false);
            self.ring = Some(Slot {
                stop,
                muted: None,
                link: None,
                running: false,
                stopping: false,
            });
            let done = self.task_tx.clone();
            let ring = run_ringtone(
                Arc::clone(&self.audio),
                self.alert_sink.clone(),
                stop_rx,
                done,
            );
            self.spawn_reported(ring, TaskMsg::RingFailed("it panicked".to_owned()));
        }

        // Call audio: while a call needs it, and only when the phone is known and
        // a CarPlay session offers the telephony stream. It does not wait for the
        // ringtone to finish: the ringtone stops itself once the bridge exists.
        if let Some(slot) = self.bridge.as_mut() {
            if !audio_wanted {
                slot.request_stop();
            }
        } else if audio_wanted && self.next_bridge_try.is_none_or(|t| now >= t) {
            let address = self.tracker.phone().and_then(|p| p.address.clone());
            match address {
                None => self.note_bridge_block(BridgeBlock::NoAddress),
                Some(_) if !self.speech.is_available(SpeechKind::Telephony) => {
                    self.note_bridge_block(BridgeBlock::NoCarStream);
                }
                Some(address) => self.start_bridge(address),
            }
        }
    }

    /// Logs why the bridge is not started, once per reason per call, so the
    /// note about the missing sound can be explained from the log.
    fn note_bridge_block(&mut self, block: BridgeBlock) {
        if self.bridge_block_logged == Some(block) {
            return;
        }
        self.bridge_block_logged = Some(block);
        match block {
            BridgeBlock::NoAddress => tracing::info!(
                "call audio not bridged: phone address unknown (check phone.adapter and the system bus)"
            ),
            BridgeBlock::NoCarStream => {
                tracing::info!("call audio not bridged: the car offers no telephony stream");
            }
        }
    }

    fn start_bridge(&mut self, address: String) {
        let (stop, stop_rx) = watch::channel(false);
        let (muted_tx, muted_rx) = watch::channel(self.tracker.muted());
        let (link_tx, link_rx) = watch::channel(self.link_up());
        self.bridge = Some(Slot {
            stop,
            muted: Some(muted_tx),
            link: Some(link_tx),
            running: false,
            stopping: false,
        });
        let lookup = NodeLookup {
            address,
            input_pattern: self.cfg.hfp_input_node_pattern.clone(),
            output_pattern: self.cfg.hfp_output_node_pattern.clone(),
            dumped: Arc::clone(&self.node_dump_logged),
        };
        let bridge = run_call_audio(
            Arc::clone(&self.speech),
            Arc::clone(&self.audio),
            lookup,
            BridgeSwitches {
                stop: stop_rx,
                muted: muted_rx,
                link: link_rx,
            },
            self.task_tx.clone(),
        );
        self.spawn_reported(bridge, TaskMsg::BridgeEnded(BridgeEnd::PhoneEnded));
    }

    /// Runs a task that owns a [`Slot`]. When it panics, `end` reports it in its
    /// place: the slot would stay taken, and no later call would have sound.
    fn spawn_reported(&self, run: impl Future<Output = ()> + Send + 'static, end: TaskMsg) {
        let done = self.task_tx.clone();
        tokio::spawn(async move {
            if catch(run).await.is_err() {
                let _ = done.send(end).await;
            }
        });
    }

    fn publish(&mut self) {
        let mut snapshot = self.tracker.snapshot();
        (snapshot.contacts, snapshot.contacts_at_unix_ms) = self.contacts;
        snapshot.phone = self.phone;
        snapshot.can_hold = self.tracker.call_count() == 1
            && self.tracker.has_active_or_held()
            && self.backend.holds_one_call();
        snapshot.can_add = snapshot.phone_connected && self.backend.adds_call();
        snapshot.audio_in_car = self.audio_in_car();
        snapshot.car_has_call = snapshot.audio_in_car == Some(false) && self.other_kit.has_call();
        // The car's microphone is off, but another one may be heard.
        snapshot.muted &= !self.sound_is_elsewhere();
        self.call_log.see(
            Instant::now(),
            snapshot.status.is_in_call(),
            snapshot.status == CallStatus::Active,
            snapshot.link_lost,
            &self.tracker.ids(),
        );
        let before = self.calls_tx.borrow().clone();
        if before != snapshot {
            let phases = |s: &CallState| {
                (
                    s.status,
                    s.waiting.is_some(),
                    s.held.is_some(),
                    s.link_lost,
                    s.audio_in_car,
                    s.car_has_call,
                )
            };
            if phases(&before) != phases(&snapshot) {
                tracing::info!(
                    status = ?snapshot.status,
                    waiting = snapshot.waiting.is_some(),
                    held = snapshot.held.is_some(),
                    phone_link_lost = snapshot.link_lost,
                    audio_in_car = ?snapshot.audio_in_car,
                    car_has_call = snapshot.car_has_call,
                    "call state"
                );
            }
            self.calls_tx.send_replace(snapshot.clone());
            self.events.publish(CoreEvent::Call(snapshot));
        }
    }
}

/// Logs the answer to a request nobody waits for, when it is a refusal.
fn log_refusal(answer: oneshot::Receiver<ServiceResult<()>>) {
    tokio::spawn(async move {
        if let Ok(Err(e)) = answer.await {
            tracing::info!(error = %e, "call audio request refused");
        }
    });
}

/// What the actor tells a running bridge.
struct BridgeSwitches {
    stop: watch::Receiver<bool>,
    muted: watch::Receiver<bool>,
    link: watch::Receiver<bool>,
}

/// The first node whose name contains `pattern`, if any.
async fn first_node(audio: &Arc<dyn LocalAudio>, pattern: &str) -> Result<Option<String>, String> {
    audio
        .find_nodes(pattern)
        .await
        .map(|nodes| nodes.into_iter().next())
        .map_err(|e| e.to_string())
}

/// `true` when `text` contains any of `words`.
fn has_any(text: &str, words: &[&str]) -> bool {
    words.iter().any(|w| text.contains(w))
}

/// PipeWire property that carries the phone's Bluetooth address on its nodes.
const ADDRESS_PROPERTY: &str = "api.bluez5.address";
/// The property that tells the music of the phone from its calls. Both nodes
/// carry its address and similar names.
pub(crate) const PROFILE_PROPERTY: &str = "api.bluez5.profile";
pub(crate) const MUSIC_PROFILE: &str = "a2dp-source";

/// What the search for the phone's HFP nodes needs.
struct NodeLookup {
    /// Bluetooth address of the phone.
    address: String,
    /// `phone.hfp_input_node_pattern`; empty when not configured.
    input_pattern: String,
    /// `phone.hfp_output_node_pattern`; empty when not configured.
    output_pattern: String,
    /// The node list of the current call has been logged.
    dumped: Arc<AtomicBool>,
}

/// The node a configured name pattern selects; `None` when the pattern is
/// empty or matches nothing (the automatic search then goes on).
async fn configured_node(
    audio: &Arc<dyn LocalAudio>,
    pattern: &str,
    side: &'static str,
) -> Result<Option<String>, String> {
    if pattern.is_empty() {
        return Ok(None);
    }
    let node = first_node(audio, pattern).await?;
    if node.is_none() {
        tracing::debug!(
            side,
            "no node matches the configured HFP pattern; searching"
        );
    }
    Ok(node)
}

/// `true` for the media class of a node that produces the caller's voice.
fn is_input_class(class: &str) -> bool {
    class.starts_with("Audio/Source") || class.starts_with("Stream/Output/Audio")
}

/// `true` for the media class of a node that takes our voice.
fn is_output_class(class: &str) -> bool {
    class.starts_with("Audio/Sink") || class.starts_with("Stream/Input/Audio")
}

/// The HFP input (phone to Pi) and output (Pi to phone) nodes of the phone, as
/// `(input, output)`. Each side is taken from the first step that finds it:
///
/// 1. the configured name pattern;
/// 2. the nodes whose `api.bluez5.address` is the phone's, split by media class;
/// 3. the names: the BlueZ naming with the address in upper case, then lower
///    case, then any `bluez` node that carries the address and says input or
///    output in some form.
///
/// None of this is confirmed for this stack. When nothing is found, the names
/// PipeWire reports are logged once per call (for tuning on the truck); later
/// misses log at debug. The returned reason never contains the address.
async fn find_hfp_nodes(
    audio: &Arc<dyn LocalAudio>,
    lookup: &NodeLookup,
) -> Result<(String, String), String> {
    let music: Vec<String> = audio
        .find_nodes_by_property(PROFILE_PROPERTY, MUSIC_PROFILE)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|node| node.name)
        .collect();
    let mut input = configured_node(audio, &lookup.input_pattern, "input").await?;
    let mut output = configured_node(audio, &lookup.output_pattern, "output").await?;

    if input.is_none() || output.is_none() {
        match audio
            .find_nodes_by_property(ADDRESS_PROPERTY, &lookup.address)
            .await
        {
            Ok(nodes) => {
                for node in nodes.into_iter().filter(|n| !music.contains(&n.name)) {
                    if input.is_none() && is_input_class(&node.media_class) {
                        input = Some(node.name);
                    } else if output.is_none() && is_output_class(&node.media_class) {
                        output = Some(node.name);
                    }
                }
            }
            // Not every implementation reads properties; the names remain.
            Err(e) => tracing::debug!(error = %e, "node properties not read"),
        }
    }
    if let (Some(i), Some(o)) = (&input, &output) {
        return Ok((i.clone(), o.clone()));
    }

    let upper = lookup.address.replace(':', "_").to_ascii_uppercase();
    let lower = upper.to_ascii_lowercase();
    for form in [&upper, &lower] {
        if input.is_none() {
            let names = audio.find_nodes(&format!("bluez_input.{form}")).await;
            let names = names.map_err(|e| e.to_string())?;
            input = names.into_iter().find(|name| !music.contains(name));
        }
        if output.is_none() {
            output = first_node(audio, &format!("bluez_output.{form}")).await?;
        }
    }
    if let (Some(i), Some(o)) = (&input, &output) {
        return Ok((i.clone(), o.clone()));
    }

    let bluez = audio.find_nodes("bluez").await.map_err(|e| e.to_string())?;
    for name in &bluez {
        let l = name.to_ascii_lowercase();
        if !l.contains(&lower) || music.contains(name) {
            continue;
        }
        if input.is_none() && has_any(&l, &["input", "source", "capture"]) {
            input = Some(name.clone());
        } else if output.is_none() && has_any(&l, &["output", "sink", "playback"]) {
            output = Some(name.clone());
        }
    }
    match (input, output) {
        (Some(i), Some(o)) => Ok((i, o)),
        _ => {
            if lookup.dumped.swap(true, Ordering::SeqCst) {
                tracing::debug!(nodes = bluez.len(), "no HFP audio node for the phone");
            } else {
                tracing::info!(
                    nodes = ?bluez,
                    "no HFP audio node for the phone; these bluez nodes exist, tune the lookup"
                );
            }
            Err("no HFP audio node for the phone".to_owned())
        }
    }
}

/// Opens the HFP nodes and then the car stream, and bridges them until the call
/// audio ends. Reports through `done`; exactly one terminal message is sent.
///
/// The car stream comes last: opening it switches the car into phone mode and
/// interrupts media, which must not happen on every retry while the phone's
/// side cannot be opened, nor for a call that ended while it was opening.
async fn run_call_audio(
    speech: Arc<dyn SpeechAudio>,
    audio: Arc<dyn LocalAudio>,
    lookup: NodeLookup,
    switches: BridgeSwitches,
    done: mpsc::Sender<TaskMsg>,
) {
    let BridgeSwitches { stop, muted, link } = switches;
    let phone_side = async {
        let (in_node, out_node) = find_hfp_nodes(&audio, &lookup).await?;
        let hfp_in = audio
            .capture(&in_node, AudioFormat::SPEECH_16K)
            .await
            .map_err(|e| e.to_string())?;
        let hfp_out = audio
            .playback(&out_node, AudioFormat::SPEECH_16K)
            .await
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((hfp_in, hfp_out))
    };
    let mut stopped = stop.clone();
    let phone_side = tokio::select! {
        biased;
        // Also when the actor is gone.
        _ = stopped.wait_for(|stop| *stop) => None,
        side = phone_side => Some(side),
    };
    let Some(phone_side) = phone_side else {
        let _ = done.send(TaskMsg::BridgeEnded(BridgeEnd::Stopped)).await;
        return;
    };
    // Not cancelled by a stop: the bridge below ends at once and closes the
    // stream in the regular way.
    let opened = async {
        let (mut hfp_in, hfp_out) = phone_side?;
        // On failure the local streams end here, as their channels are dropped.
        let stream = speech
            .open(SpeechRequest {
                kind: SpeechKind::Telephony,
                preferred_rate: HFP_RATE,
            })
            .await
            .map_err(|e| e.to_string())?;
        // What the caller said while the car stream opened is stale: played
        // now, it would delay the whole call by that much.
        while hfp_in.try_recv().is_ok() {}
        Ok::<_, String>((hfp_in, hfp_out, stream))
    }
    .await;
    let (hfp_in, hfp_out, stream) = match opened {
        Ok(parts) => parts,
        Err(reason) => {
            let _ = done.send(TaskMsg::BridgeFailed(reason)).await;
            return;
        }
    };

    let SpeechStream {
        format,
        mic,
        speaker,
        control,
    } = stream;
    let closed = control.closed();
    let latency = Arc::clone(&control);
    let _ = done.send(TaskMsg::BridgeStarted).await;
    let end = audio::run_bridge(BridgeIo {
        car_mic: mic,
        car_speaker: speaker,
        car_rate: format.sample_rate,
        hfp_in,
        hfp_out,
        muted,
        link,
        stop,
        closed,
        queued_ms: Box::new(move || latency.queued_ms()),
    })
    .await;
    let _ = control.close().await;
    let _ = done.send(TaskMsg::BridgeEnded(end)).await;
}

/// Plays the ringtone on the local alert sink until stopped. Reports through
/// `done`. Audio that does not fit the sink's queue is dropped, never waited on.
async fn run_ringtone(
    audio: Arc<dyn LocalAudio>,
    alert_sink: String,
    mut stop: watch::Receiver<bool>,
    done: mpsc::Sender<TaskMsg>,
) {
    let speaker = match audio
        .playback(&alert_sink, AudioFormat::new(RING_RATE, 1))
        .await
    {
        Ok(tx) => tx,
        Err(e) => {
            let _ = done.send(TaskMsg::RingFailed(e.to_string())).await;
            return;
        }
    };
    let mut tone = RingTone::new(RING_RATE);
    let frames = (u64::from(RING_RATE) * RING_FRAME.as_millis() as u64 / 1000) as usize;
    let mut pace = interval(RING_FRAME);
    pace.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let _ = done.send(TaskMsg::RingStarted).await;
    loop {
        tokio::select! {
            res = stop.changed() => {
                if res.is_err() || *stop.borrow() {
                    break;
                }
            }
            _ = pace.tick() => {
                match speaker.try_send(tone.next_chunk(frames.max(1))) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
        }
    }
    // Dropping the sender ends the playback stream.
    drop(speaker);
    let _ = done.send(TaskMsg::RingEnded).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hfp::RemoteState;
    use carlink_core::{
        AudioFormat, AudioNode, CallKind, CallRecord, CallStatus, PcmChunk, PhoneNumber,
        ShutdownHandle, SpeechControl,
    };
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A scripted call backend: the test feeds events, the backend records
    /// every action it was asked to perform.
    struct FakeBackend {
        events: Mutex<mpsc::Receiver<HfpEvent>>,
        log: Arc<StdMutex<Vec<String>>>,
        holds_one: Arc<AtomicBool>,
        adds: Arc<AtomicBool>,
        moves: Arc<AtomicBool>,
        /// `bring_audio` answers as if the telephony service had died of it.
        dies: Arc<AtomicBool>,
    }

    impl FakeBackend {
        fn new() -> (Arc<Self>, mpsc::Sender<HfpEvent>) {
            let (tx, rx) = mpsc::channel(64);
            let backend = Self {
                events: Mutex::new(rx),
                log: Arc::new(StdMutex::new(Vec::new())),
                holds_one: Arc::default(),
                adds: Arc::default(),
                moves: Arc::default(),
                dies: Arc::default(),
            };
            (Arc::new(backend), tx)
        }

        fn record(&self, entry: String) -> ServiceResult<()> {
            self.log.lock().unwrap().push(entry);
            Ok(())
        }
    }

    #[async_trait]
    impl CallBackend for FakeBackend {
        async fn run(&self, events: mpsc::Sender<HfpEvent>, mut shutdown: Shutdown) {
            let mut rx = self.events.lock().await;
            loop {
                tokio::select! {
                    ev = rx.recv() => match ev {
                        Some(ev) => {
                            assert_ne!(ev, HfpEvent::PhoneBook(vec![]), "test");
                            if events.send(ev).await.is_err() {
                                return;
                            }
                        }
                        None => return,
                    },
                    _ = shutdown.wait() => return,
                }
            }
        }

        async fn dial(&self, number: &str) -> ServiceResult<()> {
            self.record(format!("dial:{number}"))
        }

        async fn answer(&self, call_id: &str) -> ServiceResult<()> {
            self.record(format!("answer:{call_id}"))
        }

        async fn hang_up(&self, call_id: &str) -> ServiceResult<()> {
            self.record(format!("hangup:{call_id}"))
        }

        async fn answer_waiting(&self, waiting_id: &str) -> ServiceResult<()> {
            self.record(format!("answer_waiting:{waiting_id}"))
        }

        async fn swap_calls(&self) -> ServiceResult<()> {
            self.record("swap".to_owned())
        }

        async fn hang_up_all(&self, waiting_id: Option<&str>) -> ServiceResult<()> {
            self.record(format!("hangup_all:{}", waiting_id.unwrap_or("-")))
        }

        async fn send_tones(&self, digits: &str) -> ServiceResult<()> {
            self.record(format!("tones:{digits}"))
        }

        async fn bring_audio(&self) -> ServiceResult<()> {
            self.record("bring_audio".to_owned())?;
            if self.dies.load(Ordering::SeqCst) {
                return Err(ServiceError::unavailable("no answer"));
            }
            Ok(())
        }

        async fn refuse_audio(&self, refuse: bool) -> ServiceResult<()> {
            self.record(format!("refuse_audio:{refuse}"))
        }

        fn moves_audio(&self) -> bool {
            self.moves.load(Ordering::SeqCst)
        }

        fn holds_one_call(&self) -> bool {
            self.holds_one.load(Ordering::SeqCst)
        }

        fn adds_call(&self) -> bool {
            self.adds.load(Ordering::SeqCst)
        }
    }

    struct FakeControl {
        closed: watch::Sender<Option<SpeechCloseReason>>,
        closes: AtomicUsize,
    }

    #[async_trait]
    impl SpeechControl for FakeControl {
        async fn set_direction(&self, _d: carlink_core::SpeechDirection) -> ServiceResult<()> {
            Ok(())
        }
        async fn flush_playout(&self) -> ServiceResult<()> {
            Ok(())
        }
        fn queued_ms(&self) -> u32 {
            0
        }
        async fn close(&self) -> ServiceResult<()> {
            self.closes.fetch_add(1, Ordering::SeqCst);
            self.closed.send_replace(Some(SpeechCloseReason::Done));
            Ok(())
        }
        fn closed(&self) -> watch::Receiver<Option<SpeechCloseReason>> {
            self.closed.subscribe()
        }
    }

    /// Hands out car streams; keeps the far ends alive so they stay open.
    #[derive(Default)]
    struct FakeSpeech {
        opens: AtomicUsize,
        fail: AtomicBool,
        /// `is_available` answers `false` while set.
        unavailable: AtomicBool,
        /// The car plays its own sound.
        cars: AtomicBool,
        /// The next `is_available` panics.
        panics: AtomicBool,
        controls: StdMutex<Vec<Arc<FakeControl>>>,
        keep: StdMutex<Vec<(mpsc::Receiver<PcmChunk>, mpsc::Sender<PcmChunk>)>>,
    }

    #[async_trait]
    impl SpeechAudio for FakeSpeech {
        fn is_available(&self, _kind: SpeechKind) -> bool {
            assert!(!self.panics.swap(false, Ordering::SeqCst), "test");
            !self.unavailable.load(Ordering::SeqCst)
        }

        fn car_has_sound(&self) -> bool {
            self.cars.load(Ordering::SeqCst)
        }

        async fn open(&self, _request: SpeechRequest) -> ServiceResult<SpeechStream> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(ServiceError::denied("another stream is active"));
            }
            self.opens.fetch_add(1, Ordering::SeqCst);
            let (speaker_tx, speaker_rx) = mpsc::channel(16);
            let (mic_tx, mic_rx) = mpsc::channel(16);
            let (closed, _) = watch::channel(None);
            let control = Arc::new(FakeControl {
                closed,
                closes: AtomicUsize::new(0),
            });
            self.controls.lock().unwrap().push(Arc::clone(&control));
            self.keep.lock().unwrap().push((speaker_rx, mic_tx));
            Ok(SpeechStream {
                format: AudioFormat::SPEECH_16K,
                mic: mic_rx,
                speaker: speaker_tx,
                control,
            })
        }
    }

    /// The HFP nodes of the test phone, in the BlueZ naming.
    const HFP_NAMES: [&str; 2] = [
        "bluez_input.AA_BB_CC_DD_EE_01.0",
        "bluez_output.AA_BB_CC_DD_EE_01.0",
    ];

    /// PipeWire nodes by name. A lookup returns the names containing its
    /// pattern; captures and playbacks stay open and are recorded.
    #[derive(Default)]
    struct FakeAudio {
        names: StdMutex<Vec<String>>,
        /// Nodes as `(name, media class, api.bluez5.address)`; empty answers
        /// `NotSupported` to a property lookup.
        nodes: StdMutex<Vec<(String, String, String)>>,
        /// Nodes that carry the music of the phone.
        music: StdMutex<Vec<String>>,
        find_calls: AtomicUsize,
        /// `capture` fails while set, counting the attempts.
        capture_fails: AtomicBool,
        /// The next `capture` panics.
        capture_panics: AtomicBool,
        capture_calls: AtomicUsize,
        /// How long opening a capture takes, ms.
        capture_delay_ms: AtomicUsize,
        /// Chunks every new capture already holds.
        stale_chunks: AtomicUsize,
        captures: StdMutex<Vec<String>>,
        playbacks: StdMutex<Vec<String>>,
        keep: StdMutex<Vec<mpsc::Sender<PcmChunk>>>,
        keep_rx: StdMutex<Vec<mpsc::Receiver<PcmChunk>>>,
    }

    impl FakeAudio {
        fn set_names(&self, names: &[&str]) {
            *self.names.lock().unwrap() = names.iter().map(|n| (*n).to_owned()).collect();
        }
    }

    #[async_trait]
    impl LocalAudio for FakeAudio {
        async fn capture(
            &self,
            node: &str,
            format: AudioFormat,
        ) -> ServiceResult<mpsc::Receiver<PcmChunk>> {
            self.capture_calls.fetch_add(1, Ordering::SeqCst);
            assert!(!self.capture_panics.swap(false, Ordering::SeqCst), "test");
            if self.capture_fails.load(Ordering::SeqCst) {
                return Err(ServiceError::backend("pw-cat did not start"));
            }
            let delay = self.capture_delay_ms.load(Ordering::SeqCst) as u64;
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            self.captures.lock().unwrap().push(node.to_owned());
            let (tx, rx) = mpsc::channel(16);
            for _ in 0..self.stale_chunks.load(Ordering::SeqCst) {
                tx.try_send(PcmChunk::new(format, vec![1; 160])).unwrap();
            }
            self.keep.lock().unwrap().push(tx);
            Ok(rx)
        }

        async fn playback(
            &self,
            node: &str,
            _format: AudioFormat,
        ) -> ServiceResult<mpsc::Sender<PcmChunk>> {
            let (tx, rx) = mpsc::channel(16);
            self.playbacks.lock().unwrap().push(node.to_owned());
            self.keep_rx.lock().unwrap().push(rx);
            Ok(tx)
        }

        async fn find_nodes(&self, pattern: &str) -> ServiceResult<Vec<String>> {
            self.find_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .names
                .lock()
                .unwrap()
                .iter()
                .filter(|n| n.contains(pattern))
                .cloned()
                .collect())
        }

        async fn find_nodes_by_property(
            &self,
            key: &str,
            value: &str,
        ) -> ServiceResult<Vec<AudioNode>> {
            if key == PROFILE_PROPERTY {
                assert_eq!(value, MUSIC_PROFILE);
                return Ok(self
                    .music
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|name| AudioNode {
                        name: name.clone(),
                        media_class: "Stream/Output/Audio".into(),
                    })
                    .collect());
            }
            assert_eq!(key, ADDRESS_PROPERTY);
            let nodes = self.nodes.lock().unwrap();
            if nodes.is_empty() {
                return Err(ServiceError::not_supported("no properties"));
            }
            Ok(nodes
                .iter()
                .filter(|(_, _, address)| address.eq_ignore_ascii_case(value))
                .map(|(name, class, _)| AudioNode {
                    name: name.clone(),
                    media_class: class.clone(),
                })
                .collect())
        }
    }

    struct Harness {
        telephony: PhoneTelephony,
        events: mpsc::Sender<HfpEvent>,
        log: Arc<StdMutex<Vec<String>>>,
        holds_one: Arc<AtomicBool>,
        adds: Arc<AtomicBool>,
        moves: Arc<AtomicBool>,
        dies: Arc<AtomicBool>,
        speech: Arc<FakeSpeech>,
        audio: Arc<FakeAudio>,
        bus: EventBus,
        _shutdown: ShutdownHandle,
        _dir: tempfile::TempDir,
    }

    fn contact(name: &str, number: &str) -> Contact {
        Contact {
            name: name.into(),
            numbers: vec![PhoneNumber {
                label: "mobile".into(),
                number: number.into(),
            }],
            address: None,
        }
    }

    fn harness(tweak: impl FnOnce(&mut PhoneConfig), book: ContactBook) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = PhoneConfig {
            contacts_cache_path: dir.path().join("contacts.json"),
            ringtone: false,
            ..PhoneConfig::default()
        };
        tweak(&mut cfg);
        let (backend, events) = FakeBackend::new();
        let log = Arc::clone(&backend.log);
        let holds_one = Arc::clone(&backend.holds_one);
        let adds = Arc::clone(&backend.adds);
        let moves = Arc::clone(&backend.moves);
        let dies = Arc::clone(&backend.dies);
        let speech = Arc::new(FakeSpeech::default());
        let audio = Arc::new(FakeAudio::default());
        let bus = EventBus::new(256);
        let (shutdown_handle, shutdown) = ShutdownHandle::new();
        let telephony = spawn(
            cfg,
            "carlink_alert".to_owned(),
            PhoneDeps {
                events: bus.clone(),
                speech: speech.clone(),
                audio: audio.clone(),
                settings: Arc::new(carlink_core::Config::default()).into(),
            },
            backend,
            book,
            shutdown,
        );
        Harness {
            telephony,
            events,
            log,
            holds_one,
            adds,
            moves,
            dies,
            speech,
            audio,
            bus,
            _shutdown: shutdown_handle,
            _dir: dir,
        }
    }

    fn phone() -> HfpEvent {
        HfpEvent::PhoneConnected {
            address: Some("AA:BB:CC:DD:EE:01".into()),
            name: Some("iPhone".into()),
        }
    }

    fn added(id: &str, state: RemoteState, number: Option<&str>) -> HfpEvent {
        HfpEvent::CallAdded {
            id: id.into(),
            state,
            number: number.map(str::to_owned),
            name: None,
        }
    }

    async fn wait_state(
        rx: &mut watch::Receiver<CallState>,
        pred: impl Fn(&CallState) -> bool,
    ) -> CallState {
        let state = tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|s| pred(s)))
            .await
            .expect("call state did not change")
            .expect("service stopped");
        state.clone()
    }

    async fn wait_for_bus(
        rx: &mut tokio::sync::broadcast::Receiver<CoreEvent>,
        pred: impl Fn(&CoreEvent) -> bool,
    ) -> CoreEvent {
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("no matching event on the bus")
                .expect("bus closed");
            if pred(&ev) {
                return ev;
            }
        }
    }

    async fn until(pred: impl Fn() -> bool) {
        // Longer than the slowest retry the actor makes (after a preemption).
        tokio::time::timeout(Duration::from_secs(30), async {
            while !pred() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("condition not reached");
    }

    #[tokio::test]
    async fn incoming_call_is_announced_and_named_from_the_phone_book() {
        let book = ContactBook::from_contacts(vec![contact("Ana", "555-010-2030")]);
        let h = harness(|_| {}, book);
        let mut calls = h.telephony.watch_calls();
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added(
                "/ag0/call0",
                RemoteState::Incoming,
                Some("5550102030"),
            ))
            .await
            .unwrap();
        let state = wait_state(&mut calls, |s| s.status == CallStatus::Incoming).await;
        assert_eq!(state.name.as_deref(), Some("Ana"));
        assert_eq!(state.number.as_deref(), Some("5550102030"));
        assert_eq!(state.phone_name.as_deref(), Some("iPhone"));
        assert!(h.telephony.call_state().await.unwrap().phone_connected);
    }

    #[tokio::test]
    async fn calls_come_in_again_after_the_backend_panicked() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        h.events.send(phone()).await.unwrap();
        let old = added("/ag0/call0", RemoteState::Incoming, None);
        h.events.send(old).await.unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Incoming).await;
        // The fake backend panics on this.
        h.events.send(HfpEvent::PhoneBook(vec![])).await.unwrap();
        // It only rang, so nothing of it is kept.
        let state = wait_state(&mut calls, |s| s.status == CallStatus::Idle).await;
        assert!(!state.phone_connected, "nothing of the old run is left");
        h.events.send(phone()).await.unwrap();
        let new = added("/ag0/call1", RemoteState::Incoming, None);
        h.events.send(new).await.unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Incoming).await;
    }

    #[tokio::test]
    async fn a_call_outlives_a_panic_of_the_service() {
        let h = harness(|_| {}, ContactBook::new());
        *h.audio.names.lock().unwrap() = HFP_NAMES.map(str::to_owned).to_vec();
        let mut calls = h.telephony.watch_calls();
        h.speech.panics.store(true, Ordering::SeqCst);
        h.events.send(phone()).await.unwrap();
        let call = added("/ag0/call0", RemoteState::Active, None);
        h.events.send(call).await.unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Active).await;
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;
        assert!(!h.speech.panics.load(Ordering::SeqCst));
        h.telephony.hang_up().await.unwrap();
        assert_eq!(h.log.lock().unwrap().last().unwrap(), "hangup:/ag0/call0");
    }

    #[tokio::test]
    async fn call_audio_is_opened_again_after_the_bridge_panicked() {
        let h = harness(|_| {}, ContactBook::new());
        h.audio.set_names(&HFP_NAMES);
        h.audio.capture_panics.store(true, Ordering::SeqCst);
        h.events.send(phone()).await.unwrap();
        let call = added("/ag0/call0", RemoteState::Active, None);
        h.events.send(call).await.unwrap();
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;
        assert!(h.audio.capture_calls.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn answer_and_hang_up_drive_the_backend() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Incoming, None))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Incoming).await;

        h.telephony.answer().await.unwrap();
        assert_eq!(h.log.lock().unwrap().last().unwrap(), "answer:/ag0/call0");

        h.events
            .send(HfpEvent::CallChanged {
                id: "/ag0/call0".into(),
                state: RemoteState::Active,
                number: None,
                name: None,
            })
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Active).await;
        h.telephony.hang_up().await.unwrap();
        assert_eq!(h.log.lock().unwrap().last().unwrap(), "hangup:/ag0/call0");
    }

    #[tokio::test]
    async fn answer_without_a_ringing_call_is_not_found() {
        let h = harness(|_| {}, ContactBook::new());
        let err = h.telephony.answer().await.unwrap_err();
        assert_eq!(err.kind(), "not_found");
        let err = h.telephony.hang_up().await.unwrap_err();
        assert_eq!(err.kind(), "not_found");
    }

    #[tokio::test]
    async fn waiting_call_is_answered_with_hold_and_answer() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("1")))
            .await
            .unwrap();
        // PipeWire and oFono report the second call as "waiting".
        h.events
            .send(added("/ag0/call1", RemoteState::Waiting, Some("2")))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.number.as_deref() == Some("1")).await;
        h.telephony.answer().await.unwrap();
        assert_eq!(
            h.log.lock().unwrap().last().unwrap(),
            "answer_waiting:/ag0/call1"
        );
    }

    #[tokio::test]
    async fn incoming_second_call_is_answered_with_hold_and_answer() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("1")))
            .await
            .unwrap();
        h.events
            .send(added("/ag0/call1", RemoteState::Incoming, Some("2")))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.number.as_deref() == Some("1")).await;
        h.telephony.answer().await.unwrap();
        assert_eq!(
            h.log.lock().unwrap().last().unwrap(),
            "answer_waiting:/ag0/call1"
        );
    }

    #[tokio::test]
    async fn a_waiting_call_is_rejected_and_the_current_one_kept() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        active_call(&h).await;
        wait_state(&mut calls, |s| s.status == CallStatus::Active).await;
        let err = h.telephony.reject_waiting().await.unwrap_err();
        assert_eq!(err.kind(), "not_found");

        h.events
            .send(added("/ag0/call1", RemoteState::Waiting, Some("2")))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.waiting.is_some()).await;
        h.telephony.reject_waiting().await.unwrap();
        assert_eq!(*h.log.lock().unwrap(), ["hangup:/ag0/call1"]);
    }

    #[tokio::test]
    async fn swap_needs_a_connected_call_and_none_waiting() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        let err = h.telephony.swap_calls().await.unwrap_err();
        assert_eq!(err.kind(), "not_found");

        // PipeWire cannot hold a single call, so no button is offered for it.
        active_call(&h).await;
        let state = wait_state(&mut calls, |s| s.status == CallStatus::Active).await;
        assert!(!state.can_hold);
        let err = h.telephony.swap_calls().await.unwrap_err();
        assert_eq!(err.kind(), "not_supported");
        h.holds_one.store(true, Ordering::SeqCst);
        wait_state(&mut calls, |s| s.can_hold).await;
        h.telephony.swap_calls().await.unwrap();
        assert_eq!(*h.log.lock().unwrap(), ["swap"]);
        h.holds_one.store(false, Ordering::SeqCst);

        // Two calls can always be swapped.
        h.events
            .send(added("/ag0/call2", RemoteState::Held, Some("3")))
            .await
            .unwrap();
        let state = wait_state(&mut calls, |s| s.held.is_some()).await;
        assert!(!state.can_hold);
        h.telephony.swap_calls().await.unwrap();
        h.log.lock().unwrap().pop();

        // A swap would answer the waiting call on the phone link.
        h.events
            .send(added("/ag0/call1", RemoteState::Waiting, Some("2")))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.waiting.is_some()).await;
        let err = h.telephony.swap_calls().await.unwrap_err();
        assert_eq!(err.kind(), "denied");
        assert_eq!(h.log.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn hang_up_all_ends_the_waiting_call_too() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        let err = h.telephony.hang_up_all().await.unwrap_err();
        assert_eq!(err.kind(), "not_found");

        active_call(&h).await;
        wait_state(&mut calls, |s| s.status == CallStatus::Active).await;
        h.telephony.hang_up_all().await.unwrap();
        assert_eq!(*h.log.lock().unwrap(), ["hangup:/ag0/call0"]);

        h.log.lock().unwrap().clear();
        h.events
            .send(added("/ag0/call1", RemoteState::Waiting, Some("2")))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.waiting.is_some()).await;
        h.telephony.hang_up_all().await.unwrap();
        assert_eq!(*h.log.lock().unwrap(), ["hangup_all:/ag0/call1"]);
    }

    #[tokio::test]
    async fn a_lone_held_call_can_be_ended() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Held, Some("1")))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Held).await;
        // The call's own hang-up is refused by PipeWire while it is held.
        h.telephony.hang_up().await.unwrap();
        h.telephony.hang_up_all().await.unwrap();
        assert_eq!(*h.log.lock().unwrap(), ["hangup_all:-", "hangup_all:-"]);
    }

    #[tokio::test]
    async fn a_waiting_call_left_alone_is_answered_as_a_normal_call() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call1", RemoteState::Waiting, Some("2")))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Incoming).await;
        h.telephony.answer().await.unwrap();
        assert_eq!(*h.log.lock().unwrap(), ["answer:/ag0/call1"]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_other_calls_end_although_the_reject_never_answers() {
        let ended = AtomicBool::new(false);
        let end_others = async {
            ended.store(true, Ordering::SeqCst);
            Ok(())
        };
        let started = Instant::now();
        let err = reject_then_end(std::future::pending(), end_others)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "timeout");
        assert!(ended.load(Ordering::SeqCst));
        assert!(started.elapsed() < COMMAND_TIMEOUT);
    }

    #[tokio::test]
    async fn dial_is_validated_and_refused_while_busy() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        let err = h.telephony.dial("5550102030").await.unwrap_err();
        assert_eq!(err.kind(), "unavailable", "no phone yet");

        h.events.send(phone()).await.unwrap();
        wait_state(&mut calls, |s| s.phone_connected).await;
        let err = h.telephony.dial("call me").await.unwrap_err();
        assert_eq!(err.kind(), "invalid_argument");

        h.telephony.dial("(555) 010-2030").await.unwrap();
        assert_eq!(h.log.lock().unwrap().last().unwrap(), "dial:5550102030");

        h.events
            .send(added(
                "/ag0/call0",
                RemoteState::Dialing,
                Some("5550102030"),
            ))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Dialing).await;
        let err = h.telephony.dial("5550102031").await.unwrap_err();
        assert_eq!(err.kind(), "denied");
    }

    #[tokio::test]
    async fn a_second_number_is_dialled_only_beside_one_connected_call() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        active_call(&h).await;
        let state = wait_state(&mut calls, |s| s.status == CallStatus::Active).await;
        // The phone link cannot do it: no button is offered, and nothing is dialled.
        assert!(!state.can_add);
        let refused = |e: ServiceError| assert_eq!(e.kind(), "denied");
        refused(h.telephony.dial("5550102031").await.unwrap_err());

        h.adds.store(true, Ordering::SeqCst);
        wait_state(&mut calls, |s| s.can_add).await;
        h.telephony.dial("5550102031").await.unwrap();
        // Only dialled: the first call is not ended, swapped or held by us.
        assert_eq!(*h.log.lock().unwrap(), ["dial:5550102031"]);

        // The new one is there before the phone says that it holds the first: End is
        // for the new one already.
        let second = added("/ag0/call1", RemoteState::Dialing, Some("5550102031"));
        h.events.send(second).await.unwrap();
        let state = wait_state(&mut calls, |s| s.status == CallStatus::Dialing).await;
        assert_eq!(state.number.as_deref(), Some("5550102031"));
        assert_eq!(state.held.unwrap().number.as_deref(), Some("1"));
        h.telephony.hang_up().await.unwrap();
        let last = h.log.lock().unwrap().pop();
        assert_eq!(last.as_deref(), Some("hangup:/ag0/call1"));

        // The same once it is on hold.
        let first = "/ag0/call0";
        let held = HfpEvent::CallChanged {
            id: first.into(),
            state: RemoteState::Held,
            number: Some("1".into()),
            name: None,
        };
        h.events.send(held).await.unwrap();
        let ringing = HfpEvent::CallChanged {
            id: "/ag0/call1".into(),
            state: RemoteState::Alerting,
            number: Some("5550102031".into()),
            name: None,
        };
        h.events.send(ringing).await.unwrap();
        let state = wait_state(&mut calls, |s| s.status == CallStatus::Alerting).await;
        assert!(state.held.is_some());
        refused(h.telephony.dial("5550102032").await.unwrap_err());
        h.telephony.hang_up().await.unwrap();
        let last = h.log.lock().unwrap().last().cloned();
        assert_eq!(last.as_deref(), Some("hangup:/ag0/call1"));
    }

    #[tokio::test]
    async fn call_audio_bridge_opens_for_a_connected_call_and_closes_at_hangup() {
        let h = harness(|_| {}, ContactBook::new());
        h.audio.set_names(&HFP_NAMES);
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("1")))
            .await
            .unwrap();

        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;

        h.events
            .send(HfpEvent::CallRemoved {
                id: "/ag0/call0".into(),
            })
            .await
            .unwrap();
        until(|| {
            h.speech
                .controls
                .lock()
                .unwrap()
                .first()
                .is_some_and(|c| c.closes.load(Ordering::SeqCst) >= 1)
        })
        .await;
    }

    #[tokio::test]
    async fn call_audio_finds_lower_case_bluez_node_names() {
        let h = harness(|_| {}, ContactBook::new());
        h.audio.set_names(&[
            "bluez_input.aa_bb_cc_dd_ee_01.0",
            "bluez_output.aa_bb_cc_dd_ee_01.0",
        ]);
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("1")))
            .await
            .unwrap();
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;
    }

    #[tokio::test]
    async fn call_audio_finds_nodes_by_address_when_the_naming_differs() {
        let h = harness(|_| {}, ContactBook::new());
        // Another prefix and suffix, the address in lower case: only the
        // fallback search can match these.
        h.audio.set_names(&[
            "bluez5.hfp.source.aa_bb_cc_dd_ee_01",
            "bluez5.hfp.sink.aa_bb_cc_dd_ee_01",
        ]);
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("1")))
            .await
            .unwrap();
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;
    }

    /// Nodes no name rule matches, tagged with addresses.
    fn tagged_nodes() -> Vec<(String, String, String)> {
        [
            ("other.src", "Stream/Output/Audio", "11:22:33:44:55:66"),
            ("phone.sink", "Stream/Input/Audio", "aa:bb:cc:dd:ee:01"),
            ("phone.src", "Stream/Output/Audio", "aa:bb:cc:dd:ee:01"),
        ]
        .map(|(n, c, a)| (n.to_owned(), c.to_owned(), a.to_owned()))
        .to_vec()
    }

    async fn active_call(h: &Harness) {
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("1")))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn call_audio_finds_nodes_by_the_address_property() {
        let h = harness(|_| {}, ContactBook::new());
        // The names would match too; the property comes first.
        h.audio.set_names(&HFP_NAMES);
        *h.audio.nodes.lock().unwrap() = tagged_nodes();
        active_call(&h).await;
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;
        assert_eq!(*h.audio.captures.lock().unwrap(), ["phone.src"]);
        assert_eq!(*h.audio.playbacks.lock().unwrap(), ["phone.sink"]);
    }

    #[tokio::test]
    async fn the_music_of_the_phone_is_not_taken_for_the_caller() {
        let h = harness(|_| {}, ContactBook::new());
        let mut nodes = tagged_nodes();
        nodes.insert(
            0,
            (
                "phone.music".into(),
                "Stream/Output/Audio".into(),
                "aa:bb:cc:dd:ee:01".into(),
            ),
        );
        *h.audio.nodes.lock().unwrap() = nodes;
        *h.audio.music.lock().unwrap() = vec!["phone.music".into()];
        active_call(&h).await;
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;
        assert_eq!(*h.audio.captures.lock().unwrap(), ["phone.src"]);
    }

    #[tokio::test]
    async fn configured_node_patterns_win_and_a_miss_falls_back() {
        let h = harness(
            |cfg| {
                cfg.hfp_input_node_pattern = "my_mic".into();
                cfg.hfp_output_node_pattern = "not_there".into();
            },
            ContactBook::new(),
        );
        h.audio.set_names(&["the_my_mic_node"]);
        *h.audio.nodes.lock().unwrap() = tagged_nodes();
        active_call(&h).await;
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;
        assert_eq!(*h.audio.captures.lock().unwrap(), ["the_my_mic_node"]);
        assert_eq!(*h.audio.playbacks.lock().unwrap(), ["phone.sink"]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_car_stream_stays_closed_while_the_phone_side_fails() {
        let h = harness(|_| {}, ContactBook::new());
        h.audio.set_names(&HFP_NAMES);
        h.audio.capture_fails.store(true, Ordering::SeqCst);
        active_call(&h).await;
        until(|| h.audio.capture_calls.load(Ordering::SeqCst) >= 3).await;
        assert_eq!(h.speech.opens.load(Ordering::SeqCst), 0);

        h.audio.capture_fails.store(false, Ordering::SeqCst);
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_that_ends_while_the_phone_side_opens_never_reaches_the_car() {
        let h = harness(|_| {}, ContactBook::new());
        h.audio.set_names(&HFP_NAMES);
        h.audio.capture_delay_ms.store(3_000, Ordering::SeqCst);
        active_call(&h).await;
        until(|| h.audio.capture_calls.load(Ordering::SeqCst) == 1).await;
        h.events.send(removed("/ag0/call0")).await.unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(h.speech.opens.load(Ordering::SeqCst), 0);

        // The aborted attempt does not delay the next call.
        h.audio.capture_delay_ms.store(0, Ordering::SeqCst);
        active_call(&h).await;
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn audio_from_before_the_car_stream_is_not_played() {
        let h = harness(|_| {}, ContactBook::new());
        h.audio.set_names(&HFP_NAMES);
        h.audio.stale_chunks.store(8, Ordering::SeqCst);
        active_call(&h).await;
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let mut keep = h.speech.keep.lock().unwrap();
        assert!(keep[0].0.try_recv().is_err(), "stale audio reached the car");
    }

    #[tokio::test]
    async fn unrelated_nodes_keep_the_call_on_the_phone_and_retry_quietly() {
        let h = harness(|_| {}, ContactBook::new());
        h.audio.set_names(&[
            "alsa_output.pci-0000_00_1f.3.analog-stereo",
            "carlink_alert",
        ]);
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("1")))
            .await
            .unwrap();
        // The bridge keeps looking every retry period; no car stream opens.
        until(|| h.audio.find_calls.load(Ordering::SeqCst) >= 6).await;
        assert_eq!(h.speech.opens.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn audio_stays_on_the_phone_when_no_nodes_appear() {
        let h = harness(|_| {}, ContactBook::new());
        let mut bus = h.bus.subscribe();
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("1")))
            .await
            .unwrap();
        let ev = wait_for_bus(&mut bus, |e| {
            matches!(e, CoreEvent::Toast { level: ToastLevel::Warning, text } if text.contains("sound"))
        })
        .await;
        assert!(matches!(ev, CoreEvent::Toast { .. }));
        assert_eq!(h.speech.opens.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn audio_toast_waits_for_the_connected_call_not_for_dialing() {
        let h = harness(|_| {}, ContactBook::new());
        let mut bus = h.bus.subscribe();
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Dialing, Some("1")))
            .await
            .unwrap();
        // Dialing for longer than the deadline: no toast yet.
        tokio::time::sleep(Duration::from_secs(10)).await;
        let toasted = tokio::time::timeout(Duration::from_millis(1), async {
            loop {
                if let Ok(CoreEvent::Toast { .. }) = bus.recv().await {
                    break;
                }
            }
        })
        .await;
        assert!(toasted.is_err(), "toast shown during ring-back");

        h.events
            .send(HfpEvent::CallChanged {
                id: "/ag0/call0".into(),
                state: RemoteState::Active,
                number: None,
                name: None,
            })
            .await
            .unwrap();
        wait_for_bus(&mut bus, |e| matches!(e, CoreEvent::Toast { .. })).await;
    }

    fn asked(h: &Harness) -> usize {
        let log = h.log.lock().unwrap();
        log.iter().filter(|entry| *entry == "bring_audio").count()
    }

    #[tokio::test(start_paused = true)]
    async fn an_incoming_call_answered_on_the_phone_comes_to_the_car() {
        let h = harness(|_| {}, ContactBook::new());
        h.moves.store(true, Ordering::SeqCst);
        let mut calls = h.telephony.watch_calls();
        for ev in [
            phone(),
            HfpEvent::AudioLink(false),
            added("/ag0/call0", RemoteState::Incoming, Some("1")),
        ] {
            h.events.send(ev).await.unwrap();
        }
        wait_state(&mut calls, |s| s.status == CallStatus::Incoming).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(asked(&h), 0, "it only rings");

        h.events
            .send(HfpEvent::CallChanged {
                id: "/ag0/call0".into(),
                state: RemoteState::Active,
                number: Some("1".into()),
                name: None,
            })
            .await
            .unwrap();
        let state = wait_state(&mut calls, |s| s.status == CallStatus::Active).await;
        assert_eq!(state.audio_in_car, Some(false));
        until(|| asked(&h) == 1).await;

        // The phone brings the link: its nodes appear and the car stream opens.
        h.audio.set_names(&HFP_NAMES);
        h.events.send(HfpEvent::AudioLink(true)).await.unwrap();
        wait_state(&mut calls, |s| s.audio_in_car == Some(true)).await;
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(asked(&h), 1, "nothing more to ask for");
    }

    #[tokio::test(start_paused = true)]
    async fn the_audio_button_moves_the_call_both_ways() {
        let h = harness(|_| {}, ContactBook::new());
        h.moves.store(true, Ordering::SeqCst);
        h.audio.set_names(&HFP_NAMES);
        let mut calls = h.telephony.watch_calls();
        assert!(h.telephony.set_audio_in_car(false).await.is_err());
        active_call(&h).await;
        h.events.send(HfpEvent::AudioLink(true)).await.unwrap();
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;

        h.telephony.set_audio_in_car(false).await.unwrap();
        wait_state(&mut calls, |s| s.audio_in_car == Some(false)).await;
        let control = Arc::clone(&h.speech.controls.lock().unwrap()[0]);
        until(|| control.closes.load(Ordering::SeqCst) == 1).await;
        h.events.send(HfpEvent::AudioLink(false)).await.unwrap();
        // The phone may bring it back later, but it is not asked to.
        until(|| h.log.lock().unwrap().last().unwrap() == "refuse_audio:false").await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(asked(&h), 0);
        assert_eq!(h.speech.opens.load(Ordering::SeqCst), 1);
        assert!(h.telephony.set_muted(true).await.is_err(), "not ours");

        h.telephony.set_audio_in_car(true).await.unwrap();
        assert_eq!(asked(&h), 1);
        h.events.send(HfpEvent::AudioLink(true)).await.unwrap();
        until(|| h.speech.opens.load(Ordering::SeqCst) == 2).await;
        wait_state(&mut calls, |s| s.audio_in_car == Some(true)).await;
        h.telephony.set_muted(true).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_phone_is_not_asked_when_the_car_takes_no_audio() {
        let h = harness(|_| {}, ContactBook::new());
        h.speech.unavailable.store(true, Ordering::SeqCst);
        active_call(&h).await;
        h.events.send(HfpEvent::AudioLink(false)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(asked(&h), 0);
        assert!(h.telephony.set_muted(true).await.is_err(), "not ours");
    }

    fn changed(state: RemoteState) -> HfpEvent {
        HfpEvent::CallChanged {
            id: "/ag0/call0".into(),
            state,
            number: Some("1".into()),
            name: None,
        }
    }

    /// A call that was dialled and rings at the other end, with its sound elsewhere.
    async fn alerting(h: &Harness, unopened: bool) {
        h.moves.store(true, Ordering::SeqCst);
        let mut calls = h.telephony.watch_calls();
        h.events
            .send(HfpEvent::Together(vec![
                phone(),
                HfpEvent::AudioUnopened(unopened),
                HfpEvent::AudioLink(false),
                added("/ag0/call0", RemoteState::Alerting, Some("1")),
            ]))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Alerting).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_phone_that_has_not_opened_call_audio_is_left_alone() {
        let h = harness(|_| {}, ContactBook::new());
        alerting(&h, true).await;
        let active = changed(RemoteState::Active);
        h.events.send(active).await.unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(asked(&h), 0);
        // The button does not ask either, but lets the phone bring it.
        let refused = h.telephony.set_audio_in_car(true).await.unwrap_err();
        assert_eq!(refused.message(), NOT_OPENED);
        until(|| h.log.lock().unwrap().last().unwrap() == "refuse_audio:false").await;
        assert_eq!(asked(&h), 0);

        // The phone agrees on a codec: from now on it can be asked.
        let opened = HfpEvent::AudioUnopened(false);
        h.events.send(opened).await.unwrap();
        until(|| asked(&h) == 1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_nobody_answers_is_the_last_one_of_the_call() {
        let h = harness(|_| {}, ContactBook::new());
        h.dies.store(true, Ordering::SeqCst);
        alerting(&h, false).await;
        let active = changed(RemoteState::Active);
        h.events.send(active).await.unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(asked(&h), 1);
        h.telephony.set_audio_in_car(true).await.unwrap_err();
        assert_eq!(asked(&h), 2, "the driver may");
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(asked(&h), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_the_truck_has_on_its_own_bluetooth_is_not_pulled_away() {
        let h = harness(|_| {}, ContactBook::new());
        let mut bus = h.bus.subscribe();
        alerting(&h, false).await;
        h.speech.cars.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let active = changed(RemoteState::Active);
        h.events.send(active).await.unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(asked(&h), 0);
        assert_eq!(drain_toasts(&mut bus), [""; 0], "it is heard in the truck");
        let calls = h.telephony.watch_calls();
        assert!(calls.borrow().car_has_call);
        // The truck gives the sound back in the middle of the call: somebody moved it to
        // the iPhone, perhaps to talk in private.
        h.speech.cars.store(false, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(asked(&h), 0);
        assert_eq!(drain_toasts(&mut bus), [""; 0], "somebody chose that");
        assert!(!calls.borrow().car_has_call);
        assert_eq!(calls.borrow().audio_in_car, Some(false));
        h.telephony.set_audio_in_car(true).await.unwrap();
        assert_eq!(asked(&h), 1, "the button brings it");
    }

    #[tokio::test(start_paused = true)]
    async fn a_ring_the_truck_got_first_is_not_pulled_away() {
        let h = harness(|_| {}, ContactBook::new());
        h.moves.store(true, Ordering::SeqCst);
        for ev in [phone(), HfpEvent::AudioLink(false)] {
            h.events.send(ev).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        h.speech.cars.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(600)).await;
        let rings = added("/ag0/call0", RemoteState::Incoming, Some("1"));
        h.events.send(rings).await.unwrap();
        tokio::time::sleep(Duration::from_secs(4)).await;
        let active = changed(RemoteState::Active);
        h.events.send(active).await.unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(asked(&h), 0);
        assert!(h.telephony.watch_calls().borrow().car_has_call);
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_that_only_rang_in_the_truck_comes_here_as_any_other() {
        let h = harness(|_| {}, ContactBook::new());
        alerting(&h, false).await;
        h.speech.cars.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(4)).await;
        let active = changed(RemoteState::Active);
        h.events.send(active).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        h.speech.cars.store(false, Ordering::SeqCst);
        until(|| asked(&h) == 1).await;
    }

    /// What the phone was told about bringing its sound.
    fn refusals(h: &Harness) -> Vec<String> {
        let log = h.log.lock().unwrap();
        let told = log.iter().filter(|l| l.starts_with("refuse_audio"));
        told.cloned().collect()
    }

    /// The telephony service was started again in a call: the phone is back with its
    /// sound, the call is not.
    async fn unlisted(h: &Harness) -> watch::Receiver<CallState> {
        let mut calls = talking(h).await;
        let news = vec![
            HfpEvent::PhoneDisconnected,
            phone(),
            HfpEvent::AudioLink(true),
        ];
        h.events.send(HfpEvent::Together(news)).await.unwrap();
        wait_state(&mut calls, |s| s.link_lost).await;
        calls
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_nobody_hears_because_it_is_not_listed_goes_to_the_phone() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = unlisted(&h).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(refusals(&h), [""; 0], "it may still be listed");
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(refusals(&h), ["refuse_audio:true"], "once");
        // The link ends because of that, so this does not say that the call is over.
        h.events.send(HfpEvent::AudioLink(false)).await.unwrap();
        tokio::time::sleep(AWAY_LIMIT - Duration::from_secs(5)).await;
        assert!(calls.borrow().link_lost);
        assert_eq!(refusals(&h).len(), 1);
        // Listed again: the sound comes back to the car.
        let listed = added("/ag1/call0", RemoteState::Active, Some("1"));
        h.events.send(listed).await.unwrap();
        wait_state(&mut calls, |s| !s.link_lost).await;
        until(|| asked(&h) == 1).await;
        assert_eq!(refusals(&h), ["refuse_audio:true", "refuse_audio:false"]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_phone_may_bring_the_next_call_after_one_that_was_not_listed() {
        // Nothing more is heard of the call, or the driver closes it.
        for closed in [false, true] {
            let h = harness(|_| {}, ContactBook::new());
            let mut calls = unlisted(&h).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
            h.events.send(HfpEvent::AudioLink(false)).await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            if closed {
                h.telephony.hang_up().await.unwrap();
            } else {
                tokio::time::sleep(AWAY_LIMIT).await;
            }
            wait_state(&mut calls, |s| s.status == CallStatus::Idle).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(refusals(&h), ["refuse_audio:true", "refuse_audio:false"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_sound_of_a_call_that_is_not_listed_can_be_sent_to_the_phone() {
        let h = harness(|_| {}, ContactBook::new());
        unlisted(&h).await;
        h.telephony.set_audio_in_car(false).await.unwrap();
        assert_eq!(refusals(&h), ["refuse_audio:true"]);
        let refused = h.telephony.set_audio_in_car(true).await.unwrap_err();
        assert!(!refused.message().contains("no phone"), "it is connected");
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(refusals(&h).len(), 1, "not told twice");
        // The phone took it, and is still connected.
        h.events.send(HfpEvent::AudioLink(false)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        for in_car in [true, false] {
            let refused = h.telephony.set_audio_in_car(in_car).await.unwrap_err();
            assert!(!refused.message().contains("no phone"), "{in_car}");
        }
        // Listed again: the sound stays where the driver put it.
        let listed = added("/ag1/call0", RemoteState::Active, Some("1"));
        h.events.send(listed).await.unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(!h.telephony.watch_calls().borrow().link_lost);
        assert_eq!(asked(&h), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_button_brings_a_call_here_whoever_has_it() {
        let h = harness(|_| {}, ContactBook::new());
        alerting(&h, false).await;
        h.speech.cars.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let active = changed(RemoteState::Active);
        h.events.send(active).await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(asked(&h), 0);
        h.telephony.set_audio_in_car(true).await.unwrap();
        assert_eq!(asked(&h), 1);
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(asked(&h), 2, "it is tried like any other");
    }

    #[tokio::test(start_paused = true)]
    async fn a_radio_from_before_the_call_does_not_keep_the_call_away() {
        let h = harness(|_| {}, ContactBook::new());
        h.speech.cars.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(1)).await;
        alerting(&h, false).await;
        let active = changed(RemoteState::Active);
        h.events.send(active).await.unwrap();
        until(|| asked(&h) == 1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_the_phone_does_not_list_goes_on_while_its_audio_link_is_up() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = talking(&h).await;
        // The telephony service was started again: the phone is back, the call is not.
        let news = vec![
            HfpEvent::PhoneDisconnected,
            phone(),
            HfpEvent::AudioLink(true),
        ];
        h.events.send(HfpEvent::Together(news)).await.unwrap();
        wait_state(&mut calls, |s| s.link_lost).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        h.events.send(HfpEvent::AudioLink(false)).await.unwrap();
        tokio::time::sleep(BACK_LIMIT - Duration::from_secs(1)).await;
        assert!(calls.borrow().link_lost);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(calls.borrow().status, CallStatus::Idle);

        // Later the phone was told to take the sound, so that a link that ends says less.
        let mut calls = unlisted(&h).await;
        tokio::time::sleep(Duration::from_secs(90)).await;
        assert!(calls.borrow().link_lost, "still there");
        h.events.send(HfpEvent::AudioLink(false)).await.unwrap();
        tokio::time::sleep(AWAY_LIMIT - Duration::from_secs(1)).await;
        assert!(calls.borrow().link_lost);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(calls.borrow().status, CallStatus::Idle);
        wait_state(&mut calls, |s| !s.link_lost).await;

        // A link that hangs does not hold it for ever.
        let mut calls = talking(&h).await;
        let news = vec![
            HfpEvent::PhoneDisconnected,
            phone(),
            HfpEvent::AudioLink(true),
        ];
        h.events.send(HfpEvent::Together(news)).await.unwrap();
        wait_state(&mut calls, |s| s.link_lost).await;
        tokio::time::sleep(UNLISTED_LIMIT - Duration::from_secs(5)).await;
        assert!(calls.borrow().link_lost);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(calls.borrow().status, CallStatus::Idle);
    }

    /// A connected call with its sound in the car.
    async fn talking(h: &Harness) -> watch::Receiver<CallState> {
        h.moves.store(true, Ordering::SeqCst);
        h.audio.set_names(&HFP_NAMES);
        let mut calls = h.telephony.watch_calls();
        active_call(h).await;
        h.events.send(HfpEvent::AudioLink(true)).await.unwrap();
        wait_state(&mut calls, |s| s.audio_in_car == Some(true)).await;
        until(|| h.speech.opens.load(Ordering::SeqCst) >= 1).await;
        calls
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_stays_on_the_screen_while_its_phone_is_away() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = talking(&h).await;
        h.telephony.set_muted(true).await.unwrap();
        let before = wait_state(&mut calls, |s| s.muted).await;
        h.events.send(HfpEvent::PhoneDisconnected).await.unwrap();
        let state = wait_state(&mut calls, |s| s.link_lost).await;
        assert_eq!(state.status, CallStatus::Active);
        assert_eq!(state.active_since_unix_ms, before.active_since_unix_ms);
        assert_eq!(state.audio_in_car, None);
        assert!(!state.muted, "the microphone of the phone is on");
        assert!(h.telephony.set_audio_in_car(true).await.is_err());
        assert!(h.telephony.set_muted(true).await.is_err(), "not ours");

        // It is back in time, and with its sound the car's microphone, still off.
        tokio::time::sleep(Duration::from_secs(40)).await;
        assert!(calls.borrow().link_lost);
        let back = vec![
            phone(),
            HfpEvent::AudioLink(false),
            added("/ag1/call0", RemoteState::Active, Some("1")),
        ];
        h.events.send(HfpEvent::Together(back)).await.unwrap();
        let state = wait_state(&mut calls, |s| !s.link_lost).await;
        assert_eq!(state.status, CallStatus::Active);
        assert!(!state.muted);
        assert_eq!(state.active_since_unix_ms, before.active_since_unix_ms);
        until(|| asked(&h) == 1).await;
        h.events.send(HfpEvent::AudioLink(true)).await.unwrap();
        let state = wait_state(&mut calls, |s| s.audio_in_car == Some(true)).await;
        assert!(state.muted);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_call_ends_with_the_word_of_the_phone_the_driver_or_the_time() {
        // The phone is back and knows of no call.
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = talking(&h).await;
        h.events.send(HfpEvent::PhoneDisconnected).await.unwrap();
        wait_state(&mut calls, |s| s.link_lost).await;
        h.events.send(phone()).await.unwrap();
        tokio::time::sleep(BACK_LIMIT - Duration::from_secs(1)).await;
        assert!(calls.borrow().link_lost, "it may still tell of it");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(calls.borrow().status, CallStatus::Idle);

        // The driver closes it. The phone is not there to be told.
        let mut calls = talking(&h).await;
        h.events.send(HfpEvent::PhoneDisconnected).await.unwrap();
        wait_state(&mut calls, |s| s.link_lost).await;
        h.telephony.hang_up().await.unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Idle).await;
        assert!(
            !h.log
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.starts_with("hangup"))
        );

        // Nobody says anything: not for ever.
        let mut calls = talking(&h).await;
        h.events.send(HfpEvent::PhoneDisconnected).await.unwrap();
        wait_state(&mut calls, |s| s.link_lost).await;
        tokio::time::sleep(Duration::from_secs(59)).await;
        assert!(calls.borrow().link_lost);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(calls.borrow().status, CallStatus::Idle);
    }

    #[tokio::test(start_paused = true)]
    async fn changes_of_one_moment_show_no_end_of_the_call() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = talking(&h).await;
        let mut bus = h.bus.subscribe();
        let since = calls.borrow_and_update().active_since_unix_ms;
        h.events
            .send(HfpEvent::Together(vec![
                removed("/ag0/call0"),
                added("/ag0/call1", RemoteState::Active, Some("1")),
            ]))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        while let Ok(event) = bus.try_recv() {
            if let CoreEvent::Call(call) = event {
                assert_eq!(call.status, CallStatus::Active);
            }
        }
        assert_eq!(calls.borrow().active_since_unix_ms, since);
        assert_eq!(
            h.speech.opens.load(Ordering::SeqCst),
            1,
            "the sound went on"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn sound_that_breaks_in_a_call_is_asked_for_again() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = talking(&h).await;
        tokio::time::sleep(Duration::from_secs(240)).await;
        h.telephony.set_muted(true).await.unwrap();
        let mut bus = h.bus.subscribe();
        h.events
            .send(HfpEvent::Together(vec![
                HfpEvent::AudioFailed,
                HfpEvent::AudioLink(false),
            ]))
            .await
            .unwrap();
        let state = wait_state(&mut calls, |s| s.audio_in_car == Some(false)).await;
        assert!(!state.muted, "nobody knows which microphone is on");
        until(|| asked(&h) == 1).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        h.events.send(HfpEvent::AudioLink(true)).await.unwrap();
        let state = wait_state(&mut calls, |s| s.audio_in_car == Some(true)).await;
        assert!(state.muted, "still off, and the button says so");
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(drain_toasts(&mut bus), [""; 0], "it came back by itself");
    }

    #[tokio::test(start_paused = true)]
    async fn sound_taken_on_the_phone_stays_there_and_no_mute_is_shown() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = talking(&h).await;
        tokio::time::sleep(Duration::from_secs(10)).await;
        h.telephony.set_muted(true).await.unwrap();
        let mut bus = h.bus.subscribe();
        h.events.send(HfpEvent::AudioLink(false)).await.unwrap();
        let state = wait_state(&mut calls, |s| s.audio_in_car == Some(false)).await;
        assert!(!state.muted);
        assert!(h.telephony.set_muted(true).await.is_err());
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(asked(&h), 0);
        assert_eq!(drain_toasts(&mut bus), [""; 0], "somebody chose that");
        // Much later the button brings it back: with the microphone on.
        h.telephony.set_audio_in_car(true).await.unwrap();
        h.events.send(HfpEvent::AudioLink(true)).await.unwrap();
        let state = wait_state(&mut calls, |s| s.audio_in_car == Some(true)).await;
        assert!(!state.muted);
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_phone_that_had_the_call_can_say_that_it_is_over() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = talking(&h).await;
        h.events.send(HfpEvent::PhoneDisconnected).await.unwrap();
        wait_state(&mut calls, |s| s.link_lost).await;
        // The phone of a passenger connects meanwhile.
        h.events
            .send(HfpEvent::PhoneConnected {
                address: Some("AA:BB:CC:DD:EE:02".into()),
                name: None,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(calls.borrow().link_lost, "the call is still waited for");
        let since = calls.borrow().active_since_unix_ms;
        let back = vec![
            HfpEvent::PhoneDisconnected,
            phone(),
            added("/ag1/call0", RemoteState::Active, Some("1")),
        ];
        h.events.send(HfpEvent::Together(back)).await.unwrap();
        let state = wait_state(&mut calls, |s| !s.link_lost).await;
        assert_eq!(state.status, CallStatus::Active);
        assert_eq!(state.active_since_unix_ms, since);
    }

    #[tokio::test(start_paused = true)]
    async fn while_carplay_is_away_the_phone_has_the_sound() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = talking(&h).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        h.telephony.set_muted(true).await.unwrap();
        let mut bus = h.bus.subscribe();
        h.speech.unavailable.store(true, Ordering::SeqCst);
        let control = Arc::clone(&h.speech.controls.lock().unwrap()[0]);
        control.closed.send_replace(Some(SpeechCloseReason::Done));
        until(|| {
            h.log
                .lock()
                .unwrap()
                .iter()
                .any(|l| l == "refuse_audio:true")
        })
        .await;
        h.events.send(HfpEvent::AudioLink(false)).await.unwrap();
        let state = wait_state(&mut calls, |s| s.audio_in_car == Some(false)).await;
        assert_eq!(state.status, CallStatus::Active, "the call goes on");
        assert!(!state.muted, "the phone's microphone is on");
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(asked(&h), 0);
        assert_eq!(drain_toasts(&mut bus), [""; 0], "that was done by itself");
        // CarPlay is back: at once, not after the pause for a car that took it.
        h.speech.unavailable.store(false, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(asked(&h), 1);
        h.events.send(HfpEvent::AudioLink(true)).await.unwrap();
        let state = wait_state(&mut calls, |s| s.audio_in_car == Some(true)).await;
        assert!(!state.muted, "as the button says");
    }

    fn removed(id: &str) -> HfpEvent {
        HfpEvent::CallRemoved { id: id.into() }
    }

    /// Every toast text waiting on the bus.
    fn drain_toasts(rx: &mut tokio::sync::broadcast::Receiver<CoreEvent>) -> Vec<String> {
        let mut texts = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let CoreEvent::Toast { text, .. } = ev {
                texts.push(text);
            }
        }
        texts
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_right_after_hang_up_gets_its_audio_without_the_retry_pause() {
        let h = harness(|_| {}, ContactBook::new());
        h.audio.set_names(&HFP_NAMES);
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("1")))
            .await
            .unwrap();
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;

        h.events.send(removed("/ag0/call0")).await.unwrap();
        until(|| {
            h.speech
                .controls
                .lock()
                .unwrap()
                .first()
                .is_some_and(|c| c.closes.load(Ordering::SeqCst) >= 1)
        })
        .await;

        let redial = Instant::now();
        h.events
            .send(added("/ag0/call1", RemoteState::Dialing, Some("2")))
            .await
            .unwrap();
        until(|| h.speech.opens.load(Ordering::SeqCst) == 2).await;
        assert!(
            redial.elapsed() < Duration::from_millis(500),
            "bridge reopened only after {:?}",
            redial.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn preemption_is_announced_once_per_call_and_retried_slowly() {
        let h = harness(|_| {}, ContactBook::new());
        h.audio.set_names(&HFP_NAMES);
        let mut bus = h.bus.subscribe();
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("1")))
            .await
            .unwrap();
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;

        let preempt = |n: usize| {
            h.speech.controls.lock().unwrap()[n]
                .closed
                .send_replace(Some(SpeechCloseReason::Preempted));
        };

        let first = Instant::now();
        preempt(0);
        wait_for_bus(
            &mut bus,
            |e| matches!(e, CoreEvent::Toast { text, .. } if text.contains("took")),
        )
        .await;
        until(|| h.speech.opens.load(Ordering::SeqCst) == 2).await;
        let waited = first.elapsed();
        assert!(
            waited >= BRIDGE_RETRY_PREEMPTED && waited < BRIDGE_RETRY_PREEMPTED + TICK * 2,
            "reopened after {waited:?}"
        );

        // The car takes it again: retried again, not announced again.
        preempt(1);
        until(|| h.speech.opens.load(Ordering::SeqCst) == 3).await;
        let again = drain_toasts(&mut bus);
        assert!(
            !again.iter().any(|t| t.contains("took")),
            "second preemption toast: {again:?}"
        );

        // A new call may announce it once more.
        h.events.send(removed("/ag0/call0")).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        h.events
            .send(added("/ag0/call1", RemoteState::Active, Some("2")))
            .await
            .unwrap();
        until(|| h.speech.opens.load(Ordering::SeqCst) == 4).await;
        preempt(3);
        wait_for_bus(
            &mut bus,
            |e| matches!(e, CoreEvent::Toast { text, .. } if text.contains("took")),
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn no_audio_toast_when_bridging_is_switched_off() {
        let h = harness(|cfg| cfg.bridge_audio = false, ContactBook::new());
        h.audio.set_names(&HFP_NAMES);
        let mut bus = h.bus.subscribe();
        let mut calls = h.telephony.watch_calls();
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("1")))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Active).await;
        tokio::time::sleep(CAR_AUDIO_DEADLINE * 4).await;
        assert_eq!(drain_toasts(&mut bus), Vec::<String>::new());
        assert_eq!(h.speech.opens.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn bridge_waits_for_the_phone_address_and_the_car_stream() {
        let h = harness(|_| {}, ContactBook::new());
        h.audio.set_names(&HFP_NAMES);
        h.speech.unavailable.store(true, Ordering::SeqCst);
        let mut calls = h.telephony.watch_calls();
        // A phone whose address could not be read (no system bus).
        h.events
            .send(HfpEvent::PhoneConnected {
                address: None,
                name: None,
            })
            .await
            .unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("1")))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Active).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(h.audio.find_calls.load(Ordering::SeqCst), 0);

        // The address becomes known, the car still has no telephony stream.
        h.events.send(HfpEvent::PhoneDisconnected).await.unwrap();
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("1")))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(h.audio.find_calls.load(Ordering::SeqCst), 0);
        assert_eq!(h.speech.opens.load(Ordering::SeqCst), 0);

        // The car offers the stream: the bridge opens on the next tick.
        h.speech.unavailable.store(false, Ordering::SeqCst);
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;
    }

    #[tokio::test]
    async fn mute_dtmf_and_contacts_work_during_a_call() {
        let book = ContactBook::from_contacts(vec![contact("Ana Lopez", "5550102030")]);
        let h = harness(|_| {}, book);
        let mut calls = h.telephony.watch_calls();
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Active, Some("5550102030")))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Active).await;

        h.telephony.set_muted(true).await.unwrap();
        assert!(h.telephony.call_state().await.unwrap().muted);

        h.telephony.send_dtmf("1#").await.unwrap();
        assert_eq!(h.log.lock().unwrap().last().unwrap(), "tones:1#");
        assert_eq!(
            h.telephony.send_dtmf("1,2").await.unwrap_err().kind(),
            "invalid_argument"
        );

        let hits = h.telephony.find_contacts("ana", 5).await.unwrap();
        assert_eq!(hits[0].name, "Ana Lopez");

        h.events
            .send(HfpEvent::CallRemoved {
                id: "/ag0/call0".into(),
            })
            .await
            .unwrap();
        let state = wait_state(&mut calls, |s| s.status == CallStatus::Idle).await;
        assert!(!state.muted, "mute is cleared when the call ends");
    }

    #[tokio::test]
    async fn phone_book_from_the_phone_names_a_call_already_ringing() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added(
                "/ag0/call0",
                RemoteState::Incoming,
                Some("5550102030"),
            ))
            .await
            .unwrap();
        wait_state(&mut calls, |s| s.status == CallStatus::Incoming).await;
        assert!(
            h.telephony
                .find_contacts("ana", 5)
                .await
                .unwrap()
                .is_empty()
        );

        h.events
            .send(HfpEvent::PhoneBook(vec![contact("Ana", "555-010-2030")]))
            .await
            .unwrap();
        let state = wait_state(&mut calls, |s| s.name.is_some()).await;
        assert_eq!(state.name.as_deref(), Some("Ana"));
        // The cache is written from a blocking task; wait for it.
        until(|| ContactBook::load(&h._dir.path().join("contacts.json")).len() == 1).await;
    }

    #[tokio::test]
    async fn the_end_of_a_phone_book_read_is_told() {
        use crate::pbap::{Outcome, Reason};
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        h.events.send(phone()).await.unwrap();
        let refused = Outcome::Failed(Reason::Refused).into();
        h.events.send(HfpEvent::NoPhoneBook(refused)).await.unwrap();
        let state = wait_state(&mut calls, |s| s.contacts == ContactsRead::Refused).await;
        assert_eq!(state.contacts_at_unix_ms, None);
        let book = HfpEvent::PhoneBook(vec![contact("Ana", "555-010-2030")]);
        h.events.send(book).await.unwrap();
        let state = wait_state(&mut calls, |s| s.contacts == ContactsRead::Read).await;
        let at = state.contacts_at_unix_ms;
        assert!(at.is_some());
        // A later failure keeps the time, and the next connection starts anew.
        let empty = HfpEvent::NoPhoneBook(ContactsRead::Empty);
        h.events.send(empty).await.unwrap();
        let state = wait_state(&mut calls, |s| s.contacts == ContactsRead::Empty).await;
        assert_eq!(state.contacts_at_unix_ms, at);
        h.events.send(HfpEvent::PhoneDisconnected).await.unwrap();
        wait_state(&mut calls, |s| s.contacts == ContactsRead::NotYet).await;
    }

    #[tokio::test]
    async fn favourites_and_calls_are_told_named_and_kept_from_another_phone() {
        let book = ContactBook::from_contacts(vec![contact("Ana", "+1 555-010-2030")]);
        let h = harness(|_| {}, book);
        let mut events = h.bus.subscribe();
        let record = |number: &str| CallRecord {
            number: Some(number.into()),
            kind: CallKind::Missed,
            ..CallRecord::default()
        };
        let mut told = async || {
            loop {
                if let CoreEvent::PhoneLists(lists) = events.recv().await.unwrap() {
                    break lists;
                }
            }
        };
        h.events.send(phone()).await.unwrap();
        let calls = vec![record("5550102030"), record("5550199")];
        h.events.send(HfpEvent::Calls(Ok(calls))).await.unwrap();
        let lists = told().await;
        assert_eq!(lists.calls_read, ContactsRead::Read);
        let names = |lists: &PhoneLists| -> Vec<Option<String>> {
            lists.calls.iter().map(|c| c.name.clone()).collect()
        };
        assert_eq!(names(&lists), [Some("Ana".to_owned()), None]);

        // The favourites know the other one, and name a call that rings.
        let favourites = Ok(vec![contact("Bo", "555-0199")]);
        h.events
            .send(HfpEvent::Favourites(favourites))
            .await
            .unwrap();
        let lists = told().await;
        assert_eq!(lists.favourites.len(), 1);
        assert_eq!(names(&lists)[1].as_deref(), Some("Bo"));
        let mut calls = h.telephony.watch_calls();
        let ring = added("/ag0/call0", RemoteState::Incoming, Some("5550199"));
        h.events.send(ring).await.unwrap();
        let state = wait_state(&mut calls, |s| s.status == CallStatus::Incoming).await;
        assert_eq!(state.name.as_deref(), Some("Bo"));

        // No answer keeps what is there; "nothing" does not.
        for (why, left) in [(ContactsRead::Timeout, 1), (ContactsRead::Empty, 0)] {
            h.events.send(HfpEvent::Favourites(Err(why))).await.unwrap();
            let lists = told().await;
            assert_eq!((lists.favourites_read, lists.favourites.len()), (why, left));
        }
        // They stay while the phone is gone, but another one does not get them.
        h.events.send(HfpEvent::PhoneDisconnected).await.unwrap();
        let lists = told().await;
        assert_eq!(
            (lists.calls_read, lists.calls.len()),
            (ContactsRead::NotYet, 2)
        );
        let other = HfpEvent::PhoneConnected {
            address: Some("AA:BB:CC:DD:EE:99".into()),
            name: None,
        };
        let first = h.telephony.call_state().await.unwrap().phone;
        h.events.send(other).await.unwrap();
        assert_eq!(*told().await, PhoneLists::default());
        let state = wait_state(&mut calls, |s| s.phone_connected).await;
        assert!(
            first > 0 && state.phone > first,
            "the screen can tell them apart"
        );
        assert_eq!(*h.telephony.phone_lists(), PhoneLists::default());
        // Nothing of it was written down.
        let files = std::fs::read_dir(h._dir.path()).unwrap().count();
        assert_eq!(files, 0);
    }

    #[tokio::test]
    async fn lists_asked_for_by_hand_are_marked_until_each_is_there() {
        let h = harness(|_| {}, ContactBook::new());
        let mut calls = h.telephony.watch_calls();
        h.events.send(phone()).await.unwrap();
        wait_state(&mut calls, |s| s.phone_connected).await;
        let asked = || {
            let lists = h.telephony.phone_lists();
            [
                lists.contacts_asked,
                lists.favourites_asked,
                lists.calls_asked,
            ]
        };
        assert_eq!(asked(), [false; 3]);
        h.telephony.read_lists().await.unwrap();
        assert_eq!(asked(), [true; 3]);
        let no = ContactsRead::Timeout;
        let mut left = [true; 3];
        for (i, event) in [
            (2, HfpEvent::Calls(Err(no))),
            (1, HfpEvent::Favourites(Ok(vec![contact("Bo", "555-0199")]))),
            (0, HfpEvent::NoPhoneBook(no)),
        ] {
            h.events.send(event).await.unwrap();
            left[i] = false;
            until(|| asked() == left).await;
        }
        // The read by hand began after another one had ended.
        h.events.send(HfpEvent::ListsAsked).await.unwrap();
        until(|| asked() == [true; 3]).await;
        h.events.send(HfpEvent::PhoneDisconnected).await.unwrap();
        until(|| asked() == [false; 3]).await;
    }

    #[tokio::test]
    async fn the_list_of_all_contacts_is_no_search() {
        let book = ContactBook::from_contacts(vec![
            contact("Bo", "555-0199"),
            contact("Ana", "555-010-2030"),
        ]);
        let h = harness(|_| {}, book);
        let all = h.telephony.all_contacts().await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].name, "Ana");
        assert!(h.telephony.find_contacts(" ", 5).await.unwrap().is_empty());
        assert!(h.telephony.read_lists().await.is_err(), "no phone");
    }

    #[tokio::test]
    async fn ringtone_plays_on_the_alert_sink_and_yields_to_the_call_audio() {
        let h = harness(|cfg| cfg.ringtone = true, ContactBook::new());
        h.audio.set_names(&HFP_NAMES);
        h.events.send(phone()).await.unwrap();
        h.events
            .send(added("/ag0/call0", RemoteState::Incoming, Some("1")))
            .await
            .unwrap();
        until(|| {
            h.audio
                .playbacks
                .lock()
                .unwrap()
                .iter()
                .any(|n| n == "carlink_alert")
        })
        .await;
        // Ringing never opens a car telephony stream.
        assert_eq!(h.speech.opens.load(Ordering::SeqCst), 0);

        h.events
            .send(HfpEvent::CallChanged {
                id: "/ag0/call0".into(),
                state: RemoteState::Active,
                number: Some("1".into()),
                name: None,
            })
            .await
            .unwrap();
        // The call audio opens once the call is connected.
        until(|| h.speech.opens.load(Ordering::SeqCst) == 1).await;
    }

    #[tokio::test]
    async fn dtmf_needs_a_connected_call() {
        let h = harness(|_| {}, ContactBook::new());
        let err = h.telephony.send_dtmf("1").await.unwrap_err();
        assert_eq!(err.kind(), "not_found");
    }

    #[tokio::test]
    async fn shutdown_ends_the_service() {
        let h = harness(|_| {}, ContactBook::new());
        let Harness {
            telephony,
            _shutdown,
            ..
        } = h;
        drop(_shutdown);
        // Once the actor stops, requests report that the service is gone.
        let mut gone = false;
        for _ in 0..50 {
            if telephony
                .answer()
                .await
                .is_err_and(|e| e.kind() == "unavailable")
            {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(gone);
    }
}
