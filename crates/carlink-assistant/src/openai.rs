//! OpenAI clients: streaming transcription (WebSocket), the Responses API with
//! function tools and hosted web search (HTTP server-sent events), and text to
//! speech (Realtime WebSocket, or the speech endpoint as a fallback). GPT-Live is in `live`.
//!
//! Every model id, URL and voice comes from [`AssistantConfig`]. The API key is
//! sent only as the `Authorization` header, only to hosts in
//! `assistant.allowed_hosts`, and only over TLS in production
//! ([`HostPolicy::from_config`]). Nothing in this module logs the key or a
//! request body.

mod live;
mod outbox;

use std::sync::Arc;
use std::time::Duration;

use carlink_core::Secret;
use carlink_core::config::assistant::{AssistantConfig, TtsMode};
use carlink_core::media::{AudioFormat, PcmChunk};
use futures_util::{Sink, SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, CONTENT_TYPE};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};
use url::Url;

use crate::AssistantError;
use crate::audio::{LinearResampler, decode_pcm_b64, encode_pcm_b64};
use crate::budget::{SpendMeter, Usage};

pub(crate) use live::{LiveEvent, LiveFailure, LiveSession};
use outbox::Outbox;
pub(crate) use outbox::Room;

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
type WsSink = futures_util::stream::SplitSink<WsStream, Message>;
type WsRead = futures_util::stream::SplitStream<WsStream>;

/// A WebSocket ping is sent this often on the transcription and speech sockets (spec 08
/// section 7.2).
pub const PING_EVERY: Duration = Duration::from_secs(5);

/// This many pings in a row without any frame coming back means the connection is lost.
pub const MAX_MISSED_PONGS: u8 = 2;

/// Keep-alive bookkeeping for one WebSocket.
///
/// Any received frame proves the link is alive. The link is only declared lost once the
/// service has answered at least one ping on this socket: whether OpenAI's edge answers
/// WebSocket pings is not confirmed, and a service that never answers must not end every
/// long turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Liveness {
    unanswered: u8,
    pong_seen: bool,
    warned: bool,
}

impl Liveness {
    /// Records a received frame.
    pub fn on_frame(&mut self, frame: &Message) {
        self.unanswered = 0;
        if matches!(frame, Message::Pong(_)) {
            self.pong_seen = true;
        }
    }

    /// Call before sending a ping. Fails when [`MAX_MISSED_PONGS`] pings went unanswered on
    /// a socket that has answered pings before.
    pub fn before_ping(&mut self) -> Result<(), AssistantError> {
        if self.unanswered >= MAX_MISSED_PONGS {
            if self.pong_seen {
                return Err(AssistantError::Network("connection lost".into()));
            }
            if !self.warned {
                self.warned = true;
                tracing::info!(
                    "the service has not answered any WebSocket ping on this socket; keep-alive check is off for it"
                );
            }
        }
        self.unanswered = self.unanswered.saturating_add(1);
        Ok(())
    }
}

/// Which hosts the key may go to, and whether TLS is required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPolicy {
    /// Allowed host names (case-insensitive).
    pub allowed_hosts: Vec<String>,
    /// Require `https` / `wss`. Only tests turn this off, for loopback mock servers.
    pub require_tls: bool,
}

impl HostPolicy {
    /// The production policy from the configuration.
    pub fn from_config(cfg: &AssistantConfig) -> Self {
        Self {
            allowed_hosts: cfg.allowed_hosts.clone(),
            require_tls: true,
        }
    }

    /// Parses `url` and checks its scheme and host.
    pub fn check(&self, url: &str) -> Result<Url, AssistantError> {
        let parsed = Url::parse(url)
            .map_err(|_| AssistantError::Config("an endpoint URL is not valid".into()))?;
        let scheme_ok = if self.require_tls {
            matches!(parsed.scheme(), "https" | "wss")
        } else {
            matches!(parsed.scheme(), "http" | "https" | "ws" | "wss")
        };
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
        if !scheme_ok
            || !self
                .allowed_hosts
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&host))
        {
            return Err(AssistantError::Blocked(format!(
                "host {host} is not allowed"
            )));
        }
        Ok(parsed)
    }
}

/// A function call the model wants made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionCall {
    /// Id the output must echo.
    pub call_id: String,
    /// Function name.
    pub name: String,
    /// JSON text of the arguments.
    pub arguments: String,
}

/// Input for one Responses request.
#[derive(Debug, Clone, Copy)]
pub struct ResponsesRequest<'a> {
    /// System instructions for this request.
    pub instructions: &'a str,
    /// Conversation items so far.
    pub input: &'a [Value],
    /// The `tools` array.
    pub tools: &'a [Value],
}

/// What one Responses call produced.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResponsesOutput {
    /// Every output item, verbatim and in order (reasoning, messages, calls). They go
    /// back into the input of the next request unchanged.
    pub items: Vec<Value>,
    /// Assistant text.
    pub text: String,
    /// Function calls to run.
    pub calls: Vec<FunctionCall>,
    /// Token usage as reported by the service.
    pub usage: Option<Value>,
    /// Event types already logged as unhandled in this request.
    unknown_types: Vec<String>,
}

/// One server-sent event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The `event:` field, when present.
    pub event: Option<String>,
    /// The joined `data:` lines.
    pub data: String,
}

/// Incremental server-sent-events parser. Handles chunk boundaries anywhere,
/// including inside a UTF-8 sequence, and `\r\n` line endings.
#[derive(Debug, Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
    /// Bytes in `data`.
    data_len: usize,
    overflowed: bool,
}

/// Largest server-sent event, and largest line waiting for its newline.
const SSE_MAX_EVENT: usize = 1 << 20;

/// Most bytes accepted for one Responses answer.
const MAX_RESPONSE: usize = 2 << 20;

/// Largest WebSocket message accepted.
const MAX_WS_MESSAGE: usize = 1 << 20;

/// A socket that does not finish its closing handshake in this time is dropped.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

impl SseParser {
    /// True once a line or an event grew past the size limit. The stream is then unusable.
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// Feeds bytes and returns the events completed by them.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        if self.overflowed {
            return Vec::new();
        }
        self.buf.extend_from_slice(chunk);
        if !self.buf.contains(&b'\n') && self.buf.len() > SSE_MAX_EVENT {
            self.buf = Vec::new();
            self.overflowed = true;
            return Vec::new();
        }
        let mut events = Vec::new();
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let line_bytes: Vec<u8> = self.buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                self.data_len = 0;
                if !self.data.is_empty() {
                    events.push(SseEvent {
                        event: self.event.take(),
                        data: std::mem::take(&mut self.data).join("\n"),
                    });
                }
                self.event = None;
            } else if let Some(rest) = line.strip_prefix("data:") {
                let rest = rest.strip_prefix(' ').unwrap_or(rest);
                // The line break counts too, so endless empty lines are bounded as well.
                self.data_len += rest.len() + 1;
                if self.data_len > SSE_MAX_EVENT {
                    self.buf = Vec::new();
                    self.data = Vec::new();
                    self.overflowed = true;
                    break;
                }
                self.data.push(rest.to_string());
            } else if let Some(rest) = line.strip_prefix("event:") {
                self.event = Some(rest.trim().to_string());
            }
        }
        events
    }

    /// Ends the stream: returns an event that was not closed by a blank line.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        self.push(b"\n\n")
    }
}

/// The OpenAI client. Cheap to clone; all clones share one connection pool.
#[derive(Clone)]
pub struct OpenAi {
    http: reqwest::Client,
    key: Arc<Secret>,
    cfg: Arc<AssistantConfig>,
    policy: HostPolicy,
    meter: SpendMeter,
}

impl std::fmt::Debug for OpenAi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAi")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl OpenAi {
    /// Builds the client. Needs a rustls crypto provider installed for the process
    /// (the daemon does this at start-up).
    pub fn new(
        cfg: Arc<AssistantConfig>,
        key: Secret,
        policy: HostPolicy,
    ) -> Result<Self, AssistantError> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            // A redirect could carry the key to another host; none is ever followed.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| AssistantError::Config(format!("HTTP client: {}", e.without_url())))?;
        let meter = SpendMeter::from_config(&cfg);
        Ok(Self {
            http,
            key: Arc::new(key),
            cfg,
            policy,
            meter,
        })
    }

    /// Books the spend on `meter` instead of one of its own.
    pub fn with_meter(mut self, meter: SpendMeter) -> Self {
        self.meter = meter;
        self
    }

    /// The estimated spend of everything this client does.
    pub fn meter(&self) -> &SpendMeter {
        &self.meter
    }

    /// The effective host policy.
    pub fn policy(&self) -> &HostPolicy {
        &self.policy
    }

    /// The assistant configuration this client was built from.
    pub fn config(&self) -> &AssistantConfig {
        &self.cfg
    }

    /// The `Authorization` value, marked sensitive so it stays out of debug output.
    fn auth_value(&self) -> Result<reqwest::header::HeaderValue, AssistantError> {
        let mut value =
            reqwest::header::HeaderValue::from_str(&format!("Bearer {}", self.key.expose()))
                .map_err(|_| AssistantError::Config("the key cannot be sent as a header".into()))?;
        value.set_sensitive(true);
        Ok(value)
    }

    /// Sends a cheap HEAD request to the Responses host so DNS and TLS are ready before the
    /// driver speaks. The result is ignored.
    pub async fn prewarm(&self) {
        let Ok(url) = self.policy.check(&self.cfg.responses.url) else {
            return;
        };
        let _ = self
            .http
            .head(url)
            .timeout(Duration::from_secs(5))
            .send()
            .await;
    }

    /// Runs one Responses request. Streams text through `on_text` as it arrives
    /// and returns every output item plus the function calls.
    pub async fn respond(
        &self,
        req: ResponsesRequest<'_>,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<ResponsesOutput, AssistantError> {
        let url = self.policy.check(&self.cfg.responses.url)?;
        let r = &self.cfg.responses;
        let mut body = json!({
            "model": r.model,
            "instructions": req.instructions,
            "input": req.input,
            "tool_choice": "auto",
            "parallel_tool_calls": r.parallel_tool_calls,
            "max_output_tokens": r.max_output_tokens,
            "store": r.store,
            "stream": r.stream,
        });
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(req.tools.to_vec());
        }
        if !r.reasoning_effort.is_empty() && r.reasoning_effort != "none" {
            body["reasoning"] = json!({"effort": r.reasoning_effort});
        }
        if !r.store {
            // Reasoning items must come back with the conversation when nothing is stored.
            body["include"] = json!(["reasoning.encrypted_content"]);
        }

        let body = body.to_string();
        let mut charge = ResponseCharge {
            meter: &self.meter,
            input_bytes: body.len(),
            output_bytes: 0,
            settled: false,
        };
        let sent = self
            .authorized(self.http.post(url))?
            .header(CONTENT_TYPE, "application/json")
            .timeout(Duration::from_millis(r.timeout_ms))
            .body(body)
            .send()
            .await;
        let response = match sent {
            Ok(response) => check_status(response).await,
            Err(e) => Err(map_reqwest(e)),
        };
        // A request that was refused or never got through costs nothing; one that timed out may.
        let mut response =
            response.inspect_err(|e| charge.settled = !matches!(e, AssistantError::Timeout(_)))?;

        let mut received = 0usize;
        let mut out = ResponsesOutput::default();
        if r.stream {
            let mut parser = SseParser::default();
            let mut done = false;
            while let Some(chunk) = capped_chunk(&mut response, &mut received).await? {
                for ev in parser.push(&chunk) {
                    if handle_event(&ev.data, &mut out, on_text)? {
                        done = true;
                    }
                }
                charge.output_bytes = out.text.len();
                if parser.overflowed() {
                    return Err(AssistantError::Protocol("event too large".into()));
                }
            }
            if !done {
                for ev in parser.finish() {
                    handle_event(&ev.data, &mut out, on_text)?;
                }
            }
        } else {
            let mut body = Vec::new();
            while let Some(chunk) = capped_chunk(&mut response, &mut received).await? {
                body.extend_from_slice(&chunk);
            }
            let value: Value = serde_json::from_slice(&body)
                .map_err(|_| AssistantError::Protocol("the answer is not JSON".into()))?;
            if let Some(items) = value.get("output").and_then(Value::as_array) {
                for item in items {
                    handle_item(item, &mut out);
                }
            }
            if !out.text.is_empty() {
                on_text(&out.text.clone());
            }
            out.usage = value.get("usage").cloned();
        }
        charge.output_bytes = out.text.len();
        charge.settle(out.usage.as_ref());
        tracing::info!(usage = ?out.usage, calls = out.calls.len(), "responses call finished");
        Ok(out)
    }

    fn authorized(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, AssistantError> {
        let mut b = builder.header(AUTHORIZATION, self.auth_value()?);
        if let Some(org) = &self.cfg.organization {
            b = b.header("OpenAI-Organization", org);
        }
        if let Some(project) = &self.cfg.project {
            b = b.header("OpenAI-Project", project);
        }
        Ok(b)
    }

    async fn connect_ws(&self, url: &str) -> Result<WsStream, AssistantError> {
        let checked = self.policy.check(url)?;
        let mut request = checked
            .as_str()
            .into_client_request()
            .map_err(|_| AssistantError::Config("a WebSocket URL is not valid".into()))?;
        let mut value = HeaderValue::from_bytes(self.auth_value()?.as_bytes())
            .map_err(|_| AssistantError::Config("the key cannot be sent as a header".into()))?;
        value.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, value);
        if let Some(org) = &self.cfg.organization
            && let Ok(v) = HeaderValue::from_str(org)
        {
            request.headers_mut().insert("OpenAI-Organization", v);
        }
        if let Some(project) = &self.cfg.project
            && let Ok(v) = HeaderValue::from_str(project)
        {
            request.headers_mut().insert("OpenAI-Project", v);
        }
        let limits = WebSocketConfig::default()
            .max_message_size(Some(MAX_WS_MESSAGE))
            .max_frame_size(Some(MAX_WS_MESSAGE));
        let connect = tokio::time::timeout(
            Duration::from_secs(5),
            connect_async_with_config(request, Some(limits), false),
        );
        match connect.await {
            Err(_) => Err(AssistantError::Timeout("connect")),
            Ok(Err(e)) => Err(map_ws(&e)),
            Ok(Ok((ws, _response))) => Ok(ws),
        }
    }

    /// Opens the streaming transcription session (`gpt-live-transcribe` by default).
    pub async fn open_transcription(&self) -> Result<TranscriptionSession, AssistantError> {
        let t = &self.cfg.transcription;
        let ws = self.connect_ws(&t.url).await?;
        let (mut sink, read) = ws.split();
        let mut transcription = json!({
            "model": t.model,
            "prompt": transcription_prompt(&t.prompt, &t.keywords),
        });
        if let Some(lang) = t.languages.first() {
            transcription["language"] = json!(lang);
        }
        if !t.delay.is_empty() {
            transcription["delay"] = json!(t.delay);
        }
        let update = json!({
            "type": "session.update",
            "session": {
                "type": "transcription",
                "audio": {
                    "input": {
                        "format": {"type": "audio/pcm", "rate": self.cfg.sample_rate},
                        "transcription": transcription,
                        "turn_detection": null
                    }
                }
            }
        });
        send_frame(&mut sink, Message::Text(update.to_string().into())).await?;
        Ok(TranscriptionSession {
            out: Outbox::spawn(sink),
            read,
            rate: self.cfg.sample_rate,
            meter: self.meter.clone(),
            log_transcripts: self.cfg.log_transcripts,
            liveness: Liveness::default(),
        })
    }

    /// Opens the Realtime session used to speak (`gpt-realtime-2.1-mini` by default).
    pub async fn open_tts(&self) -> Result<TtsSession, AssistantError> {
        let t = &self.cfg.tts;
        let url = with_query(&t.realtime_url, "model", &t.realtime_model)?;
        let ws = self.connect_ws(&url).await?;
        let (mut sink, read) = ws.split();
        let update = json!({
            "type": "session.update",
            "session": {
                "type": "realtime",
                "output_modalities": ["audio"],
                "audio": {
                    "output": {
                        "format": {"type": "audio/pcm", "rate": self.cfg.sample_rate},
                        "voice": t.voice
                    }
                },
                "instructions": t.instructions
            }
        });
        send_frame(&mut sink, Message::Text(update.to_string().into())).await?;
        let mut session = TtsSession {
            sink,
            read,
            rate: self.cfg.sample_rate,
            meter: self.meter.clone(),
            timeout: Duration::from_millis(t.timeout_ms),
            liveness: Liveness::default(),
        };
        session.await_ready().await?;
        Ok(session)
    }

    /// Speaks `text` with the configured mode. PCM is resampled to `target` and sent
    /// to `speaker`; the call returns when the sentence has been sent.
    pub async fn speak(
        &self,
        tts: Option<&mut TtsSession>,
        text: &str,
        target: AudioFormat,
        resampler: &mut LinearResampler,
        speaker: &mpsc::Sender<PcmChunk>,
    ) -> Result<(), AssistantError> {
        match (self.cfg.tts.mode, tts) {
            (TtsMode::Realtime, Some(session)) => {
                session.speak(text, target, resampler, speaker).await
            }
            (TtsMode::Realtime, None) => {
                Err(AssistantError::Protocol("no speech session open".into()))
            }
            (TtsMode::SpeechEndpoint, _) => self.speak_http(text, target, resampler, speaker).await,
        }
    }

    async fn speak_http(
        &self,
        text: &str,
        target: AudioFormat,
        resampler: &mut LinearResampler,
        speaker: &mpsc::Sender<PcmChunk>,
    ) -> Result<(), AssistantError> {
        let t = &self.cfg.tts;
        let url = self.policy.check(&t.speech_url)?;
        let body = json!({
            "model": t.speech_model,
            "voice": t.voice,
            "input": text,
            "instructions": t.instructions,
            "response_format": "pcm",
        });
        let response = self
            .authorized(self.http.post(url))?
            .timeout(Duration::from_millis(t.timeout_ms))
            .json(&body)
            .send()
            .await
            .map_err(map_reqwest)?;
        let response = check_status(response).await?;
        let mut stream = response.bytes_stream();
        let mut carry: Option<u8> = None;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(map_reqwest)?;
            let mut bytes = Vec::with_capacity(chunk.len() + 1);
            bytes.extend(carry.take());
            bytes.extend_from_slice(&chunk);
            if bytes.len() % 2 == 1 {
                carry = bytes.pop();
            }
            let samples: Vec<i16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| i16::from_le_bytes([p[0], p[1]]))
                .collect();
            self.meter.charge(Usage::Speech {
                seconds: seconds(samples.len(), self.cfg.sample_rate),
            });
            send_pcm(speaker, resampler, &samples, target).await?;
        }
        Ok(())
    }
}

/// A transcription WebSocket session. Feed audio with [`append`](Self::append), end the turn with
/// [`commit`](Self::commit), and read events with [`next_event`](Self::next_event).
pub struct TranscriptionSession {
    out: Outbox,
    read: WsRead,
    rate: u32,
    meter: SpendMeter,
    log_transcripts: bool,
    liveness: Liveness,
}

impl std::fmt::Debug for TranscriptionSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TranscriptionSession")
            .field("rate", &self.rate)
            .finish_non_exhaustive()
    }
}

/// Events of the transcription session that the voice turn uses. Text events carry the id
/// of the transcription item they belong to, so a late event from an earlier turn can be told
/// apart from the current one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEvent {
    /// Partial text of an item.
    Partial { item_id: String, text: String },
    /// Final text of an item (may be empty).
    Final { item_id: String, text: String },
    /// The service reported an error.
    Error(String),
    /// The socket closed.
    Closed,
}

impl TranscriptionSession {
    /// Never logs this session's text, whatever `assistant.log_transcripts` says.
    pub(crate) fn keep_private(&mut self) {
        self.log_transcripts = false;
    }

    /// Queues PCM samples (at the session rate). Never waits for the network: a link that stopped
    /// taking data is reported by [`next_event`](Self::next_event).
    pub fn append(&mut self, samples: &[i16]) -> Result<(), AssistantError> {
        let msg = json!({"type": "input_audio_buffer.append", "audio": encode_pcm_b64(samples)});
        self.out.send(Message::Text(msg.to_string().into()))?;
        self.meter.charge(Usage::Transcription {
            seconds: seconds(samples.len(), self.rate),
        });
        Ok(())
    }

    /// Ends the user turn; the final transcript follows.
    pub fn commit(&mut self) -> Result<(), AssistantError> {
        let msg = json!({"type": "input_audio_buffer.commit"});
        self.out.send(Message::Text(msg.to_string().into()))
    }

    /// Tells when more audio may be queued.
    pub(crate) fn room(&self) -> Room {
        self.out.room()
    }

    /// Sends a WebSocket ping. Call every [`PING_EVERY`] while listening. Fails with
    /// [`AssistantError::Network`] ("connection lost") when the earlier pings went unanswered.
    pub fn ping(&mut self) -> Result<(), AssistantError> {
        self.liveness.before_ping()?;
        self.out.send(Message::Ping(Vec::new().into()))
    }

    /// Waits for the next transcript event. Other service events are skipped.
    pub async fn next_event(&mut self) -> Result<TranscriptEvent, AssistantError> {
        loop {
            let frame = tokio::select! {
                biased;
                frame = self.read.next() => frame,
                error = self.out.failed() => return Err(error),
            };
            if let Some(Ok(frame)) = &frame {
                self.liveness.on_frame(frame);
            }
            match frame {
                None => return Ok(TranscriptEvent::Closed),
                Some(Err(e)) => return Err(map_ws(&e)),
                Some(Ok(Message::Close(_))) => return Ok(TranscriptEvent::Closed),
                Some(Ok(Message::Text(text))) => {
                    let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    let item_id = v["item_id"].as_str().unwrap_or_default().to_string();
                    match v["type"].as_str() {
                        Some("conversation.item.input_audio_transcription.delta") => {
                            return Ok(TranscriptEvent::Partial {
                                item_id,
                                text: v["delta"].as_str().unwrap_or_default().to_string(),
                            });
                        }
                        Some("conversation.item.input_audio_transcription.completed") => {
                            let text = v["transcript"].as_str().unwrap_or_default().to_string();
                            if self.log_transcripts {
                                tracing::info!(chars = text.chars().count(), "transcript: {text}");
                            }
                            return Ok(TranscriptEvent::Final { item_id, text });
                        }
                        Some("conversation.item.input_audio_transcription.failed") => {
                            let message = v["error"]["message"]
                                .as_str()
                                .unwrap_or("transcription failed")
                                .to_string();
                            return Ok(TranscriptEvent::Error(
                                carlink_core::secret::redact(&message).into_owned(),
                            ));
                        }
                        Some("error") => {
                            let message = v["error"]["message"]
                                .as_str()
                                .unwrap_or("error")
                                .to_string();
                            return Ok(TranscriptEvent::Error(
                                carlink_core::secret::redact(&message).into_owned(),
                            ));
                        }
                        Some(other) => {
                            tracing::debug!(event = other, "transcription event not used");
                        }
                        None => {}
                    }
                }
                Some(Ok(_)) => {}
            }
        }
    }

    /// Closes the socket. Gives up after a second, so a dead link cannot hold the caller.
    pub async fn close(self) {
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, self.out.close()).await;
    }
}

/// A Realtime WebSocket used to speak sentences.
pub struct TtsSession {
    sink: WsSink,
    read: WsRead,
    rate: u32,
    meter: SpendMeter,
    /// Longest silence allowed between two server events.
    timeout: Duration,
    liveness: Liveness,
}

impl std::fmt::Debug for TtsSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TtsSession")
            .field("rate", &self.rate)
            .finish_non_exhaustive()
    }
}

/// How long opening the speech session may wait for the service to acknowledge it.
const TTS_OPEN_WAIT: Duration = Duration::from_secs(5);

impl TtsSession {
    /// Waits for `session.updated` (or any event) for at most [`TTS_OPEN_WAIT`]. An `error`
    /// event fails the open; silence after the wait is tolerated, because the first speak
    /// call has its own stall timeout.
    async fn await_ready(&mut self) -> Result<(), AssistantError> {
        let deadline = tokio::time::Instant::now() + TTS_OPEN_WAIT;
        loop {
            let Ok(next) = tokio::time::timeout_at(deadline, self.read.next()).await else {
                tracing::debug!("speech session did not confirm its settings in time");
                return Ok(());
            };
            let frame = match next {
                None => return Err(AssistantError::Network("speech socket closed".into())),
                Some(frame) => frame.map_err(|e| map_ws(&e))?,
            };
            let Message::Text(text) = frame else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else {
                continue;
            };
            match v["type"].as_str() {
                Some("session.updated") => return Ok(()),
                Some("error") => {
                    let message = v["error"]["message"].as_str().unwrap_or("speech error");
                    return Err(AssistantError::Protocol(
                        carlink_core::secret::redact(message).into_owned(),
                    ));
                }
                _ => {}
            }
        }
    }

    /// Speaks one sentence: asks the model to read `text` verbatim and streams the audio.
    /// Silence longer than the configured timeout ends the turn with [`AssistantError::Timeout`].
    pub async fn speak(
        &mut self,
        text: &str,
        target: AudioFormat,
        resampler: &mut LinearResampler,
        speaker: &mpsc::Sender<PcmChunk>,
    ) -> Result<(), AssistantError> {
        let request = tts_request(text);
        send_frame(&mut self.sink, Message::Text(request.to_string().into())).await?;
        // The stall timeout counts service events only; pongs keep the link check alive but
        // do not count as progress.
        let mut last_event = tokio::time::Instant::now();
        loop {
            let stall_at = last_event + self.timeout;
            let wake = stall_at.min(tokio::time::Instant::now() + PING_EVERY);
            let Ok(next) = tokio::time::timeout_at(wake, self.read.next()).await else {
                if tokio::time::Instant::now() >= stall_at {
                    return Err(AssistantError::Timeout("speech"));
                }
                self.liveness.before_ping()?;
                send_frame(&mut self.sink, Message::Ping(Vec::new().into())).await?;
                continue;
            };
            let Some(frame) = next else {
                return Err(AssistantError::Network("speech socket closed".into()));
            };
            let frame = frame.map_err(|e| map_ws(&e))?;
            self.liveness.on_frame(&frame);
            let Message::Text(text) = frame else {
                continue;
            };
            last_event = tokio::time::Instant::now();
            let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else {
                continue;
            };
            match v["type"].as_str() {
                Some("response.output_audio.delta") | Some("response.audio.delta") => {
                    if let Some(samples) = v["delta"].as_str().and_then(decode_pcm_b64) {
                        self.meter.charge(Usage::Speech {
                            seconds: seconds(samples.len(), self.rate),
                        });
                        send_pcm(speaker, resampler, &samples, target).await?;
                    }
                }
                Some("response.done") => {
                    return match v["response"]["status"].as_str() {
                        None | Some("completed") => Ok(()),
                        Some(status) => {
                            let detail = v["response"]["status_details"]["error"]["message"]
                                .as_str()
                                .or_else(|| v["response"]["status_details"]["reason"].as_str())
                                .unwrap_or_default();
                            tracing::warn!(status, "speech response did not complete");
                            Err(AssistantError::Protocol(
                                carlink_core::secret::redact(&format!("{status} {detail}"))
                                    .trim()
                                    .to_string(),
                            ))
                        }
                    };
                }
                Some("error") => {
                    let message = v["error"]["message"]
                        .as_str()
                        .unwrap_or("speech error")
                        .to_string();
                    return Err(AssistantError::Protocol(
                        carlink_core::secret::redact(&message).into_owned(),
                    ));
                }
                _ => {}
            }
        }
    }

    /// Closes the socket. Gives up after a second, so a dead link cannot hold the caller.
    pub async fn close(mut self) {
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, self.sink.close()).await;
    }
}

/// Sends one frame. A send that cannot make progress for [`PING_EVERY`] means the link is dead
/// with the socket buffer full: the turn must not hang on it.
async fn send_frame<S>(sink: &mut S, frame: Message) -> Result<(), AssistantError>
where
    S: Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    match tokio::time::timeout(PING_EVERY, sink.send(frame)).await {
        Err(_) => Err(AssistantError::Network("connection lost".into())),
        Ok(sent) => sent.map_err(|e| map_ws(&e)),
    }
}

fn seconds(samples: usize, rate: u32) -> f64 {
    samples as f64 / f64::from(rate.max(1))
}

/// The next piece of a Responses answer, refusing one that grows past [`MAX_RESPONSE`].
async fn capped_chunk(
    response: &mut reqwest::Response,
    received: &mut usize,
) -> Result<Option<bytes::Bytes>, AssistantError> {
    let chunk = response.chunk().await.map_err(map_reqwest)?;
    *received += chunk.as_ref().map_or(0, bytes::Bytes::len);
    if *received > MAX_RESPONSE {
        return Err(AssistantError::Protocol("response too large".into()));
    }
    Ok(chunk)
}

/// Books one Responses request. Usage is only reported at the end of an answer, but an answer
/// that is interrupted, times out or fails is billed as well: that one is estimated at four
/// bytes per token when the charge is dropped.
struct ResponseCharge<'a> {
    meter: &'a SpendMeter,
    input_bytes: usize,
    output_bytes: usize,
    settled: bool,
}

impl ResponseCharge<'_> {
    /// Books the reported usage. Without a usable report the estimate stays in force.
    fn settle(mut self, usage: Option<&Value>) {
        let tokens = |key: &str| usage.and_then(|u| u[key].as_u64());
        if let (Some(input_tokens), Some(output_tokens)) =
            (tokens("input_tokens"), tokens("output_tokens"))
        {
            self.settled = true;
            self.meter.charge(Usage::Responses {
                input_tokens,
                output_tokens,
            });
        }
    }
}

impl Drop for ResponseCharge<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.meter.charge(Usage::Responses {
                input_tokens: self.input_bytes as u64 / 4,
                output_tokens: self.output_bytes as u64 / 4,
            });
        }
    }
}

/// The `response.create` event that reads one sentence aloud.
///
/// `conversation: "none"` makes it an out-of-band response: the sentence is not added to the
/// session's conversation, so earlier sentences are neither billed again as context nor able to
/// change how this one is read.
pub fn tts_request(text: &str) -> Value {
    json!({
        "type": "response.create",
        "response": {
            "conversation": "none",
            "output_modalities": ["audio"],
            "instructions": format!("Read the following text aloud exactly as written, adding nothing: {text}")
        }
    })
}

/// Builds the text of the transcription prompt: the configured description plus the vocabulary.
pub fn transcription_prompt(prompt: &str, keywords: &[String]) -> String {
    if keywords.is_empty() {
        prompt.to_string()
    } else {
        format!("{prompt} Vocabulary: {}.", keywords.join(", "))
    }
}

async fn send_pcm(
    speaker: &mpsc::Sender<PcmChunk>,
    resampler: &mut LinearResampler,
    samples: &[i16],
    target: AudioFormat,
) -> Result<(), AssistantError> {
    let mut out = Vec::with_capacity(samples.len());
    resampler.process(samples, &mut out);
    if out.is_empty() {
        return Ok(());
    }
    speaker.send(PcmChunk::new(target, out)).await.map_err(|_| {
        AssistantError::Speech(carlink_core::ServiceError::unavailable("speaker closed"))
    })
}

fn with_query(url: &str, key: &str, value: &str) -> Result<String, AssistantError> {
    let mut parsed = Url::parse(url)
        .map_err(|_| AssistantError::Config("an endpoint URL is not valid".into()))?;
    parsed.query_pairs_mut().append_pair(key, value);
    Ok(parsed.to_string())
}

/// Passes a successful response through. For any other status, reads a short, redacted
/// part of the error body (the service's error code and message) into the log and the error.
async fn check_status(response: reqwest::Response) -> Result<reqwest::Response, AssistantError> {
    let code = response.status().as_u16();
    if (200..=299).contains(&code) {
        return Ok(response);
    }
    let detail = error_detail(response).await;
    match code {
        401 | 403 => {
            tracing::warn!(code, detail = %detail, "OpenAI refused the request");
            Err(if code == 401 {
                AssistantError::Unauthorized
            } else {
                AssistantError::Forbidden
            })
        }
        429 => {
            tracing::warn!(code, detail = %detail, "OpenAI rate limit or quota");
            Err(limit_error(&detail))
        }
        _ => {
            tracing::warn!(code, detail = %detail, "OpenAI request failed");
            Err(AssistantError::Network(format!("HTTP {code}: {detail}")))
        }
    }
}

/// What a 429 means: waiting does not help an account without credit.
fn limit_error(detail: &str) -> AssistantError {
    if detail.contains("insufficient_quota") {
        AssistantError::NoCredit
    } else {
        AssistantError::RateLimited
    }
}

/// The `error.code` and `error.message` of a failed response, at most 2 KiB read, redacted.
async fn error_detail(mut response: reqwest::Response) -> String {
    const LIMIT: usize = 2048;
    let mut body: Vec<u8> = Vec::new();
    while body.len() < LIMIT {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let room = LIMIT - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            _ => break,
        }
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return String::new();
    };
    let code = v["error"]["code"].as_str().unwrap_or_default();
    let message = v["error"]["message"].as_str().unwrap_or_default();
    carlink_core::secret::redact(&format!("{code} {message}"))
        .trim()
        .to_string()
}

fn map_reqwest(e: reqwest::Error) -> AssistantError {
    if e.is_timeout() {
        AssistantError::Timeout("request")
    } else {
        AssistantError::Network(e.without_url().to_string())
    }
}

fn map_ws(e: &tokio_tungstenite::tungstenite::Error) -> AssistantError {
    use tokio_tungstenite::tungstenite::Error as WsError;
    match e {
        WsError::Http(resp) if resp.status().as_u16() == 401 => AssistantError::Unauthorized,
        WsError::Http(resp) if resp.status().as_u16() == 403 => AssistantError::Forbidden,
        WsError::Http(resp) if resp.status().as_u16() == 429 => {
            let body = resp.body().as_deref().unwrap_or_default();
            limit_error(&String::from_utf8_lossy(body))
        }
        // The service answered and refused: not a connection problem.
        WsError::Http(resp) if resp.status().is_client_error() => {
            AssistantError::Protocol(format!("HTTP {}", resp.status().as_u16()))
        }
        other => {
            AssistantError::Network(carlink_core::secret::redact(&other.to_string()).into_owned())
        }
    }
}

/// Handles one Responses stream event. Returns `true` when the response is complete.
fn handle_event(
    data: &str,
    out: &mut ResponsesOutput,
    on_text: &mut (dyn FnMut(&str) + Send),
) -> Result<bool, AssistantError> {
    let Ok(v) = serde_json::from_str::<Value>(data) else {
        return Ok(false);
    };
    match v["type"].as_str() {
        Some("response.output_text.delta") => {
            if let Some(delta) = v["delta"].as_str() {
                out.text.push_str(delta);
                on_text(delta);
            }
            Ok(false)
        }
        Some("response.output_item.done") => {
            handle_item(&v["item"], out);
            Ok(false)
        }
        Some("response.completed") | Some("response.incomplete") => {
            if out.items.is_empty()
                && let Some(items) = v["response"]["output"].as_array()
            {
                for item in items {
                    handle_item(item, out);
                }
            }
            out.usage = Some(v["response"]["usage"].clone()).filter(|u| !u.is_null());
            Ok(true)
        }
        Some("response.failed") | Some("error") => {
            let message = v["response"]["error"]["message"]
                .as_str()
                .or_else(|| v["error"]["message"].as_str())
                .or_else(|| v["message"].as_str())
                .unwrap_or("the model failed")
                .to_string();
            Err(AssistantError::Protocol(
                carlink_core::secret::redact(&message).into_owned(),
            ))
        }
        other => {
            // Logged once per event type per request, so new service events show up in the
            // first-contact logs without flooding them.
            let kind = other.unwrap_or("(none)");
            if !out.unknown_types.iter().any(|t| t == kind) {
                tracing::debug!(event = kind, "unhandled Responses event type");
                out.unknown_types.push(kind.to_string());
            }
            Ok(false)
        }
    }
}

fn handle_item(item: &Value, out: &mut ResponsesOutput) {
    if !item.is_object() {
        return;
    }
    if item["type"].as_str() == Some("function_call") {
        let call_id = item["call_id"].as_str().unwrap_or_default().to_string();
        let name = item["name"].as_str().unwrap_or_default().to_string();
        let arguments = match &item["arguments"] {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        if !call_id.is_empty() && !name.is_empty() {
            out.calls.push(FunctionCall {
                call_id,
                name,
                arguments,
            });
        }
    }
    if item["type"].as_str() == Some("message")
        && out.text.is_empty()
        && let Some(parts) = item["content"].as_array()
    {
        for part in parts {
            if let Some(t) = part["text"].as_str() {
                out.text.push_str(t);
            }
        }
    }
    out.items.push(item.clone());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_policy_allows_only_listed_hosts_over_tls() {
        let policy = HostPolicy {
            allowed_hosts: vec!["api.openai.com".into()],
            require_tls: true,
        };
        assert!(policy.check("https://API.openai.com/v1/responses").is_ok());
        assert!(policy.check("wss://api.openai.com/v1/realtime").is_ok());
        assert!(policy.check("http://api.openai.com/v1/responses").is_err());
        assert!(policy.check("https://evil.example/v1/responses").is_err());
        assert!(policy.check("not a url").is_err());
    }

    #[test]
    fn an_account_without_credit_is_not_told_to_wait() {
        let e = limit_error("insufficient_quota You exceeded your current quota");
        assert!(matches!(e, AssistantError::NoCredit));
        let e = limit_error("rate_limit_exceeded Rate limit reached");
        assert!(matches!(e, AssistantError::RateLimited));
    }

    #[test]
    fn host_policy_from_default_config() {
        let cfg = AssistantConfig::default();
        let policy = HostPolicy::from_config(&cfg);
        assert!(policy.check(&cfg.responses.url).is_ok());
        assert!(policy.check(&cfg.tts.realtime_url).is_ok());
        assert!(policy.check(&cfg.transcription.url).is_ok());
    }

    #[test]
    fn sse_parser_handles_split_chunks_and_crlf() {
        let mut p = SseParser::default();
        let mut events = Vec::new();
        for chunk in [
            &b"event: response.output_text.delta\r\ndata: {\"type\":\"response.output_text.de"[..],
            &b"lta\",\"delta\":\"h\xc3"[..],
            &b"\xa9\"}\r\n\r\ndata: x\n"[..],
            &b"data: y\n\n"[..],
        ] {
            events.extend(p.push(chunk));
        }
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(
            events[0].event.as_deref(),
            Some("response.output_text.delta")
        );
        assert!(
            events[0].data.ends_with("\"delta\":\"h\u{e9}\"}"),
            "{}",
            events[0].data
        );
        assert_eq!(events[1].data, "x\ny");
    }

    #[test]
    fn sse_finish_flushes_unterminated_event() {
        let mut p = SseParser::default();
        assert!(p.push(b"data: {\"a\":1}\n").is_empty());
        let flushed = p.finish();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].data, "{\"a\":1}");
    }

    #[test]
    fn an_event_of_many_lines_is_bounded() {
        let mut p = SseParser::default();
        let line = format!("data: {}\n", "x".repeat(1000));
        for _ in 0..SSE_MAX_EVENT / 1000 + 1 {
            assert!(p.push(line.as_bytes()).is_empty());
        }
        assert!(p.overflowed());
        assert!(p.push(b"\n").is_empty(), "nothing is delivered any more");

        // The limit is per event, not per stream.
        let mut p = SseParser::default();
        let event = format!("{line}\n");
        for _ in 0..SSE_MAX_EVENT / 1000 + 1 {
            assert_eq!(p.push(event.as_bytes()).len(), 1);
        }
        assert!(!p.overflowed());
    }

    #[test]
    fn a_request_without_reported_usage_is_estimated() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut cfg = AssistantConfig {
            usage_path: dir.path().join("usage.json"),
            ..AssistantConfig::default()
        };
        // One dollar per token.
        cfg.pricing.responses_input_usd_per_mtok = 1_000_000.0;
        cfg.pricing.responses_output_usd_per_mtok = 1_000_000.0;
        let meter = SpendMeter::from_config(&cfg);
        let charge = || ResponseCharge {
            meter: &meter,
            input_bytes: 40,
            output_bytes: 8,
            settled: false,
        };
        drop(charge());
        assert_eq!(meter.spend().month_usd, 12.0, "interrupted");
        charge().settle(None);
        assert_eq!(meter.spend().month_usd, 24.0, "no report");
        charge().settle(Some(&json!({"input_tokens": 100, "output_tokens": 3})));
        assert_eq!(meter.spend().month_usd, 127.0, "reported");
    }

    #[test]
    fn stream_events_collect_text_and_calls() {
        let mut out = ResponsesOutput::default();
        let mut spoken = String::new();
        let mut sink = |d: &str| spoken.push_str(d);
        handle_event(
            r#"{"type":"response.output_text.delta","delta":"Hel"}"#,
            &mut out,
            &mut sink,
        )
        .unwrap();
        handle_event(
            r#"{"type":"response.output_text.delta","delta":"lo"}"#,
            &mut out,
            &mut sink,
        )
        .unwrap();
        handle_event(
            r#"{"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_1","encrypted_content":"abc"}}"#,
            &mut out,
            &mut sink,
        )
        .unwrap();
        handle_event(
            r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"call_1","name":"spotify_pause","arguments":"{}"}}"#,
            &mut out,
            &mut sink,
        )
        .unwrap();
        let done = handle_event(
            r#"{"type":"response.completed","response":{"usage":{"total_tokens":42}}}"#,
            &mut out,
            &mut sink,
        )
        .unwrap();
        assert!(done);
        assert_eq!(spoken, "Hello");
        assert_eq!(out.text, "Hello");
        assert_eq!(out.items.len(), 2);
        assert_eq!(
            out.calls,
            vec![FunctionCall {
                call_id: "call_1".into(),
                name: "spotify_pause".into(),
                arguments: "{}".into(),
            }]
        );
        assert_eq!(out.usage.unwrap()["total_tokens"], json!(42));
    }

    #[test]
    fn failure_events_become_protocol_errors_without_secrets() {
        let mut out = ResponsesOutput::default();
        let mut sink = |_: &str| {};
        let err = handle_event(
            r#"{"type":"response.failed","response":{"error":{"message":"bad key sk-proj-ABCDEFGH1234567890"}}}"#,
            &mut out,
            &mut sink,
        )
        .unwrap_err();
        let text = err.to_string();
        assert!(!text.contains("ABCDEFGH"), "{text}");
    }

    #[test]
    fn prompt_includes_vocabulary() {
        let p = transcription_prompt("Driving.", &["Waze".into(), "Spotify".into()]);
        assert_eq!(p, "Driving. Vocabulary: Waze, Spotify.");
    }

    #[test]
    fn speech_requests_are_out_of_band() {
        let v = tts_request("Turn left.");
        assert_eq!(v["type"], json!("response.create"));
        assert_eq!(v["response"]["conversation"], json!("none"));
        assert_eq!(v["response"]["output_modalities"], json!(["audio"]));
        assert!(
            v["response"]["instructions"]
                .as_str()
                .unwrap()
                .ends_with("Turn left.")
        );
    }

    #[test]
    fn two_missed_pongs_mean_the_connection_is_lost() {
        let mut l = Liveness::default();
        // The service answers the first ping.
        assert!(l.before_ping().is_ok());
        l.on_frame(&Message::Pong(Vec::new().into()));
        // Then two pings go unanswered: the third attempt reports the loss.
        assert!(l.before_ping().is_ok());
        assert!(l.before_ping().is_ok());
        let err = l.before_ping().unwrap_err();
        assert!(matches!(err, AssistantError::Network(ref m) if m == "connection lost"));
    }

    #[test]
    fn any_frame_counts_as_a_sign_of_life() {
        let mut l = Liveness::default();
        l.on_frame(&Message::Pong(Vec::new().into()));
        for _ in 0..10 {
            assert!(l.before_ping().is_ok());
            l.on_frame(&Message::Text("{}".into()));
        }
    }

    #[test]
    fn a_service_that_never_answers_pings_is_not_declared_lost() {
        let mut l = Liveness::default();
        for _ in 0..10 {
            assert!(l.before_ping().is_ok());
        }
    }

    #[test]
    fn with_query_appends_parameters() {
        let u = with_query(
            "wss://api.openai.com/v1/realtime",
            "model",
            "gpt-realtime-2.1-mini",
        )
        .unwrap();
        assert_eq!(
            u,
            "wss://api.openai.com/v1/realtime?model=gpt-realtime-2.1-mini"
        );
    }
}
