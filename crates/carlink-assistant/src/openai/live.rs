//! The GPT-Live WebSocket with Responses delegation (spec 08 section 3).
//!
//! One socket carries the microphone, the reply audio and the delegated work of the Responses
//! model. [`LiveSession`] speaks the protocol; what is played and which calls run is decided by
//! the conversation in `session/live.rs`.
//!
//! Protocol facts that shape this client (OpenAI docs, 2026-12-23): nothing may be sent before
//! `session.started`; the delegation settings are validated later, so a bad one arrives as an
//! `error` event on a running session; there is no event for the end of the reply audio and none
//! that cancels backend work.

use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::{
    CLOSE_TIMEOUT, FunctionCall, Liveness, OpenAi, Outbox, ResponsesOutput, Room, WsRead,
    handle_item, map_ws, send_frame,
};
use crate::AssistantError;
use crate::audio::{decode_pcm_b64, encode_pcm_b64};
use crate::budget::{SpendMeter, Usage};

/// Longest audio sent in one event, ms.
const MAX_APPEND_MS: usize = 100;

/// Smallest `max_output_tokens` the service accepts.
const MIN_OUTPUT_TOKENS: u32 = 16;

/// Why a live session cannot go on.
#[derive(Debug)]
pub(crate) struct LiveFailure {
    pub(crate) error: AssistantError,
    /// The service refused the model, the settings or the access. Trying again will not help.
    pub(crate) rejected: bool,
}

impl LiveFailure {
    /// A failure while starting, or of the settings: what the service refuses there stays refused.
    fn refused(error: AssistantError) -> Self {
        let rejected = matches!(
            error,
            AssistantError::Unauthorized
                | AssistantError::Forbidden
                | AssistantError::Protocol(_)
                | AssistantError::Config(_)
                | AssistantError::Blocked(_)
        );
        Self { error, rejected }
    }
}

impl From<AssistantError> for LiveFailure {
    fn from(error: AssistantError) -> Self {
        Self {
            error,
            rejected: false,
        }
    }
}

/// What the service reported. `delegation` is empty when the service named none.
#[derive(Debug)]
pub(crate) enum LiveEvent {
    /// Reply audio at the session rate.
    Audio(Vec<i16>),
    /// Transcript of the user.
    UserText(String),
    /// Transcript of the reply.
    ReplyText(String),
    /// The voice model handed a task to the Responses model.
    Delegated { delegation: String },
    /// The Responses model started an answer.
    ResponseStarted { delegation: String },
    /// The Responses model is at work.
    Progress,
    /// The Responses model wants a tool run.
    Call {
        delegation: String,
        call: FunctionCall,
    },
    /// An answer of the Responses model is complete. It waits when it contained calls.
    ResponseDone { delegation: String },
    /// The Responses model failed, or the session cannot be used any more.
    Failed(LiveFailure),
    /// The service rejected something but keeps the session.
    Warning(AssistantError),
    /// The service ended the session, with its reason.
    Closed(String),
}

/// A started GPT-Live session. Sending only queues: a link that stopped taking data is reported by
/// [`next_event`](LiveSession::next_event).
pub(crate) struct LiveSession {
    out: Outbox,
    read: WsRead,
    rate: u32,
    liveness: Liveness,
    bill: Bill,
}

/// Books the open time. The service reports a running total; without a final report the time on
/// our clock is used, because an interrupted session is billed too.
struct Bill {
    meter: SpendMeter,
    since: Instant,
    charged_s: f64,
    settled: bool,
}

impl Bill {
    fn total(&mut self, seconds: f64) {
        if seconds.is_finite() && seconds > self.charged_s {
            self.meter.charge(Usage::Live {
                seconds: seconds - self.charged_s,
            });
            self.charged_s = seconds;
        }
    }
}

impl Drop for Bill {
    fn drop(&mut self) {
        if !self.settled {
            self.total(self.since.elapsed().as_secs_f64());
        }
    }
}

impl OpenAi {
    /// Connects and starts a GPT-Live session that delegates to `assistant.responses.model` with
    /// `instructions` and `tools`. Bounded by `assistant.live.start_timeout_ms`.
    pub(crate) async fn start_live(
        &self,
        instructions: &str,
        tools: &[Value],
    ) -> Result<LiveSession, LiveFailure> {
        let limit = Duration::from_millis(self.cfg.live.start_timeout_ms);
        match tokio::time::timeout(limit, self.start_live_now(instructions, tools)).await {
            Ok(started) => started,
            Err(_) => Err(AssistantError::Timeout("live session").into()),
        }
    }

    async fn start_live_now(
        &self,
        instructions: &str,
        tools: &[Value],
    ) -> Result<LiveSession, LiveFailure> {
        let live = &self.cfg.live;
        let r = &self.cfg.responses;
        let ws = self
            .connect_ws(&live.url)
            .await
            .map_err(LiveFailure::refused)?;
        let (mut sink, mut read) = ws.split();
        let mut responses = json!({
            "model": r.model,
            "instructions": instructions,
            "tools": tools,
            "tool_choice": "auto",
            "parallel_tool_calls": r.parallel_tool_calls,
            "max_output_tokens": r.max_output_tokens.max(MIN_OUTPUT_TOKENS),
        });
        if !r.reasoning_effort.is_empty() {
            responses["reasoning"] = json!({"effort": r.reasoning_effort});
        }
        let start = json!({
            "type": "session.start",
            "event_id": "start",
            "session": {
                "model": live.model,
                "instructions": live.instructions,
                "speech_eagerness": live.speech_eagerness,
                "audio": {
                    "format": {"type": "audio/pcm", "rate": self.cfg.sample_rate},
                    "output": {"voice": live.voice},
                },
                "delegation": {"type": "responses", "responses": responses},
            }
        });
        send_frame(&mut sink, Message::Text(start.to_string().into())).await?;
        loop {
            let v = match read.next().await {
                Some(Ok(Message::Text(text))) => serde_json::from_str::<Value>(text.as_str()),
                Some(Err(e)) => return Err(map_ws(&e).into()),
                None | Some(Ok(Message::Close(_))) => return Err(socket_closed().into()),
                Some(Ok(_)) => continue,
            };
            let Ok(v) = v else { continue };
            match v["type"].as_str() {
                Some("session.started") => break,
                Some("error") => {
                    let mut failure = LiveFailure::refused(service_error(&v["error"]));
                    // A fault on the service's side says nothing about our settings.
                    failure.rejected &= v["error"]["type"].as_str() != Some("server_error");
                    return Err(failure);
                }
                Some("session.closed") => return Err(socket_closed().into()),
                _ => {}
            }
        }
        Ok(LiveSession {
            out: Outbox::spawn(sink),
            read,
            rate: self.cfg.sample_rate,
            liveness: Liveness::default(),
            bill: Bill {
                meter: self.meter.clone(),
                since: Instant::now(),
                charged_s: 0.0,
                settled: false,
            },
        })
    }
}

impl LiveSession {
    fn send(&self, event: Value) -> Result<(), AssistantError> {
        self.out.send(Message::Text(event.to_string().into()))
    }

    /// Tells when more microphone audio may be queued.
    pub(crate) fn room(&self) -> Room {
        self.out.room()
    }

    /// Sends microphone samples at the session rate.
    pub(crate) fn append(&self, samples: &[i16]) -> Result<(), AssistantError> {
        let most = (self.rate as usize * MAX_APPEND_MS / 1000).max(1);
        for piece in samples.chunks(most) {
            let audio = encode_pcm_b64(piece);
            self.send(json!({"type": "session.input_audio.append", "audio": audio}))?;
        }
        Ok(())
    }

    /// While muted the model hears silence, so its sense of time goes on.
    pub(crate) fn mute(&self, muted: bool) -> Result<(), AssistantError> {
        let kind = if muted {
            "session.input_audio.mute"
        } else {
            "session.input_audio.unmute"
        };
        self.send(json!({"type": kind}))
    }

    /// Tells the voice model something about the course of the conversation.
    pub(crate) fn instruct(&self, content: &str) -> Result<(), AssistantError> {
        self.send(json!({
            "type": "session.instructions.append",
            "delegation_id": null,
            "content": content,
        }))
    }

    /// Replaces the instructions of the Responses model (they carry the vehicle state).
    pub(crate) fn update_backend(&self, instructions: &str) -> Result<(), AssistantError> {
        self.send(json!({
            "type": "session.update",
            "session": {"delegation": {
                "type": "responses",
                "responses": {"instructions": instructions},
            }},
        }))
    }

    /// Answers a function call. [`resume`](Self::resume) must follow once all are answered.
    pub(crate) fn answer(&self, call_id: &str, output: &str) -> Result<(), AssistantError> {
        self.send(json!({
            "type": "response.item.create",
            "item": {"type": "function_call_output", "call_id": call_id, "output": output},
        }))
    }

    /// Lets the Responses model go on with the answers.
    pub(crate) fn resume(&self) -> Result<(), AssistantError> {
        self.send(json!({"type": "response.create"}))
    }

    /// Sends a WebSocket ping. Fails when the earlier ones went unanswered.
    pub(crate) fn ping(&mut self) -> Result<(), AssistantError> {
        self.liveness.before_ping()?;
        self.out.send(Message::Ping(Vec::new().into()))
    }

    /// Waits for the next event of interest. Cancelling it loses nothing.
    pub(crate) async fn next_event(&mut self) -> Result<LiveEvent, AssistantError> {
        loop {
            let frame = tokio::select! {
                biased;
                frame = self.read.next() => frame,
                error = self.out.failed() => return Err(error),
            };
            let frame = match frame {
                None => return Err(socket_closed()),
                Some(frame) => frame.map_err(|e| map_ws(&e))?,
            };
            self.liveness.on_frame(&frame);
            let text = match frame {
                Message::Text(text) => text,
                Message::Close(_) => return Err(socket_closed()),
                _ => continue,
            };
            let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else {
                continue;
            };
            self.book(&v);
            if let Some(event) = parse(&v) {
                return Ok(event);
            }
        }
    }

    /// Books what an event says about usage.
    fn book(&mut self, v: &Value) {
        let kind = v["type"].as_str().unwrap_or_default();
        if matches!(kind, "session.usage.updated" | "session.closed") {
            let seconds = v["usage"]["seconds"]
                .as_f64()
                .or_else(|| v["session"]["usage"]["seconds"].as_f64());
            if let Some(seconds) = seconds {
                self.bill.total(seconds);
                self.bill.settled |= kind == "session.closed";
            }
        } else if kind == "response.event" && ends_response(&v["event"]) {
            let usage = &v["event"]["response"]["usage"];
            if let (Some(input_tokens), Some(output_tokens)) = (
                usage["input_tokens"].as_u64(),
                usage["output_tokens"].as_u64(),
            ) {
                self.bill.meter.charge(Usage::Responses {
                    input_tokens,
                    output_tokens,
                });
            }
        }
    }

    /// Ends the session and waits a moment for the final usage. Never takes longer than a second.
    pub(crate) async fn close(mut self) {
        let goodbye = async {
            if self.send(json!({"type": "session.close"})).is_err() {
                return;
            }
            while let Some(Ok(frame)) = self.read.next().await {
                let Message::Text(text) = frame else { continue };
                if let Ok(v) = serde_json::from_str::<Value>(text.as_str()) {
                    self.book(&v);
                    if v["type"].as_str() == Some("session.closed") {
                        break;
                    }
                }
            }
            self.out.close().await;
        };
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, goodbye).await;
    }
}

fn socket_closed() -> AssistantError {
    AssistantError::Network("live socket closed".into())
}

fn ends_response(event: &Value) -> bool {
    matches!(
        event["type"].as_str(),
        Some("response.completed" | "response.incomplete" | "response.failed")
    )
}

/// The error of an `error` event, without secrets.
fn service_error(error: &Value) -> AssistantError {
    let code = error["code"].as_str().unwrap_or_default();
    let message = error["message"].as_str().unwrap_or("live session error");
    match code {
        "invalid_api_key" => AssistantError::Unauthorized,
        "insufficient_quota" | "rate_limit_exceeded" => super::limit_error(code),
        _ => AssistantError::Protocol(
            carlink_core::secret::redact(&format!("{code} {message}"))
                .trim()
                .to_string(),
        ),
    }
}

/// Translates one server event. `None`: nothing the conversation needs.
fn parse(v: &Value) -> Option<LiveEvent> {
    let delta = || v["delta"].as_str().map(str::to_string);
    match v["type"].as_str()? {
        "session.output_audio.delta" => v["delta"]
            .as_str()
            .and_then(decode_pcm_b64)
            .map(LiveEvent::Audio),
        "session.input_transcript.delta" => delta().map(LiveEvent::UserText),
        "session.output_transcript.delta" => delta().map(LiveEvent::ReplyText),
        "session.delegation.created" => Some(LiveEvent::Delegated {
            delegation: text(&v["delegation"]["id"]),
        }),
        "response.event" => parse_response(text(&v["delegation_id"]), &v["event"]),
        "error" => {
            let error = service_error(&v["error"]);
            Some(match error {
                AssistantError::Unauthorized
                | AssistantError::RateLimited
                | AssistantError::NoCredit => LiveEvent::Failed(LiveFailure::refused(error)),
                // Not fatal for the service, but without a backend nothing can be answered.
                _ if v["error"]["code"].as_str() == Some("responses_validation_failed") => {
                    LiveEvent::Failed(LiveFailure::refused(error))
                }
                _ => LiveEvent::Warning(error),
            })
        }
        "session.closed" => Some(LiveEvent::Closed(text(&v["reason"]))),
        "session.usage.updated"
        | "session.updated"
        | "session.instructions.appended"
        | "session.input_audio.muted"
        | "session.input_audio.unmuted" => None,
        other => {
            tracing::debug!(event = other, "live event not used");
            None
        }
    }
}

/// Translates a Responses event forwarded by the live session.
fn parse_response(delegation: String, event: &Value) -> Option<LiveEvent> {
    match event["type"].as_str()? {
        "response.created" => Some(LiveEvent::ResponseStarted { delegation }),
        "response.output_item.done" => {
            let mut out = ResponsesOutput::default();
            handle_item(&event["item"], &mut out);
            Some(match out.calls.pop() {
                Some(call) => LiveEvent::Call { delegation, call },
                None => LiveEvent::Progress,
            })
        }
        "response.completed" | "response.incomplete" | "response.cancelled" => {
            Some(LiveEvent::ResponseDone { delegation })
        }
        "response.failed" => Some(LiveEvent::Failed(
            service_error(&event["response"]["error"]).into(),
        )),
        "error" => {
            let error = if event["error"].is_object() {
                &event["error"]
            } else {
                event
            };
            Some(LiveEvent::Failed(service_error(error).into()))
        }
        _ => Some(LiveEvent::Progress),
    }
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nested(event: Value) -> Value {
        json!({"type": "response.event", "delegation_id": "d1", "event": event})
    }

    #[test]
    fn a_finished_function_item_is_a_call() {
        let v = nested(json!({"type": "response.output_item.done", "item": {
            "type": "function_call", "call_id": "c1", "name": "go_home", "arguments": "{}"}}));
        let Some(LiveEvent::Call { delegation, call }) = parse(&v) else {
            panic!("no call");
        };
        assert_eq!(
            (&*delegation, &*call.call_id, &*call.name),
            ("d1", "c1", "go_home")
        );
        // The end of the arguments alone does not name the call.
        let v = nested(json!({"type": "response.function_call_arguments.done"}));
        assert!(matches!(parse(&v), Some(LiveEvent::Progress)));
    }

    #[test]
    fn rejected_settings_end_the_session_and_other_rejections_do_not() {
        let error = |code: &str| {
            parse(
                &json!({"type": "error", "error": {"code": code, "message": "no sk-proj-ABCDEFGH12345678"}}),
            )
        };
        let Some(LiveEvent::Failed(f)) = error("responses_validation_failed") else {
            panic!("not fatal");
        };
        assert!(!f.error.to_string().contains("ABCDEFGH"), "{}", f.error);
        assert!(f.rejected);
        assert!(matches!(
            error("immutable_field_update"),
            Some(LiveEvent::Warning(_))
        ));
        let Some(LiveEvent::Failed(f)) = error("rate_limit_exceeded") else {
            panic!("not fatal");
        };
        assert!(!f.rejected, "a limit passes");
    }

    #[test]
    fn unusable_events_are_skipped() {
        for v in [
            json!({}),
            json!({"type": "session.output_audio.delta", "delta": "***"}),
            json!({"type": "session.usage.updated", "usage": {"seconds": 3}}),
            json!({"type": "something.new"}),
        ] {
            assert!(parse(&v).is_none(), "{v}");
        }
    }
}
