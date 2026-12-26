//! The two RTSP connections of a session, each split into a reader task and a
//! writer task (spec 03 §4.3, §4.4, §12 concurrency rules).
//!
//! Control channel: callers queue encoded requests and wait on a oneshot keyed
//! by CSeq; a timeout only abandons the waiter, it never cancels a write, so a
//! slow reply can still be collected later from the stash. Event channel: the
//! reader answers every car request itself, in arrival order, and hands the
//! follow-up work to the session only after the reply has been written.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use carlink_core::input::InputEvent;
use carlink_core::time::mono_ms;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};

use crate::AirPlayError;
use crate::bplist::{self, Value};
use crate::first_contact::FirstContact;
use crate::hid::HidDecoder;
use crate::modes::ModesArbiter;
use crate::rtsp::{
    CseqCounter, Message, Opener, Parser, ReplyStash, Request, Response, Sealer, encode_response,
};

/// Content type of plist bodies.
pub(crate) const PLIST: &str = "application/x-apple-binary-plist";
/// Content type of pairing bodies.
pub(crate) const PAIRING: &str = "application/pairing+tlv8";
/// Requests waiting for the control writer.
const WRITE_QUEUE: usize = 64;
/// Car commands waiting for the session (spec: bounded, 1024).
pub(crate) const CAR_EVENT_QUEUE: usize = 1024;
/// Longest wait at the end of a session for what the car sent last.
const FINISH_LIMIT: Duration = Duration::from_millis(200);
/// Socket read buffer, reused for every read.
const READ_BUF: usize = 16 * 1024;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Reports the first fatal error of a socket; later ones are dropped. `what`
/// names the connection in the log.
pub(crate) fn report(fatal: &mpsc::Sender<AirPlayError>, what: &str, error: AirPlayError) {
    tracing::warn!(%error, "the {what} connection ended");
    let _ = fatal.try_send(error);
}

// ---------------------------------------------------------------------------
// Control channel
// ---------------------------------------------------------------------------

enum WriteJob {
    /// Plaintext bytes of one message.
    Data(Vec<u8>),
    /// Everything after this is sealed.
    Secure(Sealer),
}

struct CtlInner {
    cseq: CseqCounter,
    waiters: HashMap<u32, oneshot::Sender<Response>>,
    stash: ReplyStash,
    closed: bool,
}

struct CtlShared {
    inner: Mutex<CtlInner>,
    /// Set before the first encrypted request is queued.
    opener: Mutex<Option<Opener>>,
    /// Bumped whenever a reply goes into the stash.
    stash_seq: watch::Sender<u64>,
    last_rx_ms: AtomicU64,
}

impl CtlShared {
    fn deliver(&self, reply: Response) {
        let Some(cseq) = reply.cseq() else {
            tracing::debug!(status = reply.status, "reply without CSeq dropped");
            return;
        };
        let mut inner = lock(&self.inner);
        match inner.waiters.remove(&cseq) {
            // A dropped receiver means nobody wants this reply any more.
            Some(waiter) => {
                let _ = waiter.send(reply);
            }
            None => {
                inner.stash.put(reply);
                self.stash_seq.send_modify(|n| *n = n.wrapping_add(1));
            }
        }
    }

    fn close(&self) {
        let mut inner = lock(&self.inner);
        inner.closed = true;
        // Dropping the senders wakes every waiter with "closed".
        inner.waiters.clear();
        self.stash_seq.send_modify(|n| *n = n.wrapping_add(1));
    }
}

/// A request that is on its way; the reply arrives on `rx`.
pub(crate) struct Pending {
    /// The CSeq the request went out with.
    pub(crate) cseq: u32,
    rx: oneshot::Receiver<Response>,
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pending").field("cseq", &self.cseq).finish()
    }
}

/// What a non-blocking look at a pending reply found.
#[derive(Debug)]
pub(crate) enum Peek {
    /// The reply is here.
    Ready(Response),
    /// Not yet.
    Waiting,
    /// The connection is gone.
    Closed,
}

impl Pending {
    /// Waits for the reply. On timeout the waiter is abandoned (the request
    /// stays written) and a later reply lands in the stash.
    pub(crate) async fn wait(
        mut self,
        ctl: &Control,
        wait: Duration,
        what: &'static str,
    ) -> Result<Response, AirPlayError> {
        match timeout(wait, &mut self.rx).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => Err(AirPlayError::Closed),
            Err(_) => {
                lock(&ctl.shared.inner).waiters.remove(&self.cseq);
                // The reply may have been delivered just before the removal.
                match self.rx.try_recv() {
                    Ok(reply) => Ok(reply),
                    Err(_) => Err(AirPlayError::Timeout(what)),
                }
            }
        }
    }

    /// The reply; `None` when the connection is gone. Safe to cancel.
    pub(crate) async fn reply(&mut self) -> Option<Response> {
        (&mut self.rx).await.ok()
    }

    /// Looks for the reply without waiting.
    pub(crate) fn peek(&mut self) -> Peek {
        match self.rx.try_recv() {
            Ok(reply) => Peek::Ready(reply),
            Err(oneshot::error::TryRecvError::Empty) => Peek::Waiting,
            Err(oneshot::error::TryRecvError::Closed) => Peek::Closed,
        }
    }
}

/// The control connection: a writer task, a reader task and the CSeq map.
pub(crate) struct Control {
    tx: mpsc::Sender<WriteJob>,
    shared: Arc<CtlShared>,
    user_agent: String,
    always_length: bool,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl std::fmt::Debug for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Control").finish_non_exhaustive()
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

impl Control {
    /// Splits `stream` and starts both tasks. The first socket error, EOF or
    /// framing error goes to `fatal`.
    pub(crate) fn spawn(
        stream: TcpStream,
        user_agent: String,
        always_length: bool,
        fatal: mpsc::Sender<AirPlayError>,
    ) -> Self {
        let (rd, wr) = stream.into_split();
        let (tx, rx) = mpsc::channel(WRITE_QUEUE);
        let (stash_seq, _) = watch::channel(0u64);
        let shared = Arc::new(CtlShared {
            inner: Mutex::new(CtlInner {
                cseq: CseqCounter::default(),
                waiters: HashMap::new(),
                stash: ReplyStash::default(),
                closed: false,
            }),
            opener: Mutex::new(None),
            stash_seq,
            last_rx_ms: AtomicU64::new(mono_ms()),
        });
        let writer = tokio::spawn(control_writer(wr, rx, Arc::clone(&shared), fatal.clone()));
        let reader = tokio::spawn(control_reader(rd, Arc::clone(&shared), tx.clone(), fatal));
        Self {
            tx,
            shared,
            user_agent,
            always_length,
            reader,
            writer,
        }
    }

    /// Switches both directions to encrypted framing. Call after the last
    /// plaintext reply was received and before the next request.
    pub(crate) fn secure(
        &self,
        write_key: [u8; 32],
        read_key: [u8; 32],
    ) -> Result<(), AirPlayError> {
        *lock(&self.shared.opener) = Some(Opener::new(read_key));
        self.tx
            .try_send(WriteJob::Secure(Sealer::new(write_key)))
            .map_err(|_| AirPlayError::Closed)
    }

    /// Queues a request without waiting: assigns the CSeq, adds the
    /// `User-Agent` and registers the waiter. Requests leave in call order.
    pub(crate) fn send(&self, mut request: Request) -> Result<Pending, AirPlayError> {
        let mut inner = lock(&self.shared.inner);
        if inner.closed {
            return Err(AirPlayError::Closed);
        }
        let cseq = inner.cseq.next_cseq();
        request.cseq = Some(cseq);
        request.user_agent = Some(self.user_agent.clone());
        let bytes = request.encode(self.always_length);
        let (tx, rx) = oneshot::channel();
        inner.waiters.insert(cseq, tx);
        // Queued under the lock so the wire order equals the CSeq order.
        if self.tx.try_send(WriteJob::Data(bytes)).is_err() {
            inner.waiters.remove(&cseq);
            return Err(AirPlayError::Protocol(
                "control channel write queue is full".into(),
            ));
        }
        Ok(Pending { cseq, rx })
    }

    /// Sends a request and waits up to `wait` for its reply.
    pub(crate) async fn request(
        &self,
        request: Request,
        wait: Duration,
        what: &'static str,
    ) -> Result<Response, AirPlayError> {
        self.send(request)?.wait(self, wait, what).await
    }

    /// A plist request. Non-2xx replies are refusals; an empty body is an
    /// empty dict.
    pub(crate) async fn plist(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        wait: Duration,
        what: &'static str,
    ) -> Result<Value, AirPlayError> {
        let reply = self
            .request(plist_request(method, path, body)?, wait, what)
            .await?;
        if !reply.is_success() {
            return Err(AirPlayError::Refused(what, reply.status));
        }
        decode_body(&reply)
    }

    /// Waits up to `wait` for a reply that missed its first deadline.
    pub(crate) async fn late_reply(&self, cseq: u32, wait: Duration) -> Option<Response> {
        let mut seq = self.shared.stash_seq.subscribe();
        let deadline = Instant::now() + wait;
        loop {
            {
                let mut inner = lock(&self.shared.inner);
                if let Some(reply) = inner.stash.take(cseq) {
                    return Some(reply);
                }
                if inner.closed {
                    return None;
                }
            }
            match timeout_at(deadline, seq.changed()).await {
                Ok(Ok(())) => {}
                _ => return lock(&self.shared.inner).stash.take(cseq),
            }
        }
    }

    /// Closes the connection now, whoever still holds this channel: waiters
    /// fail, later requests are refused and the socket goes away.
    pub(crate) fn close(&self) {
        self.shared.close();
        self.reader.abort();
        self.writer.abort();
    }

    /// Monotonic time of the last byte received from the car.
    pub(crate) fn last_rx_ms(&self) -> u64 {
        self.shared.last_rx_ms.load(Ordering::Relaxed)
    }
}

/// Builds a request with an optional plist body.
pub(crate) fn plist_request(
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Request, AirPlayError> {
    let mut request = Request::new(method, path, 0);
    if let Some(value) = body {
        request.body = bplist::encode(value)?;
        request.content_type = Some(PLIST.to_owned());
    }
    Ok(request)
}

/// `POST /command` with this envelope.
pub(crate) fn command_request(envelope: &Value) -> Result<Request, AirPlayError> {
    plist_request("POST", "/command", Some(envelope))
}

/// The places of a list such as `adjacentViewAreas`.
pub(crate) fn indices(list: &[Value]) -> Vec<usize> {
    list.iter()
        .filter_map(|v| usize::try_from(v.tolerant_i64()?).ok())
        .collect()
}

/// The plist body of a reply; an empty body is an empty dict.
pub(crate) fn decode_body(reply: &Response) -> Result<Value, AirPlayError> {
    if reply.body.is_empty() {
        return Ok(Value::dict(Vec::<(String, Value)>::new()));
    }
    Ok(bplist::decode(&reply.body)?)
}

async fn control_writer(
    mut wr: OwnedWriteHalf,
    mut rx: mpsc::Receiver<WriteJob>,
    shared: Arc<CtlShared>,
    fatal: mpsc::Sender<AirPlayError>,
) {
    let mut sealer: Option<Sealer> = None;
    while let Some(job) = rx.recv().await {
        let bytes = match job {
            WriteJob::Secure(new) => {
                sealer = Some(new);
                continue;
            }
            WriteJob::Data(bytes) => bytes,
        };
        let out = match sealer.as_mut() {
            Some(sealer) => match sealer.seal(&bytes) {
                Ok(out) => out,
                Err(error) => {
                    shared.close();
                    report(&fatal, "control", error.into());
                    return;
                }
            },
            None => bytes,
        };
        if let Err(error) = wr.write_all(&out).await {
            shared.close();
            report(&fatal, "control", error.into());
            return;
        }
    }
}

/// Decrypts (when an opener is installed) and feeds the parser.
fn feed(
    opener: &Mutex<Option<Opener>>,
    parser: &mut Parser,
    data: &[u8],
) -> Result<(), AirPlayError> {
    let mut guard = lock(opener);
    match guard.as_mut() {
        Some(opener) => {
            opener.push(data);
            let plain = opener.open_available()?;
            parser.push(&plain);
        }
        None => parser.push(data),
    }
    Ok(())
}

async fn control_reader(
    mut rd: OwnedReadHalf,
    shared: Arc<CtlShared>,
    tx: mpsc::Sender<WriteJob>,
    fatal: mpsc::Sender<AirPlayError>,
) {
    let mut parser = Parser::default();
    let mut buf = vec![0u8; READ_BUF];
    let error = loop {
        let n = match rd.read(&mut buf).await {
            Ok(0) => break AirPlayError::Closed,
            Ok(n) => n,
            Err(error) => break error.into(),
        };
        shared.last_rx_ms.store(mono_ms(), Ordering::Relaxed);
        if let Err(error) = feed(&shared.opener, &mut parser, &buf[..n]) {
            break error;
        }
        let drained = loop {
            match parser.next_message() {
                Ok(Some(Message::Response(reply))) => shared.deliver(reply),
                Ok(Some(Message::Request(request))) => {
                    // The car does not normally ask anything here; acknowledge.
                    tracing::debug!(method = %request.method, path = %request.path, "car request on the control channel");
                    let ack = encode_response(200, "OK", request.cseq, None, &[]);
                    let _ = tx.try_send(WriteJob::Data(ack));
                }
                Ok(None) => break Ok(()),
                Err(error) => break Err(AirPlayError::from(error)),
            }
        };
        if let Err(error) = drained {
            break error;
        }
    };
    shared.close();
    report(&fatal, "control", error);
}

// ---------------------------------------------------------------------------
// Event channel
// ---------------------------------------------------------------------------

/// Follow-up work for the session, delivered after the reply was written.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CarEvent {
    /// Decoded HID input.
    Input(Vec<InputEvent>),
    /// A `changeModes` was applied to the arbiter and answered.
    Modes {
        /// A resource or app state was mentioned: `modesChanged` must follow.
        mentions: bool,
        /// The car held the screen before the change.
        screen_was_cars: bool,
        /// The car held MainAudio before the change.
        audio_was_cars: bool,
        /// Fingers cancelled because the car took the screen.
        cancelled: Vec<InputEvent>,
    },
    /// `requestSiri` with this action value.
    Siri(i64),
    /// `requestUI`.
    RequestUi,
    /// `forceKeyFrame`.
    ForceKeyFrame,
    /// `setNightMode`.
    NightMode(bool),
    /// `updateViewArea`.
    ViewArea {
        /// Place in the car's list.
        index: usize,
        /// The areas the driver may switch to from there, when the car names them.
        adjacent: Option<Vec<usize>>,
    },
}

/// Decides the reply to each car command. Sans-IO.
pub(crate) struct CarCommands {
    arbiter: Arc<Mutex<ModesArbiter>>,
    /// Shared with the session, which releases what is held when it ends.
    hid: Arc<Mutex<HidDecoder>>,
    first: FirstContact,
    last_siri_ms: Option<u64>,
    /// The session ends: commands are still answered, but touch no input any more.
    ending: bool,
}

impl std::fmt::Debug for CarCommands {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CarCommands").finish_non_exhaustive()
    }
}

impl CarCommands {
    pub(crate) fn new(
        arbiter: Arc<Mutex<ModesArbiter>>,
        hid: Arc<Mutex<HidDecoder>>,
        first: FirstContact,
    ) -> Self {
        Self {
            arbiter,
            hid,
            first,
            last_siri_ms: None,
            ending: false,
        }
    }

    /// The encoded reply to `request` and what the session must do after it
    /// went out (spec 03 §10.5). Unknown types are acknowledged; an empty or
    /// unreadable body is a 400.
    pub(crate) fn handle(&mut self, request: &Request) -> (Vec<u8>, Option<CarEvent>) {
        let bad = || encode_response(400, "Bad Request", request.cseq, None, &[]);
        if request.body.is_empty() {
            return (bad(), None);
        }
        let Ok(body) = bplist::decode(&request.body) else {
            return (bad(), None);
        };
        let kind = body.dict_str("type").unwrap_or_default().to_owned();
        self.first.command(&kind, &body);
        let params = body.get("params");
        let mut reply_body = Vec::new();
        let follow = match kind.as_str() {
            // Flat: uuid and report sit next to `type` (spec 03 §10.2).
            "hidSendReport" => {
                let field = |key: &str| body.get(key).or_else(|| params.and_then(|p| p.get(key)));
                let uuid = field("uuid").and_then(Value::as_str);
                let report = field("hidReport").and_then(Value::as_data);
                match (uuid, report) {
                    _ if self.ending => None,
                    (Some(uuid), Some(report)) => {
                        self.first.hid_report(uuid, report);
                        let ours = !lock(&self.arbiter).screen_held_by_car();
                        let now = mono_ms();
                        let mut hid = lock(&self.hid);
                        let mut events = hid.set_touch_enabled(ours, now);
                        events.extend(hid.decode(uuid, report, now));
                        drop(hid);
                        (!events.is_empty()).then_some(CarEvent::Input(events))
                    }
                    _ => {
                        tracing::debug!("hidSendReport without uuid or report");
                        None
                    }
                }
            }
            "changeModes" => {
                let empty = Value::dict(Vec::<(String, Value)>::new());
                let params = params.unwrap_or(&empty);
                let mut arbiter = lock(&self.arbiter);
                let screen_was_cars = arbiter.screen_held_by_car();
                let audio_was_cars = arbiter.audio_held_by_car();
                let outcome = arbiter.on_change_modes(params);
                let ours = !arbiter.screen_held_by_car();
                drop(arbiter);
                let cancelled = if self.ending {
                    Vec::new()
                } else {
                    lock(&self.hid).set_touch_enabled(ours, mono_ms())
                };
                tracing::info!(
                    reason = params.dict_str("reasonStr").unwrap_or(""),
                    // 1 takes, 2 gives back, 3 borrows, 4 returns what was borrowed.
                    audio_transfer = ModesArbiter::audio_transfer(params),
                    audio_taken = outcome.audio_taken_by_car,
                    screen_taken = outcome.screen_taken_by_car,
                    "changeModes from the car"
                );
                reply_body = bplist::encode(&outcome.reply).unwrap_or_default();
                Some(CarEvent::Modes {
                    mentions: ModesArbiter::mentions_state(params),
                    screen_was_cars,
                    audio_was_cars,
                    cancelled,
                })
            }
            "requestSiri" => {
                let action = params
                    .and_then(|p| p.dict_i64("siriAction"))
                    .or_else(|| body.dict_i64("siriAction"));
                let now = mono_ms();
                let since = self.last_siri_ms.map(|last| now.saturating_sub(last));
                self.last_siri_ms = Some(now);
                tracing::info!(?action, since_previous_ms = ?since, "requestSiri");
                action.map(CarEvent::Siri)
            }
            "requestUI" => {
                let url = params.and_then(|p| p.dict_str("url")).unwrap_or("");
                tracing::info!(url, "requestUI");
                Some(CarEvent::RequestUi)
            }
            "forceKeyFrame" => {
                tracing::info!("forceKeyFrame");
                Some(CarEvent::ForceKeyFrame)
            }
            "setNightMode" => params
                .and_then(|p| p.dict_bool("nightMode"))
                .or_else(|| body.dict_bool("nightMode"))
                .map(CarEvent::NightMode),
            "updateViewArea" => {
                let index = params
                    .and_then(|p| p.dict_i64("viewAreaIndex"))
                    .or_else(|| body.dict_i64("viewAreaIndex"));
                let adjacent = params
                    .and_then(|p| p.dict_array("adjacentViewAreas"))
                    .or_else(|| body.dict_array("adjacentViewAreas"))
                    .map(indices);
                tracing::info!(?index, ?adjacent, "updateViewArea");
                index
                    .and_then(|i| usize::try_from(i).ok())
                    .map(|index| CarEvent::ViewArea { index, adjacent })
            }
            "setLimitedUI" => {
                let limited = params.and_then(|p| p.dict_bool("limitedUI"));
                tracing::info!(?limited, "car set limited UI");
                None
            }
            other => {
                tracing::info!(command = other, "car command acknowledged");
                None
            }
        };
        let content_type = (!reply_body.is_empty()).then_some(PLIST);
        (
            encode_response(200, "OK", request.cseq, content_type, &reply_body),
            follow,
        )
    }
}

enum EventJob {
    /// The reply to a command, and what the session does after it.
    Reply(Vec<u8>, Option<CarEvent>),
    /// Told when everything before it is done.
    Flush(oneshot::Sender<()>),
}

/// The event connection. Dropping it stops both tasks.
#[derive(Debug)]
pub(crate) struct EventChannel {
    commands: Arc<Mutex<CarCommands>>,
    tx: mpsc::Sender<EventJob>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl Drop for EventChannel {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

impl EventChannel {
    /// Starts the reader and writer. `keys` is `(write, read)` in profile B.
    pub(crate) fn spawn(
        stream: TcpStream,
        keys: Option<([u8; 32], [u8; 32])>,
        commands: CarCommands,
        events: mpsc::Sender<CarEvent>,
        fatal: mpsc::Sender<AirPlayError>,
    ) -> Self {
        let (rd, wr) = stream.into_split();
        let (tx, rx) = mpsc::channel(WRITE_QUEUE);
        let (sealer, opener) = match keys {
            Some((write, read)) => (Some(Sealer::new(write)), Some(Opener::new(read))),
            None => (None, None),
        };
        let writer = tokio::spawn(event_writer(wr, rx, sealer, events, fatal.clone()));
        let commands = Arc::new(Mutex::new(commands));
        let read = event_reader(rd, opener, Arc::clone(&commands), tx.clone(), fatal);
        let reader = tokio::spawn(read);
        Self {
            commands,
            tx,
            reader,
            writer,
        }
    }

    /// For the end of a session: leaves the inputs alone from now on, and waits until the
    /// follow-up of every command before is in the queue. The decoder changes before the
    /// session hears of it: a lift that is lost between the two would leave a finger down
    /// in the UI for good. The car still gets its answers, until this is dropped.
    pub(crate) async fn finish_inputs(&self) {
        lock(&self.commands).ending = true;
        let (done, flushed) = oneshot::channel();
        let flush = async {
            let _ = self.tx.send(EventJob::Flush(done)).await;
            let _ = flushed.await;
        };
        if timeout(FINISH_LIMIT, flush).await.is_err() {
            tracing::warn!("the last commands of the car were not finished in time");
        }
    }
}

async fn event_reader(
    mut rd: OwnedReadHalf,
    opener: Option<Opener>,
    commands: Arc<Mutex<CarCommands>>,
    tx: mpsc::Sender<EventJob>,
    fatal: mpsc::Sender<AirPlayError>,
) {
    let opener = Mutex::new(opener);
    let mut parser = Parser::default();
    let mut buf = vec![0u8; READ_BUF];
    let error = 'outer: loop {
        let n = match rd.read(&mut buf).await {
            Ok(0) => break AirPlayError::Closed,
            Ok(n) => n,
            Err(error) => break error.into(),
        };
        if let Err(error) = feed(&opener, &mut parser, &buf[..n]) {
            break error;
        }
        loop {
            match parser.next_message() {
                Ok(Some(Message::Request(request))) => {
                    let Ok(place) = tx.reserve().await else {
                        break 'outer AirPlayError::Closed;
                    };
                    // Queued under the lock, so that a flush comes after all that was handled.
                    let mut commands = lock(&commands);
                    let (reply, follow) = commands.handle(&request);
                    place.send(EventJob::Reply(reply, follow));
                }
                Ok(Some(Message::Response(_))) => {}
                Ok(None) => break,
                Err(error) => break 'outer error.into(),
            }
        }
    };
    report(&fatal, "event", error);
}

async fn write_reply(
    wr: &mut OwnedWriteHalf,
    sealer: Option<&mut Sealer>,
    bytes: Vec<u8>,
) -> Result<(), AirPlayError> {
    let out = match sealer {
        Some(sealer) => sealer.seal(&bytes)?,
        None => bytes,
    };
    wr.write_all(&out).await?;
    Ok(())
}

async fn event_writer(
    mut wr: OwnedWriteHalf,
    mut rx: mpsc::Receiver<EventJob>,
    mut sealer: Option<Sealer>,
    events: mpsc::Sender<CarEvent>,
    fatal: mpsc::Sender<AirPlayError>,
) {
    // After an error nothing more is written, but what was read still counts.
    let mut broken = false;
    while let Some(job) = rx.recv().await {
        let (bytes, follow) = match job {
            EventJob::Reply(bytes, follow) => (bytes, follow),
            EventJob::Flush(done) => {
                let _ = done.send(());
                continue;
            }
        };
        if !broken && let Err(error) = write_reply(&mut wr, sealer.as_mut(), bytes).await {
            report(&fatal, "event", error);
            broken = true;
        }
        // Reply first, follow-up second (spec 03 §9.3).
        if let Some(event) = follow
            && events.try_send(event).is_err()
        {
            tracing::warn!("car event queue full; a command's follow-up was dropped");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::media::DisplayInfo;
    use tokio::net::TcpListener;

    async fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (client, server) = tokio::join!(TcpStream::connect(addr), listener.accept());
        (client.expect("connect"), server.expect("accept").0)
    }

    async fn read_request(stream: &mut TcpStream, parser: &mut Parser) -> Request {
        loop {
            if let Some(Message::Request(request)) = parser.next_message().expect("parse") {
                return request;
            }
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.expect("read");
            assert!(n > 0, "peer closed");
            parser.push(&buf[..n]);
        }
    }

    #[tokio::test]
    async fn replies_are_matched_by_cseq_and_late_ones_are_stashed() {
        let (client, mut car) = pair().await;
        let (fatal_tx, mut fatal_rx) = mpsc::channel(4);
        let ctl = Control::spawn(client, "AirPlay/566.25.21".into(), false, fatal_tx);
        let first = ctl.send(Request::new("GET", "/a", 0)).expect("send");
        let second = ctl.send(Request::new("GET", "/b", 0)).expect("send");
        let mut parser = Parser::default();
        let a = read_request(&mut car, &mut parser).await;
        let b = read_request(&mut car, &mut parser).await;
        assert_eq!(a.user_agent.as_deref(), Some("AirPlay/566.25.21"));
        assert_eq!((a.cseq, b.cseq), (Some(first.cseq), Some(second.cseq)));
        // Answer out of order: each waiter still gets its own reply.
        car.write_all(&encode_response(201, "B", b.cseq, None, &[]))
            .await
            .expect("write");
        car.write_all(&encode_response(200, "A", a.cseq, None, &[]))
            .await
            .expect("write");
        let wait = Duration::from_secs(2);
        assert_eq!(first.wait(&ctl, wait, "a").await.expect("a").status, 200);
        assert_eq!(second.wait(&ctl, wait, "b").await.expect("b").status, 201);

        // A reply that misses its deadline is collected from the stash.
        let slow = ctl.send(Request::new("SETUP", "/", 0)).expect("send");
        let cseq = slow.cseq;
        let request = read_request(&mut car, &mut parser).await;
        let result = slow.wait(&ctl, Duration::from_millis(50), "slow").await;
        assert!(matches!(result, Err(AirPlayError::Timeout("slow"))));
        assert!(
            ctl.late_reply(cseq, Duration::from_millis(30))
                .await
                .is_none()
        );
        car.write_all(&encode_response(200, "OK", request.cseq, None, &[]))
            .await
            .expect("write");
        let late = ctl.late_reply(cseq, wait).await.expect("late reply");
        assert_eq!(late.cseq(), Some(cseq));
        assert!(fatal_rx.try_recv().is_err());

        // EOF ends every waiter at once and is reported as fatal.
        let hanging = ctl.send(Request::new("GET", "/c", 0)).expect("send");
        // Read first: closing with unread data would be a reset, not an EOF.
        let _ = read_request(&mut car, &mut parser).await;
        drop(car);
        let result = hanging.wait(&ctl, wait, "c").await;
        assert!(matches!(result, Err(AirPlayError::Closed)));
        let fatal = timeout(wait, fatal_rx.recv()).await.expect("fatal in time");
        assert!(matches!(fatal, Some(AirPlayError::Closed)));
        assert!(matches!(
            ctl.send(Request::new("GET", "/d", 0)),
            Err(AirPlayError::Closed)
        ));
    }

    #[tokio::test]
    async fn close_ends_the_connection_for_every_holder() {
        let (client, mut car) = pair().await;
        let (fatal_tx, _fatal_rx) = mpsc::channel(4);
        let ctl = Arc::new(Control::spawn(client, "x".into(), false, fatal_tx));
        // An audio helper that still waits for its SETUP reply.
        let helper = Arc::clone(&ctl);
        let pending = helper.send(Request::new("SETUP", "/", 0)).expect("send");
        let waiting = tokio::spawn(async move {
            let wait = Duration::from_secs(60);
            pending.wait(&helper, wait, "audio SETUP").await
        });
        let _ = read_request(&mut car, &mut Parser::default()).await;
        ctl.close();
        let limit = Duration::from_secs(5);
        let result = timeout(limit, waiting).await.expect("ends").expect("join");
        assert!(matches!(result, Err(AirPlayError::Closed)));
        assert!(ctl.send(Request::new("SETUP", "/", 0)).is_err());
        let mut buf = [0u8; 16];
        let read = timeout(limit, car.read(&mut buf)).await.expect("closed");
        assert!(matches!(read, Ok(0) | Err(_)));
    }

    #[tokio::test]
    async fn what_was_read_reaches_the_session_when_the_reply_cannot_be_written() {
        let (phone, _car) = pair().await;
        let (_rd, mut wr) = phone.into_split();
        wr.shutdown().await.expect("shutdown");
        let (jobs, rx) = mpsc::channel(4);
        let (events, mut heard) = mpsc::channel(4);
        let (fatal, mut fatal_rx) = mpsc::channel(4);
        for event in [CarEvent::Siri(2), CarEvent::Siri(3)] {
            let job = EventJob::Reply(vec![1], Some(event));
            jobs.send(job).await.expect("queued");
        }
        drop(jobs);
        event_writer(wr, rx, None, events, fatal).await;
        assert_eq!(heard.recv().await, Some(CarEvent::Siri(2)));
        assert_eq!(heard.recv().await, Some(CarEvent::Siri(3)));
        assert!(fatal_rx.recv().await.is_some());
        assert!(fatal_rx.recv().await.is_none(), "told once");
    }

    #[tokio::test]
    async fn the_end_of_a_session_waits_for_what_was_read_and_still_answers() {
        let (phone, mut car) = pair().await;
        let (events, mut heard) = mpsc::channel(4);
        let (fatal, _fatal_rx) = mpsc::channel(4);
        let (commands, _) = commands();
        let hid = Arc::clone(&commands.hid);
        let descriptor = crate::testing::TOUCH_DESCRIPTOR;
        lock(&hid).register("touch", descriptor).expect("parse");
        let channel = EventChannel::spawn(phone, None, commands, events, fatal);
        // On this one thread the writer has not run when the end comes.
        let job = EventJob::Reply(vec![], Some(CarEvent::Siri(3)));
        channel.tx.try_send(job).expect("queued");
        channel.finish_inputs().await;
        assert_eq!(heard.try_recv(), Ok(CarEvent::Siri(3)));
        // The finger that comes now is answered, and nobody has to lift it.
        let touch = Value::dict([
            ("type", Value::text("hidSendReport")),
            ("uuid", Value::text("touch")),
            ("hidReport", Value::Data(vec![1, 0, 64, 0, 64])),
        ]);
        let bytes = command(&touch).encode(false);
        car.write_all(&bytes).await.expect("write");
        let mut buf = [0u8; 512];
        let n = timeout(Duration::from_secs(5), car.read(&mut buf))
            .await
            .expect("answered")
            .expect("read");
        assert_eq!(status_of(&buf[..n]), 200);
        assert!(heard.try_recv().is_err());
        assert!(lock(&hid).release_all(1).is_empty());
    }

    fn commands() -> (CarCommands, Arc<Mutex<ModesArbiter>>) {
        let arbiter = Arc::new(Mutex::new(ModesArbiter::new(false)));
        let hid = Arc::new(Mutex::new(HidDecoder::new(DisplayInfo::new(800, 480, 30))));
        (
            CarCommands::new(Arc::clone(&arbiter), hid, FirstContact::disabled()),
            arbiter,
        )
    }

    fn command(value: &Value) -> Request {
        let mut request = Request::new("POST", "/command", 7);
        request.body = bplist::encode(value).expect("encode");
        request
    }

    fn status_of(reply: &[u8]) -> u16 {
        let mut parser = Parser::default();
        parser.push(reply);
        match parser.next_message().expect("parse") {
            Some(Message::Response(r)) => {
                assert_eq!(r.cseq(), Some(7));
                r.status
            }
            other => panic!("expected a response, got {other:?}"),
        }
    }

    #[test]
    fn request_siri_reads_params_then_top_level_and_always_answers_200() {
        let (mut commands, _) = commands();
        let nested = Value::dict([
            ("type", Value::text("requestSiri")),
            ("params", Value::dict([("siriAction", Value::Int(2))])),
        ]);
        let (reply, follow) = commands.handle(&command(&nested));
        assert_eq!(status_of(&reply), 200);
        assert_eq!(follow, Some(CarEvent::Siri(2)));
        let flat = Value::dict([
            ("type", Value::text("requestSiri")),
            ("siriAction", Value::Int(3)),
        ]);
        assert_eq!(commands.handle(&command(&flat)).1, Some(CarEvent::Siri(3)));
        // Unknown action values and a missing action still get 200.
        let odd = Value::dict([
            ("type", Value::text("requestSiri")),
            ("params", Value::dict([("siriAction", Value::Int(99))])),
        ]);
        let (reply, follow) = commands.handle(&command(&odd));
        assert_eq!(status_of(&reply), 200);
        assert_eq!(follow, Some(CarEvent::Siri(99)));
        let none = Value::dict([("type", Value::text("requestSiri"))]);
        let (reply, follow) = commands.handle(&command(&none));
        assert_eq!(status_of(&reply), 200);
        assert_eq!(follow, None);
    }

    #[test]
    fn change_modes_reply_carries_the_state_and_asks_for_modes_changed() {
        let (mut commands, arbiter) = commands();
        let take_screen = Value::dict([
            ("type", Value::text("changeModes")),
            (
                "params",
                Value::dict([(
                    "resources",
                    Value::Array(vec![Value::dict([
                        ("resourceID", Value::Int(1)),
                        ("transferType", Value::Int(3)),
                    ])]),
                )]),
            ),
        ]);
        let (reply, follow) = commands.handle(&command(&take_screen));
        let mut parser = Parser::default();
        parser.push(&reply);
        let Some(Message::Response(response)) = parser.next_message().expect("parse") else {
            panic!("no response");
        };
        assert_eq!(response.status, 200);
        let body = bplist::decode(&response.body).expect("plist reply");
        assert_eq!(body.dict_i64("status"), Some(0));
        assert!(body.get("params").is_some());
        assert_eq!(
            follow,
            Some(CarEvent::Modes {
                mentions: true,
                screen_was_cars: false,
                audio_was_cars: false,
                cancelled: Vec::new(),
            })
        );
        assert!(lock(&arbiter).screen_held_by_car());
        // Nothing mentioned: answered, but no modesChanged is owed.
        let idle = Value::dict([
            ("type", Value::text("changeModes")),
            ("params", Value::dict([("reasonStr", Value::text("hello"))])),
        ]);
        let (_, follow) = commands.handle(&command(&idle));
        assert_eq!(
            follow,
            Some(CarEvent::Modes {
                mentions: false,
                screen_was_cars: true,
                audio_was_cars: false,
                cancelled: Vec::new(),
            })
        );
    }

    #[test]
    fn empty_and_unreadable_bodies_get_400_and_unknown_types_200() {
        let (mut commands, _) = commands();
        let empty = Request::new("POST", "/command", 7);
        assert_eq!(status_of(&commands.handle(&empty).0), 400);
        let mut garbage = Request::new("POST", "/command", 7);
        garbage.body = b"not a plist".to_vec();
        assert_eq!(status_of(&commands.handle(&garbage).0), 400);
        let unknown = Value::dict([("type", Value::text("performHapticFeedback"))]);
        let (reply, follow) = commands.handle(&command(&unknown));
        assert_eq!(status_of(&reply), 200);
        assert_eq!(follow, None);
        let night = Value::dict([
            ("type", Value::text("setNightMode")),
            ("params", Value::dict([("nightMode", Value::text("1"))])),
        ]);
        assert_eq!(
            commands.handle(&command(&night)).1,
            Some(CarEvent::NightMode(true))
        );
    }
}
