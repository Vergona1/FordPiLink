//! One CarPlay session on one link (spec 03 §5, §11, §12): bootstrap, steady
//! state and teardown. Every failure ends the session; nothing here panics on
//! car input.
//!
//! The steady-state loop never waits on the network: RTSP round trips run in
//! the channel tasks, screen writes in the screen writer, audio in its own
//! task. So touch input and encoder frames are never held up by a slow reply.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use carlink_core::config::link::{CarPlayConfig, SecurityProfile};
use carlink_core::error::{ServiceError, ServiceResult};
use carlink_core::event::{CoreEvent, LinkPhase, LinkStatus};
use carlink_core::input::{Button, InputEvent, SiriAction, TouchPhase, VoiceTrigger};
use carlink_core::media::{AudioStreamKind, DisplayInfo, EncodedVideo, Rect, VideoRequest};
use carlink_core::shutdown::{Shutdown, ShutdownHandle};
use carlink_core::time::mono_ms;
use carlink_core::transport::NetLink;
use carlink_core::vehicle::CarInfo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until, timeout, timeout_at};

use crate::audio::{AudioFormatEntry, parse_audio_formats};
use crate::audio_task::{
    self, AudioCmd, AudioContext, duplex_format, ephemeral_bind, random_stream_id, socket_for,
};
use crate::bplist::Value;
use crate::channel::{
    CAR_EVENT_QUEUE, CarCommands, CarEvent, Control, EventChannel, PAIRING, Peek, Pending,
    command_request, decode_body, indices, plist_request, report,
};
use crate::discovery::{DialTarget, mac_text};
use crate::first_contact::{self, FirstContact};
use crate::hid::HidDecoder;
use crate::modes::{Entity, ModesArbiter};
use crate::pairing::{
    Identity, PairSetup, PairVerify, PairedCar, PairingError, PairingStore, VerifiedSession,
    control_keys, data_stream_keys, event_keys, hex, pair_setup_m1, tlv_decode, tlv_error,
};
use crate::rtsp::{Request, Response};
use crate::screen::{ScreenCipher, ScreenPacketizer, keepalive_packet, opcode};
use crate::timing;
use crate::voice::VoiceButton;
use crate::{AirPlayError, Command, Ports, VIEW_AREA_LIMIT};

/// Screen stream type in the `streams` descriptor (spec 03 §7.4).
const STREAM_TYPE_SCREEN: i64 = 110;
/// Secondary (instrument cluster) display type (spec 03 §5.7).
const DISPLAY_TYPE_SECONDARY: i64 = 111;
/// An unanswered `/feedback`, or a silent control channel, ends the session
/// after this long. Spec 03 §11.6 counts three misses, but a car that answers
/// one request after another holds the reply back for as long as an audio
/// SETUP takes it, and 3.2 s were seen for one.
const FEEDBACK_PATIENCE_MS: u64 = 10_000;
/// From here on a slow `/feedback` is worth a line.
const FEEDBACK_SLOW_MS: u64 = 3_000;
/// A screen write blocked this long ends the session (spec 03 §11.6).
const SCREEN_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// TCP connect limit (spec 03 §5.2 steps 1 and 8).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Reply limit of the bootstrap requests: SETUP, /info, RECORD, screen SETUP
/// and TEARDOWN, pair-verify. The Jaguar took 3.2 s for one SETUP and answers
/// the screen SETUP only after its time sync.
const BOOT_WAIT: Duration = Duration::from_secs(10);
/// Reply limit of each pair-setup POST: the car computes SRP-3072.
const PAIR_SETUP_WAIT: Duration = Duration::from_secs(30);
/// Budget of the whole goodbye sequence (spec 03 §12 Closing).
const TEARDOWN_BUDGET: Duration = Duration::from_millis(500);

/// How a session ended.
#[derive(Debug)]
pub(crate) enum End {
    /// The daemon is shutting down.
    Shutdown,
    /// The USB host phase ended.
    LinkGone,
    /// The session failed; the caller backs off and retries.
    Failed(AirPlayError),
}

/// What [`run`] reports to the service loop.
#[derive(Debug)]
pub(crate) struct Finished {
    /// Why it ended.
    pub(crate) end: End,
    /// `true` when the session reached `Streaming`.
    pub(crate) streamed: bool,
    /// The last step that worked.
    pub(crate) reached: String,
}

/// The security profile in force (spec 03 §5.1). Every cipher of the session
/// is derived from this one value.
#[derive(Clone)]
enum Profile {
    /// Profile A: plaintext channels, zero-key AES-CTR screen, plain RTP.
    Plain,
    /// Profile B: everything keyed from the pair-verify secret.
    Paired { shared: [u8; 32] },
}

impl std::fmt::Debug for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the secret.
        f.write_str(match self {
            Self::Plain => "Plain",
            Self::Paired { .. } => "Paired",
        })
    }
}

impl Profile {
    fn secret(&self) -> Option<[u8; 32]> {
        match self {
            Self::Plain => None,
            Self::Paired { shared } => Some(*shared),
        }
    }

    fn screen_cipher(&self, stream_id: u64) -> ScreenCipher {
        match self {
            // No unencrypted screen mode exists: `et = 1` is AES-CTR with a
            // zero session key, keyed by the advertised id (spec 03 §8.3).
            Self::Plain => ScreenCipher::AesCtr {
                session_key: [0u8; 16],
                stream_id,
            },
            Self::Paired { shared } => ScreenCipher::ChaCha {
                key: data_stream_keys(shared, stream_id).0,
            },
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs blocking work (file I/O, SRP big-number math) off the reactor.
async fn blocking<T, F>(work: F) -> Result<T, AirPlayError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| AirPlayError::Protocol(format!("background task failed: {e}")))
}

// ---------------------------------------------------------------------------
// /info
// ---------------------------------------------------------------------------

/// What the session keeps from `/info` (spec 03 §5.6, §5.7).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InfoDigest {
    /// Our screen, in the view area the car starts with.
    pub(crate) display: DisplayInfo,
    views: ViewAreas,
    pub(crate) display_uuid: String,
    pub(crate) car: CarInfo,
    pub(crate) formats: Vec<AudioFormatEntry>,
    /// `keepAliveSendStatsAsBody`: screen keepalives use opcode 5.
    pub(crate) keepalive_stats: bool,
    pub(crate) night_mode: Option<bool>,
    /// `/info.modes` asks for MainScreen Take with `takeConstraint 100`.
    pub(crate) screen_take_anytime: bool,
    /// `(uuid, descriptor)` of each HID device.
    pub(crate) hid: Vec<(String, Vec<u8>)>,
}

fn dim(value: Option<i64>) -> Option<u32> {
    value.and_then(|v| u32::try_from(v).ok()).filter(|v| *v > 0)
}

/// The display to drive (spec 03 §5.7): among the displays that are not
/// secondary (type 111), the one with `viewAreas`, else the largest.
fn choose_display(displays: &[Value]) -> Option<&Value> {
    let usable = |d: &&Value| {
        dim(d.dict_i64("widthPixels")).is_some() && dim(d.dict_i64("heightPixels")).is_some()
    };
    let primary: Vec<&Value> = displays
        .iter()
        .filter(|d| d.dict_i64("type") != Some(DISPLAY_TYPE_SECONDARY))
        .filter(usable)
        .collect();
    if primary.len() <= 1 {
        return primary.first().copied();
    }
    let area = |d: &Value| {
        u64::from(dim(d.dict_i64("widthPixels")).unwrap_or(0))
            * u64::from(dim(d.dict_i64("heightPixels")).unwrap_or(0))
    };
    primary
        .iter()
        .find(|d| d.dict_array("viewAreas").is_some_and(|v| !v.is_empty()))
        .copied()
        .or_else(|| primary.iter().copied().max_by_key(|d| area(d)))
}

fn rect_of(area: &Value) -> Option<Rect> {
    let get = |key: &str| {
        area.dict_i64(key)
            .and_then(|v| u32::try_from(v.max(0)).ok())
    };
    let rect = Rect {
        x: get("originXPixels")?,
        y: get("originYPixels")?,
        width: get("widthPixels")?,
        height: get("heightPixels")?,
    };
    (rect.width > 0 && rect.height > 0).then_some(rect)
}

/// One entry of `viewAreas`, in stream pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ViewArea {
    rect: Rect,
    safe: Option<Rect>,
    /// `viewAreaTransitionControl`: the driver may leave this area on our screen. Without
    /// the key `adjacentViewAreas` alone decides.
    transition: Option<bool>,
}

fn inside(r: &Rect, outer: &Rect) -> bool {
    r.x >= outer.x
        && r.y >= outer.y
        && r.x.saturating_add(r.width) <= outer.x.saturating_add(outer.width)
        && r.y.saturating_add(r.height) <= outer.y.saturating_add(outer.height)
}

/// The even part of the stream `whole` that `area` covers, when we can use it.
fn usable_rect(whole: &DisplayInfo, area: &ViewArea) -> Option<Rect> {
    let rect = Rect {
        x: area.rect.x & !1,
        y: area.rect.y & !1,
        width: area.rect.width & !1,
        height: area.rect.height & !1,
    };
    (rect.width > 0 && rect.height > 0 && inside(&rect, &whole.safe_area)).then_some(rect)
}

/// Our screen when the car shows it in `area` of the stream `whole`.
fn display_in(whole: DisplayInfo, area: ViewArea) -> DisplayInfo {
    let Some(rect) = usable_rect(&whole, &area) else {
        tracing::warn!(?area, "unusable view area");
        return whole;
    };
    let mut display = DisplayInfo::new(rect.width, rect.height, whole.max_fps);
    let part =
        |mm: u32, of: u32, all: u32| (u64::from(mm) * u64::from(of) / u64::from(all.max(1))) as u32;
    display.width_mm = part(whole.width_mm, rect.width, whole.width_px);
    display.height_mm = part(whole.height_mm, rect.height, whole.height_px);
    if let Some(safe) = area.safe.filter(|safe| inside(safe, &rect)) {
        display.safe_area = Rect {
            x: safe.x - rect.x,
            y: safe.y - rect.y,
            ..safe
        };
    }
    if rect != whole.safe_area {
        display.stream = Some(Rect {
            x: rect.x,
            y: rect.y,
            width: whole.width_px,
            height: whole.height_px,
        });
    }
    display
}

/// The parts of the stream the car may show our screen in, and the one it shows now.
#[derive(Debug, Clone, PartialEq)]
struct ViewAreas {
    /// The whole stream.
    whole: DisplayInfo,
    areas: Vec<Option<ViewArea>>,
    current: usize,
    /// `adjacentViewAreas`: where the driver may switch to.
    adjacent: Vec<usize>,
    /// We asked for view areas and the car named some.
    negotiated: bool,
}

impl ViewAreas {
    fn area(&self, index: usize) -> Option<ViewArea> {
        self.areas.get(index).copied().flatten()
    }

    fn rect(&self, index: usize) -> Option<Rect> {
        usable_rect(&self.whole, &self.area(index)?)
    }

    /// Our screen in the current area.
    fn display(&self) -> DisplayInfo {
        let mut display = match self.area(self.current) {
            Some(area) => display_in(self.whole, area),
            None => self.whole,
        };
        display.largest = (0..self.areas.len())
            .filter_map(|i| self.rect(i))
            .map(|r| (r.width, r.height))
            .max_by_key(|(w, h)| u64::from(*w) * u64::from(*h));
        display.other_area = self.other().and_then(|i| u8::try_from(i).ok());
        display
    }

    /// The area the driver may switch to.
    fn other(&self) -> Option<usize> {
        let here = self.area(self.current)?;
        if !self.negotiated || here.transition == Some(false) {
            return None;
        }
        self.adjacent
            .iter()
            .copied()
            .find(|i| *i != self.current && self.rect(*i).is_some())
    }

    /// The car shows the area `index` from now on. `false` when it named no such area.
    fn switch(&mut self, index: usize, adjacent: Option<Vec<usize>>) -> bool {
        if self.area(index).is_none() {
            return false;
        }
        match adjacent {
            Some(list) => self.adjacent = list,
            // Without a new list the way that was open is open in the other direction.
            None => {
                if let Some(way) = self.adjacent.iter_mut().find(|i| **i == index) {
                    *way = self.current;
                }
            }
        }
        self.current = index;
        true
    }

    /// The part of the stream our screen fills, for the VideoConfig. Once view areas are
    /// negotiated the car needs it also when it is the whole stream.
    fn in_stream(&self, display: &DisplayInfo) -> Option<Rect> {
        if display.stream.is_none() && !self.negotiated {
            return None;
        }
        let (x, y) = display.stream_corner();
        Some(Rect {
            x,
            y,
            width: display.width_px,
            height: display.height_px,
        })
    }
}

/// After this many failed sessions in a row we do without view areas.
const MAX_AREA_FAILURES: u32 = 2;

/// A plist value as short text for `CarInfo.extra`.
fn text_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Int(i) => i.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Real(r) => r.to_string(),
        Value::Data(d) => format!("<{} bytes>", d.len()),
        Value::Array(items) => items.iter().map(text_of).collect::<Vec<_>>().join(", "),
        Value::Dict(map) => format!("<dict of {}>", map.len()),
    }
}

/// Reads `/info`. Tolerant of string-typed numbers and missing optional keys;
/// only a missing usable display is an error. `asked`: we offered the feature
/// `viewAreas` in this session.
pub(crate) fn digest_info(
    info: &Value,
    cfg: &CarPlayConfig,
    asked: bool,
) -> Result<InfoDigest, AirPlayError> {
    let displays = info.dict_array("displays").unwrap_or(&[]);
    let chosen = choose_display(displays).ok_or(AirPlayError::Protocol(
        "car offered no usable display".into(),
    ))?;
    let offered_w = dim(chosen.dict_i64("widthPixels")).unwrap_or(0);
    let offered_h = dim(chosen.dict_i64("heightPixels")).unwrap_or(0);
    let mut width = cfg
        .video
        .force_width
        .filter(|w| *w > 0)
        .unwrap_or(offered_w);
    let mut height = cfg
        .video
        .force_height
        .filter(|h| *h > 0)
        .unwrap_or(offered_h);
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        tracing::warn!(width, height, "odd display size rounded down to even");
        width &= !1;
        height &= !1;
    }
    if width == 0 || height == 0 {
        return Err(AirPlayError::Protocol("car display has no size".into()));
    }
    let car_fps = dim(chosen.dict_i64("maxFPS")).unwrap_or(30);
    let fps = car_fps.min(cfg.video.max_fps.max(1)).clamp(1, 120);
    let mut whole = DisplayInfo::new(width, height, fps);
    if let Some(mm) = dim(chosen.dict_i64("widthPhysical")) {
        whole.width_mm = mm;
    }
    if let Some(mm) = dim(chosen.dict_i64("heightPhysical")) {
        whole.height_mm = mm;
    }
    // We draw in the view area the car shows, important controls in its safe area. An
    // entry we cannot read keeps its place, because the car names them by index.
    let forced = (width, height) != (offered_w & !1, offered_h & !1);
    let named = chosen.dict_array("viewAreas").unwrap_or(&[]);
    let transition = chosen.dict_bool("viewAreaTransitionControl");
    let areas: Vec<Option<ViewArea>> = named
        .iter()
        .filter(|_| !forced)
        .map(|area| {
            Some(ViewArea {
                rect: rect_of(area)?,
                safe: area.get("safeArea").and_then(rect_of),
                transition: area.dict_bool("viewAreaTransitionControl").or(transition),
            })
        })
        .collect();
    let index = chosen
        .dict_i64("initialViewArea")
        .and_then(|i| usize::try_from(i).ok())
        .unwrap_or(0);
    let adjacent = chosen.dict_array("adjacentViewAreas").map(indices);
    tracing::info!(width, height, ?areas, index, ?adjacent, "screen of the car");
    let views = ViewAreas {
        whole,
        current: if index < areas.len() { index } else { 0 },
        areas,
        adjacent: adjacent.unwrap_or_default(),
        negotiated: asked && !named.is_empty(),
    };
    let display_uuid = match chosen.dict_str("uuid") {
        Some(uuid) => uuid.to_owned(),
        None => {
            tracing::warn!("the chosen display has no uuid; sending an empty one");
            String::new()
        }
    };

    let text = |key: &str| info.dict_str(key).map(str::to_owned);
    let mut extra = BTreeMap::new();
    for key in [
        "features",
        "statusFlags",
        "OSInfo",
        "bluetoothIDs",
        "extendedFeatures",
        "limitedUI",
    ] {
        if let Some(value) = info.get(key) {
            let text = match value {
                // Bit masks may use all 64 bits.
                Value::Int(mask) if *mask < 0 => mask.cast_unsigned().to_string(),
                other => text_of(other),
            };
            extra.insert(key.to_owned(), text);
        }
    }
    let car = CarInfo {
        name: text("name"),
        manufacturer: text("manufacturer"),
        model: text("model"),
        firmware: text("firmwareRevision"),
        hardware: text("hardwareRevision"),
        serial: text("deviceID"),
        source_version: text("sourceVersion"),
        right_hand_drive: info.dict_bool("rightHandDrive"),
        extra,
    };

    let screen_take_anytime = info
        .get("modes")
        .and_then(|m| m.dict_array("resources"))
        .unwrap_or(&[])
        .iter()
        .any(|r| {
            r.dict_i64("resourceID") == Some(1)
                && r.dict_i64("transferType") == Some(1)
                && r.dict_i64("takeConstraint") == Some(100)
        });
    let hid = info
        .dict_array("hidDevices")
        .unwrap_or(&[])
        .iter()
        .filter_map(|d| {
            Some((
                d.dict_str("uuid")?.to_owned(),
                d.dict_data("hidDescriptor")?.to_vec(),
            ))
        })
        .collect();
    Ok(InfoDigest {
        display: views.display(),
        views,
        display_uuid,
        car,
        formats: parse_audio_formats(info.dict_array("audioFormats")),
        keepalive_stats: info.dict_bool("keepAliveSendStatsAsBody").unwrap_or(false),
        night_mode: info.dict_bool("nightMode"),
        screen_take_anytime,
        hid,
    })
}

// ---------------------------------------------------------------------------
// Bootstrap
// ---------------------------------------------------------------------------

/// A helper task that ends with its owner, on every way out of a session.
struct TaskGuard(JoinHandle<()>);

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One control connection and the channel its tasks report fatal errors on.
struct Conn {
    ctl: Arc<Control>,
    fatal_tx: mpsc::Sender<AirPlayError>,
    fatal_rx: mpsc::Receiver<AirPlayError>,
}

/// The screen data connection: a writer fed by a bounded queue, and a reader
/// that only watches for EOF.
struct ScreenLink {
    tx: mpsc::Sender<Vec<u8>>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl Drop for ScreenLink {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

async fn screen_writer(
    mut wr: OwnedWriteHalf,
    mut rx: mpsc::Receiver<Vec<u8>>,
    fatal: mpsc::Sender<AirPlayError>,
) {
    while let Some(packet) = rx.recv().await {
        let error = match timeout(SCREEN_WRITE_TIMEOUT, wr.write_all(&packet)).await {
            Ok(Ok(())) => continue,
            Ok(Err(error)) => error.into(),
            Err(_) => AirPlayError::Timeout("screen write"),
        };
        report(&fatal, "screen", error);
        return;
    }
}

async fn screen_reader(mut rd: OwnedReadHalf, fatal: mpsc::Sender<AirPlayError>) {
    let mut buf = [0u8; 256];
    loop {
        match rd.read(&mut buf).await {
            Ok(0) => {
                report(&fatal, "screen", AirPlayError::Closed);
                return;
            }
            // The car sends nothing on this socket; ignore what it might.
            Ok(_) => {}
            Err(error) => {
                report(&fatal, "screen", error.into());
                return;
            }
        }
    }
}

/// Everything known before the first byte is sent.
struct Boot<'a> {
    ports: &'a mut Ports,
    cfg: CarPlayConfig,
    mac: [u8; 6],
    ifindex: u32,
    addr: IpAddr,
    port: u16,
    car_key: String,
    attempt: u32,
    first: FirstContact,
    timing_port: u16,
}

/// A session that reached `Streaming`.
struct Live<'a> {
    ports: &'a mut Ports,
    cfg: CarPlayConfig,
    ctl: Arc<Control>,
    fatal_rx: mpsc::Receiver<AirPlayError>,
    arbiter: Arc<Mutex<ModesArbiter>>,
    voice: VoiceButton,
    hid: Arc<Mutex<HidDecoder>>,
    car_events: mpsc::Receiver<CarEvent>,
    events: EventChannel,
    screen: Option<ScreenLink>,
    packetizer: ScreenPacketizer,
    display_uuid: String,
    keepalive_stats: bool,
    keepalive: Option<TaskGuard>,
    audio: mpsc::Sender<AudioCmd>,
    audio_task: TaskGuard,
    /// The `/feedback` on its way and when it was sent.
    feedback: Option<(Pending, u64)>,
    feedback_slow: bool,
    screen_paused: bool,
    display: DisplayInfo,
    views: ViewAreas,
    view_request: Option<ViewRequest>,
    /// The header of the first VideoConfig is in the log.
    header_logged: bool,
}

/// A `requestViewArea` the car has not followed yet.
struct ViewRequest {
    area: u8,
    /// Its reply, until that is here.
    answer: Option<Pending>,
    /// The car follows until then or not at all.
    until: Instant,
    /// Who asked.
    reply: oneshot::Sender<ServiceResult<()>>,
}

/// What came of a [`ViewRequest`].
enum ViewNews {
    Answer(Response),
    /// The time is over.
    Silence,
    /// The connection is gone.
    Closed,
}

/// The next news of the request, never without one. Safe to cancel.
async fn view_news(request: &mut Option<ViewRequest>) -> ViewNews {
    let Some(request) = request else {
        return std::future::pending().await;
    };
    let Some(answer) = &mut request.answer else {
        sleep_until(request.until).await;
        return ViewNews::Silence;
    };
    match timeout_at(request.until, answer.reply()).await {
        Ok(Some(reply)) => ViewNews::Answer(reply),
        Ok(None) => ViewNews::Closed,
        Err(_) => ViewNews::Silence,
    }
}

/// Runs one session towards `target`. Returns when it ends for any reason.
pub(crate) async fn run(
    ports: &mut Ports,
    net: &NetLink,
    target: &DialTarget,
    attempt: u32,
    ended: &mut watch::Receiver<bool>,
    shutdown: &mut Shutdown,
) -> Finished {
    let cfg = ports.config.carplay.clone();
    let car_key = target
        .car_id
        .clone()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| target.addr.to_string());
    let first = FirstContact::open(
        cfg.first_contact_dump,
        &ports.config.general.log_dir,
        &car_key,
    );
    if let Some(record) = &target.record {
        first.section(
            "_airplay._tcp record (TXT and SRV port)",
            &record.describe(),
        );
    }
    first.section(
        "dial",
        &format!("{} port {} ({:?})", target.addr, target.port, target.source),
    );

    // Bound before any SETUP: the car pings this socket for time, and its
    // screen SETUP hangs until that worked (spec 03 §5.2 step 0).
    let (stop_timing, timing_shutdown) = ShutdownHandle::new();
    let timing_socket = match UdpSocket::bind(ephemeral_bind(target.addr)).await {
        Ok(socket) => socket,
        Err(error) => {
            return Finished {
                end: End::Failed(error.into()),
                streamed: false,
                reached: first.reached(),
            };
        }
    };
    let timing_port = timing_socket.local_addr().map(|a| a.port()).unwrap_or(0);
    let timing_task = TaskGuard(tokio::spawn(async move {
        if let Err(error) = timing::serve(timing_socket, timing_shutdown).await {
            tracing::warn!(%error, "timing responder stopped");
        }
    }));

    let log = first.clone();
    let boot = Boot {
        ports,
        cfg,
        mac: net.mac,
        ifindex: net.ifindex,
        addr: target.addr,
        port: target.port,
        car_key,
        attempt,
        first,
        timing_port,
    };
    boot.publish_link(LinkPhase::Connecting, None);
    let shared = Arc::clone(&boot.ports.shared);
    let events = boot.ports.events.clone();
    let video_requests = boot.ports.video_requests.clone();

    // Bootstrap can be interrupted by shutdown or the end of the link.
    let booted = tokio::select! {
        () = shutdown.wait() => Err(End::Shutdown),
        () = wait_ended(ended) => Err(End::LinkGone),
        live = boot.bootstrap() => live.map_err(End::Failed),
    };
    let finished = match booted {
        Ok(mut live) => {
            live.catch_up();
            let end = live.steady_state(ended, shutdown).await;
            shared.streaming.store(false, Ordering::SeqCst);
            let graceful = !matches!(end, End::Failed(_));
            live.close(graceful).await;
            Finished {
                end,
                streamed: true,
                reached: log.reached(),
            }
        }
        Err(end) => Finished {
            end,
            streamed: false,
            reached: log.reached(),
        },
    };
    if let End::Failed(error) = &finished.end {
        log.failed(&error.to_string());
    }
    match (&finished.end, finished.streamed) {
        (_, true) => shared.area_failures.store(0, Ordering::Relaxed),
        (End::Failed(_), false) => {
            shared.area_failures.fetch_add(1, Ordering::Relaxed);
        }
        _ => {}
    }
    // Local cleanup, whatever happened (spec 03 §12 Closing).
    stop_timing.trigger();
    drop(timing_task);
    shared.streaming.store(false, Ordering::SeqCst);
    shared.end_session();
    let _ = video_requests.try_send(VideoRequest::Stop);
    events.publish(CoreEvent::ScreenOwned(false));
    finished
}

impl<'a> Boot<'a> {
    fn publish_link(&self, phase: LinkPhase, detail: Option<String>) {
        self.ports.events.publish(CoreEvent::Link(LinkStatus {
            phase,
            detail,
            attempt: self.attempt,
        }));
    }

    fn wants_view_areas(&self) -> bool {
        let failures = self.ports.shared.area_failures.load(Ordering::Relaxed);
        self.cfg.view_areas && failures < MAX_AREA_FAILURES
    }

    async fn connect(&self) -> Result<Conn, AirPlayError> {
        let target = socket_for(self.addr, self.ifindex, self.port);
        let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(target))
            .await
            .map_err(|_| AirPlayError::Timeout("TCP connect"))??;
        stream.set_nodelay(true)?;
        let (fatal_tx, fatal_rx) = mpsc::channel(8);
        let ctl = Arc::new(Control::spawn(
            stream,
            self.cfg.identity.user_agent.clone(),
            self.cfg.always_content_length,
            fatal_tx.clone(),
        ));
        Ok(Conn {
            ctl,
            fatal_tx,
            fatal_rx,
        })
    }

    /// Steps 2 to 6 of spec 03 §5.2: finds the profile the car accepts and
    /// leaves the first SETUP answered on the returned connection.
    async fn establish(&self) -> Result<(Conn, Profile, Value), AirPlayError> {
        let store_path = self.cfg.pairing_store_path.clone();
        let key = self.car_key.clone();
        let stored = blocking(move || PairingStore::load(&store_path).get(&key).is_some()).await?;
        let mut conn = Some(self.connect().await?);
        self.first.step("TCP connect");
        if stored {
            // A car we paired with: straight to pair-verify (step 2).
            tracing::info!("stored pairing found; pair-verify");
            let paired = conn.take().ok_or(AirPlayError::Closed)?;
            let result = match self.homekit(&paired).await {
                Ok(shared) => self
                    .first_setup(&paired, false)
                    .await
                    .map(|reply| (Profile::Paired { shared }, reply)),
                Err(error) => Err(error),
            };
            match result {
                Ok((profile, reply)) => return Ok((paired, profile, reply)),
                // The car may have been reset or replaced since: go through
                // the configured profiles as for a car we never met.
                Err(error) => {
                    tracing::warn!(%error, "the stored pairing no longer works; trying every profile");
                }
            }
        }
        let order = if self.cfg.security_order.is_empty() {
            vec![SecurityProfile::None, SecurityProfile::HomeKit]
        } else {
            self.cfg.security_order.clone()
        };
        let mut last = AirPlayError::Protocol("no security profile configured".into());
        for profile in order {
            // A receiver that refused a SETUP may stop serving that socket:
            // every further attempt gets a new connection (step 4).
            let attempt_conn = match conn.take() {
                Some(conn) => conn,
                None => {
                    let conn = self.connect().await?;
                    self.first.step("TCP reconnect");
                    conn
                }
            };
            let result = match profile {
                SecurityProfile::None => self
                    .first_setup(&attempt_conn, true)
                    .await
                    .map(|reply| (Profile::Plain, reply)),
                SecurityProfile::HomeKit => match self.homekit(&attempt_conn).await {
                    Ok(shared) => self
                        .first_setup(&attempt_conn, false)
                        .await
                        .map(|reply| (Profile::Paired { shared }, reply)),
                    Err(error) => Err(error),
                },
            };
            match result {
                Ok((chosen, reply)) => {
                    tracing::info!(profile = ?chosen, "security profile accepted");
                    return Ok((attempt_conn, chosen, reply));
                }
                Err(error) => {
                    tracing::warn!(?profile, %error, "security profile not accepted by the car");
                    drop(attempt_conn);
                    last = error;
                }
            }
        }
        Err(last)
    }

    /// `SETUP /setup` (spec 03 §5.3). `unpaired` adds `et = 1` (profile A);
    /// profile B omits the key.
    async fn first_setup(&self, conn: &Conn, unpaired: bool) -> Result<Value, AirPlayError> {
        let id = &self.cfg.identity;
        let device_id = mac_text(&self.mac);
        let mut body = vec![
            ("deviceID", Value::text(device_id.clone())),
            ("macAddress", Value::text(device_id)),
            ("name", Value::text(id.name.clone())),
            ("model", Value::text(id.model.clone())),
            ("osName", Value::text("iPhone OS")),
            ("osVersion", Value::text(id.os_version.clone())),
            ("osBuildVersion", Value::text(id.os_build.clone())),
            ("sourceVersion", Value::text(id.source_version.clone())),
            (
                "sessionUUID",
                Value::text(uuid::Uuid::new_v4().to_string().to_uppercase()),
            ),
            (
                "sessionCorrelationUUID",
                Value::text(uuid::Uuid::new_v4().to_string().to_uppercase()),
            ),
            ("timingPort", Value::Int(i64::from(self.timing_port))),
            ("statsCollectionEnabled", Value::Bool(false)),
            ("updateSessionRequest", Value::Bool(false)),
            ("keepAliveLowPower", Value::Bool(true)),
            ("isScreenMirroringSession", Value::Bool(false)),
            (
                "features",
                Value::Array(if self.wants_view_areas() {
                    vec![Value::text("viewAreas")]
                } else {
                    Vec::new()
                }),
            ),
        ];
        if unpaired {
            body.push(("et", Value::Int(1)));
        }
        let request = plist_request("SETUP", &self.cfg.setup_path, Some(&Value::dict(body)))?;
        let reply = conn.ctl.request(request, BOOT_WAIT, "SETUP /setup").await?;
        let title = format!(
            "first SETUP reply ({}): status {}",
            if unpaired { "et = 1" } else { "paired, no et" },
            reply.status
        );
        let decoded = decode_body(&reply);
        match &decoded {
            Ok(value) => self.first.plist(&title, value),
            Err(_) => self.first.section(
                &title,
                &format!("body: {}", first_contact::hex(&reply.body)),
            ),
        }
        self.first.step("SETUP /setup");
        if !reply.is_success() {
            let body = decoded
                .map(|v| crate::bplist::pretty(&v))
                .unwrap_or_else(|_| first_contact::hex(&reply.body));
            tracing::warn!(status = reply.status, unpaired, %body, "the car refused SETUP");
            return Err(AirPlayError::Refused("SETUP /setup", reply.status));
        }
        let value = decoded?;
        let enabled = value
            .dict_array("enabledFeatures")
            .map(|list| list.iter().map(text_of).collect::<Vec<_>>().join(", "));
        tracing::info!(enabled_features = ?enabled, unpaired, "SETUP accepted");
        Ok(value)
    }

    /// One pairing exchange: POST a TLV8 body, get the decoded TLV8 reply.
    async fn pairing_post(
        &self,
        conn: &Conn,
        path: &str,
        body: Vec<u8>,
        verify: bool,
        wait: Duration,
    ) -> Result<Vec<(u8, Vec<u8>)>, AirPlayError> {
        let mut request = Request::new("POST", path, 0);
        request
            .headers
            .push(("X-Apple-HKP".to_owned(), "2".to_owned()));
        if verify {
            request
                .headers
                .push(("X-Apple-PD".to_owned(), "1".to_owned()));
        }
        request.content_type = Some(PAIRING.to_owned());
        request.body = body;
        let reply = conn.ctl.request(request, wait, "pairing").await?;
        if !reply.is_success() {
            return Err(AirPlayError::Refused("pairing", reply.status));
        }
        Ok(tlv_decode(&reply.body)?)
    }

    /// Step 5 and the first half of 6: pair-verify with the stored key;
    /// without one, or when the car rejects it, pair-setup and verify again.
    /// On return the control channel is encrypted.
    async fn homekit(&self, conn: &Conn) -> Result<[u8; 32], AirPlayError> {
        let identity_path = self.cfg.identity.identity_path.clone();
        let identity = Arc::new(blocking(move || Identity::load_or_create(&identity_path)).await?);
        let store_path = self.cfg.pairing_store_path.clone();
        let mut store = blocking(move || PairingStore::load(&store_path)).await?;
        let verified = match store.get(&self.car_key).cloned() {
            Some(car) => match self.verify(conn, &identity, &car).await {
                Ok(verified) => verified,
                Err(error) => {
                    // Only a failed proof says the key is dead. A busy car
                    // gets time; a storage or network error keeps the key.
                    let forget = matches!(&error, AirPlayError::Pairing(e) if e.forgets_pairing());
                    let again = match &error {
                        AirPlayError::Pairing(
                            PairingError::Store(_) | PairingError::BadSrpValue,
                        ) => false,
                        AirPlayError::Pairing(e) => !e.is_temporary(),
                        AirPlayError::Refused("pairing", _) => true,
                        _ => false,
                    };
                    if !again {
                        tracing::warn!(%error, "pair-verify failed; the stored key is kept");
                        return Err(error);
                    }
                    tracing::warn!(%error, forget, "pair-verify with the stored key failed; pairing again");
                    if forget {
                        let key = self.car_key.clone();
                        store = blocking(move || {
                            let mut store = store;
                            store.forget(&key);
                            store
                        })
                        .await?;
                    }
                    self.pair_again(conn, &identity, store).await?
                }
            },
            None => self.pair_again(conn, &identity, store).await?,
        };
        self.first.step("pairing");
        let (write, read) = control_keys(&verified.shared);
        conn.ctl.secure(write, read)?;
        Ok(verified.shared)
    }

    async fn pair_again(
        &self,
        conn: &Conn,
        identity: &Arc<Identity>,
        store: PairingStore,
    ) -> Result<VerifiedSession, AirPlayError> {
        let car = self.pair_setup(conn, identity, store).await?;
        self.verify(conn, identity, &car).await
    }

    /// pair-setup, unless a refused one was too short ago.
    async fn pair_setup(
        &self,
        conn: &Conn,
        identity: &Arc<Identity>,
        store: PairingStore,
    ) -> Result<PairedCar, AirPlayError> {
        let gate = &self.ports.shared.pairing;
        if let Some(ms) = lock(gate).remaining_ms(mono_ms()) {
            return Err(AirPlayError::Protocol(format!(
                "pair-setup was refused before; the next one is in {} s",
                ms.div_ceil(1_000)
            )));
        }
        let result = self.pair_setup_now(conn, identity, store).await;
        match &result {
            Ok(_) => lock(gate).succeeded(),
            Err(error @ (AirPlayError::Pairing(_) | AirPlayError::Refused(..))) => {
                // A plain HTTP refusal is no judged try either: the car may
                // still be starting.
                let busy = matches!(
                    error,
                    AirPlayError::Pairing(PairingError::Refused(6 | 7)) | AirPlayError::Refused(..)
                );
                let pause_ms = lock(gate).failed(busy, mono_ms());
                tracing::warn!(%error, pause_s = pause_ms / 1_000, "pair-setup failed; pausing before the next one");
            }
            Err(_) => {}
        }
        result
    }

    /// pair-setup M1 to M6 (spec 03 §6.2). The SRP math runs off the reactor.
    async fn pair_setup_now(
        &self,
        conn: &Conn,
        identity: &Arc<Identity>,
        mut store: PairingStore,
    ) -> Result<PairedCar, AirPlayError> {
        tracing::info!("pair-setup with the car");
        let pin = self.cfg.pairing_pin.clone();
        let mut setup = blocking(move || PairSetup::new(&pin)).await?;
        let m2 = self
            .pairing_post(conn, "/pair-setup", pair_setup_m1(), false, PAIR_SETUP_WAIT)
            .await?;
        let (returned, m3) = blocking(move || {
            let m3 = setup.on_m2(&m2);
            (setup, m3)
        })
        .await?;
        setup = returned;
        let m4 = self
            .pairing_post(conn, "/pair-setup", m3?, false, PAIR_SETUP_WAIT)
            .await?;
        let signer = Arc::clone(identity);
        let (setup, m5) = blocking(move || {
            let m5 = setup.on_m4(&m4, &signer);
            (setup, m5)
        })
        .await?;
        let m6 = self
            .pairing_post(conn, "/pair-setup", m5?, false, PAIR_SETUP_WAIT)
            .await?;
        let outcome = setup.on_m6(&m6)?;
        let car = PairedCar {
            accessory_id: outcome.accessory_id,
            public_key: hex(&outcome.accessory_key),
        };
        let key = self.car_key.clone();
        let stored = car.clone();
        blocking(move || store.put(&key, stored)).await?;
        Ok(car)
    }

    /// pair-verify M1 to M4 (spec 03 §6.3).
    async fn verify(
        &self,
        conn: &Conn,
        identity: &Identity,
        car: &PairedCar,
    ) -> Result<VerifiedSession, AirPlayError> {
        let pv = PairVerify::new();
        let m2 = self
            .pairing_post(conn, "/pair-verify", pv.m1(), true, BOOT_WAIT)
            .await?;
        if let Some(code) = tlv_error(&m2) {
            return Err(AirPlayError::Pairing(PairingError::Refused(code)));
        }
        let verified = pv.on_m2(&m2, identity, car)?;
        let m4 = self
            .pairing_post(conn, "/pair-verify", verified.m3.clone(), true, BOOT_WAIT)
            .await?;
        if let Some(code) = tlv_error(&m4) {
            return Err(AirPlayError::Pairing(PairingError::Refused(code)));
        }
        Ok(verified)
    }

    /// `modesChanged` during bootstrap: queued under the arbiter lock, then
    /// awaited. A non-2xx reply is an error for the caller to judge.
    async fn post_modes_wait(
        &self,
        ctl: &Control,
        arbiter: &Mutex<ModesArbiter>,
        build: impl FnOnce(&mut ModesArbiter) -> Option<Value>,
    ) -> Result<(), AirPlayError> {
        let pending = {
            let mut guard = lock(arbiter);
            match build(&mut guard) {
                Some(envelope) => Some(ctl.send(command_request(&envelope)?)?),
                None => None,
            }
        };
        if let Some(pending) = pending {
            let reply = pending.wait(ctl, BOOT_WAIT, "modesChanged").await?;
            if !reply.is_success() {
                return Err(AirPlayError::Refused("modesChanged", reply.status));
            }
        }
        Ok(())
    }

    async fn screen_sync(
        &self,
        ctl: &Control,
        arbiter: &Mutex<ModesArbiter>,
    ) -> Result<(), AirPlayError> {
        self.post_modes_wait(ctl, arbiter, |a| Some(a.give_screen_to_car()))
            .await?;
        self.post_modes_wait(ctl, arbiter, |a| a.take_screen_back())
            .await
    }

    /// Steps 0 to 12 of spec 03 §5.2.
    async fn bootstrap(self) -> Result<Live<'a>, AirPlayError> {
        let (conn, profile, setup) = self.establish().await?;
        let Conn {
            ctl,
            fatal_tx,
            fatal_rx,
        } = conn;
        let port_of = |key: &str| {
            setup
                .dict_i64(key)
                .and_then(|p| u16::try_from(p).ok())
                .filter(|p| *p != 0)
        };
        let event_port = port_of("eventPort")
            .ok_or(AirPlayError::Protocol("SETUP reply lacks eventPort".into()))?;
        let keepalive_port = port_of("keepAlivePort");

        // 7. GET /info with an empty dict as body.
        let empty = Value::dict(Vec::<(String, Value)>::new());
        let info = ctl
            .plist("GET", "/info", Some(&empty), BOOT_WAIT, "GET /info")
            .await?;
        self.first.plist("/info", &info);
        self.first.step("GET /info");
        let digest = digest_info(&info, &self.cfg, self.wants_view_areas())?;
        for entry in &digest.formats {
            tracing::info!(
                stream_type = entry.stream_type,
                audio_type = entry.audio_type.as_deref().unwrap_or("-"),
                input_formats = format_args!("{:#x}", entry.input_mask),
                output_formats = format_args!("{:#x}", entry.output_mask),
                "car audio format entry"
            );
        }
        let display = digest.display;
        let mut hid = HidDecoder::new(display);
        for (uuid, descriptor) in &digest.hid {
            match hid.register(uuid, descriptor) {
                Ok(summary) => {
                    tracing::info!(%uuid, ?summary, "car HID device");
                    self.first.section(
                        &format!("hidDescriptor {uuid}"),
                        &format!("{}\n{summary:?}", first_contact::hex(descriptor)),
                    );
                }
                Err(error) => {
                    tracing::warn!(%uuid, %error, "car HID descriptor rejected");
                    self.first.section(
                        &format!("hidDescriptor {uuid} (rejected: {error})"),
                        &first_contact::hex(descriptor),
                    );
                }
            }
        }
        let shared = &self.ports.shared;
        shared.set_car(Some(digest.car.clone()));
        self.ports.vehicle.set_car_info(digest.car.clone());
        shared.set_display(Some(display));
        shared.speech_ok.store(
            duplex_format(&digest.formats, &self.cfg, AudioStreamKind::Speech, None).is_some(),
            Ordering::SeqCst,
        );
        shared.telephony_ok.store(
            duplex_format(&digest.formats, &self.cfg, AudioStreamKind::Telephony, None).is_some(),
            Ordering::SeqCst,
        );
        self.ports.events.publish(CoreEvent::Display(display));
        if let Some(night) = digest.night_mode {
            self.ports.events.publish(CoreEvent::NightMode(night));
        }

        // The modes state of this session starts from what the daemon wants.
        let mut arbiter = ModesArbiter::from_config(&self.cfg.voice);
        if shared.phone_call() {
            let _ = arbiter.begin_phone_call();
        }
        if shared.turn_by_turn() {
            let _ = arbiter.set_turn_by_turn(true);
        }
        let arbiter = Arc::new(Mutex::new(arbiter));
        let hid = Arc::new(Mutex::new(hid));

        // 8. The event channel, encrypted with the Events keys in profile B.
        let stream = timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect(socket_for(self.addr, self.ifindex, event_port)),
        )
        .await
        .map_err(|_| AirPlayError::Timeout("event channel connect"))??;
        stream.set_nodelay(true)?;
        let (car_tx, car_events) = mpsc::channel(CAR_EVENT_QUEUE);
        let events = EventChannel::spawn(
            stream,
            profile.secret().map(|shared| event_keys(&shared)),
            CarCommands::new(Arc::clone(&arbiter), Arc::clone(&hid), self.first.clone()),
            car_tx,
            fatal_tx.clone(),
        );
        self.first.step("event channel");

        // 9. UDP keepalive when the car gave a port.
        let keepalive = match keepalive_port {
            Some(port) => Some(self.start_keepalive(port).await?),
            None => None,
        };
        self.publish_link(LinkPhase::Negotiated, None);

        // 10 to 12, in the configured order.
        if self.cfg.record_before_streams {
            self.record(&ctl).await?;
        }
        let mut announced = false;
        if self.cfg.initial_screen_sync && digest.screen_take_anytime {
            // Show the car a transfer to the phone, so it switches its
            // display to CarPlay by itself (spec 03 §9.4).
            tracing::info!("initial screen sync: MainScreen 2/2, then 1/1");
            match self.screen_sync(&ctl, &arbiter).await {
                Ok(()) => announced = true,
                Err(AirPlayError::Closed) => return Err(AirPlayError::Closed),
                Err(error) => {
                    // Not every car may take it; the plain message must do.
                    tracing::warn!(%error, "initial screen sync failed; going on without it");
                    // The screen is the phone's again.
                    let _ = lock(&arbiter).take_screen_back();
                }
            }
        }
        if !announced {
            self.post_modes_wait(&ctl, &arbiter, |a| Some(a.modes_changed()))
                .await?;
        }
        self.first.step("modesChanged");

        let sid = random_stream_id();
        let descriptor = Value::dict(vec![
            ("type", Value::Int(STREAM_TYPE_SCREEN)),
            (
                "streamConnectionID",
                Value::Int(i64::try_from(sid).unwrap_or(1)),
            ),
            (
                "latencyMs",
                Value::Int(i64::from(self.cfg.video.latency_ms)),
            ),
            ("uuid", Value::text(digest.display_uuid.clone())),
        ]);
        let body = Value::dict(vec![("streams", Value::Array(vec![descriptor]))]);
        let reply = ctl
            .plist("SETUP", "/", Some(&body), BOOT_WAIT, "screen SETUP")
            .await?;
        let data_port = reply
            .dict_array("streams")
            .unwrap_or(&[])
            .iter()
            .find(|s| s.dict_i64("type") == Some(STREAM_TYPE_SCREEN))
            .and_then(|s| s.dict_i64("dataPort"))
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p != 0)
            .ok_or(AirPlayError::Protocol("screen SETUP refused".into()))?;
        self.first.step("screen SETUP");
        let stream = timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect(socket_for(self.addr, self.ifindex, data_port)),
        )
        .await
        .map_err(|_| AirPlayError::Timeout("screen connect"))??;
        stream.set_nodelay(true)?;
        let (rd, wr) = stream.into_split();
        // Room for a VideoConfig and a frame per queued encoder frame.
        let (screen_tx, screen_rx) = mpsc::channel(self.cfg.video.queue_frames.max(2) * 2 + 2);
        let screen = ScreenLink {
            tx: screen_tx,
            reader: tokio::spawn(screen_reader(rd, fatal_tx.clone())),
            writer: tokio::spawn(screen_writer(wr, screen_rx, fatal_tx.clone())),
        };
        if !self.cfg.record_before_streams {
            self.record(&ctl).await?;
        }
        // The paired-sender header variant only exists in profile B.
        let extended =
            self.cfg.video.extended_video_config && matches!(profile, Profile::Paired { .. });
        let (width, height) = display.stream_size();
        let mut packetizer =
            ScreenPacketizer::new(width, height, profile.screen_cipher(sid), extended);
        packetizer.set_view_area(digest.views.in_stream(&display));
        packetizer.request_keyframe();

        // 13. Audio, on its own task: it can never stall video.
        let (audio_tx, audio_rx) = mpsc::channel(32);
        let audio_task = TaskGuard(audio_task::spawn(
            AudioContext {
                cfg: self.cfg.clone(),
                ctl: Arc::clone(&ctl),
                arbiter: Arc::clone(&arbiter),
                events: self.ports.events.clone(),
                shared: Arc::clone(shared),
                formats: digest.formats.clone(),
                secret: profile.secret(),
                addr: self.addr,
                ifindex: self.ifindex,
            },
            Arc::clone(&self.ports.audio),
            audio_tx.clone(),
            audio_rx,
            self.ports.audio_runtime.as_ref(),
        ));
        shared.set_audio(Some(audio_tx.clone()));

        // What the encoder still had queued for the last session is from an
        // old stream, perhaps of another size: this one starts clean.
        while self.ports.video.try_recv().is_ok() {}
        let screen_ours = !lock(&arbiter).screen_held_by_car();
        let audio_is_cars = lock(&arbiter).sound_is_cars();
        shared.begin_sound(&self.ports.events, audio_is_cars);
        if self
            .ports
            .video_requests
            .try_send(VideoRequest::Start { display })
            .is_err()
        {
            tracing::warn!("video request queue full; the encoder was not started");
        }
        self.ports
            .events
            .publish(CoreEvent::ScreenOwned(screen_ours));
        self.first.step("streaming");
        // Set before the event: who hears it may use the handle at once.
        shared.streaming.store(true, Ordering::SeqCst);
        self.publish_link(LinkPhase::Streaming, None);
        let fps = display.max_fps;
        tracing::info!(profile = ?profile, width, height, fps, "CarPlay session streaming");
        let voice = VoiceButton::new(self.cfg.voice);
        Ok(Live {
            ports: self.ports,
            cfg: self.cfg,
            ctl,
            fatal_rx,
            arbiter,
            voice,
            hid,
            car_events,
            events,
            screen: Some(screen),
            packetizer,
            display_uuid: digest.display_uuid,
            keepalive_stats: digest.keepalive_stats,
            keepalive,
            audio: audio_tx,
            audio_task,
            feedback: None,
            feedback_slow: false,
            screen_paused: false,
            display,
            views: digest.views,
            view_request: None,
            header_logged: false,
        })
    }

    async fn record(&self, ctl: &Control) -> Result<(), AirPlayError> {
        ctl.plist("RECORD", "/", None, BOOT_WAIT, "RECORD").await?;
        self.first.step("RECORD");
        Ok(())
    }

    async fn start_keepalive(&self, port: u16) -> Result<TaskGuard, AirPlayError> {
        let socket = UdpSocket::bind(ephemeral_bind(self.addr)).await?;
        let to = socket_for(self.addr, self.ifindex, port);
        let period = Duration::from_millis(self.cfg.keepalive_interval_ms.max(1));
        Ok(TaskGuard(tokio::spawn(async move {
            let mut ticker = interval(period);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                // Four zero bytes; the car sends nothing back (spec 03 §11.5).
                if let Err(error) = socket.send_to(&[0u8; 4], to).await {
                    tracing::debug!(%error, "UDP keepalive failed");
                }
            }
        })))
    }
}

// ---------------------------------------------------------------------------
// Steady state
// ---------------------------------------------------------------------------

impl Live<'_> {
    async fn steady_state(
        &mut self,
        ended: &mut watch::Receiver<bool>,
        shutdown: &mut Shutdown,
    ) -> End {
        let mut feedback = interval(Duration::from_millis(self.cfg.feedback_interval_ms.max(1)));
        feedback.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let idle = Duration::from_millis(self.cfg.video.idle_frame_interval_ms.max(1));
        let mut keepalive = interval(idle);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let voice_due = self.voice.next_deadline();
            tokio::select! {
                () = shutdown.wait() => return End::Shutdown,
                () = wait_ended(ended) => return End::LinkGone,
                error = self.fatal_rx.recv() => {
                    // EOF or an error on any socket ends the session at once.
                    return End::Failed(error.unwrap_or(AirPlayError::Closed));
                }
                event = self.car_events.recv() => match event {
                    Some(event) => self.on_car_event(event),
                    None => return End::Failed(AirPlayError::Closed),
                },
                frame = self.ports.video.recv() => match frame {
                    Some(frame) => self.send_frame(&frame),
                    None => {
                        tracing::warn!("the video source is gone; ending the CarPlay session");
                        return End::Shutdown;
                    }
                },
                cmd = self.ports.commands.recv() => match cmd {
                    Some(cmd) => self.on_command(cmd),
                    None => return End::Shutdown,
                },
                news = view_news(&mut self.view_request) => self.on_view_news(news),
                _ = feedback.tick() => {
                    if let Err(error) = self.feedback_tick() {
                        return End::Failed(error);
                    }
                }
                _ = keepalive.tick() => {
                    // Skipped when the queue is busy: frames are flowing.
                    if let Some(screen) = &self.screen {
                        let _ = screen.tx.try_send(keepalive_packet(self.keepalive_stats));
                    }
                }
                () = sleep_voice(voice_due) => {
                    for trigger in self.voice.tick(mono_ms()) {
                        self.voice_trigger(trigger);
                    }
                }
            }
        }
    }

    /// Announces a call or guidance that started or ended while the session was
    /// being set up: until now the handle could only remember it. Later
    /// changes come as commands.
    fn catch_up(&mut self) {
        let (calling, guiding) = {
            let arbiter = lock(&self.arbiter);
            (
                arbiter.phone_call_active(),
                arbiter.state().turn_by_turn == Entity::Controller,
            )
        };
        let shared = &self.ports.shared;
        let (call, guidance) = (shared.phone_call(), shared.turn_by_turn());
        if call != calling {
            self.on_command(Command::PhoneCall(call));
        }
        if guidance != guiding {
            self.on_command(Command::TurnByTurn(guidance));
        }
    }

    /// `/feedback` every tick, one at a time. The session ends when a reply, or
    /// anything at all on the control channel, stays away for too long
    /// (spec 03 §11.6). A non-2xx reply is still a reply.
    fn feedback_tick(&mut self) -> Result<(), AirPlayError> {
        let now = mono_ms();
        if let Some((mut pending, sent_ms)) = self.feedback.take() {
            match pending.peek() {
                Peek::Ready(reply) => {
                    if !reply.is_success() {
                        tracing::debug!(status = reply.status, "/feedback refused");
                    }
                    self.feedback_slow = false;
                }
                Peek::Waiting => {
                    let waited_ms = now.saturating_sub(sent_ms);
                    if waited_ms >= FEEDBACK_PATIENCE_MS {
                        return Err(AirPlayError::Timeout("/feedback"));
                    }
                    if waited_ms >= FEEDBACK_SLOW_MS && !self.feedback_slow {
                        self.feedback_slow = true;
                        tracing::warn!(waited_ms, "the car is slow to answer /feedback");
                    }
                    self.feedback = Some((pending, sent_ms));
                }
                Peek::Closed => return Err(AirPlayError::Closed),
            }
        }
        let silence = now.saturating_sub(self.ctl.last_rx_ms());
        let limit = self
            .cfg
            .liveness_timeout_ms
            .max(self.cfg.feedback_interval_ms.saturating_mul(2))
            .max(FEEDBACK_PATIENCE_MS);
        if silence > limit {
            return Err(AirPlayError::Timeout("any reply on the control channel"));
        }
        if self.feedback.is_none() {
            let sent = self.ctl.send(Request::new("POST", "/feedback", 0))?;
            self.feedback = Some((sent, now));
        }
        Ok(())
    }

    /// Queues a `modesChanged` built from the arbiter, under its lock so the
    /// wire order equals the order of the state changes. The reply is only
    /// logged; nothing waits for it here.
    fn post_modes(&self, build: impl FnOnce(&mut ModesArbiter) -> Option<Value>) {
        let pending = {
            let mut arbiter = lock(&self.arbiter);
            let Some(envelope) = build(&mut arbiter) else {
                return;
            };
            if arbiter.voice_turn_active() {
                tracing::info!(state = ?arbiter.state(), "modesChanged during a voice turn");
            }
            command_request(&envelope).and_then(|request| self.ctl.send(request))
        };
        match pending {
            Ok(pending) => {
                let ctl = Arc::clone(&self.ctl);
                let wait = Duration::from_millis(self.cfg.request_timeout_ms.max(1));
                tokio::spawn(async move {
                    match pending.wait(&ctl, wait, "modesChanged").await {
                        Ok(reply) if reply.is_success() => {}
                        Ok(reply) => tracing::warn!(status = reply.status, "modesChanged refused"),
                        Err(error) => tracing::warn!(%error, "modesChanged not answered"),
                    }
                });
            }
            Err(error) => tracing::warn!(%error, "modesChanged not sent"),
        }
    }

    fn video_request(&self, request: VideoRequest) {
        if self.ports.video_requests.try_send(request).is_err() {
            tracing::debug!("video request queue full");
        }
    }

    fn input(&self, event: InputEvent) {
        if self.ports.input.try_send(event).is_err() {
            tracing::debug!("input queue full or closed; event dropped");
        }
    }

    fn audio(&self, cmd: AudioCmd) {
        if self.audio.try_send(cmd).is_err() {
            tracing::warn!("audio task not reachable");
        }
    }

    fn send_frame(&mut self, frame: &EncodedVideo) {
        let Some(screen) = &self.screen else {
            return;
        };
        // Checked before packetizing: a packet that was built must be sent,
        // or the car's frame counter (the ChaCha nonce) falls out of step.
        let room = screen.tx.capacity() >= 2;
        if !room && let EncodedVideo::Frame { keyframe, .. } = frame {
            if drop_needs_keyframe(self.packetizer.waiting_for_idr(), *keyframe) {
                tracing::warn!("screen queue full; dropping frames until the next IDR");
                self.video_request(VideoRequest::ForceKeyframe);
            }
            self.packetizer.request_keyframe();
            return;
        }
        let mut lost = false;
        for packet in self.packetizer.push(frame) {
            if !self.header_logged && packet.get(4) == Some(&opcode::VIDEO_CONFIG) {
                self.header_logged = true;
                let sizes = packet.get(16..48).map(hex);
                tracing::info!(bytes_16_to_48 = ?sizes, "header of the VideoConfig");
            }
            lost |= screen.tx.try_send(packet).is_err();
        }
        if lost {
            // Only a plaintext VideoConfig can land here; the next IDR
            // carries it again.
            self.force_keyframe();
        }
    }

    /// A voice trigger goes to the UI and the input layer, nothing else. The
    /// modes of a voice turn belong to the speech stream (`SpeechAudio`).
    fn voice_trigger(&self, trigger: VoiceTrigger) {
        tracing::info!(?trigger, "voice button");
        self.ports.events.publish(CoreEvent::Voice(trigger));
        self.input(InputEvent::Voice { trigger });
    }

    /// The lift and release reports of a car that is gone never come: nothing
    /// may stay pressed in the UI, and no push-to-talk may hang open.
    async fn release_inputs(&mut self) {
        self.events.finish_inputs().await;
        let now = mono_ms();
        // What is still queued comes first, so that no press lacks its release and no
        // finger its lift.
        while let Ok(event) = self.car_events.try_recv() {
            match event {
                CarEvent::Input(_) | CarEvent::Siri(_) => self.on_car_event(event),
                CarEvent::Modes { cancelled, .. } => {
                    self.on_car_event(CarEvent::Input(cancelled));
                }
                _ => {}
            }
        }
        let held = lock(&self.hid).release_all(now);
        self.on_car_event(CarEvent::Input(held));
        for trigger in self.voice.cancel(now) {
            self.voice_trigger(trigger);
        }
    }

    fn force_keyframe(&mut self) {
        self.packetizer.request_keyframe();
        self.video_request(VideoRequest::ForceKeyframe);
    }

    /// Follow-up of a car command; its reply is already on the wire.
    fn on_car_event(&mut self, event: CarEvent) {
        match event {
            CarEvent::Input(events) => {
                // Touches on a screen the car is using were already held back
                // by the decoder.
                if events.iter().any(by_hand) {
                    self.ports.shared.uses.fetch_add(1, Ordering::SeqCst);
                }
                for event in events {
                    match event {
                        InputEvent::Button(b) if b.button == Button::Voice => {
                            if self.cfg.voice.accept_hid_voice_usage {
                                for trigger in self.voice.on_hid_edge(b.pressed, mono_ms()) {
                                    self.voice_trigger(trigger);
                                }
                            }
                        }
                        other => self.input(other),
                    }
                }
            }
            CarEvent::Modes {
                mentions,
                screen_was_cars,
                audio_was_cars,
                cancelled,
            } => {
                for event in cancelled {
                    self.input(event);
                }
                if !mentions {
                    return;
                }
                // The reply alone does not settle it (spec 03 §9.3).
                self.post_modes(|a| Some(a.modes_changed()));
                let (screen_is_cars, audio_is_cars) = {
                    let arbiter = lock(&self.arbiter);
                    let sound = arbiter.sound_is_cars();
                    self.ports.shared.note_sound(&self.ports.events, sound);
                    (arbiter.screen_held_by_car(), arbiter.audio_held_by_car())
                };
                self.ports
                    .events
                    .publish(CoreEvent::ScreenOwned(!screen_is_cars));
                if screen_is_cars && !screen_was_cars {
                    self.screen_paused = true;
                    self.video_request(VideoRequest::Pause);
                } else if !screen_is_cars && screen_was_cars {
                    self.resume_screen();
                }
                if audio_is_cars && !audio_was_cars {
                    self.audio(AudioCmd::CarTookAudio);
                } else if !audio_is_cars && audio_was_cars {
                    // MainAudio is back: the audio task may set up again.
                    self.audio(AudioCmd::Replan);
                }
            }
            CarEvent::Siri(wire) => match SiriAction::from_wire(wire) {
                Some(action) => {
                    if action == SiriAction::ButtonDown {
                        self.ports.shared.uses.fetch_add(1, Ordering::SeqCst);
                    }
                    for trigger in self.voice.on_action(action, mono_ms()) {
                        self.voice_trigger(trigger);
                    }
                }
                None => tracing::info!(action = wire, "unknown siriAction ignored"),
            },
            CarEvent::RequestUi => self.take_screen_back(),
            CarEvent::ForceKeyFrame => self.force_keyframe(),
            CarEvent::NightMode(on) => {
                self.ports.events.publish(CoreEvent::NightMode(on));
            }
            CarEvent::ViewArea { index, adjacent } => self.use_area(index, adjacent),
        }
    }

    /// The car shows our screen in this part of the stream.
    fn use_area(&mut self, index: usize, adjacent: Option<Vec<usize>>) {
        if !self.views.switch(index, adjacent) {
            tracing::info!(index, "the car named no such view area");
            return;
        }
        self.show_area();
        // Told last, so that who asked finds the new size.
        if let Some(request) = self.view_request.take() {
            let _ = request.reply.send(Ok(()));
        }
    }

    fn show_area(&mut self) {
        let display = self.views.display();
        let old = std::mem::replace(&mut self.display, display);
        let same_place = DisplayInfo {
            other_area: old.other_area,
            ..display
        } == old;
        if same_place {
            if display != old {
                self.ports.shared.set_display(Some(display));
                self.ports.events.publish(CoreEvent::Display(display));
            }
            // The car waits for a VideoConfig after every update.
            self.force_keyframe();
            return;
        }
        tracing::info!(area = self.views.current, screen = ?self.display, "the car changed the size of our screen");
        // A finger that is down belongs to the old layout.
        let held = lock(&self.hid).release_all(mono_ms());
        self.on_car_event(CarEvent::Input(held));
        lock(&self.hid).set_display(display);
        self.ports.shared.set_display(Some(display));
        self.ports.events.publish(CoreEvent::Display(display));
        self.video_request(VideoRequest::Start { display });
        if self.screen_paused {
            self.video_request(VideoRequest::Pause);
        }
        self.packetizer
            .set_view_area(self.views.in_stream(&display));
        self.packetizer.request_keyframe();
    }

    /// Asks the car for the other view area. Nothing changes here before its
    /// `updateViewArea`.
    fn request_area(&mut self, reply: oneshot::Sender<ServiceResult<()>>) {
        if self.view_request.is_some() {
            // The same tap twice.
            let _ = reply.send(Ok(()));
            return;
        }
        let Some(area) = self.display.other_area else {
            let error = ServiceError::unavailable("the car offers no other size");
            let _ = reply.send(Err(error));
            return;
        };
        let params = Value::dict([
            ("uuid", Value::text(self.display_uuid.clone())),
            ("viewAreaIndex", Value::Int(i64::from(area))),
        ]);
        let envelope = Value::dict([("type", Value::text("requestViewArea")), ("params", params)]);
        match command_request(&envelope).and_then(|request| self.ctl.send(request)) {
            Ok(answer) => {
                tracing::info!(area, "requestViewArea");
                self.view_request = Some(ViewRequest {
                    area,
                    answer: Some(answer),
                    until: Instant::now() + VIEW_AREA_LIMIT,
                    reply,
                });
            }
            Err(error) => {
                tracing::warn!(%error, "requestViewArea not sent");
                let _ = reply.send(Err(ServiceError::unavailable("the car is not reachable")));
            }
        }
    }

    fn on_view_news(&mut self, news: ViewNews) {
        let Some(mut request) = self.view_request.take() else {
            return;
        };
        let area = request.area;
        let error = match news {
            ViewNews::Answer(reply) => {
                let status = decode_body(&reply).ok().and_then(|b| b.dict_i64("status"));
                tracing::info!(
                    area,
                    code = reply.status,
                    ?status,
                    "requestViewArea answered"
                );
                if reply.is_success() && status.unwrap_or(0) == 0 {
                    // Accepted; the update itself comes on the event channel.
                    request.answer = None;
                    self.view_request = Some(request);
                    return;
                }
                ServiceError::denied("the car refused")
            }
            ViewNews::Silence => {
                tracing::warn!(area, "no updateViewArea after requestViewArea");
                ServiceError::timeout("the car did not answer")
            }
            ViewNews::Closed => ServiceError::unavailable("the car is not reachable"),
        };
        let _ = request.reply.send(Err(error));
    }

    /// The screen is ours again: fresh VideoConfig and IDR (spec 03 §9.4).
    fn resume_screen(&mut self) {
        if self.screen_paused {
            self.screen_paused = false;
            self.video_request(VideoRequest::Resume);
        }
        self.force_keyframe();
    }

    /// Takes the screen back from the car (`requestUI`; spec 03 §9.5).
    fn take_screen_back(&mut self) {
        let was_cars = lock(&self.arbiter).screen_held_by_car();
        self.post_modes(ModesArbiter::take_screen_back);
        if was_cars {
            self.ports.events.publish(CoreEvent::ScreenOwned(true));
        }
        self.resume_screen();
    }

    fn on_command(&mut self, cmd: Command) {
        match cmd {
            Command::RequestUi { reply } => {
                self.take_screen_back();
                let _ = reply.send(self.screen.is_some());
            }
            Command::PhoneCall(active) => {
                self.post_modes(|a| {
                    if a.phone_call_active() == active {
                        return None;
                    }
                    Some(if active {
                        a.begin_phone_call()
                    } else {
                        a.end_phone_call()
                    })
                });
                if active {
                    // A call outranks the assistant (spec 07 §7.3).
                    self.audio(AudioCmd::PhoneCall);
                }
            }
            Command::TurnByTurn(active) => {
                self.post_modes(|a| Some(a.set_turn_by_turn(active)));
            }
            Command::RequestViewArea { reply } => self.request_area(reply),
        }
    }

    /// Closing (spec 03 §7.5, §12). `graceful` is false when a socket already
    /// failed: then nothing is said on the wire.
    async fn close(mut self, graceful: bool) {
        self.video_request(VideoRequest::Stop);
        self.release_inputs().await;
        self.ports.shared.set_audio(None);
        // The screen socket closes before its TEARDOWN is sent.
        self.screen = None;
        self.keepalive = None;
        // Ask the audio task which streams the car still has, and stop it.
        let (reply, open) = oneshot::channel();
        let asked = self.audio.try_send(AudioCmd::Shutdown { reply }).is_ok();
        let audio_streams = if asked {
            timeout(Duration::from_millis(200), open)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        self.audio_task.0.abort();
        if graceful {
            let goodbye = self.goodbye(&audio_streams);
            if timeout(TEARDOWN_BUDGET, goodbye).await.is_err() {
                tracing::debug!("the car did not finish the TEARDOWN sequence in time");
            }
        }
        // An audio helper may hold the control channel for as long as it waits
        // for a late reply; the socket closes now all the same. Dropping
        // `self` closes the event socket.
        self.ctl.close();
    }

    /// Screen TEARDOWN, each audio TEARDOWN, a final `modesChanged` that
    /// releases both resources, then a body-less `TEARDOWN /`. Errors are
    /// ignored: the car handles abrupt loss.
    async fn goodbye(&self, audio_streams: &[i64]) {
        let wait = TEARDOWN_BUDGET;
        let screen = Value::dict([(
            "streams",
            Value::Array(vec![Value::dict([
                ("type", Value::Int(STREAM_TYPE_SCREEN)),
                ("uuid", Value::text(self.display_uuid.clone())),
            ])]),
        )]);
        let _ = self
            .ctl
            .plist("TEARDOWN", "/", Some(&screen), wait, "screen TEARDOWN")
            .await;
        for stream_type in audio_streams {
            let body = crate::audio::teardown_body(*stream_type);
            let _ = self
                .ctl
                .plist("TEARDOWN", "/", Some(&body), wait, "audio TEARDOWN")
                .await;
        }
        let pending = {
            let mut arbiter = lock(&self.arbiter);
            command_request(&arbiter.release_all()).and_then(|request| self.ctl.send(request))
        };
        if let Ok(pending) = pending {
            let _ = pending.wait(&self.ctl, wait, "modesChanged").await;
        }
        let _: Result<Response, _> = self
            .ctl
            .request(Request::new("TEARDOWN", "/", 0), wait, "TEARDOWN")
            .await;
    }
}

/// A finger that came down, a press or a turn: the car does not send these by
/// itself, as it may do with releases.
fn by_hand(event: &InputEvent) -> bool {
    match event {
        InputEvent::Touch(touch) => touch.contacts.iter().any(|c| c.phase == TouchPhase::Down),
        InputEvent::Button(edge) => edge.pressed,
        InputEvent::Knob(knob) => (knob.rotate, knob.dx, knob.dy) != (0, 0, 0),
        InputEvent::Voice { .. } => true,
    }
}

/// Whether a frame dropped for lack of room calls for a new keyframe request:
/// the first one dropped, and every keyframe, since the encoder sends no other
/// one by itself (`carplay.video.keyframe_interval` 0).
fn drop_needs_keyframe(waiting_for_idr: bool, keyframe: bool) -> bool {
    keyframe || !waiting_for_idr
}

/// Sleeps until the voice button's next deadline, or forever when none is pending.
async fn sleep_voice(due: Option<u64>) {
    match due {
        Some(at) => {
            let wait = at.saturating_sub(mono_ms());
            sleep_until(Instant::now() + Duration::from_millis(wait)).await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Resolves when the link reports its USB host phase over, or the sender is gone.
pub(crate) async fn wait_ended(ended: &mut watch::Receiver<bool>) {
    loop {
        if *ended.borrow() {
            return;
        }
        if ended.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::config::Config;

    fn cfg() -> CarPlayConfig {
        Config::from_toml_str("").expect("defaults").carplay
    }

    #[test]
    fn only_what_a_hand_did_counts_as_use() {
        use carlink_core::input::{ButtonEvent, KnobEvent, TouchEvent};
        let touch = |phase| by_hand(&InputEvent::Touch(TouchEvent::single(0, 1, 1, phase, 0)));
        assert!(touch(TouchPhase::Down));
        assert!(!touch(TouchPhase::Up) && !touch(TouchPhase::Cancel));
        let press = |pressed| {
            by_hand(&InputEvent::Button(ButtonEvent {
                button: Button::Home,
                pressed,
                time_ms: 0,
            }))
        };
        assert!(press(true) && !press(false));
        let turn = |rotate| {
            by_hand(&InputEvent::Knob(KnobEvent {
                rotate,
                ..KnobEvent::default()
            }))
        };
        assert!(turn(-1) && !turn(0));
    }

    fn display(pairs: Vec<(&str, Value)>) -> Value {
        Value::dict(pairs)
    }

    #[test]
    fn display_choice_follows_the_spec() {
        let cluster = display(vec![
            ("type", Value::Int(111)),
            ("widthPixels", Value::Int(1920)),
            ("heightPixels", Value::Int(720)),
            ("uuid", Value::text("cluster")),
        ]);
        let small = display(vec![
            ("widthPixels", Value::Int(800)),
            ("heightPixels", Value::Int(480)),
            ("uuid", Value::text("small")),
        ]);
        let large = display(vec![
            ("widthPixels", Value::text("1200")),
            ("heightPixels", Value::Int(512)),
            ("maxFPS", Value::Int(60)),
            ("uuid", Value::text("large")),
        ]);
        let with_areas = display(vec![
            ("widthPixels", Value::Int(900)),
            ("heightPixels", Value::Int(500)),
            ("uuid", Value::text("areas")),
            ("initialViewArea", Value::Int(1)),
            (
                "viewAreas",
                Value::Array(vec![
                    Value::dict([
                        ("originXPixels", Value::Int(0)),
                        ("originYPixels", Value::Int(0)),
                        ("widthPixels", Value::Int(900)),
                        ("heightPixels", Value::Int(500)),
                    ]),
                    Value::dict([
                        ("originXPixels", Value::Int(100)),
                        ("originYPixels", Value::Int(0)),
                        ("widthPixels", Value::Int(800)),
                        ("heightPixels", Value::Int(500)),
                        (
                            "safeArea",
                            Value::dict([
                                ("originXPixels", Value::Int(120)),
                                ("originYPixels", Value::Int(10)),
                                ("widthPixels", Value::Int(760)),
                                ("heightPixels", Value::Int(480)),
                            ]),
                        ),
                    ]),
                ]),
            ),
        ]);
        let info = |displays: Vec<Value>| Value::dict([("displays", Value::Array(displays))]);
        // The first non-secondary display, even when a cluster is listed first.
        let d =
            digest_info(&info(vec![cluster.clone(), small.clone()]), &cfg(), true).expect("digest");
        assert_eq!(d.display_uuid, "small");
        // Several: the largest; maxFPS is capped by our own limit.
        let d =
            digest_info(&info(vec![small.clone(), large.clone()]), &cfg(), true).expect("digest");
        assert_eq!(d.display_uuid, "large");
        assert_eq!((d.display.width_px, d.display.height_px), (1200, 512));
        assert_eq!(d.display.max_fps, 30);
        // Several and one has view areas: that one, in the area it starts with.
        let d = digest_info(&info(vec![large, with_areas, small]), &cfg(), true).expect("digest");
        assert_eq!(d.display_uuid, "areas");
        assert_eq!(
            d.display.safe_area,
            Rect {
                x: 20,
                y: 10,
                width: 760,
                height: 480
            }
        );
        assert_eq!((d.display.width_px, d.display.height_px), (800, 500));
        assert_eq!(d.display.stream_size(), (900, 500));
        assert_eq!(d.display.stream_corner(), (100, 0));
        assert_eq!(d.display.largest, Some((900, 500)));
        assert_eq!(d.display.other_area, None, "the car names no way back");
        let mut views = d.views;
        assert!(views.switch(0, None));
        assert_eq!(
            views.display(),
            DisplayInfo {
                largest: Some((900, 500)),
                ..views.whole
            }
        );
        assert!(!views.switch(2, None));
        // Only a cluster display, or none: an error, not a panic.
        assert!(digest_info(&info(vec![cluster]), &cfg(), true).is_err());
        assert!(digest_info(&Value::dict(Vec::<(String, Value)>::new()), &cfg(), true).is_err());
    }

    /// A display 1920x886 with the two areas of a wide car; `keys` go beside them.
    fn two_areas(transition: [Option<bool>; 2], keys: Vec<(&str, Value)>) -> Value {
        let area = |(width, transition): (i64, Option<bool>)| {
            let mut area = vec![
                ("originXPixels", Value::Int(0)),
                ("originYPixels", Value::Int(2)),
                ("widthPixels", Value::Int(width)),
                ("heightPixels", Value::Int(882)),
            ];
            area.extend(transition.map(|on| ("viewAreaTransitionControl", Value::Bool(on))));
            Value::dict(area)
        };
        let areas = [1334, 1920].into_iter().zip(transition).map(area).collect();
        let mut screen = vec![
            ("widthPixels", Value::Int(1920)),
            ("heightPixels", Value::Int(886)),
            ("viewAreas", Value::Array(areas)),
        ];
        screen.extend(keys);
        Value::dict([("displays", Value::Array(vec![Value::dict(screen)]))])
    }

    fn adjacent(list: &[i64]) -> (&'static str, Value) {
        let list = list.iter().copied().map(Value::Int).collect();
        ("adjacentViewAreas", Value::Array(list))
    }

    #[test]
    fn the_other_area_is_offered_only_when_the_car_allows_it() {
        let offered = |transition, keys: Vec<(&str, Value)>| {
            let info = two_areas(transition, keys);
            digest_info(&info, &cfg(), true).expect("digest").display
        };
        let yes = [Some(true); 2];
        let display = offered(yes, vec![adjacent(&[1])]);
        assert_eq!(display.other_area, Some(1));
        assert_eq!((display.width_px, display.height_px), (1334, 882));
        assert_eq!(display.largest, Some((1920, 882)));
        // An older car leaves the permission out; the list alone counts.
        assert_eq!(offered([None; 2], vec![adjacent(&[1])]).other_area, Some(1));
        // The key may also stand at the display.
        let no = ("viewAreaTransitionControl", Value::Bool(false));
        for (transition, keys) in [
            (yes, vec![]),
            (yes, vec![adjacent(&[])]),
            (yes, vec![adjacent(&[0, 7])]),
            ([Some(false), Some(true)], vec![adjacent(&[1])]),
            ([None; 2], vec![adjacent(&[1]), no]),
        ] {
            assert_eq!(
                offered(transition, keys.clone()).other_area,
                None,
                "{keys:?}"
            );
        }
        // A session that did not ask for view areas offers nothing.
        let info = two_areas(yes, vec![adjacent(&[1])]);
        let d = digest_info(&info, &cfg(), false).expect("digest");
        assert_eq!(d.display.other_area, None);
    }

    #[test]
    fn every_update_renews_the_way_to_the_other_area() {
        let info = two_areas([Some(true); 2], vec![adjacent(&[1])]);
        let mut views = digest_info(&info, &cfg(), true).expect("digest").views;
        // Without a list the way back stays open.
        assert!(views.switch(1, None));
        assert_eq!(views.display().other_area, Some(0));
        assert!(views.switch(0, Some(vec![])));
        assert_eq!(views.display().other_area, None);
        assert!(views.switch(1, Some(vec![0])));
        assert_eq!(views.display().other_area, Some(0));
        assert!(views.switch(1, None), "the same area again");
        assert_eq!(views.display().other_area, Some(0));
    }

    #[test]
    fn an_area_as_large_as_the_stream_is_named_once_negotiated() {
        let info = Value::dict([(
            "displays",
            Value::Array(vec![display(vec![
                ("widthPixels", Value::Int(1920)),
                ("heightPixels", Value::Int(882)),
                (
                    "viewAreas",
                    Value::Array(vec![Value::dict([
                        ("originXPixels", Value::Int(0)),
                        ("originYPixels", Value::Int(0)),
                        ("widthPixels", Value::Int(1920)),
                        ("heightPixels", Value::Int(882)),
                    ])]),
                ),
            ])]),
        )]);
        let part = |asked| {
            let d = digest_info(&info, &cfg(), asked).expect("digest");
            d.views.in_stream(&d.display)
        };
        let all = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 882,
        };
        assert_eq!(part(true), Some(all));
        assert_eq!(part(false), None);
    }

    #[test]
    fn odd_sizes_are_rounded_down_and_forced_sizes_win() {
        let info = Value::dict([(
            "displays",
            Value::Array(vec![display(vec![
                ("widthPixels", Value::Int(1281)),
                ("heightPixels", Value::Int(721)),
                ("maxFPS", Value::Int(24)),
                ("uuid", Value::text("d")),
            ])]),
        )]);
        let d = digest_info(&info, &cfg(), true).expect("digest");
        assert_eq!((d.display.width_px, d.display.height_px), (1280, 720));
        assert_eq!(d.display.max_fps, 24);
        let mut forced = cfg();
        forced.video.force_width = Some(800);
        forced.video.force_height = Some(480);
        let d = digest_info(&info, &forced, true).expect("digest");
        assert_eq!((d.display.width_px, d.display.height_px), (800, 480));
    }

    #[test]
    fn info_fills_car_info_modes_and_keepalive_form() {
        let info = Value::dict([
            ("name", Value::text("CarPlay")),
            ("manufacturer", Value::text("Ford")),
            ("model", Value::text("SYNC4")),
            ("firmwareRevision", Value::text("1.2.3")),
            ("hardwareRevision", Value::text("B")),
            ("deviceID", Value::text("00:E0:4C:02:8A:67")),
            ("sourceVersion", Value::text("320.17")),
            ("rightHandDrive", Value::text("0")),
            ("features", Value::Int(0x1E)),
            ("statusFlags", Value::Int(4)),
            ("OSInfo", Value::text("Linux")),
            (
                "bluetoothIDs",
                Value::Array(vec![Value::text("AA:BB"), Value::text("CC:DD")]),
            ),
            (
                "extendedFeatures",
                Value::Array(vec![Value::text("vocoderInfo")]),
            ),
            ("limitedUI", Value::Bool(true)),
            ("keepAliveSendStatsAsBody", Value::Int(1)),
            ("nightMode", Value::Bool(true)),
            (
                "modes",
                Value::dict([(
                    "resources",
                    Value::Array(vec![Value::dict([
                        ("resourceID", Value::Int(1)),
                        ("transferType", Value::Int(1)),
                        ("takeConstraint", Value::text("100")),
                    ])]),
                )]),
            ),
            (
                "hidDevices",
                Value::Array(vec![
                    Value::dict([
                        ("uuid", Value::text("touch")),
                        ("hidDescriptor", Value::Data(vec![1, 2, 3])),
                    ]),
                    Value::dict([("uuid", Value::text("no descriptor"))]),
                ]),
            ),
            (
                "displays",
                Value::Array(vec![display(vec![
                    ("widthPixels", Value::Int(800)),
                    ("heightPixels", Value::Int(480)),
                    ("uuid", Value::text("d")),
                ])]),
            ),
        ]);
        let d = digest_info(&info, &cfg(), true).expect("digest");
        assert_eq!(d.car.manufacturer.as_deref(), Some("Ford"));
        assert_eq!(d.car.firmware.as_deref(), Some("1.2.3"));
        assert_eq!(d.car.hardware.as_deref(), Some("B"));
        assert_eq!(d.car.serial.as_deref(), Some("00:E0:4C:02:8A:67"));
        assert_eq!(d.car.right_hand_drive, Some(false));
        assert_eq!(d.car.extra.get("features").map(String::as_str), Some("30"));
        assert_eq!(
            d.car.extra.get("statusFlags").map(String::as_str),
            Some("4")
        );
        assert_eq!(d.car.extra.get("OSInfo").map(String::as_str), Some("Linux"));
        assert_eq!(
            d.car.extra.get("bluetoothIDs").map(String::as_str),
            Some("AA:BB, CC:DD")
        );
        assert_eq!(
            d.car.extra.get("extendedFeatures").map(String::as_str),
            Some("vocoderInfo")
        );
        assert_eq!(
            d.car.extra.get("limitedUI").map(String::as_str),
            Some("true")
        );
        assert!(d.keepalive_stats);
        assert_eq!(d.night_mode, Some(true));
        assert!(d.screen_take_anytime);
        assert_eq!(d.hid, vec![("touch".to_owned(), vec![1, 2, 3])]);
    }

    #[test]
    fn a_dropped_keyframe_is_requested_again() {
        assert!(drop_needs_keyframe(false, false), "the first dropped frame");
        assert!(!drop_needs_keyframe(true, false), "one request is enough");
        assert!(
            drop_needs_keyframe(true, true),
            "the requested IDR itself was lost: without a new request the picture stays frozen"
        );
    }

    #[test]
    fn profile_ciphers_and_debug_never_show_the_secret() {
        let plain = Profile::Plain;
        assert!(matches!(
            plain.screen_cipher(77),
            ScreenCipher::AesCtr {
                session_key: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                stream_id: 77
            }
        ));
        assert_eq!(plain.secret(), None);
        let paired = Profile::Paired { shared: [0xAB; 32] };
        let expected = data_stream_keys(&[0xAB; 32], 77).0;
        assert!(
            matches!(paired.screen_cipher(77), ScreenCipher::ChaCha { key } if key == expected)
        );
        assert_eq!(format!("{paired:?}"), "Paired");
    }

    #[test]
    fn a_feature_mask_with_the_top_bit_set_is_shown_unsigned() {
        let info = Value::dict([
            ("features", Value::Int(i64::MIN | 2)),
            (
                "displays",
                Value::Array(vec![Value::dict([
                    ("widthPixels", Value::Int(800)),
                    ("heightPixels", Value::Int(480)),
                ])]),
            ),
        ]);
        let d = digest_info(&info, &cfg(), true).expect("digest");
        assert_eq!(
            d.car.extra.get("features").map(String::as_str),
            Some("9223372036854775810")
        );
    }
}
