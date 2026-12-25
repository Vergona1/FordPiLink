#![allow(clippy::expect_used, clippy::unwrap_used)]
//! End-to-end voice turn against loopback mock servers.
//!
//! Button press -> car microphone PCM -> transcription WebSocket -> Responses SSE with a
//! function call -> the car tool (Spotify pause) through the in-process MCP bridge -> the
//! function output back to the model -> final text -> Realtime TTS WebSocket -> PCM to the
//! car speaker. Car audio and the music service are fakes; OpenAI is three local mocks.

#[path = "voice_turn/live.rs"]
mod live;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carlink_assistant::audio::{encode_pcm_b64, tone};
use carlink_assistant::budget::{SpendMeter, Usage};
use carlink_assistant::openai::{HostPolicy, OpenAi};
use carlink_assistant::session::Runtime;
use carlink_assistant::{Assistant, AssistantDeps, spend};
use carlink_core::apps::{
    AppInfo, CallState, CallStatus, Contact, MusicItem, MusicKind, MusicTarget, NowPlaying, SeekTo,
    VideoItem, VideoStatus, VideoTarget,
};
use carlink_core::config::Config;
use carlink_core::config::assistant::AssistantBackend;
use carlink_core::media::{AudioFormat, PcmChunk};
use carlink_core::nav::{
    Destination, FuelQuery, GeoPoint, NavApp, NavDelivery, NavOutcome, NavRequest, NavStatus,
    Place, PlaceQuery, PlaceSuggestion, ReportKind, RouteProgress,
};
use carlink_core::services::{
    AppLauncher, MusicPlayer, Navigator, SpeechAudio, SpeechCloseReason, SpeechControl,
    SpeechDirection, SpeechKind, SpeechRequest, SpeechStream, Telephony, VideoPlayer,
};
use carlink_core::shutdown::ShutdownHandle;
use carlink_core::vehicle::VehicleBus;
use carlink_core::{
    AppId, AssistantPhase, CoreEvent, EventBus, Secret, ServiceError, ServiceResult, ToastLevel,
    VoiceTrigger,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

/// Starts and ends of tool calls, in order.
type ToolLog = Arc<Mutex<Vec<&'static str>>>;

const KEY: &str = "sk-test-KEY-1234567890";

fn unavailable<T>() -> ServiceResult<T> {
    Err(ServiceError::unavailable("not used in this test"))
}

/// Records what the car asked the music service to do.
#[derive(Default)]
struct FakeMusic {
    pauses: AtomicU32,
    plays: AtomicU32,
    volumes: AtomicU32,
    /// Pausing takes this long, to hold a tool call open.
    pause_ms: u64,
    /// Starting to play takes this long.
    play_ms: u64,
    log: ToolLog,
}

#[async_trait]
impl MusicPlayer for FakeMusic {
    async fn search(&self, _: &str, _: &[MusicKind], _: usize) -> ServiceResult<Vec<MusicItem>> {
        unavailable()
    }
    async fn play(&self, _: MusicTarget) -> ServiceResult<MusicItem> {
        self.plays.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(self.play_ms)).await;
        unavailable()
    }
    async fn pause(&self) -> ServiceResult<()> {
        self.log.lock().unwrap().push("pause+");
        if self.pause_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.pause_ms)).await;
        }
        self.pauses.fetch_add(1, Ordering::SeqCst);
        self.log.lock().unwrap().push("pause-");
        Ok(())
    }
    async fn resume(&self) -> ServiceResult<()> {
        unavailable()
    }
    async fn next(&self) -> ServiceResult<()> {
        unavailable()
    }
    async fn previous(&self) -> ServiceResult<()> {
        unavailable()
    }
    async fn seek(&self, _: SeekTo) -> ServiceResult<()> {
        unavailable()
    }
    async fn queue(&self, _: MusicTarget) -> ServiceResult<MusicItem> {
        unavailable()
    }
    async fn set_volume(&self, _: u8) -> ServiceResult<()> {
        self.volumes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn now_playing(&self) -> ServiceResult<Option<NowPlaying>> {
        Ok(None)
    }
    async fn set_liked(&self, _: bool) -> ServiceResult<()> {
        unavailable()
    }
}

/// Lookups and adding a stop take `lookup_ms`.
struct FakeNav {
    lookup_ms: u64,
    log: ToolLog,
}

#[async_trait]
impl Navigator for FakeNav {
    async fn navigate(&self, _: NavRequest) -> ServiceResult<NavOutcome> {
        unavailable()
    }
    async fn search_places(&self, _: PlaceQuery) -> ServiceResult<Vec<Place>> {
        self.log.lock().unwrap().push("places+");
        tokio::time::sleep(Duration::from_millis(self.lookup_ms)).await;
        self.log.lock().unwrap().push("places-");
        Ok(Vec::new())
    }
    async fn suggest(
        &self,
        _: &str,
        _: &str,
        _: Option<GeoPoint>,
    ) -> ServiceResult<Vec<PlaceSuggestion>> {
        unavailable()
    }
    async fn resolve_suggestion(&self, _: &PlaceSuggestion, _: &str) -> ServiceResult<Place> {
        unavailable()
    }
    async fn find_fuel(&self, _: FuelQuery) -> ServiceResult<Vec<Place>> {
        self.log.lock().unwrap().push("fuel+");
        // Shorter than the places lookup: the calls end in another order than they were made.
        tokio::time::sleep(Duration::from_millis(self.lookup_ms / 2)).await;
        self.log.lock().unwrap().push("fuel-");
        Ok(Vec::new())
    }
    async fn cancel(&self) -> ServiceResult<()> {
        unavailable()
    }
    async fn status(&self) -> ServiceResult<NavStatus> {
        self.log.lock().unwrap().push("status");
        Ok(NavStatus::default())
    }
    async fn add_stop(&self, stop: Destination) -> ServiceResult<NavOutcome> {
        tokio::time::sleep(Duration::from_millis(self.lookup_ms)).await;
        self.log.lock().unwrap().push("stop");
        Ok(NavOutcome {
            status: NavDelivery::Started,
            destination: stop,
            app: NavApp::Waze,
            candidates: Vec::new(),
            reason: None,
        })
    }
    async fn report(&self, kind: ReportKind) -> ServiceResult<()> {
        self.log.lock().unwrap().push(match kind {
            ReportKind::Police => "police",
            _ => "another report",
        });
        Ok(())
    }
    async fn progress(&self) -> ServiceResult<RouteProgress> {
        self.log.lock().unwrap().push("progress");
        Ok(RouteProgress {
            minutes_left: Some(12),
            ..RouteProgress::default()
        })
    }
    async fn recents(&self, _: usize) -> ServiceResult<Vec<Destination>> {
        unavailable()
    }
}

struct FakeVideo;

#[async_trait]
impl VideoPlayer for FakeVideo {
    async fn search(&self, _: &str, _: usize) -> ServiceResult<Vec<VideoItem>> {
        unavailable()
    }
    async fn play(&self, _: VideoTarget) -> ServiceResult<VideoItem> {
        unavailable()
    }
    async fn pause(&self) -> ServiceResult<()> {
        unavailable()
    }
    async fn resume(&self) -> ServiceResult<()> {
        unavailable()
    }
    async fn set_muted(&self, _: bool) -> ServiceResult<()> {
        unavailable()
    }
    async fn set_volume(&self, _: u8) -> ServiceResult<()> {
        unavailable()
    }
    async fn seek(&self, _: SeekTo) -> ServiceResult<()> {
        unavailable()
    }
    async fn next(&self) -> ServiceResult<()> {
        unavailable()
    }
    async fn previous(&self) -> ServiceResult<()> {
        unavailable()
    }
    async fn set_fullscreen(&self, _: bool) -> ServiceResult<()> {
        unavailable()
    }
    async fn close(&self) -> ServiceResult<()> {
        unavailable()
    }
    async fn status(&self) -> ServiceResult<VideoStatus> {
        Ok(VideoStatus::default())
    }
    async fn back(&self) -> ServiceResult<bool> {
        Ok(false)
    }
    async fn type_text(&self, _text: &str) -> ServiceResult<()> {
        Ok(())
    }
    async fn leave_field(&self) -> ServiceResult<()> {
        Ok(())
    }
}

/// Phone double whose call state the test drives.
struct FakePhone {
    calls: Arc<watch::Sender<CallState>>,
    dials: Arc<AtomicU32>,
}

#[async_trait]
impl Telephony for FakePhone {
    async fn dial(&self, _: &str) -> ServiceResult<()> {
        self.dials.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn answer(&self) -> ServiceResult<()> {
        unavailable()
    }
    async fn hang_up(&self) -> ServiceResult<()> {
        unavailable()
    }
    async fn send_dtmf(&self, _: &str) -> ServiceResult<()> {
        unavailable()
    }
    async fn set_muted(&self, _: bool) -> ServiceResult<()> {
        unavailable()
    }
    async fn call_state(&self) -> ServiceResult<CallState> {
        Ok(self.calls.borrow().clone())
    }
    fn watch_calls(&self) -> watch::Receiver<CallState> {
        self.calls.subscribe()
    }
    async fn find_contacts(&self, _: &str, _: usize) -> ServiceResult<Vec<Contact>> {
        unavailable()
    }
}

struct FakeLauncher;

#[async_trait]
impl AppLauncher for FakeLauncher {
    async fn launch(&self, _: AppId) -> ServiceResult<()> {
        unavailable()
    }
    async fn close(&self, _: AppId) -> ServiceResult<()> {
        unavailable()
    }
    async fn go_home(&self) -> ServiceResult<()> {
        unavailable()
    }
    async fn foreground(&self) -> ServiceResult<AppId> {
        Ok(AppId::Home)
    }
    async fn list(&self) -> ServiceResult<Vec<AppInfo>> {
        Ok(Vec::new())
    }
}

type PlayedAt = Arc<Mutex<std::time::Instant>>;

/// Car audio double: the car's microphone plays a scripted utterance, the speaker output is
/// collected, and the session close is counted.
struct FakeSpeech {
    format: AudioFormat,
    speaker_out: mpsc::UnboundedSender<PcmChunk>,
    closes: Arc<AtomicU32>,
    /// Direction changes and speaker chunks, in the order the car saw them.
    log: Arc<Mutex<Vec<&'static str>>>,
    /// The driver repeats the utterance (for follow-up turns).
    repeat: bool,
    /// Opening the stream takes this long.
    open_ms: u64,
    mic: Option<Vec<(u32, bool)>>,
    noise_from_ms: Option<u32>,
    dead_mic: bool,
    slow_speaker: bool,
}

struct FakeControl {
    /// When everything sent to the car has been played. Only with a speaker that takes time.
    played_at: Option<PlayedAt>,
    closed: watch::Sender<Option<SpeechCloseReason>>,
    closes: Arc<AtomicU32>,
    log: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl SpeechControl for FakeControl {
    async fn set_direction(&self, direction: SpeechDirection) -> ServiceResult<()> {
        self.log.lock().unwrap().push(match direction {
            SpeechDirection::Speaking => "speaking",
            SpeechDirection::Listening => "listening",
        });
        Ok(())
    }
    async fn flush_playout(&self) -> ServiceResult<()> {
        self.log.lock().unwrap().push("flush");
        if let Some(at) = &self.played_at {
            *at.lock().unwrap() = std::time::Instant::now();
        }
        Ok(())
    }
    fn queued_ms(&self) -> u32 {
        self.played_at.as_ref().map_or(0, |at| {
            let left = at
                .lock()
                .unwrap()
                .saturating_duration_since(std::time::Instant::now());
            left.as_millis() as u32
        })
    }
    async fn close(&self) -> ServiceResult<()> {
        if self.closed.borrow().is_none() {
            self.closes.fetch_add(1, Ordering::SeqCst);
            self.log.lock().unwrap().push("close");
        }
        self.closed.send_replace(Some(SpeechCloseReason::Done));
        Ok(())
    }
    fn closed(&self) -> watch::Receiver<Option<SpeechCloseReason>> {
        self.closed.subscribe()
    }
}

#[async_trait]
impl SpeechAudio for FakeSpeech {
    fn is_available(&self, kind: SpeechKind) -> bool {
        kind == SpeechKind::Assistant
    }
    async fn open(&self, _: SpeechRequest) -> ServiceResult<SpeechStream> {
        tokio::time::sleep(Duration::from_millis(self.open_ms)).await;
        let (mic_tx, mic_rx) = mpsc::channel::<PcmChunk>(512);
        let (speaker_tx, mut speaker_rx) = mpsc::channel::<PcmChunk>(64);
        let out = self.speaker_out.clone();
        let log = Arc::clone(&self.log);
        let now = std::time::Instant::now();
        let played_at = self.slow_speaker.then(|| Arc::new(Mutex::new(now)));
        let playing = played_at.clone();
        tokio::spawn(async move {
            while let Some(chunk) = speaker_rx.recv().await {
                log.lock().unwrap().push("chunk");
                if let Some(at) = &playing {
                    let mut at = at.lock().unwrap();
                    let us = chunk.samples.len() as u64 * 1_000_000;
                    let length = Duration::from_micros(us / u64::from(chunk.format.sample_rate));
                    *at = (*at).max(std::time::Instant::now()) + length;
                }
                if out.send(chunk).is_err() {
                    break;
                }
            }
        });
        // 600 ms of quiet while the listening earcon plays, then 500 ms of "speech" and 2.4 s of
        // quiet, in real-time 20 ms frames (the car's microphone is real time too).
        let format = self.format;
        let mut script = vec![0i16; format.sample_rate as usize * 6 / 10];
        script.extend(tone(format.sample_rate, 300.0, 500, 0.3));
        script.extend(vec![0i16; format.sample_rate as usize * 24 / 10]);
        let rounds = match (self.dead_mic, self.repeat) {
            (true, _) => 0,
            (_, true) => 8,
            _ => 1,
        };
        if let Some(parts) = &self.mic {
            script.clear();
            let mut at = 0;
            for (ms, voice) in parts.iter().chain(&[(30_000, false)]) {
                for _ in 0..ms / 50 {
                    // The noise is above the detector's thresholds and never steady.
                    let level = match self.noise_from_ms {
                        _ if *voice => 0.3,
                        Some(from) if at >= from => [0.04, 0.065][at as usize / 100 % 2],
                        _ => 0.0,
                    };
                    script.extend(tone(format.sample_rate, 300.0, 50, level));
                    at += 50;
                }
            }
        }
        tokio::spawn(async move {
            // An interval catches up, so coarse timers do not slow the audio down.
            let mut frames = tokio::time::interval(Duration::from_millis(20));
            for _ in 0..rounds {
                for frame in script.chunks(format.sample_rate as usize / 50) {
                    if mic_tx
                        .send(PcmChunk::new(format, frame.to_vec()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    frames.tick().await;
                }
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let (closed, _) = watch::channel(None);
        Ok(SpeechStream {
            format,
            mic: mic_rx,
            speaker: speaker_tx,
            control: Arc::new(FakeControl {
                played_at,
                closed,
                closes: Arc::clone(&self.closes),
                log: Arc::clone(&self.log),
            }),
        })
    }
}

/// What the mock OpenAI servers saw.
#[derive(Default)]
struct Seen {
    http_bodies: Mutex<Vec<Value>>,
    http_auth: Mutex<Vec<String>>,
    http_heads: AtomicU32,
    transcriber_connections: AtomicU32,
    ws_transcription: Mutex<Vec<String>>,
    ws_tts: Mutex<Vec<String>>,
    ws_tts_requests: Mutex<Vec<Value>>,
}

/// How the mock services and the fake car behave in one test.
#[derive(Clone)]
struct Mock {
    /// The speech socket never answers `response.create`.
    silent_tts: bool,
    /// The speech socket waits this long before it ends a response (keeps the reply "speaking").
    tts_hold_ms: u64,
    /// Requests carrying this bearer key get HTTP 401.
    reject_key: Option<String>,
    /// HTTP status of the first requests to the model; 0 never answers. Later ones are served.
    failures: Vec<u16>,
    /// The function calls of the model's first round in every later turn.
    later_calls: Vec<(&'static str, &'static str)>,
    /// What the transcriber hears, turn by turn; "pause the music" after the last one.
    transcripts: Vec<&'static str>,
    /// The transcription socket closes after its first transcript, and no new one opens.
    transcriber_drop: bool,
    /// The function calls of the model's first round: `(name, arguments JSON)`.
    calls: Vec<(&'static str, &'static str)>,
    /// The transcription socket answers `session.update` with an error and never transcribes.
    transcriber_error: bool,
    /// The transcription socket closes right after `session.update`.
    transcriber_close: bool,
    /// `spotify_pause` takes this long.
    pause_ms: u64,
    /// Starting media takes this long.
    play_ms: u64,
    /// The driver repeats the utterance.
    repeat_mic: bool,
    /// Opening the car audio takes this long.
    open_ms: u64,
    /// The transcription server accepts the connection but never answers the handshake.
    transcriber_hang: bool,
    /// The speech socket streams audio in real time for this long before it ends a response.
    tts_stream_ms: u64,
    /// `search_places` and `add_stop` take this long, `find_fuel` half of it.
    lookup_ms: u64,
    /// The model says this before its function calls.
    preamble: Option<&'static str>,
    /// The model answers every request with function calls.
    always_call: bool,
    /// What the microphone hears: `(length in ms, voice)`, then quiet. Default: one utterance.
    mic: Option<Vec<(u32, bool)>>,
    /// From here on the car is noisy: the scripted microphone is never quiet again.
    noise_from_ms: Option<u32>,
    /// The car takes as long to play audio as it lasts. Otherwise it is played at once.
    slow_speaker: bool,
    /// The car opens the audio session but sends no microphone audio.
    dead_mic: bool,
}

impl Default for Mock {
    fn default() -> Self {
        Self {
            silent_tts: false,
            tts_hold_ms: 0,
            reject_key: None,
            failures: Vec::new(),
            later_calls: Vec::new(),
            transcripts: Vec::new(),
            transcriber_drop: false,
            calls: vec![("spotify_pause", "{}")],
            transcriber_error: false,
            transcriber_close: false,
            pause_ms: 0,
            play_ms: 0,
            repeat_mic: false,
            open_ms: 0,
            transcriber_hang: false,
            tts_stream_ms: 0,
            lookup_ms: 0,
            preamble: None,
            always_call: false,
            mic: None,
            noise_from_ms: None,
            slow_speaker: false,
            dead_mic: false,
        }
    }
}

async fn read_http_request(sock: &mut TcpStream) -> Option<(String, String)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let content_length = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
    Some((head, body))
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| {
            format!(
                "event: {}\ndata: {}\n\n",
                e["type"].as_str().unwrap_or(""),
                e
            )
        })
        .collect()
}

async fn spawn_http(seen: Arc<Seen>, mock: Mock) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let seen = Arc::clone(&seen);
            let mock = mock.clone();
            tokio::spawn(async move {
                let Some((head, body)) = read_http_request(&mut sock).await else {
                    return;
                };
                if head.starts_with("HEAD ") {
                    // The prewarm request.
                    seen.http_heads.fetch_add(1, Ordering::SeqCst);
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = sock.shutdown().await;
                    return;
                }
                let auth = head
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("authorization: ")
                            .or_else(|| l.strip_prefix("Authorization: "))
                    })
                    .unwrap_or_default()
                    .to_string();
                seen.http_auth.lock().unwrap().push(auth.clone());
                if mock
                    .reject_key
                    .as_ref()
                    .is_some_and(|k| auth == format!("Bearer {k}"))
                {
                    let body = r#"{"error":{"code":"invalid_api_key","message":"Incorrect API key provided"}}"#;
                    let response = format!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(response.as_bytes()).await;
                    let _ = sock.shutdown().await;
                    return;
                }
                let request: Value = serde_json::from_str(&body).expect("request JSON");
                let earlier = seen.http_bodies.lock().unwrap().len();
                if let Some(status) = mock.failures.get(earlier) {
                    seen.http_bodies.lock().unwrap().push(request);
                    if *status == 0 {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        return;
                    }
                    let body = r#"{"error":{"code":"some_code","message":"some reason"}}"#;
                    let response = format!(
                        "HTTP/1.1 {status} Failed\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(response.as_bytes()).await;
                    let _ = sock.shutdown().await;
                    return;
                }
                let is_output = |i: &Value| i["type"] == "function_call_output";
                let items = request["input"].as_array().cloned().unwrap_or_default();
                let later = !mock.later_calls.is_empty() && items.iter().any(is_output);
                let has_output = if later {
                    items.last().is_some_and(is_output)
                } else {
                    items.iter().any(is_output)
                };
                seen.http_bodies.lock().unwrap().push(request);
                let events = if has_output && !mock.always_call {
                    vec![
                        json!({"type": "response.output_text.delta", "delta": "Paused the music. "}),
                        json!({"type": "response.output_text.delta", "delta": "Enjoy the drive."}),
                        json!({"type": "response.output_item.done", "item": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Paused the music. Enjoy the drive."}]}}),
                        json!({"type": "response.completed", "response": {"usage": {"total_tokens": 99}}}),
                    ]
                } else {
                    let mut events = vec![
                        json!({"type": "response.output_item.done", "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "enc"}}),
                    ];
                    if let Some(text) = mock.preamble {
                        events.push(json!({"type": "response.output_text.delta", "delta": text}));
                        events.push(json!({"type": "response.output_item.done", "item": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}}));
                    }
                    let calls = if later {
                        &mock.later_calls
                    } else {
                        &mock.calls
                    };
                    for (i, (name, arguments)) in calls.iter().enumerate() {
                        let n = i + 1 + usize::from(later) * 10;
                        events.push(json!({"type": "response.output_item.done", "item": {"type": "function_call", "id": format!("fc_{n}"), "call_id": format!("call_{n}"), "name": name, "arguments": arguments}}));
                    }
                    events.push(json!({"type": "response.completed", "response": {"usage": {"total_tokens": 42}}}));
                    events
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{}",
                    sse(&events)
                );
                let _ = sock.write_all(response.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    addr
}

/// Transcription mock: records the client's events, answers a commit with a transcript.
/// Accepts any number of connections (one per voice session).
async fn spawn_transcriber(seen: Arc<Seen>, mock: Mock) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let seen = Arc::clone(&seen);
            let mock = mock.clone();
            let earlier = seen.transcriber_connections.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut turn = 0;
                if mock.transcriber_hang || (mock.transcriber_drop && earlier > 0) {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    drop(sock);
                    return;
                }
                let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else {
                    return;
                };
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(text) = msg else { continue };
                    let v: Value = serde_json::from_str(text.as_str()).expect("client JSON");
                    let kind = v["type"].as_str().unwrap_or_default().to_string();
                    seen.ws_transcription.lock().unwrap().push(kind.clone());
                    if kind == "session.update" && mock.transcriber_close {
                        let _ = ws.close(None).await;
                        return;
                    }
                    if kind == "session.update" && mock.transcriber_error {
                        let reply = json!({"type": "error", "error": {"type": "invalid_request_error", "message": "The model `gpt-live-transcribe` does not exist"}});
                        if ws
                            .send(Message::Text(reply.to_string().into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    if kind == "input_audio_buffer.commit" && !mock.transcriber_error {
                        let text = mock.transcripts.get(turn).unwrap_or(&"pause the music");
                        turn += 1;
                        let reply = json!({"type": "conversation.item.input_audio_transcription.completed", "transcript": text});
                        if ws
                            .send(Message::Text(reply.to_string().into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        if mock.transcriber_drop {
                            let _ = ws.close(None).await;
                            return;
                        }
                    }
                }
            });
        }
    });
    addr
}

/// Realtime TTS mock: acknowledges the session, then answers each `response.create` with two
/// audio deltas at 24 kHz. Accepts any number of connections (one per reply).
async fn spawn_tts(seen: Arc<Seen>, mock: Mock) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let seen = Arc::clone(&seen);
            let mock = mock.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else {
                    return;
                };
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(text) = msg else { continue };
                    let v: Value = serde_json::from_str(text.as_str()).expect("client JSON");
                    let kind = v["type"].as_str().unwrap_or_default().to_string();
                    seen.ws_tts.lock().unwrap().push(kind.clone());
                    if kind == "session.update" {
                        let ack = json!({"type": "session.updated", "session": {}});
                        if ws
                            .send(Message::Text(ack.to_string().into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    if kind == "response.create" {
                        seen.ws_tts_requests.lock().unwrap().push(v.clone());
                    }
                    if kind == "response.create" && !mock.silent_tts {
                        let samples = tone(24_000, 440.0, 20, 0.2);
                        for _ in 0..2.max(mock.tts_stream_ms / 20) {
                            if mock.tts_stream_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                            let delta = json!({"type": "response.output_audio.delta", "delta": encode_pcm_b64(&samples)});
                            if ws
                                .send(Message::Text(delta.to_string().into()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        if mock.tts_hold_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(mock.tts_hold_ms)).await;
                        }
                        let done = json!({"type": "response.done", "response": {}});
                        if ws
                            .send(Message::Text(done.to_string().into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            });
        }
    });
    addr
}

struct Harness {
    seen: Arc<Seen>,
    music: Arc<FakeMusic>,
    speaker: mpsc::UnboundedReceiver<PcmChunk>,
    closes: Arc<AtomicU32>,
    events: EventBus,
    deps: AssistantDeps,
    cfg: Arc<Config>,
    calls: Arc<watch::Sender<CallState>>,
    dials: Arc<AtomicU32>,
    log: Arc<Mutex<Vec<&'static str>>>,
    http: SocketAddr,
    transcriber: SocketAddr,
    tts: SocketAddr,
    tool_log: ToolLog,
    /// Holds the usage file.
    _state: tempfile::TempDir,
}

async fn harness(format: AudioFormat) -> Harness {
    harness_with(format, Mock::default(), |_| {}).await
}

async fn harness_with(format: AudioFormat, mock: Mock, tweak: impl FnOnce(&mut Config)) -> Harness {
    let silent_tts = mock.silent_tts;
    let seen = Arc::new(Seen::default());
    let http = spawn_http(Arc::clone(&seen), mock.clone()).await;
    let transcriber = spawn_transcriber(Arc::clone(&seen), mock.clone()).await;
    let tts = spawn_tts(Arc::clone(&seen), mock.clone()).await;

    let state = tempfile::tempdir().expect("temp dir");
    let mut cfg = Config::default();
    // The live backend has its own tests in `voice_turn/live.rs`.
    cfg.assistant.backend = AssistantBackend::Pipeline;
    cfg.assistant.usage_path = state.path().join("usage.json");
    cfg.assistant.responses.url = format!("http://{http}/v1/responses");
    cfg.assistant.transcription.url =
        format!("ws://{transcriber}/v1/realtime?intent=transcription");
    cfg.assistant.tts.realtime_url = format!("ws://{tts}/v1/realtime");
    cfg.assistant.allowed_hosts = vec!["127.0.0.1".into()];
    cfg.assistant.max_followups = 0;
    cfg.assistant.idle_close_s = 1;
    if silent_tts {
        cfg.assistant.tts.timeout_ms = 400;
    }
    tweak(&mut cfg);

    let (speaker_out, speaker) = mpsc::unbounded_channel();
    let closes = Arc::new(AtomicU32::new(0));
    let log = Arc::new(Mutex::new(Vec::new()));
    let tool_log = ToolLog::default();
    let music = Arc::new(FakeMusic {
        pause_ms: mock.pause_ms,
        play_ms: mock.play_ms,
        log: Arc::clone(&tool_log),
        ..FakeMusic::default()
    });
    let events = EventBus::new(512);
    let calls = Arc::new(watch::channel(CallState::default()).0);
    let dials = Arc::new(AtomicU32::new(0));
    let deps = AssistantDeps {
        speech: Arc::new(FakeSpeech {
            format,
            speaker_out,
            closes: Arc::clone(&closes),
            log: Arc::clone(&log),
            repeat: mock.repeat_mic,
            open_ms: mock.open_ms,
            mic: mock.mic.clone(),
            noise_from_ms: mock.noise_from_ms,
            slow_speaker: mock.slow_speaker,
            dead_mic: mock.dead_mic,
        }),
        navigator: Arc::new(FakeNav {
            lookup_ms: mock.lookup_ms,
            log: Arc::clone(&tool_log),
        }),
        music: Arc::clone(&music) as Arc<dyn MusicPlayer>,
        video: Arc::new(FakeVideo),
        telephony: Arc::new(FakePhone {
            calls: Arc::clone(&calls),
            dials: Arc::clone(&dials),
        }),
        launcher: Arc::new(FakeLauncher),
        vehicle: VehicleBus::new(5_000),
        events: events.clone(),
    };
    Harness {
        seen,
        music,
        speaker,
        closes,
        events,
        deps,
        cfg: Arc::new(cfg),
        calls,
        dials,
        log,
        http,
        transcriber,
        tts,
        tool_log,
        _state: state,
    }
}

fn runtime(h: &Harness, policy: HostPolicy) -> Runtime {
    let assistant = Arc::new(h.cfg.assistant.clone());
    let openai = OpenAi::new(assistant, Secret::new(KEY), policy).expect("client");
    Runtime::with_client(Arc::clone(&h.cfg), h.deps.clone(), openai)
}

fn loopback_policy() -> HostPolicy {
    HostPolicy {
        allowed_hosts: vec!["127.0.0.1".into()],
        require_tls: false,
    }
}

fn install_crypto() {
    let _ = rustls::crypto::CryptoProvider::install_default(rustls_rustcrypto::provider());
}

/// Waits until an event matching `wanted` is published.
async fn wait_for(
    rx: &mut tokio::sync::broadcast::Receiver<CoreEvent>,
    limit: Duration,
    wanted: impl Fn(&CoreEvent) -> bool,
) -> bool {
    tokio::time::timeout(limit, async {
        loop {
            match rx.recv().await {
                Ok(e) if wanted(&e) => return true,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
            }
        }
    })
    .await
    .unwrap_or(false)
}

fn is_phase(e: &CoreEvent, phase: carlink_core::AssistantPhase) -> bool {
    matches!(e, CoreEvent::Assistant(s) if s.phase == phase)
}

fn is_error_with(e: &CoreEvent, text: &str) -> bool {
    matches!(e, CoreEvent::Assistant(s) if s.phase == carlink_core::AssistantPhase::Error
        && s.detail.as_deref().is_some_and(|d| d.contains(text)))
}

fn drain(rx: &mut tokio::sync::broadcast::Receiver<CoreEvent>) -> Vec<CoreEvent> {
    let mut out = Vec::new();
    while let Ok(e) = rx.try_recv() {
        out.push(e);
    }
    out
}

fn dictated(events: &[CoreEvent]) -> Vec<carlink_core::DictationState> {
    events
        .iter()
        .filter_map(|e| match e {
            CoreEvent::Dictation(s) => Some((**s).clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dictation_gives_text_and_asks_no_model() {
    use carlink_core::DictationPhase::{Finishing, Idle, Listening, Opening};
    install_crypto();
    let h = harness(AudioFormat::SPEECH_16K).await;
    let mut events = h.events.subscribe();
    let rt = runtime(&h, loopback_policy());
    let (_tx, mut rx) = mpsc::channel::<VoiceTrigger>(8);
    let (_handle, mut shutdown) = ShutdownHandle::new();
    let run = rt.run_dictation(&mut rx, &mut shutdown);
    let assistant = tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("ends by itself");
    assert!(!assistant);
    let all = drain(&mut events);
    let states = dictated(&all);
    let mut phases: Vec<_> = states.iter().map(|s| s.phase).collect();
    phases.dedup();
    assert_eq!(phases, [Opening, Listening, Finishing, Idle]);
    assert_eq!(states.last().unwrap().text, "pause the music");
    // Only text: no model, no tool, no assistant panel, and the car stream is closed.
    assert!(h.seen.http_bodies.lock().unwrap().is_empty());
    assert_eq!(h.music.pauses.load(Ordering::SeqCst), 0);
    assert!(!all.iter().any(|e| matches!(e, CoreEvent::Assistant(_))));
    assert_eq!(h.closes.load(Ordering::SeqCst), 1);
    assert!(!format!("{:?}", states.last().unwrap()).contains("pause"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dictation_can_be_stopped_cancelled_or_handed_to_the_assistant() {
    // Someone who does not stop speaking for ten seconds.
    let talk = Mock {
        mic: Some((0..100).map(|i| (100, i % 3 != 0)).collect()),
        ..Mock::default()
    };
    for (press, text, assistant) in [
        (VoiceTrigger::DictateStop, "pause the music", false),
        (VoiceTrigger::Cancel, "", false),
        (VoiceTrigger::Activate, "", true),
    ] {
        install_crypto();
        let h = harness_with(AudioFormat::SPEECH_16K, talk.clone(), |_| {}).await;
        let mut events = h.events.subscribe();
        let rt = runtime(&h, loopback_policy());
        let (tx, mut rx) = mpsc::channel::<VoiceTrigger>(8);
        let (_handle, mut shutdown) = ShutdownHandle::new();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let _ = tx.send(press).await;
            tokio::time::sleep(Duration::from_secs(20)).await;
        });
        let run = rt.run_dictation(&mut rx, &mut shutdown);
        let got = tokio::time::timeout(Duration::from_secs(7), run)
            .await
            .expect("ends on the press");
        assert_eq!(got, assistant, "{press:?}");
        let last = dictated(&drain(&mut events)).pop().unwrap();
        assert_eq!(last.phase, carlink_core::DictationPhase::Idle);
        assert_eq!(last.text, text, "{press:?}");
        assert_eq!(h.closes.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dictation_can_be_stopped_while_the_car_opens() {
    for (press, assistant) in [
        (VoiceTrigger::DictateStop, false),
        (VoiceTrigger::Cancel, false),
        (VoiceTrigger::Activate, true),
    ] {
        install_crypto();
        let mock = Mock {
            open_ms: 5_000,
            ..Mock::default()
        };
        let h = harness_with(AudioFormat::SPEECH_16K, mock, |_| {}).await;
        let mut events = h.events.subscribe();
        let rt = runtime(&h, loopback_policy());
        let (tx, mut rx) = mpsc::channel::<VoiceTrigger>(8);
        let (_handle, mut shutdown) = ShutdownHandle::new();
        tx.send(press).await.unwrap();
        let run = rt.run_dictation(&mut rx, &mut shutdown);
        let got = tokio::time::timeout(Duration::from_secs(3), run)
            .await
            .expect("ends on the press");
        assert_eq!(got, assistant, "{press:?}");
        let states = dictated(&drain(&mut events));
        let last = states.last().unwrap();
        assert_eq!(last.phase, carlink_core::DictationPhase::Idle);
        assert_eq!(last.text, "", "{press:?}");
        assert!(
            !states
                .iter()
                .any(|s| s.phase == carlink_core::DictationPhase::Listening),
            "{press:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_press_while_media_starts_drops_it_and_is_handed_on() {
    for (press, handed_on) in [
        (VoiceTrigger::Activate, Some(VoiceTrigger::Activate)),
        (VoiceTrigger::Dictate, Some(VoiceTrigger::Dictate)),
        (VoiceTrigger::Cancel, None),
    ] {
        install_crypto();
        let mock = Mock {
            calls: vec![
                ("spotify_play", r#"{"query":"jazz"}"#),
                ("spotify_play", r#"{"query":"blues"}"#),
            ],
            play_ms: 4_000,
            ..Mock::default()
        };
        let h = harness_with(AudioFormat::SPEECH_16K, mock, |_| {}).await;
        let rt = runtime(&h, loopback_policy());
        let (tx, mut rx) = mpsc::channel::<VoiceTrigger>(8);
        let (_handle, mut shutdown) = ShutdownHandle::new();
        let music = Arc::clone(&h.music);
        let presser = tokio::spawn(async move {
            while music.plays.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // The release of an earlier press changes nothing.
            tx.send(VoiceTrigger::Release { held_ms: 900 })
                .await
                .unwrap();
            tx.send(press).await.unwrap();
            (tx, std::time::Instant::now())
        });
        let run = rt.run_session(&mut rx, &mut shutdown);
        let got = tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("ended");
        let (_tx, pressed_at) = presser.await.unwrap();
        assert!(pressed_at.elapsed() < Duration::from_secs(2), "{press:?}");
        assert_eq!(got, handed_on, "{press:?}");
        assert_eq!(h.music.plays.load(Ordering::SeqCst), 1, "{press:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_model_does_not_block_the_key() {
    install_crypto();
    let mock = Mock {
        failures: vec![403, 403],
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |_| {}).await;
    let mut events = h.events.subscribe();
    let rt = runtime(&h, loopback_policy());
    let (_tx, mut rx) = mpsc::channel::<VoiceTrigger>(8);
    let (_handle, mut shutdown) = ShutdownHandle::new();
    for request in 1..=2 {
        let run = rt.run_session(&mut rx, &mut shutdown);
        tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("ended");
        assert_eq!(h.seen.http_bodies.lock().unwrap().len(), request);
    }
    let events = drain(&mut events);
    assert!(events.iter().any(|e| is_error_with(e, "refused")));
    assert!(!events.iter().any(|e| is_error_with(e, "key")));
}

/// How often a failure was shown: the error states and the error toasts.
fn failures_shown(events: &[CoreEvent]) -> (usize, usize) {
    let states = events
        .iter()
        .filter(|e| matches!(e, CoreEvent::Assistant(s) if s.phase == AssistantPhase::Error))
        .count();
    let toasts = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                CoreEvent::Toast {
                    level: ToastLevel::Error,
                    ..
                }
            )
        })
        .count();
    (states, toasts)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_any_failure_the_next_press_works() {
    install_crypto();
    let failures = [429, 500, 503, 0];
    let mock = Mock {
        failures: failures.to_vec(),
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |cfg| {
        cfg.assistant.responses.timeout_ms = 1_500;
    })
    .await;
    let rt = runtime(&h, loopback_policy());
    let (_tx, mut rx) = mpsc::channel::<VoiceTrigger>(8);
    let (_handle, mut shutdown) = ShutdownHandle::new();
    for (nth, status) in failures.iter().enumerate() {
        let mut events = h.events.subscribe();
        let run = rt.run_session(&mut rx, &mut shutdown);
        tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("ended");
        assert_eq!(h.seen.http_bodies.lock().unwrap().len(), nth + 1);
        let events = drain(&mut events);
        assert_eq!(failures_shown(&events), (1, 1), "HTTP {status}");
        assert_eq!(h.closes.load(Ordering::SeqCst) as usize, nth + 1);
    }
    assert_eq!(h.music.pauses.load(Ordering::SeqCst), 0);
    let mut events = h.events.subscribe();
    let run = rt.run_session(&mut rx, &mut shutdown);
    tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("ended");
    assert_eq!(failures_shown(&drain(&mut events)), (0, 0));
    assert_eq!(h.music.pauses.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_network_every_press_gives_one_message() {
    for backend in [AssistantBackend::Pipeline, AssistantBackend::Live] {
        install_crypto();
        // Nobody listens on this port any more.
        let gone = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = gone.local_addr().unwrap();
        drop(gone);
        let h = harness_with(AudioFormat::SPEECH_16K, Mock::default(), |cfg| {
            cfg.assistant.backend = backend;
            cfg.assistant.live.url = format!("ws://{addr}/v1/live");
            cfg.assistant.transcription.url = format!("ws://{addr}/v1/realtime");
        })
        .await;
        let rt = runtime(&h, loopback_policy());
        let (_tx, mut rx) = mpsc::channel::<VoiceTrigger>(8);
        let (_handle, mut shutdown) = ShutdownHandle::new();
        for press in 1..=3 {
            let mut events = h.events.subscribe();
            let run = rt.run_session(&mut rx, &mut shutdown);
            tokio::time::timeout(Duration::from_secs(20), run)
                .await
                .expect("ended");
            let events = drain(&mut events);
            assert_eq!(failures_shown(&events), (1, 1), "{backend:?} {press}");
            assert!(events.iter().any(|e| is_error_with(e, "connection")));
            let last = events.iter().rev().find_map(|e| match e {
                CoreEvent::Assistant(s) => Some(s.phase),
                _ => None,
            });
            assert_eq!(last, Some(AssistantPhase::Idle), "{backend:?} {press}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_key_can_be_added_replaced_and_removed_while_running() {
    /// Like the component that writes it: a new file is moved over the old one.
    fn put(file: &std::path::Path, key: &str) {
        let new = file.with_extension("new");
        std::fs::write(&new, key).unwrap();
        std::fs::rename(&new, file).unwrap();
    }
    install_crypto();
    let dir = tempfile::tempdir().expect("temp dir");
    let (h, assistant, file) = assistant_with_key_file(Mock::default(), dir.path()).await;
    std::fs::remove_file(&file).unwrap();
    let mut events = h.events.subscribe();
    let (tx, rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, shutdown) = ShutdownHandle::new();
    let task = tokio::spawn(assistant.run(rx, shutdown));

    for key in [None, Some(OLD_KEY), Some(NEW_KEY), None, Some(OLD_KEY)] {
        match key {
            Some(key) => put(&file, key),
            None => {
                let _ = std::fs::remove_file(&file);
            }
        }
        let before = h.seen.http_auth.lock().unwrap().len();
        tx.send(VoiceTrigger::Activate).await.unwrap();
        if let Some(key) = key {
            let ended = wait_for(&mut events, Duration::from_secs(20), |e| {
                matches!(e, CoreEvent::MediaInterrupted(false))
            });
            assert!(ended.await);
            let auth = h.seen.http_auth.lock().unwrap().clone();
            assert!(auth.len() > before);
            let right = auth[before..].iter().all(|a| a.ends_with(key));
            assert!(right, "another key was used");
        } else {
            let told = wait_for(
                &mut events,
                Duration::from_secs(5),
                |e| matches!(e, CoreEvent::Toast { text, .. } if text.contains("not set up")),
            );
            assert!(told.await);
            assert_eq!(h.seen.http_auth.lock().unwrap().len(), before);
        }
    }

    shutdown_handle.trigger();
    let result = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("run stops");
    assert!(result.unwrap().is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopening_the_transcriber_can_be_cancelled() {
    install_crypto();
    let mock = Mock {
        transcriber_drop: true,
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |cfg| {
        cfg.assistant.max_followups = 3;
    })
    .await;
    let rt = runtime(&h, loopback_policy());
    let (tx, mut rx) = mpsc::channel::<VoiceTrigger>(8);
    let (_handle, mut shutdown) = ShutdownHandle::new();
    let seen = Arc::clone(&h.seen);
    let canceller = tokio::spawn(async move {
        while seen.transcriber_connections.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tx.send(VoiceTrigger::Cancel).await.unwrap();
        (tx, std::time::Instant::now())
    });
    let run = rt.run_session(&mut rx, &mut shutdown);
    tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("ended");
    let (_tx, cancelled_at) = canceller.await.unwrap();
    // The cancel tone and closing take a moment; the connection would take five seconds.
    let took = cancelled_at.elapsed();
    assert!(took < Duration::from_secs(3), "took {took:?}");
    assert_eq!(h.closes.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pipeline_dials_only_after_the_drivers_own_yes() {
    for (answer, dials) in [("Yes, please.", 1), ("What time is it?", 0)] {
        install_crypto();
        let mock = Mock {
            calls: vec![("phone_call", r#"{"number":"+15551234567"}"#)],
            later_calls: vec![(
                "phone_call",
                r#"{"number":"+15551234567","confirmed":true}"#,
            )],
            transcripts: vec!["Call the office", answer],
            repeat_mic: true,
            ..Mock::default()
        };
        let h = harness_with(AudioFormat::SPEECH_16K, mock, |cfg| {
            cfg.assistant.max_followups = 1;
            cfg.assistant.idle_close_s = 6;
        })
        .await;
        let rt = runtime(&h, loopback_policy());
        let (_tx, mut rx) = mpsc::channel::<VoiceTrigger>(8);
        let (_handle, mut shutdown) = ShutdownHandle::new();
        let run = rt.run_session(&mut rx, &mut shutdown);
        tokio::time::timeout(Duration::from_secs(30), run)
            .await
            .expect("ended");
        assert_eq!(h.seen.http_bodies.lock().unwrap().len(), 4, "{answer}");
        assert_eq!(h.dials.load(Ordering::SeqCst), dials, "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dictation_is_refused_during_a_call() {
    install_crypto();
    let h = harness(AudioFormat::SPEECH_16K).await;
    h.calls.send_modify(|c| c.status = CallStatus::Active);
    let mut events = h.events.subscribe();
    let rt = runtime(&h, loopback_policy());
    let (_tx, mut rx) = mpsc::channel::<VoiceTrigger>(8);
    let (_handle, mut shutdown) = ShutdownHandle::new();
    rt.run_dictation(&mut rx, &mut shutdown).await;
    let last = dictated(&drain(&mut events)).pop().unwrap();
    assert_eq!(last.detail.as_deref(), Some("A call is in progress"));
    assert_eq!(h.closes.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_voice_turn_runs_tool_and_speaks_reply() {
    install_crypto();
    // The car negotiates 16 kHz, so both directions are resampled.
    let mut h = harness(AudioFormat::SPEECH_16K).await;
    let mut events = h.events.subscribe();
    let rt = runtime(&h, loopback_policy());
    let (_trig_tx, mut trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, mut shutdown) = ShutdownHandle::new();
    // Assistant::run consumes the Activate before a session starts; the channel stays open.

    let run = tokio::time::timeout(
        Duration::from_secs(30),
        rt.run_session(&mut trig_rx, &mut shutdown),
    )
    .await;
    assert!(run.is_ok(), "the voice session did not finish in time");
    shutdown_handle.trigger();
    let all = drain(&mut events);

    // The model was asked twice: once for the tool call, once with its output.
    let bodies = h.seen.http_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "requests: {bodies:?}");
    let second_input = bodies[1]["input"].as_array().unwrap();
    let output_item = second_input
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .expect("function output sent back");
    assert_eq!(output_item["call_id"], json!("call_1"));
    let output: Value = serde_json::from_str(output_item["output"].as_str().unwrap()).unwrap();
    assert_eq!(output["ok"], json!(true), "{output}");
    assert!(bodies[0]["tools"].as_array().map_or(0, Vec::len) >= 30);
    assert_eq!(bodies[0]["store"], json!(false));
    assert!(
        bodies[0]["include"].as_array().is_some(),
        "encrypted reasoning requested"
    );

    // The tool reached the music service exactly once.
    assert_eq!(h.music.pauses.load(Ordering::SeqCst), 1);

    // Transcription: audio was streamed, committed once.
    let t = h.seen.ws_transcription.lock().unwrap().clone();
    assert!(t.iter().any(|k| k == "input_audio_buffer.append"), "{t:?}");
    assert_eq!(
        t.iter()
            .filter(|k| *k == "input_audio_buffer.commit")
            .count(),
        1,
        "{t:?}"
    );

    // TTS: one sentence per response.create, and PCM reached the car speaker.
    let tts = h.seen.ws_tts.lock().unwrap().clone();
    assert!(
        tts.iter().filter(|k| *k == "response.create").count() >= 1,
        "{tts:?}"
    );
    let mut speaker_samples = 0usize;
    while let Ok(chunk) = h.speaker.try_recv() {
        speaker_samples += chunk.samples.len();
        assert_eq!(chunk.format, AudioFormat::SPEECH_16K);
    }
    assert!(
        speaker_samples > 500,
        "speaker received {speaker_samples} samples"
    );

    // The car stream was closed (media restored) and the key was only ever an header.
    assert_eq!(h.closes.load(Ordering::SeqCst), 1);
    let auth = h.seen.http_auth.lock().unwrap().clone();
    assert!(
        auth.iter().all(|a| a == &format!("Bearer {KEY}")),
        "{auth:?}"
    );
    let _ = (h.http, h.transcriber, h.tts);

    // Events: media paused and resumed, the overlay went through Thinking and Speaking.
    let interrupts: Vec<bool> = all
        .iter()
        .filter_map(|e| match e {
            CoreEvent::MediaInterrupted(b) => Some(*b),
            _ => None,
        })
        .collect();
    assert_eq!(interrupts, vec![true, false]);
    let phases: Vec<_> = all
        .iter()
        .filter_map(|e| match e {
            CoreEvent::Assistant(s) => Some(s.phase),
            _ => None,
        })
        .collect();
    assert!(
        phases.contains(&carlink_core::AssistantPhase::Thinking),
        "{phases:?}"
    );
    assert!(
        phases.contains(&carlink_core::AssistantPhase::Speaking),
        "{phases:?}"
    );
    let reply_seen = all.iter().any(
        |e| matches!(e, CoreEvent::Assistant(s) if s.assistant_text.contains("Enjoy the drive")),
    );
    assert!(reply_seen, "the reply text reached the overlay");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_policy_refuses_hosts_outside_the_allow_list() {
    install_crypto();
    let mut h = harness(AudioFormat::SPEECH_24K).await;
    let mut events = h.events.subscribe();
    // The policy only allows api.openai.com, so the loopback mocks must be refused.
    let rt = runtime(
        &h,
        HostPolicy {
            allowed_hosts: vec!["api.openai.com".into()],
            require_tls: true,
        },
    );
    let (_trig_tx, mut trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, mut shutdown) = ShutdownHandle::new();
    tokio::time::timeout(
        Duration::from_secs(10),
        rt.run_session(&mut trig_rx, &mut shutdown),
    )
    .await
    .expect("session ends");
    shutdown_handle.trigger();

    assert!(h.seen.http_bodies.lock().unwrap().is_empty());
    assert!(h.seen.ws_transcription.lock().unwrap().is_empty());
    assert!(h.speaker.try_recv().is_err());
    let all = drain(&mut events);
    let failed = all.iter().any(|e| {
        matches!(e, CoreEvent::Assistant(s) if s.phase == carlink_core::AssistantPhase::Error
            && s.detail.as_deref().is_some_and(|d| d.contains("not")))
    });
    assert!(failed, "the error reached the overlay");
}

#[tokio::test]
async fn activate_without_a_key_shows_a_toast_and_run_stops_on_shutdown() {
    let cfg = Config::default();
    let events = EventBus::new(64);
    let mut rx = events.subscribe();
    let h = harness(AudioFormat::SPEECH_24K).await;
    let deps = AssistantDeps {
        events: events.clone(),
        ..h.deps.clone()
    };
    let assistant = Assistant::new(Arc::new(cfg), deps);
    let (trig_tx, trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, shutdown) = ShutdownHandle::new();
    trig_tx.send(VoiceTrigger::Activate).await.unwrap();
    let task = tokio::spawn(assistant.run(trig_rx, shutdown));
    tokio::time::sleep(Duration::from_millis(200)).await;
    shutdown_handle.trigger();
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("run stops");
    assert!(result.unwrap().is_ok());
    let toast = drain(&mut rx)
        .into_iter()
        .any(|e| matches!(e, CoreEvent::Toast { .. }));
    assert!(toast, "the missing key is reported as a toast");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_active_call_preempts_the_listening_turn() {
    install_crypto();
    let h = harness(AudioFormat::SPEECH_16K).await;
    let mut events = h.events.subscribe();
    let rt = runtime(&h, loopback_policy());
    let (_trig_tx, mut trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, mut shutdown) = ShutdownHandle::new();

    // A call starts while the session is listening: the session must end at once.
    let calls = Arc::clone(&h.calls);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        calls.send_replace(CallState {
            status: CallStatus::Incoming,
            ..CallState::default()
        });
    });
    let run = tokio::time::timeout(
        Duration::from_secs(5),
        rt.run_session(&mut trig_rx, &mut shutdown),
    )
    .await;
    assert!(run.is_ok(), "the session ignored the call");
    shutdown_handle.trigger();

    assert_eq!(
        h.closes.load(Ordering::SeqCst),
        1,
        "the car stream was closed"
    );
    assert!(
        h.seen.http_bodies.lock().unwrap().is_empty(),
        "no model call after the call started"
    );
    let all = drain(&mut events);
    let interrupts: Vec<bool> = all
        .iter()
        .filter_map(|e| match e {
            CoreEvent::MediaInterrupted(b) => Some(*b),
            _ => None,
        })
        .collect();
    assert_eq!(interrupts, vec![true, false]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_speech_socket_ends_the_turn_with_a_timeout() {
    install_crypto();
    let mock = Mock {
        silent_tts: true,
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |_| {}).await;
    let mut events = h.events.subscribe();
    let rt = runtime(&h, loopback_policy());
    let (_trig_tx, mut trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, mut shutdown) = ShutdownHandle::new();

    let run = tokio::time::timeout(
        Duration::from_secs(15),
        rt.run_session(&mut trig_rx, &mut shutdown),
    )
    .await;
    assert!(run.is_ok(), "the session did not end after the stall");
    shutdown_handle.trigger();

    let all = drain(&mut events);
    let timed_out = all.iter().any(|e| {
        matches!(e, CoreEvent::Assistant(s) if s.phase == carlink_core::AssistantPhase::Error
            && s.detail.as_deref().is_some_and(|d| d.contains("slow")))
    });
    assert!(timed_out, "the stall reached the overlay as a timeout");
    assert_eq!(h.closes.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.music.pauses.load(Ordering::SeqCst),
        1,
        "the tool ran first"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_early_release_is_a_tap_and_never_commits_an_empty_turn() {
    install_crypto();
    let mut h = harness(AudioFormat::SPEECH_16K).await;
    let rt = runtime(&h, loopback_policy());
    let (trig_tx, mut trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, mut shutdown) = ShutdownHandle::new();
    // The driver held the button for about a second and let go before the tone played.
    trig_tx
        .send(VoiceTrigger::Release { held_ms: 900 })
        .await
        .expect("queued");

    let run = tokio::time::timeout(
        Duration::from_secs(30),
        rt.run_session(&mut trig_rx, &mut shutdown),
    )
    .await;
    assert!(run.is_ok(), "the session did not finish");
    shutdown_handle.trigger();

    let t = h.seen.ws_transcription.lock().unwrap().clone();
    let first_commit = t
        .iter()
        .position(|k| k == "input_audio_buffer.commit")
        .expect("a commit was sent");
    let first_append = t
        .iter()
        .position(|k| k == "input_audio_buffer.append")
        .expect("audio was sent");
    assert!(first_append < first_commit, "{t:?}");
    assert_eq!(
        h.music.pauses.load(Ordering::SeqCst),
        1,
        "the turn completed"
    );
    let _ = (h.http, h.transcriber, h.tts, &mut h.speaker);
}

#[test]
fn spoken_error_texts_never_contain_the_key() {
    use carlink_assistant::AssistantError;
    let errors = [
        AssistantError::KeyMissing,
        AssistantError::Unauthorized,
        AssistantError::RateLimited,
        AssistantError::NoCredit,
        AssistantError::NoMicrophone,
        AssistantError::BudgetReached,
        AssistantError::Network(format!("failed with {KEY}")),
        AssistantError::Timeout("model"),
        AssistantError::Protocol("x".into()),
        AssistantError::Blocked("host".into()),
    ];
    for e in errors {
        assert!(!e.spoken().contains("sk-"), "{}", e.spoken());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_car_without_microphone_sound_is_reported() {
    install_crypto();
    let mock = Mock {
        dead_mic: true,
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |_| {}).await;
    let mut events = h.events.subscribe();
    let rt = runtime(&h, loopback_policy());
    let (_tx, mut rx) = mpsc::channel::<VoiceTrigger>(8);
    let (_handle, mut shutdown) = ShutdownHandle::new();
    let run = rt.run_session(&mut rx, &mut shutdown);
    tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("ends by itself");
    let events = drain(&mut events);
    assert!(events.iter().any(|e| is_error_with(e, "microphone")));
}

/// The model asks for music; the reply is being spoken when `interrupt` happens.
async fn run_music_request(
    tts_hold_ms: u64,
    interrupt: impl FnOnce(&Harness, mpsc::Sender<VoiceTrigger>),
) -> (Harness, Vec<CoreEvent>) {
    install_crypto();
    let mock = Mock {
        calls: vec![("spotify_play", r#"{"query":"road trip jazz"}"#)],
        tts_hold_ms,
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |_| {}).await;
    let mut events = h.events.subscribe();
    let mut watcher = h.events.subscribe();
    let rt = runtime(&h, loopback_policy());
    let (trig_tx, mut trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, mut shutdown) = ShutdownHandle::new();

    let keep = trig_tx.clone();
    let session = async {
        tokio::time::timeout(
            Duration::from_secs(30),
            rt.run_session(&mut trig_rx, &mut shutdown),
        )
        .await
        .expect("the session ended in time");
    };
    let interrupter = async {
        let speaking = wait_for(&mut watcher, Duration::from_secs(20), |e| {
            is_phase(e, carlink_core::AssistantPhase::Speaking)
        })
        .await;
        assert!(speaking, "the reply never started");
        interrupt(&h, trig_tx);
    };
    tokio::join!(session, interrupter);
    drop(keep);
    shutdown_handle.trigger();
    let all = drain(&mut events);
    (h, all)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requested_music_starts_after_a_completed_reply() {
    let (h, all) = run_music_request(0, |_, _| {}).await;
    // The request was accepted as deferred, and ran once the stream was closed.
    let bodies = h.seen.http_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert_eq!(h.music.plays.load(Ordering::SeqCst), 1);
    let order: Vec<&CoreEvent> = all
        .iter()
        .filter(|e| matches!(e, CoreEvent::MediaInterrupted(_)))
        .collect();
    assert_eq!(order.len(), 2);
    assert_eq!(h.closes.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_while_speaking_drops_the_requested_music() {
    let (h, _) = run_music_request(3_000, |_, triggers| {
        triggers.try_send(VoiceTrigger::Cancel).expect("queued");
    })
    .await;
    // Give a wrongly kept action time to show up.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        h.music.plays.load(Ordering::SeqCst),
        0,
        "music started after the driver cancelled"
    );
    assert_eq!(h.closes.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_while_speaking_drops_the_requested_music() {
    let (h, _) = run_music_request(3_000, |h, _| {
        h.calls.send_replace(CallState {
            status: CallStatus::Active,
            ..CallState::default()
        });
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        h.music.plays.load(Ordering::SeqCst),
        0,
        "music started during a call"
    );
    assert_eq!(h.closes.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_car_is_told_speaking_before_the_first_reply_audio() {
    install_crypto();
    // Without earcons every speaker chunk is reply audio.
    let h = harness_with(AudioFormat::SPEECH_16K, Mock::default(), |cfg| {
        cfg.assistant.earcons = false;
    })
    .await;
    let rt = runtime(&h, loopback_policy());
    let (_trig_tx, mut trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, mut shutdown) = ShutdownHandle::new();
    tokio::time::timeout(
        Duration::from_secs(30),
        rt.run_session(&mut trig_rx, &mut shutdown),
    )
    .await
    .expect("the session ended in time");
    shutdown_handle.trigger();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let log = h.log.lock().unwrap().clone();
    let speaking = log.iter().position(|e| *e == "speaking");
    let first_chunk = log.iter().position(|e| *e == "chunk");
    assert!(speaking.is_some() && first_chunk.is_some(), "{log:?}");
    assert!(speaking < first_chunk, "{log:?}");
    assert_eq!(
        log.iter().filter(|e| **e == "speaking").count(),
        1,
        "once per turn: {log:?}"
    );
    // Back to listening once the reply has been spoken.
    let listening = log
        .iter()
        .rposition(|e| *e == "listening")
        .expect("listening");
    assert!(listening > speaking.unwrap(), "{log:?}");

    // Each sentence is an out-of-band response, so earlier sentences are not context.
    let requests = h.seen.ws_tts_requests.lock().unwrap().clone();
    assert!(!requests.is_empty());
    for r in &requests {
        assert_eq!(r["response"]["conversation"], json!("none"), "{r}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_press_during_a_tool_skips_the_rest_and_keeps_the_history_valid() {
    install_crypto();
    // The model asks for two tools; the first one hangs for a while.
    let mock = Mock {
        calls: vec![
            ("spotify_pause", "{}"),
            ("spotify_set_volume", r#"{"percent":40}"#),
        ],
        pause_ms: 4_000,
        repeat_mic: true,
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |cfg| {
        cfg.assistant.max_followups = 1;
        cfg.assistant.idle_close_s = 6;
    })
    .await;
    let mut watcher = h.events.subscribe();
    let rt = runtime(&h, loopback_policy());
    let (trig_tx, mut trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, mut shutdown) = ShutdownHandle::new();

    let session = async {
        tokio::time::timeout(
            Duration::from_secs(40),
            rt.run_session(&mut trig_rx, &mut shutdown),
        )
        .await
        .expect("the session ended in time");
    };
    let barge = async {
        let in_tool = wait_for(&mut watcher, Duration::from_secs(20), |e| {
            matches!(e, CoreEvent::Assistant(s) if s.active_tool.as_deref() == Some("spotify_pause"))
        })
        .await;
        assert!(in_tool, "the tool call never started");
        trig_tx.send(VoiceTrigger::Activate).await.expect("queued");
        // The session must leave the tool at once, not after its four seconds.
        let listening = wait_for(&mut watcher, Duration::from_secs(2), |e| {
            is_phase(e, carlink_core::AssistantPhase::Listening)
        })
        .await;
        assert!(listening, "the press was not seen until the tool finished");
        trig_tx
    };
    let (_, _keep) = tokio::join!(session, barge);
    shutdown_handle.trigger();

    // The second tool of the interrupted round never ran.
    assert_eq!(h.music.volumes.load(Ordering::SeqCst), 0);
    // The follow-up turn sent the history: both calls of the interrupted round have an output.
    let bodies = h.seen.http_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    let input = bodies[1]["input"].as_array().unwrap();
    let outputs: Vec<&Value> = input
        .iter()
        .filter(|i| i["type"] == "function_call_output")
        .collect();
    assert_eq!(outputs.len(), 2, "{input:?}");
    for (output, id) in outputs.iter().zip(["call_1", "call_2"]) {
        assert_eq!(output["call_id"], json!(id));
        let v: Value = serde_json::from_str(output["output"].as_str().unwrap()).unwrap();
        assert_eq!(v["ok"], json!(false), "{v}");
        assert_eq!(v["kind"], json!("cancelled"), "{v}");
    }
    let calls = input
        .iter()
        .filter(|i| i["type"] == "function_call")
        .count();
    assert_eq!(calls, 2, "{input:?}");
    assert_eq!(input.last().unwrap()["role"], json!("user"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transcription_error_before_the_commit_is_reported() {
    install_crypto();
    let mock = Mock {
        transcriber_error: true,
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |cfg| {
        cfg.assistant.transcription.final_timeout_ms = 600;
    })
    .await;
    let mut events = h.events.subscribe();
    let rt = runtime(&h, loopback_policy());
    let (_trig_tx, mut trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, mut shutdown) = ShutdownHandle::new();
    tokio::time::timeout(
        Duration::from_secs(20),
        rt.run_session(&mut trig_rx, &mut shutdown),
    )
    .await
    .expect("the session ended in time");
    shutdown_handle.trigger();

    let all = drain(&mut events);
    assert!(
        all.iter().any(|e| is_error_with(e, "went wrong")),
        "the error reached the overlay"
    );
    assert!(
        all.iter().any(|e| matches!(e, CoreEvent::Toast { .. })),
        "the error reached the driver as a toast"
    );
    assert!(h.seen.http_bodies.lock().unwrap().is_empty());
    assert_eq!(h.closes.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transcription_socket_that_closes_on_the_first_turn_is_reported() {
    install_crypto();
    let mock = Mock {
        transcriber_close: true,
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |_| {}).await;
    let mut events = h.events.subscribe();
    let rt = runtime(&h, loopback_policy());
    let (_trig_tx, mut trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, mut shutdown) = ShutdownHandle::new();
    tokio::time::timeout(
        Duration::from_secs(20),
        rt.run_session(&mut trig_rx, &mut shutdown),
    )
    .await
    .expect("the session ended in time");
    shutdown_handle.trigger();

    let all = drain(&mut events);
    assert!(
        all.iter().any(|e| is_error_with(e, "lost the connection")),
        "the closed socket reached the overlay"
    );
    assert_eq!(h.closes.load(Ordering::SeqCst), 1);
}

const OLD_KEY: &str = "sk-test-OLD-000000000000";
const NEW_KEY: &str = "sk-test-NEW-11111111111111";

/// An assistant whose key comes from a file named by a relative `api_key_file` in a temporary
/// `general.secrets_dir`, as on the Pi.
async fn assistant_with_key_file(
    mock: Mock,
    dir: &std::path::Path,
) -> (Harness, Assistant, std::path::PathBuf) {
    let secrets = dir.to_path_buf();
    let h = harness_with(AudioFormat::SPEECH_16K, mock, move |cfg| {
        cfg.general.secrets_dir = secrets;
        cfg.general.enforce_secret_permissions = false;
        // Every endpoint is checked against the host policy when the client is built.
        cfg.assistant.tts.speech_url = cfg
            .assistant
            .responses
            .url
            .replace("/v1/responses", "/v1/audio/speech");
    })
    .await;
    assert!(h.cfg.assistant.api_key_file.is_relative());
    let file = dir.join(&h.cfg.assistant.api_key_file);
    std::fs::write(&file, OLD_KEY).expect("key file");
    let assistant =
        Assistant::new(Arc::clone(&h.cfg), h.deps.clone()).with_host_policy(loopback_policy());
    (h, assistant, file)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_key_file_is_picked_up_after_a_rejected_key() {
    install_crypto();
    let dir = tempfile::tempdir().expect("temp dir");
    let mock = Mock {
        reject_key: Some(OLD_KEY.into()),
        ..Mock::default()
    };
    let (h, assistant, file) = assistant_with_key_file(mock, dir.path()).await;
    let mut events = h.events.subscribe();
    let (trig_tx, trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, shutdown) = ShutdownHandle::new();
    let task = tokio::spawn(assistant.run(trig_rx, shutdown));

    // First press: the service rejects the key.
    trig_tx.send(VoiceTrigger::Activate).await.unwrap();
    assert!(
        wait_for(&mut events, Duration::from_secs(30), |e| is_error_with(
            e,
            "not valid"
        ))
        .await,
        "the rejected key was not reported"
    );
    assert_eq!(h.seen.http_auth.lock().unwrap().len(), 1);

    // Second press with the same file: refused at once, nothing is sent.
    trig_tx.send(VoiceTrigger::Activate).await.unwrap();
    assert!(
        wait_for(&mut events, Duration::from_secs(5), |e| is_error_with(
            e,
            "not valid"
        ))
        .await,
        "the second press was not refused"
    );
    assert_eq!(h.seen.http_auth.lock().unwrap().len(), 1);
    let sessions = |h: &Harness| {
        h.seen
            .ws_transcription
            .lock()
            .unwrap()
            .iter()
            .filter(|k| *k == "session.update")
            .count()
    };
    assert_eq!(sessions(&h), 1);

    // The owner replaces the key file: the next press is a real session with the new key.
    std::fs::write(&file, NEW_KEY).expect("rewrite");
    trig_tx.send(VoiceTrigger::Activate).await.unwrap();
    let new_key = format!("Bearer {NEW_KEY}");
    let mut used = false;
    for _ in 0..300 {
        if h.seen
            .http_auth
            .lock()
            .unwrap()
            .iter()
            .any(|a| a == &new_key)
        {
            used = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(used, "the new key was never used: the refusal stuck");
    assert_eq!(sessions(&h), 2);

    shutdown_handle.trigger();
    let result = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("run stops");
    assert!(result.unwrap().is_ok());
    // Neither key ever reached an event.
    for e in drain(&mut events) {
        let text = format!("{e:?}");
        assert!(!text.contains(OLD_KEY) && !text.contains(NEW_KEY));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prewarm_before_the_first_press_reaches_the_service() {
    install_crypto();
    let dir = tempfile::tempdir().expect("temp dir");
    let (h, assistant, _file) = assistant_with_key_file(Mock::default(), dir.path()).await;
    let (trig_tx, trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (shutdown_handle, shutdown) = ShutdownHandle::new();
    let task = tokio::spawn(assistant.run(trig_rx, shutdown));

    // No Activate has been sent yet: the runtime must be built for the prewarm itself.
    trig_tx.send(VoiceTrigger::Prewarm).await.unwrap();
    let mut warmed = false;
    for _ in 0..100 {
        if h.seen.http_heads.load(Ordering::SeqCst) > 0 {
            warmed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(warmed, "the first prewarm was ignored");
    assert!(
        h.seen.http_bodies.lock().unwrap().is_empty(),
        "a prewarm is not a session"
    );

    shutdown_handle.trigger();
    let result = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("run stops");
    assert!(result.unwrap().is_ok());
}

/// Runs one session to its end and returns how long it took.
async fn run_once(h: &Harness, limit: Duration) -> Duration {
    let rt = runtime(h, loopback_policy());
    let (_trig_tx, mut trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (_shutdown_handle, mut shutdown) = ShutdownHandle::new();
    let started = std::time::Instant::now();
    tokio::time::timeout(limit, rt.run_session(&mut trig_rx, &mut shutdown))
        .await
        .expect("the session ended in time");
    started.elapsed()
}

fn interrupts(events: &[CoreEvent]) -> Vec<bool> {
    events
        .iter()
        .filter_map(|e| match e {
            CoreEvent::MediaInterrupted(b) => Some(*b),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_time_limit_stops_the_reply_and_closes_the_car_stream() {
    install_crypto();
    let mock = Mock {
        calls: vec![("spotify_play", r#"{"query":"road trip jazz"}"#)],
        tts_stream_ms: 10_000,
        ..Mock::default()
    };
    let mut h = harness_with(AudioFormat::SPEECH_16K, mock, |cfg| {
        cfg.assistant.max_session_s = 3;
        cfg.assistant.vad.end_silence_ms = 200;
    })
    .await;
    let mut events = h.events.subscribe();
    let took = run_once(&h, Duration::from_secs(20)).await;
    assert!(took < Duration::from_millis(4_500), "took {took:?}");
    assert_eq!(h.closes.load(Ordering::SeqCst), 1, "the car stream closed");

    let all = drain(&mut events);
    assert!(
        all.iter()
            .any(|e| is_phase(e, carlink_core::AssistantPhase::Speaking)),
        "the limit fell into the reply"
    );
    assert!(all.iter().any(|e| is_error_with(e, "time limit")));
    assert_eq!(interrupts(&all), vec![true, false]);

    // The reply had ten seconds of audio: none of it may arrive any more.
    tokio::time::sleep(Duration::from_millis(100)).await;
    while h.speaker.try_recv().is_ok() {}
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(h.speaker.try_recv().is_err(), "the reply went on");
    assert_eq!(h.music.plays.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_is_interrupted_by_shutdown_cancel_and_a_call() {
    install_crypto();
    for what in ["shutdown", "cancel", "call"] {
        // The car takes five seconds; or it is there at once and the network hangs.
        for (open_ms, transcriber_hang, closes) in [(5_000, false, 0), (0, true, 1)] {
            let mock = Mock {
                open_ms,
                transcriber_hang,
                ..Mock::default()
            };
            let h = harness_with(AudioFormat::SPEECH_16K, mock, |_| {}).await;
            let mut events = h.events.subscribe();
            let rt = runtime(&h, loopback_policy());
            let (trig_tx, mut trig_rx) = mpsc::channel::<VoiceTrigger>(8);
            let (shutdown_handle, mut shutdown) = ShutdownHandle::new();
            let session = async {
                tokio::time::timeout(
                    Duration::from_secs(2),
                    rt.run_session(&mut trig_rx, &mut shutdown),
                )
                .await
                .unwrap_or_else(|_| panic!("{what} was not seen while opening"));
            };
            let interrupt = async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                match what {
                    "shutdown" => shutdown_handle.trigger(),
                    "cancel" => trig_tx.send(VoiceTrigger::Cancel).await.expect("queued"),
                    _ => {
                        h.calls.send_replace(CallState {
                            status: CallStatus::Incoming,
                            ..CallState::default()
                        });
                    }
                }
            };
            tokio::join!(session, interrupt);
            assert_eq!(h.closes.load(Ordering::SeqCst), closes, "{what} {open_ms}");
            assert_eq!(interrupts(&drain(&mut events)), vec![true, false]);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_largest_round_limit_still_ends_the_turn() {
    install_crypto();
    let mock = Mock {
        calls: vec![("navigation_status", "{}")],
        always_call: true,
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |cfg| {
        cfg.assistant.responses.max_tool_rounds = u8::MAX;
    })
    .await;
    run_once(&h, Duration::from_secs(90)).await;
    assert_eq!(h.seen.http_bodies.lock().unwrap().len(), 255);
    let spoken = h.seen.ws_tts_requests.lock().unwrap().clone();
    assert_eq!(spoken.len(), 1);
    assert!(spoken[0].to_string().contains("I could not finish that."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lookups_run_together_and_effects_stay_in_order() {
    install_crypto();
    let mock = Mock {
        calls: vec![
            ("search_places", r#"{"query":"coffee"}"#),
            ("find_fuel", "{}"),
            ("spotify_pause", "{}"),
            ("navigation_status", "{}"),
        ],
        lookup_ms: 400,
        pause_ms: 200,
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |_| {}).await;
    run_once(&h, Duration::from_secs(30)).await;

    let log = h.tool_log.lock().unwrap().clone();
    let mut starts = log[..2].to_vec();
    starts.sort_unstable();
    assert_eq!(starts, ["fuel+", "places+"], "both lookups first: {log:?}");
    assert_eq!(
        log[2..],
        ["fuel-", "places-", "pause+", "pause-", "status"],
        "{log:?}"
    );
    // The outputs go back in the order of the calls, not in the order they finished.
    let bodies = h.seen.http_bodies.lock().unwrap().clone();
    let ids: Vec<&str> = bodies[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == "function_call_output")
        .map(|i| i["call_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["call_1", "call_2", "call_3", "call_4"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_press_keeps_the_lookups_that_had_finished() {
    install_crypto();
    let mock = Mock {
        calls: vec![
            ("search_places", r#"{"query":"coffee"}"#),
            ("navigation_status", "{}"),
        ],
        lookup_ms: 4_000,
        repeat_mic: true,
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |cfg| {
        cfg.assistant.max_followups = 1;
        cfg.assistant.idle_close_s = 6;
    })
    .await;
    let mut watcher = h.events.subscribe();
    let rt = runtime(&h, loopback_policy());
    let (trig_tx, mut trig_rx) = mpsc::channel::<VoiceTrigger>(8);
    let (_shutdown_handle, mut shutdown) = ShutdownHandle::new();
    let session = async {
        tokio::time::timeout(
            Duration::from_secs(40),
            rt.run_session(&mut trig_rx, &mut shutdown),
        )
        .await
        .expect("the session ended in time");
    };
    let barge = async {
        let in_tool = wait_for(
            &mut watcher,
            Duration::from_secs(20),
            |e| matches!(e, CoreEvent::Assistant(s) if s.active_tool.is_some()),
        )
        .await;
        assert!(in_tool, "the tool calls never started");
        tokio::time::sleep(Duration::from_millis(500)).await;
        trig_tx.send(VoiceTrigger::Activate).await.expect("queued");
    };
    tokio::join!(session, barge);

    let bodies = h.seen.http_bodies.lock().unwrap().clone();
    let outputs: Vec<Value> = bodies[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == "function_call_output")
        .map(|i| serde_json::from_str(i["output"].as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0]["kind"], json!("cancelled"), "{outputs:?}");
    assert_eq!(outputs[1]["ok"], json!(true), "{outputs:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sentence_before_a_tool_call_is_spoken_while_the_tool_runs() {
    install_crypto();
    // No space after the period: nothing but the end of the message says it is complete.
    let mock = Mock {
        preamble: Some("Let me check."),
        pause_ms: 3_000,
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |_| {}).await;
    let session = run_once(&h, Duration::from_secs(30));
    let check = async {
        for _ in 0..1_000 {
            if !h.seen.ws_tts_requests.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            h.music.pauses.load(Ordering::SeqCst),
            0,
            "the sentence waited for the tool"
        );
    };
    tokio::join!(session, check);

    let spoken: Vec<String> = h
        .seen
        .ws_tts_requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| r["response"]["instructions"].as_str().unwrap().to_string())
        .collect();
    let expected = ["Let me check.", "Paused the music.", "Enjoy the drive."];
    assert_eq!(spoken.len(), expected.len(), "{spoken:?}");
    for (said, wanted) in spoken.iter().zip(expected) {
        assert!(said.ends_with(&format!(": {wanted}")), "{spoken:?}");
    }
    assert_eq!(h.music.pauses.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_is_booked_and_the_daily_budget_refuses_the_next_one() {
    install_crypto();
    let h = harness_with(AudioFormat::SPEECH_16K, Mock::default(), |cfg| {
        cfg.assistant.daily_budget_usd = 0.001;
    })
    .await;
    assert_eq!(spend(&h.cfg), None, "nothing recorded yet");
    // The budget is reached during this session, which is still finished.
    run_once(&h, Duration::from_secs(30)).await;
    assert_eq!(h.music.pauses.load(Ordering::SeqCst), 1);
    let booked = spend(&h.cfg).expect("the session was recorded");
    assert!(booked.is_exhausted(), "{booked:?}");
    // Two seconds of audio and two small requests cost well under a cent.
    assert!(booked.today_usd < 0.01, "{booked:?}");

    let requests = h.seen.http_bodies.lock().unwrap().len();
    let sockets = h.seen.ws_transcription.lock().unwrap().len();
    let mut events = h.events.subscribe();
    run_once(&h, Duration::from_secs(2)).await;
    let all = drain(&mut events);
    assert!(all.iter().any(|e| is_error_with(e, "budget")));
    assert!(all.iter().any(|e| matches!(e, CoreEvent::Toast { .. })));
    assert!(interrupts(&all).is_empty(), "the music was left alone");
    assert_eq!(h.seen.http_bodies.lock().unwrap().len(), requests);
    assert_eq!(h.seen.ws_transcription.lock().unwrap().len(), sockets);
    assert_eq!(h.closes.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_zero_budget_means_no_limit() {
    install_crypto();
    let h = harness_with(AudioFormat::SPEECH_16K, Mock::default(), |cfg| {
        cfg.assistant.daily_budget_usd = 0.0;
    })
    .await;
    let meter = SpendMeter::from_config(&h.cfg.assistant);
    meter.charge(Usage::Live { seconds: 1e6 });
    meter.save().await;
    run_once(&h, Duration::from_secs(30)).await;
    assert_eq!(h.music.pauses.load(Ordering::SeqCst), 1);
}

/// Answers every HTTP request with `body` of the given type.
async fn spawn_body(content_type: &'static str, body: String) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            if read_http_request(&mut sock).await.is_some() {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(body.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        }
    });
    addr
}

#[tokio::test]
async fn an_endless_model_answer_is_cut_off() {
    use carlink_assistant::AssistantError;
    use carlink_assistant::openai::ResponsesRequest;
    install_crypto();
    let dir = tempfile::tempdir().expect("temp dir");
    let event = sse(&[json!({"type": "response.output_text.delta", "delta": "x".repeat(10_000)})]);
    let whole = json!({"output": [], "padding": "x".repeat(3 << 20)}).to_string();
    for (stream, content_type, body) in [
        (true, "text/event-stream", event.repeat(300)),
        (false, "application/json", whole),
    ] {
        let addr = spawn_body(content_type, body).await;
        let mut cfg = Config::default().assistant;
        cfg.usage_path = dir.path().join("usage.json");
        cfg.responses.url = format!("http://{addr}/v1/responses");
        cfg.responses.stream = stream;
        let openai =
            OpenAi::new(Arc::new(cfg), Secret::new(KEY), loopback_policy()).expect("client");
        let request = ResponsesRequest {
            instructions: "",
            input: &[],
            tools: &[],
        };
        let err = openai
            .respond(request, &mut |_| {})
            .await
            .expect_err("cut off");
        assert!(
            matches!(&err, AssistantError::Protocol(m) if m == "response too large"),
            "{err}"
        );
    }
}

#[tokio::test]
async fn an_oversized_socket_message_is_refused() {
    install_crypto();
    let dir = tempfile::tempdir().expect("temp dir");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let (sock, _) = listener.accept().await.expect("client");
        let mut ws = tokio_tungstenite::accept_async(sock).await.expect("ws");
        let big = json!({"type": "conversation.item.input_audio_transcription.completed", "transcript": "x".repeat(2 << 20)});
        let _ = ws.send(Message::Text(big.to_string().into())).await;
        while let Some(Ok(_)) = ws.next().await {}
    });
    let mut cfg = Config::default().assistant;
    cfg.usage_path = dir.path().join("usage.json");
    cfg.transcription.url = format!("ws://{addr}/v1/realtime");
    let openai = OpenAi::new(Arc::new(cfg), Secret::new(KEY), loopback_policy()).expect("client");
    let mut session = openai.open_transcription().await.expect("open");
    let event = tokio::time::timeout(Duration::from_secs(5), session.next_event())
        .await
        .expect("answered");
    assert!(event.is_err(), "the message was accepted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pipeline_reports_only_after_the_drivers_own_yes() {
    const POLICE: &str = r#"{"kind":"police","confirmed":true}"#;
    const CRASH: &str = r#"{"kind":"crash","confirmed":true}"#;
    for (answer, confirms, sent) in [
        ("Yes, please.", POLICE, &["police"][..]),
        ("No.", POLICE, &[]),
        ("Yes.", CRASH, &[]),
    ] {
        install_crypto();
        let mock = Mock {
            calls: vec![("report_road", r#"{"kind":"police"}"#)],
            later_calls: vec![("report_road", confirms)],
            transcripts: vec!["Report police", answer],
            repeat_mic: true,
            ..Mock::default()
        };
        let h = harness_with(AudioFormat::SPEECH_16K, mock, |cfg| {
            cfg.assistant.max_followups = 1;
            cfg.assistant.idle_close_s = 6;
        })
        .await;
        run_once(&h, Duration::from_secs(30)).await;
        assert_eq!(h.seen.http_bodies.lock().unwrap().len(), 4, "{answer}");
        assert_eq!(*h.tool_log.lock().unwrap(), sent, "{answer} {confirms}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_navigation_action_is_waited_for() {
    install_crypto();
    let mock = Mock {
        calls: vec![("add_stop", r#"{"place":"the lake"}"#)],
        lookup_ms: 2_500,
        ..Mock::default()
    };
    let h = harness_with(AudioFormat::SPEECH_16K, mock, |cfg| {
        cfg.assistant.think_timeout_ms = 1_500;
        cfg.assistant.tools.default_timeout_ms = 500;
        // A configuration file from before the tool existed.
        cfg.assistant.tools.timeouts_ms.clear();
    })
    .await;
    run_once(&h, Duration::from_secs(30)).await;
    assert_eq!(*h.tool_log.lock().unwrap(), ["stop"]);
    let bodies = h.seen.http_bodies.lock().unwrap().clone();
    let last = bodies[1]["input"].as_array().unwrap().last().unwrap();
    let output: Value = serde_json::from_str(last["output"].as_str().unwrap()).unwrap();
    assert_eq!(output["added"], json!(true), "{output}");
}
