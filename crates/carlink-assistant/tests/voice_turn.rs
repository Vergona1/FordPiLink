#![allow(clippy::expect_used, clippy::unwrap_used)]
//! End-to-end voice turn against loopback mock servers.
//!
//! Button press -> car microphone PCM -> transcription WebSocket -> Responses SSE with a
//! function call -> the car tool (Spotify pause) through the in-process MCP bridge -> the
//! function output back to the model -> final text -> Realtime TTS WebSocket -> PCM to the
//! car speaker. Car audio and the music service are fakes; OpenAI is three local mocks.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carlink_assistant::audio::{encode_pcm_b64, tone};
use carlink_assistant::openai::{HostPolicy, OpenAi};
use carlink_assistant::session::Runtime;
use carlink_assistant::{Assistant, AssistantDeps};
use carlink_core::apps::{
    AppInfo, CallState, CallStatus, Contact, MusicItem, MusicKind, MusicTarget, NowPlaying, SeekTo,
    VideoItem, VideoStatus, VideoTarget,
};
use carlink_core::config::Config;
use carlink_core::media::{AudioFormat, PcmChunk};
use carlink_core::nav::{
    Destination, FuelQuery, GeoPoint, NavOutcome, NavRequest, NavStatus, Place, PlaceQuery,
    PlaceSuggestion,
};
use carlink_core::services::{
    AppLauncher, MusicPlayer, Navigator, SpeechAudio, SpeechCloseReason, SpeechControl,
    SpeechDirection, SpeechKind, SpeechRequest, SpeechStream, Telephony, VideoPlayer,
};
use carlink_core::shutdown::ShutdownHandle;
use carlink_core::vehicle::VehicleBus;
use carlink_core::{AppId, CoreEvent, EventBus, Secret, ServiceError, ServiceResult, VoiceTrigger};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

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
}

#[async_trait]
impl MusicPlayer for FakeMusic {
    async fn search(&self, _: &str, _: &[MusicKind], _: usize) -> ServiceResult<Vec<MusicItem>> {
        unavailable()
    }
    async fn play(&self, _: MusicTarget) -> ServiceResult<MusicItem> {
        self.plays.fetch_add(1, Ordering::SeqCst);
        unavailable()
    }
    async fn pause(&self) -> ServiceResult<()> {
        if self.pause_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.pause_ms)).await;
        }
        self.pauses.fetch_add(1, Ordering::SeqCst);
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

struct FakeNav;

#[async_trait]
impl Navigator for FakeNav {
    async fn navigate(&self, _: NavRequest) -> ServiceResult<NavOutcome> {
        unavailable()
    }
    async fn search_places(&self, _: PlaceQuery) -> ServiceResult<Vec<Place>> {
        unavailable()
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
        unavailable()
    }
    async fn cancel(&self) -> ServiceResult<()> {
        unavailable()
    }
    async fn status(&self) -> ServiceResult<NavStatus> {
        Ok(NavStatus::default())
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
}

/// Phone double whose call state the test drives.
struct FakePhone {
    calls: Arc<watch::Sender<CallState>>,
}

#[async_trait]
impl Telephony for FakePhone {
    async fn dial(&self, _: &str) -> ServiceResult<()> {
        unavailable()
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
}

struct FakeControl {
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
        Ok(())
    }
    fn queued_ms(&self) -> u32 {
        0
    }
    async fn close(&self) -> ServiceResult<()> {
        if self.closed.borrow().is_none() {
            self.closes.fetch_add(1, Ordering::SeqCst);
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
        let (mic_tx, mic_rx) = mpsc::channel::<PcmChunk>(512);
        let (speaker_tx, mut speaker_rx) = mpsc::channel::<PcmChunk>(64);
        let out = self.speaker_out.clone();
        let log = Arc::clone(&self.log);
        tokio::spawn(async move {
            while let Some(chunk) = speaker_rx.recv().await {
                log.lock().unwrap().push("chunk");
                if out.send(chunk).is_err() {
                    break;
                }
            }
        });
        // 600 ms of quiet while the listening earcon plays, then 500 ms of "speech" and 1.2 s of
        // quiet, in real-time 20 ms frames (the car's microphone is real time too).
        let format = self.format;
        let mut script = vec![0i16; format.sample_rate as usize * 6 / 10];
        script.extend(tone(format.sample_rate, 300.0, 500, 0.3));
        script.extend(vec![0i16; format.sample_rate as usize * 12 / 10]);
        let rounds = if self.repeat { 8 } else { 1 };
        tokio::spawn(async move {
            for _ in 0..rounds {
                for frame in script.chunks(format.sample_rate as usize / 50) {
                    if mic_tx
                        .send(PcmChunk::new(format, frame.to_vec()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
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
    /// The function calls of the model's first round: `(name, arguments JSON)`.
    calls: Vec<(&'static str, &'static str)>,
    /// The transcription socket answers `session.update` with an error and never transcribes.
    transcriber_error: bool,
    /// The transcription socket closes right after `session.update`.
    transcriber_close: bool,
    /// `spotify_pause` takes this long.
    pause_ms: u64,
    /// The driver repeats the utterance.
    repeat_mic: bool,
}

impl Default for Mock {
    fn default() -> Self {
        Self {
            silent_tts: false,
            tts_hold_ms: 0,
            reject_key: None,
            calls: vec![("spotify_pause", "{}")],
            transcriber_error: false,
            transcriber_close: false,
            pause_ms: 0,
            repeat_mic: false,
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
                let has_output = request["input"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|i| i["type"] == "function_call_output"));
                seen.http_bodies.lock().unwrap().push(request);
                let events = if has_output {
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
                    for (i, (name, arguments)) in mock.calls.iter().enumerate() {
                        let n = i + 1;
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
            tokio::spawn(async move {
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
                        let reply = json!({"type": "conversation.item.input_audio_transcription.completed", "transcript": "pause the music"});
                        if ws
                            .send(Message::Text(reply.to_string().into()))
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
                        for _ in 0..2 {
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
    log: Arc<Mutex<Vec<&'static str>>>,
    http: SocketAddr,
    transcriber: SocketAddr,
    tts: SocketAddr,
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

    let mut cfg = Config::default();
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
    let music = Arc::new(FakeMusic {
        pause_ms: mock.pause_ms,
        ..FakeMusic::default()
    });
    let events = EventBus::new(512);
    let calls = Arc::new(watch::channel(CallState::default()).0);
    let deps = AssistantDeps {
        speech: Arc::new(FakeSpeech {
            format,
            speaker_out,
            closes: Arc::clone(&closes),
            log: Arc::clone(&log),
            repeat: mock.repeat_mic,
        }),
        navigator: Arc::new(FakeNav),
        music: Arc::clone(&music) as Arc<dyn MusicPlayer>,
        video: Arc::new(FakeVideo),
        telephony: Arc::new(FakePhone {
            calls: Arc::clone(&calls),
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
        log,
        http,
        transcriber,
        tts,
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
        AssistantError::Network(format!("failed with {KEY}")),
        AssistantError::Timeout("model"),
        AssistantError::Protocol("x".into()),
        AssistantError::Blocked("host".into()),
    ];
    for e in errors {
        assert!(!e.spoken().contains("sk-"), "{}", e.spoken());
    }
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
