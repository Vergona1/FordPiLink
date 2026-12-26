//! In-process accessory ("FakeCar") for tests and bring-up without a truck.
//!
//! It speaks the car side of spec 03 over loopback: both security profiles
//! (an unpaired `SETUP` with `et = 1`, or pair-setup and pair-verify with
//! encrypted channels), `GET /info`, the event channel with commands sent
//! from the test, `RECORD`, `POST /command`, `POST /feedback`, the screen
//! stream (decrypted per §8.3), audio streams over UDP in both directions and
//! timing pings. What it sees is kept in [`Observed`], bounded, so it can also
//! run for hours behind `carlinkd --simulate`.
//!
//! It is a test double, not a receiver: one phone at a time, PCM only.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::AirPlayError;
use crate::audio::{AudioCipher, RtpPacketizer};
use crate::bplist::{self, Value};
use crate::crypto::{
    AesCtr, X25519Pair, aead_open, aead_seal, ed25519_from_seed, ed25519_public, ed25519_sign,
    ed25519_verify, nonce_from_counter, nonce_from_label, random_bytes, screen_aes_key_iv,
};
use crate::pairing::{
    SrpServer, accessory_sign_x, control_keys, controller_sign_x, data_stream_keys, event_keys,
    pair_setup_key, pair_verify_key, tlv, tlv_decode, tlv_encode, tlv_get,
};
use crate::rtsp::{Message, Opener, Parser, Request, Response, Sealer, encode_response};
use crate::screen::HEADER_LEN;

/// Something the car observed. Read from [`FakeCarHandle::reports`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CarReport {
    /// A control connection was accepted; the value counts them from 1.
    Connected(u32),
    /// Pair-setup finished and the phone's key was accepted.
    Paired,
    /// Pair-verify finished; the control channel is encrypted from here on.
    Verified,
    /// The first `SETUP` was refused with this status.
    SetupRefused(u16),
    /// `SETUP /setup` was answered. `true` when it carried `et = 1`.
    Setup {
        /// The request carried `et = 1` (profile A).
        unpaired: bool,
    },
    /// `GET /info` was answered.
    Info,
    /// `RECORD` was answered.
    Record,
    /// A `POST /command` arrived; the value is its `type`.
    Command(String),
    /// `POST /feedback` arrived.
    Feedback,
    /// A header on the screen stream.
    ScreenHeader {
        /// Frame opcode (0 frame, 1 config, 2 or 5 keepalive).
        opcode: u8,
        /// Body size in the header.
        body_size: u32,
    },
    /// An audio stream was set up.
    AudioSetup {
        /// Stream type (100 or 101).
        stream_type: i64,
        /// `audioType` of the descriptor.
        audio_type: String,
        /// The phone asked for the microphone.
        input: bool,
    },
    /// A `TEARDOWN` arrived: the stream type, or `None` for the whole session.
    Teardown(Option<i64>),
    /// The control connection closed.
    Disconnected,
}

/// What the fake car does with a `requestViewArea`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AreaRequests {
    /// `/info` names no way from one area to another; a request gets 200.
    NotOffered,
    /// The way to every other area is open, and the car follows a request.
    Follows,
    /// Open in `/info`, but a request gets 501.
    Refuses,
    /// Open in `/info`, but nothing follows the 200.
    Ignores,
}

/// How the fake car behaves.
#[derive(Debug, Clone)]
pub struct FakeCarOptions {
    /// The pairing PIN.
    pub pin: String,
    /// Answer an unpaired `SETUP` (`et = 1`) with 200 (profile A).
    pub accept_unpaired: bool,
    /// Answer an unpaired `SETUP` with 403 whatever `accept_unpaired` says
    /// (a receiver that enforces pairing).
    pub require_pairing: bool,
    /// Leave audio streams out of the `SETUP` reply (a refusal).
    pub refuse_audio: bool,
    /// `/info.modes` asks for MainScreen Take with `takeConstraint 100`.
    pub screen_take_in_info: bool,
    /// Width of the display in `/info`, in pixels.
    pub width_px: u32,
    /// Height of the display in `/info`, in pixels.
    pub height_px: u32,
    /// Highest frame rate in `/info`.
    pub max_fps: u32,
    /// Give a `keepAlivePort` in the first `SETUP` reply and count what
    /// arrives there.
    pub keepalive_port: bool,
    /// Answer the screen `SETUP` only after this long, as a slow head unit.
    pub screen_setup_delay: Duration,
    /// Answer an audio `SETUP`, and with it everything sent after it, only
    /// after this long.
    pub audio_setup_delay: Duration,
    /// Refuse a `modesChanged` that gives MainScreen to the car.
    pub refuse_screen_sync: bool,
    /// The `viewAreas` of the display as `(x, y, width, height)`; the car starts with the
    /// first. Empty leaves them out, and so does a phone that did not ask for the feature.
    pub view_areas: Vec<(u32, u32, u32, u32)>,
    /// The phone's way from one view area to another.
    pub area_requests: AreaRequests,
}

impl Default for FakeCarOptions {
    fn default() -> Self {
        Self {
            pin: "3939".to_owned(),
            accept_unpaired: true,
            require_pairing: false,
            refuse_audio: false,
            screen_take_in_info: false,
            width_px: 800,
            height_px: 480,
            max_fps: 30,
            keepalive_port: true,
            screen_setup_delay: Duration::ZERO,
            audio_setup_delay: Duration::ZERO,
            refuse_screen_sync: false,
            view_areas: Vec::new(),
            area_requests: AreaRequests::NotOffered,
        }
    }
}

/// One decoded screen message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenMessage {
    /// The 128-byte header as received.
    pub header: Vec<u8>,
    /// The body: the avcC record of a VideoConfig, the decrypted AVCC NALs of
    /// a VideoFrame, or a keepalive body.
    pub body: Vec<u8>,
    /// NAL unit types of a VideoFrame, in order.
    pub nal_types: Vec<u8>,
    /// `false` when a profile B frame failed authentication.
    pub authentic: bool,
}

/// One audio stream as the car saw it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioSeen {
    /// Stream type.
    pub stream_type: i64,
    /// The whole descriptor of the `SETUP`.
    pub descriptor: Option<Value>,
    /// RTP packets received.
    pub packets: u64,
    /// Packets with a wrong header, size or authentication tag.
    pub bad_packets: u64,
    /// Sequence number of the first and the last packet.
    pub first_seq: Option<u16>,
    /// Sequence number of the last packet.
    pub last_seq: u16,
    /// Decoded samples (big-endian on the wire), newest last, bounded.
    pub samples: Vec<i16>,
    /// Payload bytes after the RTP header in the last packet.
    pub last_payload_len: usize,
}

/// Everything the car has seen so far. The lists that grow with time are
/// bounded: the oldest and the newest entries stay, those in between go first.
/// `audio` gets one small entry per `SETUP` and `first_setup_keys` one per
/// connection. The counters count all.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Observed {
    /// Control connections accepted.
    pub control_connections: u32,
    /// `User-Agent` of each control request, in order.
    pub user_agents: Vec<Option<String>>,
    /// Keys of the first `SETUP` body of each connection that sent one.
    pub first_setup_keys: Vec<Vec<String>>,
    /// `features` of the newest first `SETUP`.
    pub phone_features: Vec<String>,
    /// Every control request as `METHOD path` (commands: `POST /command
    /// <type>`), and every reply on the event channel as `event-reply
    /// <type>`, in the order the car read them.
    pub order: Vec<String>,
    /// Screen messages, decrypted.
    pub screen: Vec<ScreenMessage>,
    /// VideoFrames received.
    pub video_frames: u64,
    /// VideoFrames that failed authentication or hold no valid NAL unit.
    pub bad_video_frames: u64,
    /// Audio streams by SETUP order. Samples are kept for the newest
    /// [`AUDIO_STREAMS_WITH_SAMPLES`] streams only.
    pub audio: Vec<AudioSeen>,
    /// Datagrams on the UDP `keepAlivePort`.
    pub udp_keepalives: u64,
    /// Control requests without a body that still carried `Content-Length: 0`.
    pub zero_content_lengths: u64,
    /// Things a real car would object to, in words. Empty in a good session.
    pub violations: Vec<String>,
    /// The last `modesChanged` params.
    pub last_modes: Option<Value>,
    /// The last `requestViewArea` params.
    pub last_view_request: Option<Value>,
    /// The body of the `GET /info` request, when it had one.
    pub info_request_body: Option<Value>,
}

/// The car's long-term identity, fixed for the fake.
const CAR_SEED: [u8; 32] = [0x2a; 32];
/// The car's pairing identifier.
pub const CAR_ID: &str = "FAKE-CAR-0001";
/// Plist content type.
const PLIST: &str = "application/x-apple-binary-plist";
/// uuid of the fake touch screen.
pub const TOUCH_UUID: &str = "FAKE-TOUCH-1";
/// uuid of the fake steering-wheel keys (one bit: Voice Command, 0x0C/0xCF).
pub const KEYS_UUID: &str = "FAKE-KEYS-1";
/// uuid of the fake display.
pub const DISPLAY_UUID: &str = "FAKE-DISPLAY-1";
/// Audio streams whose samples are kept.
pub const AUDIO_STREAMS_WITH_SAMPLES: usize = 8;
/// Screen messages kept, and how many of them from the start.
const SCREEN_KEEP: (usize, usize) = (256, 32);
/// Requests kept in `order` and `user_agents`, and how many from the start.
const ORDER_KEEP: (usize, usize) = (4_096, 512);
/// Violations kept.
const VIOLATIONS_KEEP: usize = 64;
/// Samples kept per audio stream.
const AUDIO_KEEP: usize = 96_000;

/// Single-finger digitizer: 5-byte report, tip bit, X and Y as u16 in 0..32767.
pub(crate) const TOUCH_DESCRIPTOR: &[u8] = &[
    0x05, 0x0D, 0x09, 0x04, 0xA1, 0x01, 0x09, 0x22, 0xA1, 0x02, 0x09, 0x42, 0x15, 0x00, 0x25, 0x01,
    0x75, 0x01, 0x95, 0x01, 0x81, 0x02, 0x75, 0x07, 0x95, 0x01, 0x81, 0x03, 0x05, 0x01, 0x09, 0x30,
    0x16, 0x00, 0x00, 0x26, 0xFF, 0x7F, 0x75, 0x10, 0x95, 0x01, 0x81, 0x02, 0x09, 0x31, 0x81, 0x02,
    0xC0, 0xC0,
];
/// Consumer control: one bit, Voice Command.
const KEYS_DESCRIPTOR: &[u8] = &[
    0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, 0x09, 0xCF, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x01,
    0x81, 0x02, 0x75, 0x07, 0x95, 0x01, 0x81, 0x03, 0xC0,
];

/// Pushes, keeping at most `keep.0` entries of which the first `keep.1` stay.
fn push_bounded<T>(list: &mut Vec<T>, item: T, keep: (usize, usize)) {
    if list.len() >= keep.0 {
        list.remove(keep.1);
    }
    list.push(item);
}

impl Observed {
    fn violation(&mut self, what: String) {
        tracing::warn!(%what, "fake car: the phone broke the protocol");
        if self.violations.len() < VIOLATIONS_KEEP {
            self.violations.push(what);
        }
    }

    /// The last `modesChanged` gives this resource to the car.
    fn car_holds(&self, resource: i64) -> bool {
        self.last_modes
            .as_ref()
            .and_then(|m| m.dict_array("resources"))
            .unwrap_or(&[])
            .iter()
            .any(|r| r.dict_i64("resourceID") == Some(resource) && r.dict_i64("entity") == Some(2))
    }
}

enum CarCmd {
    /// Send this plist as a request on the event channel; reply with the
    /// phone's answer.
    Event {
        body: Value,
        reply: oneshot::Sender<Result<Response, AirPlayError>>,
    },
    /// Send a timing request to the phone's `timingPort`; reply with its answer.
    Ping {
        reply: oneshot::Sender<Result<Vec<u8>, AirPlayError>>,
    },
    /// Send microphone PCM on the duplex stream.
    Mic {
        samples: Vec<i16>,
        reply: oneshot::Sender<Result<usize, AirPlayError>>,
    },
    /// Close the control connection.
    Drop,
}

/// Handle to a running fake car.
#[derive(Debug)]
pub struct FakeCarHandle {
    /// The TCP port the phone connects to (the start hint's port).
    pub control_port: u16,
    /// What the car observed, as events.
    pub reports: mpsc::Receiver<CarReport>,
    cmds: mpsc::Sender<CarCmd>,
    observed: Arc<Mutex<Observed>>,
    display: (u32, u32),
    task: JoinHandle<()>,
}

impl std::fmt::Debug for CarCmd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CarCmd")
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl FakeCarHandle {
    /// Stops the fake car. Dropping the handle does the same.
    pub fn stop(&self) {
        self.task.abort();
    }

    /// A copy of everything seen so far.
    pub fn observed(&self) -> Observed {
        lock(&self.observed).clone()
    }

    async fn ask<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T, AirPlayError>>) -> CarCmd,
    ) -> Result<T, AirPlayError> {
        let (reply, answer) = oneshot::channel();
        self.cmds
            .send(make(reply))
            .await
            .map_err(|_| AirPlayError::Closed)?;
        match tokio::time::timeout(Duration::from_secs(5), answer).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(AirPlayError::Closed),
            Err(_) => Err(AirPlayError::Timeout("fake car command")),
        }
    }

    /// Sends a command plist on the event channel and returns the phone's
    /// reply: its status and its plist body, when it has one.
    pub async fn send_event(&self, body: Value) -> Result<(u16, Option<Value>), AirPlayError> {
        let reply = self.ask(|reply| CarCmd::Event { body, reply }).await?;
        let value = if reply.body.is_empty() {
            None
        } else {
            Some(bplist::decode(&reply.body)?)
        };
        Ok((reply.status, value))
    }

    /// `changeModes` with these params.
    pub async fn change_modes(&self, params: Value) -> Result<(u16, Option<Value>), AirPlayError> {
        self.send_event(Value::dict([
            ("type", Value::text("changeModes")),
            ("params", params),
        ]))
        .await
    }

    /// `hidSendReport` (flat form) for one of the fake HID devices.
    pub async fn hid_report(&self, uuid: &str, report: &[u8]) -> Result<u16, AirPlayError> {
        self.send_event(Value::dict([
            ("type", Value::text("hidSendReport")),
            ("uuid", Value::text(uuid)),
            ("hidReport", Value::Data(report.to_vec())),
        ]))
        .await
        .map(|(status, _)| status)
    }

    /// One finger on the fake touch screen, in display pixels; `down = false`
    /// lifts it. Returns the phone's status.
    pub async fn touch(&self, x_px: u32, y_px: u32, down: bool) -> Result<u16, AirPlayError> {
        // The inverse of the phone's scaling, rounded up so it lands on the
        // same pixel again.
        let raw = |px: u32, size: u32| {
            let size = u64::from(size.max(1));
            let px = u64::from(px).min(size - 1);
            u16::try_from((px * 32_768).div_ceil(size).min(32_767)).unwrap_or(32_767)
        };
        let mut report = vec![u8::from(down)];
        report.extend_from_slice(&raw(x_px, self.display.0).to_le_bytes());
        report.extend_from_slice(&raw(y_px, self.display.1).to_le_bytes());
        self.hid_report(TOUCH_UUID, &report).await
    }

    /// `requestSiri` with this action (1 prewarm, 2 button down, 3 button up).
    pub async fn request_siri(&self, action: i64) -> Result<u16, AirPlayError> {
        self.send_event(Value::dict([
            ("type", Value::text("requestSiri")),
            ("params", Value::dict([("siriAction", Value::Int(action))])),
        ]))
        .await
        .map(|(status, _)| status)
    }

    /// `forceKeyFrame`.
    pub async fn force_key_frame(&self) -> Result<u16, AirPlayError> {
        self.send_event(Value::dict([
            ("type", Value::text("forceKeyFrame")),
            ("params", Value::dict([("uuid", Value::text(DISPLAY_UUID))])),
        ]))
        .await
        .map(|(status, _)| status)
    }

    /// `updateViewArea`: the car shows this entry of `viewAreas` from now on.
    pub async fn update_view_area(&self, index: i64) -> Result<u16, AirPlayError> {
        self.send_event(Value::dict([
            ("type", Value::text("updateViewArea")),
            (
                "params",
                Value::dict([("viewAreaIndex", Value::Int(index))]),
            ),
        ]))
        .await
        .map(|(status, _)| status)
    }

    /// `setNightMode`.
    pub async fn set_night_mode(&self, night: bool) -> Result<u16, AirPlayError> {
        self.send_event(Value::dict([
            ("type", Value::text("setNightMode")),
            ("params", Value::dict([("nightMode", Value::Bool(night))])),
        ]))
        .await
        .map(|(status, _)| status)
    }

    /// Sends a 0xD2 timing request to the phone's `timingPort` and returns
    /// the datagram it answers with.
    pub async fn ping_timing(&self) -> Result<Vec<u8>, AirPlayError> {
        self.ask(|reply| CarCmd::Ping { reply }).await
    }

    /// Sends microphone PCM to the phone on the open duplex stream. Returns
    /// the number of RTP packets sent.
    pub async fn send_mic(&self, samples: &[i16]) -> Result<usize, AirPlayError> {
        let samples = samples.to_vec();
        self.ask(|reply| CarCmd::Mic { samples, reply }).await
    }

    /// Closes the control connection, as a car that gave up would.
    pub async fn drop_connection(&self) {
        let _ = self.cmds.send(CarCmd::Drop).await;
    }
}

impl Drop for FakeCarHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts a fake car on loopback.
#[derive(Debug)]
pub struct FakeCar;

impl FakeCar {
    /// A car that accepts an unpaired session and also supports pairing.
    pub async fn start(pin: &str) -> Result<FakeCarHandle, AirPlayError> {
        Self::start_with(FakeCarOptions {
            pin: pin.to_owned(),
            ..FakeCarOptions::default()
        })
        .await
    }

    /// Binds the control listener and serves one phone at a time.
    pub async fn start_with(options: FakeCarOptions) -> Result<FakeCarHandle, AirPlayError> {
        let control = TcpListener::bind("127.0.0.1:0").await?;
        let control_port = control.local_addr()?.port();
        let (report_tx, report_rx) = mpsc::channel(4096);
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let observed = Arc::new(Mutex::new(Observed::default()));
        let display = (options.width_px, options.height_px);
        let car = Car {
            options,
            phone_key: None,
            reports: report_tx,
            observed: Arc::clone(&observed),
        };
        let task = tokio::spawn(car.serve(control, cmd_rx));
        Ok(FakeCarHandle {
            control_port,
            reports: report_rx,
            cmds: cmd_tx,
            observed,
            display,
            task,
        })
    }
}

/// State that outlives a connection.
struct Car {
    options: FakeCarOptions,
    /// The phone's long-term key, accepted in pair-setup.
    phone_key: Option<[u8; 32]>,
    reports: mpsc::Sender<CarReport>,
    observed: Arc<Mutex<Observed>>,
}

/// A sealed or plain connection on the car side.
struct Wire {
    stream: TcpStream,
    parser: Parser,
    sealer: Option<Sealer>,
    opener: Option<Opener>,
    buf: Vec<u8>,
    /// `Content-Length: 0` headers read.
    zero_lengths: u64,
}

fn count_zero_lengths(plain: &[u8]) -> u64 {
    const HEADER: &[u8] = b"\r\nContent-Length: 0\r\n";
    plain.windows(HEADER.len()).filter(|w| *w == HEADER).count() as u64
}

impl Wire {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            parser: Parser::default(),
            sealer: None,
            opener: None,
            buf: vec![0u8; 16 * 1024],
            zero_lengths: 0,
        }
    }

    /// The next message. Cancel-safe: a cancelled read loses nothing.
    async fn next_message(&mut self) -> Result<Message, AirPlayError> {
        loop {
            if let Some(message) = self.parser.next_message()? {
                return Ok(message);
            }
            let n = self.stream.read(&mut self.buf).await?;
            if n == 0 {
                return Err(AirPlayError::Closed);
            }
            match self.opener.as_mut() {
                Some(opener) => {
                    opener.push(&self.buf[..n]);
                    let plain = opener.open_available()?;
                    self.zero_lengths += count_zero_lengths(&plain);
                    self.parser.push(&plain);
                }
                None => {
                    self.zero_lengths += count_zero_lengths(&self.buf[..n]);
                    self.parser.push(&self.buf[..n]);
                }
            }
        }
    }

    async fn write(&mut self, bytes: Vec<u8>) -> Result<(), AirPlayError> {
        let out = match self.sealer.as_mut() {
            Some(sealer) => sealer.seal(&bytes)?,
            None => bytes,
        };
        self.stream.write_all(&out).await?;
        Ok(())
    }

    async fn reply(
        &mut self,
        cseq: Option<u32>,
        status: u16,
        content_type: Option<&str>,
        body: &[u8],
    ) -> Result<(), AirPlayError> {
        let reason = if status == 200 { "OK" } else { "Error" };
        self.write(encode_response(status, reason, cseq, content_type, body))
            .await
    }

    async fn reply_plist(&mut self, cseq: Option<u32>, value: &Value) -> Result<(), AirPlayError> {
        let body = bplist::encode(value)?;
        self.reply(cseq, 200, Some(PLIST), &body).await
    }
}

/// An audio stream on the car side.
struct CarAudio {
    stream_type: i64,
    input: bool,
    socket: Arc<UdpSocket>,
    /// Where the phone wants microphone RTP.
    phone_data: Option<SocketAddr>,
    mic: RtpPacketizer,
    sink: JoinHandle<()>,
}

/// An event-channel request somebody waits on: command type and reply slot.
type Waiting = (String, oneshot::Sender<Result<Response, AirPlayError>>);

/// State of one control connection.
struct Conn {
    wire: Wire,
    peer: SocketAddr,
    /// Pair-verify secret once verified on this connection.
    shared: Option<[u8; 32]>,
    pending_srp: Option<SrpServer>,
    srp_key: Option<[u8; 64]>,
    verify: Option<([u8; 32], [u8; 32], [u8; 32])>,
    setup_seen: bool,
    events_listener: Option<TcpListener>,
    events: Option<Wire>,
    event_cseq: u32,
    /// By CSeq: several commands may be on their way at once.
    waiting: HashMap<u32, Waiting>,
    timing_port: Option<u16>,
    tasks: Vec<JoinHandle<()>>,
    audio: Vec<CarAudio>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        for audio in &self.audio {
            audio.sink.abort();
        }
    }
}

async fn read_events(events: Option<&mut Wire>) -> Result<Message, AirPlayError> {
    match events {
        Some(wire) => wire.next_message().await,
        None => std::future::pending().await,
    }
}

async fn accept_events(listener: Option<&TcpListener>) -> std::io::Result<TcpStream> {
    match listener {
        Some(listener) => listener.accept().await.map(|(stream, _)| stream),
        None => std::future::pending().await,
    }
}

impl Car {
    fn report(&self, report: CarReport) {
        let _ = self.reports.try_send(report);
    }

    async fn serve(mut self, control: TcpListener, mut cmds: mpsc::Receiver<CarCmd>) {
        let mut count = 0u32;
        loop {
            let (stream, peer) = tokio::select! {
                accepted = control.accept() => match accepted {
                    Ok(pair) => pair,
                    Err(_) => return,
                },
                cmd = cmds.recv() => match cmd {
                    Some(cmd) => {
                        refuse(cmd);
                        continue;
                    }
                    None => return,
                },
            };
            let _ = stream.set_nodelay(true);
            count += 1;
            lock(&self.observed).control_connections = count;
            self.report(CarReport::Connected(count));
            let mut conn = Conn {
                wire: Wire::new(stream),
                peer,
                shared: None,
                pending_srp: None,
                srp_key: None,
                verify: None,
                setup_seen: false,
                events_listener: None,
                events: None,
                event_cseq: 0,
                waiting: HashMap::new(),
                timing_port: None,
                tasks: Vec::new(),
                audio: Vec::new(),
            };
            if let Err(error) = self.serve_connection(&mut conn, &mut cmds).await {
                tracing::debug!(%error, "fake car: connection over");
            }
            for (_, reply) in std::mem::take(&mut conn.waiting).into_values() {
                let _ = reply.send(Err(AirPlayError::Closed));
            }
            drop(conn);
            self.report(CarReport::Disconnected);
        }
    }

    async fn serve_connection(
        &mut self,
        conn: &mut Conn,
        cmds: &mut mpsc::Receiver<CarCmd>,
    ) -> Result<(), AirPlayError> {
        let identity = ed25519_from_seed(&CAR_SEED);
        loop {
            // Biased: a reply on the event channel is always noted before a
            // control request that followed it on the wire.
            tokio::select! {
                biased;
                message = read_events(conn.events.as_mut()) => {
                    if let Message::Response(response) = message? {
                        self.on_event_reply(conn, response);
                    }
                }
                accepted = accept_events(conn.events_listener.as_ref()), if conn.events.is_none() => {
                    let stream = accepted?;
                    let _ = stream.set_nodelay(true);
                    let mut wire = Wire::new(stream);
                    if let Some(shared) = &conn.shared {
                        // The phone's (write, read); ours are the mirror.
                        let (phone_write, phone_read) = event_keys(shared);
                        wire.sealer = Some(Sealer::new(phone_read));
                        wire.opener = Some(Opener::new(phone_write));
                    }
                    conn.events = Some(wire);
                }
                message = conn.wire.next_message() => {
                    if let Message::Request(request) = message? {
                        self.on_request(conn, request, &identity).await?;
                    }
                }
                cmd = cmds.recv() => match cmd {
                    Some(CarCmd::Drop) | None => return Ok(()),
                    Some(cmd) => self.on_command(conn, cmd).await,
                },
            }
        }
    }

    fn on_event_reply(&self, conn: &mut Conn, response: Response) {
        let mut seen = lock(&self.observed);
        match response.cseq().and_then(|c| conn.waiting.remove(&c)) {
            Some((kind, reply)) => {
                push_bounded(&mut seen.order, format!("event-reply {kind}"), ORDER_KEEP);
                let _ = reply.send(Ok(response));
            }
            None => seen.violation("a reply on the event channel with an unknown CSeq".into()),
        }
    }

    async fn on_command(&mut self, conn: &mut Conn, cmd: CarCmd) {
        match cmd {
            CarCmd::Event { body, reply } => {
                let kind = body.dict_str("type").unwrap_or_default().to_owned();
                let Some(events) = conn.events.as_mut() else {
                    let _ = reply.send(Err(AirPlayError::Protocol(
                        "the phone has not opened the event channel".into(),
                    )));
                    return;
                };
                conn.event_cseq += 1;
                let mut request = Request::new("POST", "/command", conn.event_cseq);
                request.content_type = Some(PLIST.to_owned());
                request.body = bplist::encode(&body).unwrap_or_default();
                match events.write(request.encode(false)).await {
                    Ok(()) => {
                        conn.waiting.insert(conn.event_cseq, (kind, reply));
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            CarCmd::Ping { reply } => {
                let _ = reply.send(ping(conn).await);
            }
            CarCmd::Mic { samples, reply } => {
                let _ = reply.send(send_mic(conn, &samples).await);
            }
            CarCmd::Drop => {}
        }
    }

    async fn on_request(
        &mut self,
        conn: &mut Conn,
        request: Request,
        identity: &ed25519_dalek::SigningKey,
    ) -> Result<(), AirPlayError> {
        let cseq = request.cseq;
        let body = bplist::decode(&request.body).ok();
        {
            let mut seen = lock(&self.observed);
            seen.zero_content_lengths += std::mem::take(&mut conn.wire.zero_lengths);
            push_bounded(
                &mut seen.user_agents,
                request.user_agent.clone(),
                ORDER_KEEP,
            );
            let kind = if request.path == "/command" {
                format!(
                    " {}",
                    body.as_ref()
                        .and_then(|b| b.dict_str("type"))
                        .unwrap_or_default()
                )
            } else {
                String::new()
            };
            let entry = format!("{} {}{kind}", request.method, request.path);
            push_bounded(&mut seen.order, entry, ORDER_KEEP);
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/pair-setup") => self.pair_setup(conn, &request).await,
            ("POST", "/pair-verify") => self.pair_verify(conn, &request, identity).await,
            ("SETUP", "/setup") => self.session_setup(conn, cseq, body).await,
            ("GET", "/info") => {
                lock(&self.observed).info_request_body = body;
                conn.wire.reply_plist(cseq, &self.info()).await?;
                self.report(CarReport::Info);
                Ok(())
            }
            // The first SETUP of a phone configured with `setup_path = "/"`.
            ("SETUP", "/")
                if conn.events_listener.is_none()
                    && body.as_ref().is_none_or(|b| b.get("streams").is_none()) =>
            {
                self.session_setup(conn, cseq, body).await
            }
            ("SETUP", "/") => {
                let reply = self.stream_setup(conn, body).await?;
                conn.wire.reply_plist(cseq, &reply).await
            }
            ("TEARDOWN", _) => {
                let stream_type = body
                    .as_ref()
                    .and_then(|b| b.dict_array("streams"))
                    .and_then(|s| s.first())
                    .and_then(|s| s.dict_i64("type"));
                if let Some(t) = stream_type {
                    conn.audio.retain(|a| {
                        if a.stream_type == t {
                            a.sink.abort();
                        }
                        a.stream_type != t
                    });
                }
                conn.wire.reply(cseq, 200, None, &[]).await?;
                self.report(CarReport::Teardown(stream_type));
                Ok(())
            }
            ("RECORD", _) => {
                conn.wire.reply(cseq, 200, None, &[]).await?;
                self.report(CarReport::Record);
                Ok(())
            }
            ("POST", "/command") => {
                let kind = body
                    .as_ref()
                    .and_then(|b| b.dict_str("type"))
                    .unwrap_or_default()
                    .to_owned();
                let gives_screen = body
                    .as_ref()
                    .and_then(|b| b.get("params"))
                    .and_then(|p| p.dict_array("resources"))
                    .into_iter()
                    .flatten()
                    .any(|r| {
                        r.dict_i64("resourceID") == Some(1) && r.dict_i64("entity") == Some(2)
                    });
                if self.options.refuse_screen_sync && gives_screen {
                    conn.wire.reply(cseq, 501, None, &[]).await?;
                    self.report(CarReport::Command(kind));
                    return Ok(());
                }
                let params = body.as_ref().and_then(|b| b.get("params")).cloned();
                let asked_area = params
                    .as_ref()
                    .filter(|_| kind == "requestViewArea")
                    .and_then(|p| p.dict_i64("viewAreaIndex"));
                if kind == "modesChanged" {
                    lock(&self.observed).last_modes = params;
                } else if kind == "requestViewArea" {
                    lock(&self.observed).last_view_request = params;
                    if self.options.area_requests == AreaRequests::Refuses {
                        conn.wire.reply(cseq, 501, None, &[]).await?;
                        self.report(CarReport::Command(kind));
                        return Ok(());
                    }
                }
                // An empty dict, as the Jaguar answers.
                conn.wire
                    .reply_plist(cseq, &Value::dict(Vec::<(String, Value)>::new()))
                    .await?;
                self.report(CarReport::Command(kind));
                if let Some(index) = asked_area
                    && self.options.area_requests == AreaRequests::Follows
                {
                    let body = self.area_update(index);
                    let (reply, _) = oneshot::channel();
                    self.on_command(conn, CarCmd::Event { body, reply }).await;
                }
                Ok(())
            }
            ("POST", "/feedback") => {
                conn.wire.reply(cseq, 200, None, &[]).await?;
                self.report(CarReport::Feedback);
                Ok(())
            }
            _ => conn.wire.reply(cseq, 200, None, &[]).await,
        }
    }

    /// The first SETUP: accepted when the connection is paired, or when it is
    /// unpaired with `et = 1` and the options allow that.
    async fn session_setup(
        &mut self,
        conn: &mut Conn,
        cseq: Option<u32>,
        body: Option<Value>,
    ) -> Result<(), AirPlayError> {
        let body = body.unwrap_or_else(|| Value::dict(Vec::<(String, Value)>::new()));
        if !conn.setup_seen {
            conn.setup_seen = true;
            let keys = body
                .as_dict()
                .map(|d| d.keys().cloned().collect())
                .unwrap_or_default();
            let features = body.dict_array("features").unwrap_or(&[]).iter();
            let mut seen = lock(&self.observed);
            seen.first_setup_keys.push(keys);
            seen.phone_features = features
                .filter_map(|f| f.as_str().map(str::to_owned))
                .collect();
        }
        let unpaired = conn.shared.is_none();
        let et = body.dict_i64("et");
        let allowed = if unpaired {
            self.options.accept_unpaired && !self.options.require_pairing && et == Some(1)
        } else {
            et.is_none()
        };
        if !allowed {
            let status = if unpaired { 403 } else { 466 };
            let refusal = Value::dict([("error", Value::text("pairing required"))]);
            let bytes = bplist::encode(&refusal)?;
            conn.wire.reply(cseq, status, Some(PLIST), &bytes).await?;
            self.report(CarReport::SetupRefused(status));
            return Ok(());
        }
        conn.timing_port = body
            .dict_i64("timingPort")
            .and_then(|p| u16::try_from(p).ok());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let event_port = listener.local_addr()?.port();
        conn.events_listener = Some(listener);
        let mut pairs = vec![
            ("eventPort", Value::Int(i64::from(event_port))),
            ("enabledFeatures", Value::Array(Vec::new())),
        ];
        if self.options.keepalive_port {
            let socket = UdpSocket::bind("127.0.0.1:0").await?;
            let port = socket.local_addr()?.port();
            pairs.push(("keepAlivePort", Value::Int(i64::from(port))));
            let observed = Arc::clone(&self.observed);
            conn.tasks.push(tokio::spawn(async move {
                let mut buf = [0u8; 64];
                while socket.recv_from(&mut buf).await.is_ok() {
                    lock(&observed).udp_keepalives += 1;
                }
            }));
        }
        let reply = Value::dict(pairs);
        conn.wire.reply_plist(cseq, &reply).await?;
        self.report(CarReport::Setup { unpaired });
        Ok(())
    }

    /// The view areas a phone may switch to from `index`.
    fn adjacent_areas(&self, index: usize) -> Value {
        let others = (0..self.options.view_areas.len()).filter(|i| *i != index);
        let place = |i| Value::Int(i64::try_from(i).unwrap_or(0));
        Value::Array(others.map(place).collect())
    }

    fn area_update(&self, index: i64) -> Value {
        let adjacent = self.adjacent_areas(usize::try_from(index).unwrap_or(0));
        Value::dict([
            ("type", Value::text("updateViewArea")),
            (
                "params",
                Value::dict([
                    ("uuid", Value::text(DISPLAY_UUID)),
                    ("viewAreaIndex", Value::Int(index)),
                    ("animationDurationMillis", Value::Int(0)),
                    ("adjacentViewAreas", adjacent),
                ]),
            ),
        ])
    }

    fn info(&self) -> Value {
        let mut display = vec![
            ("widthPixels", Value::Int(i64::from(self.options.width_px))),
            (
                "heightPixels",
                Value::Int(i64::from(self.options.height_px)),
            ),
            ("maxFPS", Value::Int(i64::from(self.options.max_fps))),
            ("uuid", Value::text(DISPLAY_UUID)),
        ];
        let asked = lock(&self.observed)
            .phone_features
            .iter()
            .any(|f| f == "viewAreas");
        if asked && !self.options.view_areas.is_empty() {
            let way_open = self.options.area_requests != AreaRequests::NotOffered;
            let area = |&(x, y, width, height): &(u32, u32, u32, u32)| {
                Value::dict([
                    ("originXPixels", Value::Int(i64::from(x))),
                    ("originYPixels", Value::Int(i64::from(y))),
                    ("widthPixels", Value::Int(i64::from(width))),
                    ("heightPixels", Value::Int(i64::from(height))),
                    ("viewAreaTransitionControl", Value::Bool(way_open)),
                ])
            };
            let areas = self.options.view_areas.iter().map(area).collect();
            display.push(("viewAreas", Value::Array(areas)));
            display.push(("initialViewArea", Value::Int(0)));
            if way_open {
                display.push(("adjacentViewAreas", self.adjacent_areas(0)));
            }
        }
        let display = Value::dict(display);
        let hid = |uuid: &str, descriptor: &[u8]| {
            Value::dict([
                ("uuid", Value::text(uuid)),
                ("hidDescriptor", Value::Data(descriptor.to_vec())),
            ])
        };
        let format = |kind: &str, stream_type: i64, input: i64, output: i64| {
            Value::dict([
                ("type", Value::Int(stream_type)),
                ("audioType", Value::text(kind)),
                ("audioInputFormats", Value::Int(input)),
                ("audioOutputFormats", Value::Int(output)),
            ])
        };
        let mut pairs = vec![
            ("name", Value::text("CarPlay")),
            ("model", Value::text("FakeModel")),
            ("manufacturer", Value::text("Fake Motors")),
            ("deviceID", Value::text("02:FA:CE:00:00:01")),
            ("sourceVersion", Value::text("320.17")),
            ("firmwareRevision", Value::text("1.0-fake")),
            ("features", Value::Int(0x1E)),
            ("nightMode", Value::Bool(true)),
            // An icon the first-contact log must not carry.
            ("oemIcon", Value::Data(vec![0x89; 5000])),
            ("displays", Value::Array(vec![display])),
            (
                "hidDevices",
                Value::Array(vec![
                    hid(TOUCH_UUID, TOUCH_DESCRIPTOR),
                    hid(KEYS_UUID, KEYS_DESCRIPTOR),
                ]),
            ),
            (
                "audioFormats",
                Value::Array(vec![
                    // 48 kHz stereo for media.
                    format("media", 100, 0, 1 << 15),
                    // 16 and 24 kHz mono, both directions.
                    format("speechRecognition", 100, 0x50, 0x50),
                    format("telephony", 100, 0x54, 0x54),
                    format("alert", 100, 0, (1 << 11) | (1 << 15)),
                    format("default", 101, 0, 1 << 15),
                ]),
            ),
        ];
        if self.options.screen_take_in_info {
            pairs.push((
                "modes",
                Value::dict([(
                    "resources",
                    Value::Array(vec![Value::dict([
                        ("resourceID", Value::Int(1)),
                        ("transferType", Value::Int(1)),
                        ("takeConstraint", Value::Int(100)),
                    ])]),
                )]),
            ));
        }
        Value::dict(pairs)
    }

    /// Answers a stream SETUP: the screen (a TCP listener whose reader
    /// decrypts what arrives) or an audio stream (UDP).
    async fn stream_setup(
        &mut self,
        conn: &mut Conn,
        body: Option<Value>,
    ) -> Result<Value, AirPlayError> {
        let empty = || Value::dict([("streams", Value::Array(Vec::new()))]);
        let Some(descriptor) = body
            .as_ref()
            .and_then(|b| b.dict_array("streams"))
            .and_then(|s| s.first())
            .cloned()
        else {
            return Ok(empty());
        };
        let stream_type = descriptor.dict_i64("type").unwrap_or(0);
        let stream_id = descriptor
            .dict_i64("streamConnectionID")
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(0);
        if stream_type == 110 {
            tokio::time::sleep(self.options.screen_setup_delay).await;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let port = listener.local_addr()?.port();
            let decoder = match &conn.shared {
                Some(shared) => ScreenDecoder::ChaCha {
                    key: data_stream_keys(shared, stream_id).0,
                    counter: 0,
                },
                None => {
                    let (key, iv) = screen_aes_key_iv(stream_id, &[0u8; 16]);
                    ScreenDecoder::Aes(Box::new(AesCtr::new(&key, &iv)))
                }
            };
            conn.tasks.push(tokio::spawn(screen_sink(
                listener,
                decoder,
                Arc::clone(&self.observed),
                self.reports.clone(),
            )));
            return Ok(Value::dict([(
                "streams",
                Value::Array(vec![Value::dict([
                    ("type", Value::Int(110)),
                    ("dataPort", Value::Int(i64::from(port))),
                ])]),
            )]));
        }
        if !matches!(stream_type, 100 | 101) || self.options.refuse_audio {
            return Ok(empty());
        }
        tokio::time::sleep(self.options.audio_setup_delay).await;
        {
            let mut seen = lock(&self.observed);
            if stream_type == 100 && seen.car_holds(2) {
                seen.violation("SETUP of MainAudio while the car holds it".into());
            }
            if conn.audio.iter().any(|a| a.stream_type == stream_type) {
                seen.violation(format!("second SETUP of stream type {stream_type}"));
            }
        }
        let input = descriptor.dict_bool("input").unwrap_or(false);
        let audio_type = descriptor
            .dict_str("audioType")
            .unwrap_or_default()
            .to_owned();
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
        let control = UdpSocket::bind("127.0.0.1:0").await?;
        let data_port = socket.local_addr()?.port();
        let control_port = control.local_addr()?.port();
        // From the phone's view: Output keys what it sends, Input what it receives.
        let (to_car, to_phone) = match &conn.shared {
            Some(shared) => {
                let (output, input_key) = data_stream_keys(shared, stream_id);
                (
                    AudioCipher::ChaCha { key: output },
                    AudioCipher::ChaCha { key: input_key },
                )
            }
            None => (AudioCipher::Plain, AudioCipher::Plain),
        };
        let index = {
            let mut seen = lock(&self.observed);
            seen.audio.push(AudioSeen {
                stream_type,
                descriptor: Some(descriptor.clone()),
                ..AudioSeen::default()
            });
            let index = seen.audio.len() - 1;
            if let Some(old) = index
                .checked_sub(AUDIO_STREAMS_WITH_SAMPLES)
                .and_then(|i| seen.audio.get_mut(i))
            {
                old.samples = Vec::new();
            }
            index
        };
        let sink = tokio::spawn(audio_sink(
            Arc::clone(&socket),
            control,
            u8::try_from(stream_type).unwrap_or(100),
            to_car,
            index,
            Arc::clone(&self.observed),
        ));
        let phone_data = descriptor
            .dict_i64("dataPort")
            .and_then(|p| u16::try_from(p).ok())
            .map(|port| SocketAddr::new(conn.peer.ip(), port));
        conn.audio.push(CarAudio {
            stream_type,
            input,
            socket,
            phone_data,
            mic: RtpPacketizer::new(u8::try_from(stream_type).unwrap_or(100), 1, 320, to_phone),
            sink,
        });
        self.report(CarReport::AudioSetup {
            stream_type,
            audio_type,
            input,
        });
        Ok(Value::dict([(
            "streams",
            Value::Array(vec![Value::dict([
                ("type", Value::Int(stream_type)),
                ("dataPort", Value::Int(i64::from(data_port))),
                ("controlPort", Value::Int(i64::from(control_port))),
            ])]),
        )]))
    }

    async fn pair_setup(&mut self, conn: &mut Conn, request: &Request) -> Result<(), AirPlayError> {
        const TLV8: &str = "application/pairing+tlv8";
        let items = tlv_decode(&request.body)?;
        let state = tlv_get(&items, tlv::STATE)
            .and_then(|s| s.first().copied())
            .unwrap_or(0);
        match state {
            1 => {
                let salt: [u8; 16] = random_bytes::<16>();
                let server =
                    SrpServer::new("Pair-Setup", &self.options.pin, salt, random_bytes::<64>());
                let body = tlv_encode(&[
                    (tlv::STATE, &[2]),
                    (tlv::SALT, server.salt()),
                    (tlv::PUBLIC_KEY, &server.b_pad()),
                ]);
                conn.pending_srp = Some(server);
                conn.wire.reply(request.cseq, 200, Some(TLV8), &body).await
            }
            3 => {
                let server = conn
                    .pending_srp
                    .take()
                    .ok_or(AirPlayError::Protocol("M3 before M1".into()))?;
                let a = tlv_get(&items, tlv::PUBLIC_KEY)
                    .ok_or(AirPlayError::Protocol("M3 lacks A".into()))?;
                let m1 = tlv_get(&items, tlv::PROOF)
                    .ok_or(AirPlayError::Protocol("M3 lacks proof".into()))?;
                let session = server.verify_m1("Pair-Setup", a, m1)?;
                let body = tlv_encode(&[(tlv::STATE, &[4]), (tlv::PROOF, &session.m2)]);
                conn.srp_key = Some(session.key);
                conn.wire.reply(request.cseq, 200, Some(TLV8), &body).await
            }
            5 => {
                let key = conn
                    .srp_key
                    .ok_or(AirPlayError::Protocol("M5 before M3".into()))?;
                let sealed = tlv_get(&items, tlv::ENCRYPTED_DATA)
                    .ok_or(AirPlayError::Protocol("M5 lacks data".into()))?;
                let plain = aead_open(
                    &pair_setup_key(&key),
                    &nonce_from_label(b"PS-Msg05"),
                    &[],
                    sealed,
                )
                .map_err(|_| AirPlayError::Protocol("M5 decrypt".into()))?;
                let inner = tlv_decode(&plain)?;
                let id = tlv_get(&inner, tlv::IDENTIFIER)
                    .ok_or(AirPlayError::Protocol("M5 lacks id".into()))?;
                let pk = tlv_get(&inner, tlv::PUBLIC_KEY)
                    .ok_or(AirPlayError::Protocol("M5 lacks key".into()))?;
                let sig = tlv_get(&inner, tlv::SIGNATURE)
                    .ok_or(AirPlayError::Protocol("M5 lacks signature".into()))?;
                let mut msg = controller_sign_x(&key).to_vec();
                msg.extend_from_slice(id);
                msg.extend_from_slice(pk);
                if !ed25519_verify(pk, &msg, sig) {
                    return Err(AirPlayError::Protocol("M5 signature".into()));
                }
                self.phone_key = Some(
                    pk.try_into()
                        .map_err(|_| AirPlayError::Protocol("phone key size".into()))?,
                );
                // M6: our identity, signed with the accessory prefix.
                let car_key = ed25519_public(&ed25519_from_seed(&CAR_SEED));
                let mut signed = accessory_sign_x(&key).to_vec();
                signed.extend_from_slice(CAR_ID.as_bytes());
                signed.extend_from_slice(&car_key);
                let signature = ed25519_sign(&ed25519_from_seed(&CAR_SEED), &signed);
                let inner_m6 = tlv_encode(&[
                    (tlv::IDENTIFIER, CAR_ID.as_bytes()),
                    (tlv::PUBLIC_KEY, &car_key),
                    (tlv::SIGNATURE, &signature),
                ]);
                let sealed_m6 = aead_seal(
                    &pair_setup_key(&key),
                    &nonce_from_label(b"PS-Msg06"),
                    &[],
                    &inner_m6,
                )
                .map_err(|_| AirPlayError::Protocol("M6 seal".into()))?;
                let body = tlv_encode(&[(tlv::STATE, &[6]), (tlv::ENCRYPTED_DATA, &sealed_m6)]);
                conn.wire
                    .reply(request.cseq, 200, Some(TLV8), &body)
                    .await?;
                self.report(CarReport::Paired);
                Ok(())
            }
            _ => Err(AirPlayError::Protocol("unexpected pair-setup state".into())),
        }
    }

    async fn pair_verify(
        &mut self,
        conn: &mut Conn,
        request: &Request,
        identity: &ed25519_dalek::SigningKey,
    ) -> Result<(), AirPlayError> {
        const TLV8: &str = "application/pairing+tlv8";
        let items = tlv_decode(&request.body)?;
        let state = tlv_get(&items, tlv::STATE)
            .and_then(|s| s.first().copied())
            .unwrap_or(0);
        if state == 1 {
            let phone_pub: [u8; 32] = tlv_get(&items, tlv::PUBLIC_KEY)
                .ok_or(AirPlayError::Protocol("verify M1 lacks key".into()))?
                .try_into()
                .map_err(|_| AirPlayError::Protocol("verify M1 key size".into()))?;
            let pair = X25519Pair::generate();
            let car_pub = pair.public();
            let shared = pair.shared(&phone_pub);
            let key = pair_verify_key(&shared);
            let mut signed = car_pub.to_vec();
            signed.extend_from_slice(CAR_ID.as_bytes());
            signed.extend_from_slice(&phone_pub);
            let inner = tlv_encode(&[
                (tlv::IDENTIFIER, CAR_ID.as_bytes()),
                (tlv::SIGNATURE, &ed25519_sign(identity, &signed)),
            ]);
            let sealed = aead_seal(&key, &nonce_from_label(b"PV-Msg02"), &[], &inner)
                .map_err(|_| AirPlayError::Protocol("verify M2 seal".into()))?;
            let body = tlv_encode(&[
                (tlv::STATE, &[2]),
                (tlv::PUBLIC_KEY, &car_pub),
                (tlv::ENCRYPTED_DATA, &sealed),
            ]);
            conn.wire
                .reply(request.cseq, 200, Some(TLV8), &body)
                .await?;
            conn.verify = Some((shared, phone_pub, car_pub));
            return Ok(());
        }
        // M3: the phone's identity, checked against the key it proved in
        // pair-setup. A phone this car never paired with gets a TLV error
        // (kTLVError_Authentication), as a real accessory answers.
        let (shared, phone_pub, car_pub) = conn
            .verify
            .ok_or(AirPlayError::Protocol("verify M3 before M1".into()))?;
        let accepted = (|| {
            let key = pair_verify_key(&shared);
            let sealed = tlv_get(&items, tlv::ENCRYPTED_DATA)?;
            let plain = aead_open(&key, &nonce_from_label(b"PV-Msg03"), &[], sealed).ok()?;
            let inner = tlv_decode(&plain).ok()?;
            let id = tlv_get(&inner, tlv::IDENTIFIER)?;
            let sig = tlv_get(&inner, tlv::SIGNATURE)?;
            let stored = self.phone_key?;
            let mut signed = phone_pub.to_vec();
            signed.extend_from_slice(id);
            signed.extend_from_slice(&car_pub);
            ed25519_verify(&stored, &signed, sig).then_some(())
        })();
        if accepted.is_none() {
            let body = tlv_encode(&[(tlv::STATE, &[4]), (tlv::ERROR, &[2])]);
            return conn.wire.reply(request.cseq, 200, Some(TLV8), &body).await;
        }
        let body = tlv_encode(&[(tlv::STATE, &[4])]);
        conn.wire
            .reply(request.cseq, 200, Some(TLV8), &body)
            .await?;
        self.report(CarReport::Verified);
        // The phone's (write, read); ours are the mirror.
        let (phone_write, phone_read) = control_keys(&shared);
        conn.wire.sealer = Some(Sealer::new(phone_read));
        conn.wire.opener = Some(Opener::new(phone_write));
        conn.shared = Some(shared);
        Ok(())
    }
}

fn refuse(cmd: CarCmd) {
    let gone = || AirPlayError::Protocol("no phone is connected".into());
    match cmd {
        CarCmd::Event { reply, .. } => {
            let _ = reply.send(Err(gone()));
        }
        CarCmd::Ping { reply } => {
            let _ = reply.send(Err(gone()));
        }
        CarCmd::Mic { reply, .. } => {
            let _ = reply.send(Err(gone()));
        }
        CarCmd::Drop => {}
    }
}

/// One timing request (spec 03 §11.1) to the phone, and its answer.
async fn ping(conn: &Conn) -> Result<Vec<u8>, AirPlayError> {
    let port = conn
        .timing_port
        .ok_or(AirPlayError::Protocol("no timingPort yet".into()))?;
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let mut request = [0u8; 32];
    request[0] = 0x80;
    request[1] = 0xD2;
    request[3] = 0x07;
    // Our send time goes in the transmit field.
    request[24..32].copy_from_slice(&0x0102_0304_0506_0708u64.to_be_bytes());
    socket
        .send_to(&request, SocketAddr::new(conn.peer.ip(), port))
        .await?;
    let mut buf = [0u8; 64];
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut buf))
        .await
        .map_err(|_| AirPlayError::Timeout("timing reply"))??;
    Ok(buf[..n].to_vec())
}

async fn send_mic(conn: &mut Conn, samples: &[i16]) -> Result<usize, AirPlayError> {
    let audio = conn
        .audio
        .iter_mut()
        .find(|a| a.input)
        .ok_or(AirPlayError::Protocol("no duplex stream is set up".into()))?;
    let to = audio
        .phone_data
        .ok_or(AirPlayError::Protocol("the SETUP had no dataPort".into()))?;
    let packets = audio.mic.push(samples);
    for packet in &packets {
        audio.socket.send_to(packet, to).await?;
    }
    Ok(packets.len())
}

enum ScreenDecoder {
    Aes(Box<AesCtr>),
    ChaCha { key: [u8; 32], counter: u64 },
}

/// NAL unit types of an AVCC body (4-byte big-endian length prefixes).
fn nal_types(avcc: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while let Some(len) = avcc.get(at..at + 4) {
        let len = u32::from_be_bytes([len[0], len[1], len[2], len[3]]) as usize;
        let Some(nal) = avcc.get(at + 4..at + 4 + len) else {
            break;
        };
        if let Some(first) = nal.first() {
            out.push(first & 0x1F);
        }
        at += 4 + len;
    }
    out
}

/// Accepts the screen connection and decodes every message (spec 03 §8).
async fn screen_sink(
    listener: TcpListener,
    mut decoder: ScreenDecoder,
    observed: Arc<Mutex<Observed>>,
    reports: mpsc::Sender<CarReport>,
) {
    let Ok((mut stream, _)) = listener.accept().await else {
        return;
    };
    loop {
        let mut header = [0u8; HEADER_LEN];
        if stream.read_exact(&mut header).await.is_err() {
            return;
        }
        let body_size = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        if body_size > 8 * 1024 * 1024 {
            return;
        }
        let mut body = vec![0u8; body_size as usize];
        if stream.read_exact(&mut body).await.is_err() {
            return;
        }
        let opcode = header[4];
        let mut authentic = true;
        let mut types = Vec::new();
        // Only VideoFrame bodies are encrypted.
        if opcode == 0 {
            match &mut decoder {
                ScreenDecoder::Aes(aes) => aes.apply(&mut body),
                ScreenDecoder::ChaCha { key, counter } => {
                    match aead_open(key, &nonce_from_counter(*counter), &header, &body) {
                        Ok(plain) => body = plain,
                        Err(_) => authentic = false,
                    }
                    *counter += 1;
                }
            }
            types = nal_types(&body);
        }
        {
            let mut seen = lock(&observed);
            if opcode == 0 {
                seen.video_frames += 1;
                if !authentic || types.is_empty() {
                    seen.bad_video_frames += 1;
                }
            }
            let message = ScreenMessage {
                header: header.to_vec(),
                body,
                nal_types: types,
                authentic,
            };
            push_bounded(&mut seen.screen, message, SCREEN_KEEP);
        }
        let _ = reports.try_send(CarReport::ScreenHeader { opcode, body_size });
    }
}

/// Receives RTP (spec 03 §11.2), checks the layout and keeps the PCM.
async fn audio_sink(
    socket: Arc<UdpSocket>,
    control: UdpSocket,
    payload_type: u8,
    cipher: AudioCipher,
    index: usize,
    observed: Arc<Mutex<Observed>>,
) {
    // Kept open: the phone may send sync packets here.
    let _control = control;
    let mut buf = [0u8; 2048];
    loop {
        let Ok((n, _)) = socket.recv_from(&mut buf).await else {
            return;
        };
        let datagram = &buf[..n];
        let decoded = (|| {
            let (header, rest) = datagram.split_at_checked(12)?;
            if header[0] != 0x80 || header[1] != payload_type || header[8..12] != [0; 4] {
                return None;
            }
            let seq = u16::from_be_bytes([header[2], header[3]]);
            let pcm = match &cipher {
                AudioCipher::Plain => rest.to_vec(),
                AudioCipher::ChaCha { key } => {
                    // header | ciphertext | tag (16) | nonce (8, LE counter);
                    // AAD = timestamp and SSRC.
                    let (sealed, nonce) = rest.split_at_checked(rest.len().checked_sub(8)?)?;
                    let counter = u64::from_le_bytes(nonce.try_into().ok()?);
                    aead_open(key, &nonce_from_counter(counter), &header[4..12], sealed).ok()?
                }
            };
            if pcm.len() % 2 != 0 {
                return None;
            }
            let samples: Vec<i16> = pcm
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| i16::from_be_bytes(*c))
                .collect();
            Some((seq, samples, rest.len()))
        })();
        let mut seen = lock(&observed);
        let Some(stream) = seen.audio.get_mut(index) else {
            return;
        };
        match decoded {
            Some((seq, samples, payload_len)) => {
                stream.packets += 1;
                stream.first_seq.get_or_insert(seq);
                stream.last_seq = seq;
                stream.last_payload_len = payload_len;
                stream.samples.extend_from_slice(&samples);
                let extra = stream.samples.len().saturating_sub(AUDIO_KEEP);
                stream.samples.drain(..extra);
            }
            None => stream.bad_packets += 1,
        }
    }
}

#[cfg(test)]
mod tests;
