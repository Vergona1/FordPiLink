//! The voice session: one button press to the end of a conversation.
//!
//! ```text
//! Idle --Activate--> Opening --> Listening --(text)--> Thinking --> Speaking --> Listening ...
//!   ^                    |            |                    |            |
//!   +----- Closing <-----+------------+--------------------+------------+
//! ```
//!
//! * Opening: guards (CarPlay session up, no call, no back-off), `SpeechAudio::open` (which takes
//!   MainAudio from the media stream) and the transcription WebSocket, in parallel.
//! * Listening: the listening earcon plays first and the microphone is ignored until it has
//!   finished (plus a short guard), so the tone never reaches the transcriber. Car microphone PCM
//!   is then resampled to `assistant.sample_rate`, sent to the transcription session, and end of
//!   speech is found with [`EnergyVad`]. Holding the button for at least [`PUSH_TO_TALK_MS`] and
//!   releasing commits the turn at once, provided speech was heard.
//! * Thinking: the Responses API runs with the MCP tools; each function call goes through
//!   the [`ToolBridge`] and its JSON result goes back into the same request chain.
//! * Speaking: reply text is split into sentences and spoken sentence by sentence, starting
//!   while the model is still streaming. The car is told the direction is Speaking just before
//!   the first sentence's audio. A new `Activate` is a barge-in: playback is flushed and the
//!   session listens again.
//! * Preemption: an active call or the car ending the speech session closes the conversation at
//!   once, whatever the state (spec 07 section 7.3, spec 08 sections 3.6 and 6.7).
//! * Closing: the speech stream is closed (restoring media), the sockets are dropped and
//!   `MediaInterrupted(false)` is published. Media actions the model asked for are started after
//!   that, so the music is not cut by the speech stream; they are dropped instead when the
//!   session did not complete (cancel, barge-in, a call, an error, the time limit).

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use carlink_core::apps::{AssistantPhase, AssistantUiState, CallState};
use carlink_core::config::Config;
use carlink_core::event::{EventBus, ToastLevel};
use carlink_core::media::{AudioFormat, PcmChunk};
use carlink_core::services::{
    SpeechCloseReason, SpeechControl, SpeechDirection, SpeechKind, SpeechRequest, SpeechStream,
};
use carlink_core::time::Stamp;
use carlink_core::{CoreEvent, Shutdown, VoiceTrigger};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant as TokioInstant;

use crate::audio::{Earcon, LinearResampler, earcon};
use crate::bridge::ToolBridge;
use crate::openai::{
    HostPolicy, OpenAi, PING_EVERY, ResponsesRequest, TranscriptEvent, TranscriptionSession,
};
use crate::prompt;
use crate::tools::{CarTools, ToolDeps};
use crate::vad::{EnergyVad, VadEvent};
use crate::{AssistantDeps, AssistantError};

/// A press at least this long, released, commits the turn at once (spec 07 §7.3).
pub const PUSH_TO_TALK_MS: u32 = 600;

/// A press-and-release commit needs at least this much audio sent after the microphone opened.
const MIN_COMMIT_MS: u64 = 300;

/// Extra silence after the earcon or the speaker queue empties, before the microphone is used.
/// Covers room echo on the car speakers, which the half-duplex design does not cancel.
const MIC_GUARD: Duration = Duration::from_millis(120);

/// Audio must reach the session within this time of opening, or the car input is treated as dead.
const FIRST_MIC: Duration = Duration::from_secs(2);

/// Time allowed for the car to grant the audio stream and for the transcription socket to open.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// How long new sessions are refused after the service reports a rate limit.
const RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(60);

/// How the user's turn ended without a transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// Button released early, a new press, or an explicit cancel.
    Cancelled,
    /// Nothing was said within the wait window.
    Silence,
    /// The car's microphone stopped (the speech session ended).
    MicLost,
    /// The transcription socket closed.
    TranscriptClosed,
    /// A call started or the car ended the speech session.
    Preempted,
    /// No microphone audio arrived after the session opened.
    NoMic,
    /// The daemon is shutting down.
    Shutdown,
}

/// How a voice session ended. Media actions the model asked for only start after
/// [`SessionEnd::Completed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    /// The conversation ran to its natural end.
    Completed,
    /// The driver cancelled it.
    Cancelled,
    /// A call started or the car ended the speech session.
    Preempted,
    /// The daemon is shutting down.
    Shutdown,
}

/// Result of listening for one user turn.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Heard {
    Text(String),
    Stop(Stop),
}

/// Result of answering one user turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Done,
    /// A new press interrupted the reply; listen again right away.
    Barged,
    /// Cancel was pressed; the cancel earcon plays and the session ends.
    Cancelled,
    /// A call or the car ended the speech session; end without further audio.
    Preempted,
    /// The daemon is shutting down.
    Shutdown,
}

/// Interrupts while the assistant is busy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Interrupt {
    Barge,
    Cancel,
    Preempt,
    Shutdown,
}

impl Interrupt {
    fn answer(self) -> Answer {
        match self {
            Self::Barge => Answer::Barged,
            Self::Cancel => Answer::Cancelled,
            Self::Preempt => Answer::Preempted,
            Self::Shutdown => Answer::Shutdown,
        }
    }
}

/// Why new sessions are refused.
#[derive(Debug, Default)]
struct Refusal {
    /// The key was rejected: refuse until the runtime is rebuilt from a changed key file.
    key_rejected: bool,
    /// Rate limited until this instant.
    until: Option<Instant>,
}

/// Holds what the assistant needs for the life of the process: the key-bearing client.
#[derive(Clone)]
pub struct Runtime {
    cfg: Arc<Config>,
    deps: AssistantDeps,
    openai: OpenAi,
    refusal: Arc<Mutex<Refusal>>,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime").finish_non_exhaustive()
    }
}

impl Runtime {
    /// Builds a runtime around a client the host created itself (tests, alternative
    /// key sources). The client's host policy is what gets enforced.
    pub fn with_client(cfg: Arc<Config>, deps: AssistantDeps, openai: OpenAi) -> Self {
        Self {
            cfg,
            deps,
            openai,
            refusal: Arc::new(Mutex::new(Refusal::default())),
        }
    }

    /// Loads the key, checks the endpoint URLs against the production host policy and builds
    /// the client.
    pub fn new(cfg: Arc<Config>, deps: AssistantDeps) -> Result<Self, AssistantError> {
        let policy = HostPolicy::from_config(&cfg.assistant);
        Self::with_policy(cfg, deps, policy)
    }

    /// Like [`Runtime::new`] with an explicit host policy.
    pub fn with_policy(
        cfg: Arc<Config>,
        deps: AssistantDeps,
        policy: HostPolicy,
    ) -> Result<Self, AssistantError> {
        let key = cfg
            .load_openai_key()
            .map_err(|_| AssistantError::KeyMissing)?;
        let assistant = Arc::new(cfg.assistant.clone());
        for url in [
            assistant.responses.url.as_str(),
            assistant.transcription.url.as_str(),
            assistant.tts.realtime_url.as_str(),
            assistant.tts.speech_url.as_str(),
        ] {
            policy.check(url)?;
        }
        let openai = OpenAi::new(assistant, key, policy)?;
        Ok(Self::with_client(cfg, deps, openai))
    }

    /// Warms DNS and TLS to the Responses host in the background. The result is ignored.
    pub fn prewarm(&self) {
        let openai = self.openai.clone();
        tokio::spawn(async move { openai.prewarm().await });
    }

    /// Runs one voice session. Returns when the conversation has ended.
    pub async fn run_session(
        &self,
        triggers: &mut mpsc::Receiver<VoiceTrigger>,
        shutdown: &mut Shutdown,
    ) {
        let mut ui = Ui::new(self.deps.events.clone());
        ui.phase(AssistantPhase::Opening);

        if let Some(e) = self.refusal() {
            ui.fail(e.spoken());
            return;
        }
        if !self.deps.speech.is_available(SpeechKind::Assistant) {
            ui.fail("Assistant needs the CarPlay session");
            return;
        }
        if let Ok(state) = self.deps.telephony.call_state().await
            && state.status.is_in_call()
        {
            ui.fail("A call is in progress");
            return;
        }

        let tools = Arc::new(CarTools::new(self.cfg.clone(), self.tool_deps()));
        self.deps.events.publish(CoreEvent::MediaInterrupted(true));
        let max = Duration::from_secs(u64::from(self.cfg.assistant.max_session_s));
        let outcome =
            tokio::time::timeout(max, self.converse(&mut ui, &tools, triggers, shutdown)).await;
        let end = match outcome {
            Err(_) => {
                tracing::info!("assistant session reached its time limit");
                ui.fail("Session time limit reached");
                None
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "assistant session ended with an error");
                self.note_failure(&e);
                ui.fail(e.spoken());
                None
            }
            Ok(Ok(end)) => {
                tracing::info!(?end, "assistant session ended");
                ui.phase(AssistantPhase::Idle);
                Some(end)
            }
        };
        tools.clear_pending();
        self.deps.events.publish(CoreEvent::MediaInterrupted(false));
        // Media actions the model asked for start only now, with the speech stream closed, and
        // only when the conversation ran to its end and no call has started meanwhile.
        if end == Some(SessionEnd::Completed) && tools.has_deferred() {
            let in_call = match self.deps.telephony.call_state().await {
                Ok(state) => state.status.is_in_call(),
                Err(_) => self
                    .deps
                    .telephony
                    .watch_calls()
                    .borrow()
                    .status
                    .is_in_call(),
            };
            if in_call {
                tracing::info!("a call is in progress; deferred media actions are not started");
                tools.clear_deferred();
            } else {
                tools.run_deferred().await;
            }
        } else {
            tools.clear_deferred();
        }
    }

    /// The reason new sessions are refused right now, if any.
    fn refusal(&self) -> Option<AssistantError> {
        let mut state = lock(&self.refusal);
        if state.key_rejected {
            return Some(AssistantError::Unauthorized);
        }
        match state.until {
            Some(until) if Instant::now() < until => Some(AssistantError::RateLimited),
            Some(_) => {
                state.until = None;
                None
            }
            None => None,
        }
    }

    /// Remembers a failure that should stop the next sessions for a while.
    fn note_failure(&self, error: &AssistantError) {
        let mut state = lock(&self.refusal);
        match error {
            AssistantError::Unauthorized => state.key_rejected = true,
            AssistantError::RateLimited => {
                state.until = Some(Instant::now() + RATE_LIMIT_BACKOFF);
            }
            _ => {}
        }
    }

    async fn converse(
        &self,
        ui: &mut Ui,
        tools: &Arc<CarTools>,
        triggers: &mut mpsc::Receiver<VoiceTrigger>,
        shutdown: &mut Shutdown,
    ) -> Result<SessionEnd, AssistantError> {
        let a = &self.cfg.assistant;
        let request = SpeechRequest {
            kind: SpeechKind::Assistant,
            preferred_rate: a.sample_rate,
        };
        let (speech, transcript) = tokio::join!(
            tokio::time::timeout(OPEN_TIMEOUT, self.deps.speech.open(request)),
            tokio::time::timeout(OPEN_TIMEOUT, self.openai.open_transcription()),
        );
        let mut stream = match speech {
            Err(_) => return Err(AssistantError::Timeout("car audio")),
            Ok(Err(e)) => return Err(AssistantError::Speech(e)),
            Ok(Ok(stream)) => stream,
        };
        let mut transcript = match transcript {
            Err(_) => {
                let _ = stream.control.close().await;
                return Err(AssistantError::Timeout("transcription"));
            }
            Ok(Err(e)) => {
                let _ = stream.control.close().await;
                return Err(e);
            }
            Ok(Ok(t)) => t,
        };
        let result = self
            .conversation(ui, tools, &mut stream, &mut transcript, triggers, shutdown)
            .await;
        if let Err(e) = &result
            && !matches!(e, AssistantError::Speech(_))
        {
            play_earcon_and_wait(&stream, Earcon::Error, self.cfg.assistant.earcons).await;
        }
        transcript.close().await;
        let _ = stream.control.close().await;
        result
    }

    async fn conversation(
        &self,
        ui: &mut Ui,
        tools: &Arc<CarTools>,
        stream: &mut SpeechStream,
        transcript: &mut TranscriptionSession,
        triggers: &mut mpsc::Receiver<VoiceTrigger>,
        shutdown: &mut Shutdown,
    ) -> Result<SessionEnd, AssistantError> {
        let a = &self.cfg.assistant;
        let bridge = ToolBridge::connect(Arc::clone(tools), self.cfg.clone()).await?;
        let mut watch = Watch::new(self.deps.telephony.watch_calls(), stream.control.closed());

        // The listening earcon plays first; the microphone is ignored until it has finished.
        let tone = queue_earcon(stream, Earcon::Listening, a.earcons).await;
        let mut mic_open_at = Instant::now() + tone + MIC_GUARD;

        let mut history: Vec<Value> = Vec::new();
        let mut followups: u8 = 0;
        let mut wait = Duration::from_millis(a.no_speech_timeout_ms);
        let mut reopened = false;
        loop {
            let heard = self
                .listen(
                    ui,
                    stream,
                    transcript,
                    triggers,
                    shutdown,
                    &mut watch,
                    wait,
                    mic_open_at,
                )
                .await?;
            let text = match heard {
                Heard::Text(text) => text,
                Heard::Stop(Stop::TranscriptClosed) if !history.is_empty() && !reopened => {
                    // The transcription socket dropped between turns: open it once more.
                    reopened = true;
                    tracing::info!("transcription socket closed; reopening it");
                    *transcript = self.openai.open_transcription().await?;
                    mic_open_at = Instant::now();
                    continue;
                }
                Heard::Stop(Stop::TranscriptClosed) => {
                    // On the first turn, or a second time: the driver must hear about it.
                    return Err(AssistantError::Network(
                        "transcription socket closed".into(),
                    ));
                }
                Heard::Stop(Stop::Cancelled) => {
                    play_earcon_and_wait(stream, Earcon::Cancelled, a.earcons).await;
                    return Ok(SessionEnd::Cancelled);
                }
                Heard::Stop(Stop::Preempted) => return Ok(SessionEnd::Preempted),
                Heard::Stop(Stop::Shutdown) => return Ok(SessionEnd::Shutdown),
                Heard::Stop(reason) => {
                    tracing::info!(?reason, "assistant listening ended");
                    return Ok(SessionEnd::Completed);
                }
            };
            tracing::info!(chars = text.chars().count(), "user turn transcribed");
            tools.begin_user_turn();
            match self
                .answer(
                    ui,
                    tools,
                    &text,
                    &mut history,
                    &bridge,
                    stream,
                    triggers,
                    shutdown,
                    &mut watch,
                )
                .await?
            {
                Answer::Cancelled => {
                    play_earcon_and_wait(stream, Earcon::Cancelled, a.earcons).await;
                    return Ok(SessionEnd::Cancelled);
                }
                Answer::Preempted => return Ok(SessionEnd::Preempted),
                Answer::Shutdown => return Ok(SessionEnd::Shutdown),
                Answer::Done if tools.has_deferred() => {
                    // Media starts after the stream closes; no follow-up listen in between.
                    return Ok(SessionEnd::Completed);
                }
                Answer::Done | Answer::Barged => {}
            }
            followups = followups.saturating_add(1);
            if followups > a.max_followups {
                return Ok(SessionEnd::Completed);
            }
            wait = Duration::from_secs(u64::from(a.idle_close_s));
            mic_open_at = settle_mic(stream).await;
        }
    }

    fn tool_deps(&self) -> ToolDeps {
        ToolDeps {
            navigator: Arc::clone(&self.deps.navigator),
            music: Arc::clone(&self.deps.music),
            video: Arc::clone(&self.deps.video),
            telephony: Arc::clone(&self.deps.telephony),
            launcher: Arc::clone(&self.deps.launcher),
            vehicle: self.deps.vehicle.clone(),
        }
    }

    /// Listens for one user turn: resamples the mic, streams it to the transcriber, and
    /// commits on end of speech or on release of a long press.
    #[allow(clippy::too_many_arguments)]
    async fn listen(
        &self,
        ui: &mut Ui,
        stream: &mut SpeechStream,
        transcript: &mut TranscriptionSession,
        triggers: &mut mpsc::Receiver<VoiceTrigger>,
        shutdown: &mut Shutdown,
        watch: &mut Watch,
        wait: Duration,
        mic_open_at: Instant,
    ) -> Result<Heard, AssistantError> {
        let a = &self.cfg.assistant;
        let rate = a.sample_rate;
        let chunk_len = (rate as usize * a.transcription.chunk_ms as usize / 1000).max(1);
        let final_wait = Duration::from_millis(a.transcription.final_timeout_ms);
        let min_commit = MIN_COMMIT_MS * u64::from(rate) / 1000;
        let mut resampler = LinearResampler::new(stream.format.sample_rate, rate);
        let mut vad = EnergyVad::new(a.vad, rate);
        let mut resampled: Vec<i16> = Vec::new();
        let mut committed = false;
        let mut speech_seen = false;
        let mut mic_seen = false;
        // Samples sent to the transcriber this turn (at the session rate).
        let mut appended: u64 = 0;
        // The transcription item this turn's events belong to, set by its first event.
        let mut item: Option<String> = None;
        let mut partial = String::new();
        let mut final_at: Option<TokioInstant> = None;
        let mut level_at = Instant::now();
        // The last error the transcriber reported before the commit. Listening goes on (the
        // error may be harmless), but a turn that then hears nothing fails with it instead of
        // ending as if nobody had spoken.
        let mut early_error: Option<String> = None;
        // Steady cabin noise was taken for speech once already this turn.
        let mut noise_retried = false;

        ui.phase(AssistantPhase::Listening);

        let no_speech = tokio::time::sleep_until(TokioInstant::from_std(mic_open_at + wait));
        let listen_cap = tokio::time::sleep_until(TokioInstant::from_std(
            mic_open_at + Duration::from_millis(a.max_listen_ms),
        ));
        let first_mic =
            tokio::time::sleep_until(TokioInstant::from_std(Instant::now() + FIRST_MIC));
        tokio::pin!(no_speech);
        tokio::pin!(listen_cap);
        tokio::pin!(first_mic);
        let mut ping = tokio::time::interval_at(TokioInstant::now() + PING_EVERY, PING_EVERY);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                biased;
                _ = shutdown.wait() => return Ok(Heard::Stop(Stop::Shutdown)),
                () = watch.preempted() => return Ok(Heard::Stop(Stop::Preempted)),
                trigger = triggers.recv() => match trigger {
                    None | Some(VoiceTrigger::Cancel) | Some(VoiceTrigger::Activate) => {
                        return Ok(Heard::Stop(Stop::Cancelled));
                    }
                    Some(VoiceTrigger::Release { held_ms }) if held_ms >= PUSH_TO_TALK_MS && !committed => {
                        // A press released before any speech reached the transcriber is a tap:
                        // keep listening and let end-of-speech detection decide.
                        if speech_seen && appended >= min_commit {
                            log_vad(&vad, "button released");
                            transcript.commit().await?;
                            committed = true;
                            final_at = Some(TokioInstant::now() + final_wait);
                        } else {
                            tracing::debug!("press released before speech; using end-of-speech detection");
                        }
                    }
                    Some(_) => {}
                },
                event = transcript.next_event() => match event? {
                    TranscriptEvent::Partial { item_id, text } => {
                        if accepts(&mut item, &item_id) {
                            partial.push_str(&text);
                            ui.update(|s| s.user_text = partial.clone());
                        }
                    }
                    TranscriptEvent::Final { item_id, text } => {
                        // A final before this turn's commit belongs to an earlier turn.
                        if committed && accepts(&mut item, &item_id) {
                            let text = if text.trim().is_empty() { partial.trim().to_string() } else { text.trim().to_string() };
                            if text.is_empty() {
                                return silence(early_error);
                            }
                            return Ok(Heard::Text(text));
                        }
                    }
                    TranscriptEvent::Error(message) => {
                        if committed {
                            return Err(AssistantError::Protocol(message));
                        }
                        tracing::warn!(error = %message, "transcription error before commit; continuing");
                        early_error = Some(message);
                    }
                    TranscriptEvent::Closed => return Ok(Heard::Stop(Stop::TranscriptClosed)),
                },
                mic = stream.mic.recv(), if !committed => match mic {
                    None => return Ok(Heard::Stop(Stop::MicLost)),
                    Some(pcm) => {
                        mic_seen = true;
                        // Audio captured while the earcon played (or before the guard ended) is dropped.
                        if Instant::now() >= mic_open_at {
                            resampled.clear();
                            resampler.process(&pcm.samples, &mut resampled);
                            if !resampled.is_empty() {
                                for piece in resampled.chunks(chunk_len) {
                                    transcript.append(piece).await?;
                                }
                                appended += resampled.len() as u64;
                                match vad.push(&resampled) {
                                    Some(VadEvent::SpeechStart) => speech_seen = true,
                                    Some(VadEvent::SpeechEnd { noise_only: true, .. })
                                        if a.vad.adaptive && !noise_retried =>
                                    {
                                        // Cabin noise above the start threshold, no voice yet. The
                                        // noise floor now covers it: give the driver the full wait
                                        // window again instead of committing noise.
                                        noise_retried = true;
                                        speech_seen = false;
                                        log_vad(&vad, "steady noise learned; still listening");
                                        no_speech.as_mut().reset(TokioInstant::now() + wait);
                                    }
                                    Some(VadEvent::SpeechEnd { speech_ms, noise_only }) => {
                                        tracing::debug!(speech_ms, noise_only, "end of speech");
                                        log_vad(&vad, "end of speech");
                                        transcript.commit().await?;
                                        committed = true;
                                        final_at = Some(TokioInstant::now() + final_wait);
                                    }
                                    None => {}
                                }
                                if level_at.elapsed() >= Duration::from_millis(150) {
                                    level_at = Instant::now();
                                    let level = crate::audio::rms(&resampled);
                                    ui.update(|s| s.mic_level = level.min(1.0));
                                }
                            }
                        }
                    }
                },
                () = until(final_at), if committed => {
                    let text = partial.trim().to_string();
                    if text.is_empty() {
                        return silence(early_error);
                    }
                    return Ok(Heard::Text(text));
                },
                _ = ping.tick() => {
                    // Two unanswered pings end the turn with "connection lost".
                    transcript.ping().await?;
                },
                () = &mut first_mic, if !mic_seen => {
                    tracing::info!("no microphone audio arrived after the session opened");
                    return Ok(Heard::Stop(Stop::NoMic));
                },
                () = &mut no_speech, if !speech_seen && !committed => {
                    log_vad(&vad, "no speech");
                    return silence(early_error);
                },
                () = &mut listen_cap, if !committed => {
                    log_vad(&vad, "listen limit");
                    if !speech_seen {
                        return silence(early_error);
                    }
                    transcript.commit().await?;
                    committed = true;
                    final_at = Some(TokioInstant::now() + final_wait);
                },
            }
        }
    }

    /// Answers one user turn: runs the model and its tool calls, and speaks the reply.
    #[allow(clippy::too_many_arguments)]
    async fn answer(
        &self,
        ui: &mut Ui,
        tools: &CarTools,
        text: &str,
        history: &mut Vec<Value>,
        bridge: &ToolBridge,
        stream: &mut SpeechStream,
        triggers: &mut mpsc::Receiver<VoiceTrigger>,
        shutdown: &mut Shutdown,
        watch: &mut Watch,
    ) -> Result<Answer, AssistantError> {
        let a = &self.cfg.assistant;
        ui.update(|s| {
            s.phase = AssistantPhase::Thinking;
            s.user_text = text.to_string();
            s.assistant_text.clear();
            s.detail = None;
        });
        history.push(json!({"role": "user", "content": text}));
        trim_history(history, usize::from(a.responses.history_turns) * 4);

        let (sent_tx, sent_rx) = mpsc::unbounded_channel::<String>();
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let mut started = Started {
            rx: started_rx,
            done: false,
        };
        let mut speak = tokio::spawn(speak_loop(
            self.openai.clone(),
            sent_rx,
            stream.speaker.clone(),
            stream.format,
            Arc::clone(&stream.control),
            started_tx,
        ));
        let mut splitter = SentenceSplitter::new(a.tts.incremental);
        let tool_defs =
            bridge.responses_tools(a.responses.web_search, &a.responses.web_search_tool_type);
        let think = Duration::from_millis(a.think_timeout_ms);
        let nav_app = self.cfg.nav.default_app.display_name();
        let units = self.cfg.general.units;

        let mut rounds: u8 = 0;
        let mut reply = String::new();
        let mut failure: Option<AssistantError> = None;
        let mut interrupted: Option<Interrupt> = None;

        'rounds: loop {
            rounds += 1;
            if rounds > a.responses.max_tool_rounds {
                tracing::warn!("assistant stopped after too many tool rounds");
                sent_tx.send("I could not finish that.".to_string()).ok();
                break 'rounds;
            }
            let vehicle =
                prompt::vehicle_json(&self.deps.vehicle.snapshot(), &self.cfg, Stamp::now());
            let instructions =
                prompt::instructions(&a.responses.instructions, nav_app, units, &vehicle);
            let request = ResponsesRequest {
                instructions: &instructions,
                input: history,
                tools: &tool_defs,
            };
            let mut on_text = |delta: &str| {
                for sentence in splitter.push(delta) {
                    sent_tx.send(sentence).ok();
                }
            };
            let call = tokio::time::timeout(think, self.openai.respond(request, &mut on_text));
            let output =
                match interruptible(call, ui, &mut started, triggers, shutdown, watch).await {
                    Err(interrupt) => {
                        interrupted = Some(interrupt);
                        break 'rounds;
                    }
                    Ok(Err(_)) => Err(AssistantError::Timeout("model")),
                    Ok(Ok(result)) => result,
                };
            let output = match output {
                Ok(output) => output,
                Err(e) => {
                    failure = Some(e);
                    break 'rounds;
                }
            };
            history.extend(output.items.iter().cloned());
            if output.calls.is_empty() {
                reply = output.text;
                break 'rounds;
            }
            for call in &output.calls {
                if interrupted.is_some() {
                    // Never run a tool after an interruption; the call still needs an output so
                    // the history stays valid for a follow-up turn.
                    history.push(cancelled_output(&call.call_id));
                    continue;
                }
                tracing::info!(tool = %call.name, "assistant tool call");
                ui.update(|s| s.active_tool = Some(call.name.clone()));
                let run = bridge.call(&call.name, &call.arguments);
                match interruptible(run, ui, &mut started, triggers, shutdown, watch).await {
                    Ok(result) => history.push(json!({
                        "type": "function_call_output",
                        "call_id": call.call_id,
                        "output": result,
                    })),
                    Err(interrupt) => {
                        tracing::info!(tool = %call.name, ?interrupt, "tool call interrupted");
                        interrupted = Some(interrupt);
                        history.push(cancelled_output(&call.call_id));
                    }
                }
            }
            ui.update(|s| s.active_tool = None);
            if interrupted.is_some() {
                break 'rounds;
            }
        }

        if interrupted.is_none() {
            for sentence in splitter.finish() {
                sent_tx.send(sentence).ok();
            }
        }
        if let Some(e) = &failure {
            tracing::warn!(error = %e, "assistant model call failed");
            sent_tx.send(e.spoken().to_string()).ok();
        }
        drop(sent_tx);

        if let Some(interrupt) = interrupted {
            return Ok(stop_speaking(interrupt, &speak, stream, tools).await);
        }
        if !reply.is_empty() {
            ui.update(|s| s.assistant_text = reply.clone());
        }
        // The speech task tells the car the direction is Speaking just before the first
        // sentence's audio; the overlay follows through `started`.
        let spoke =
            match interruptible(&mut speak, ui, &mut started, triggers, shutdown, watch).await {
                Err(interrupt) => return Ok(stop_speaking(interrupt, &speak, stream, tools).await),
                Ok(result) => result,
            };
        let _ = stream
            .control
            .set_direction(SpeechDirection::Listening)
            .await;
        if let Some(e) = failure {
            // The spoken apology has been played; the session ends on the model error.
            return Err(e);
        }
        match spoke {
            // The reply is already in `history` as the output message item.
            Ok(Ok(())) => Ok(Answer::Done),
            Ok(Err(e)) => Err(e),
            Err(join) => Err(AssistantError::Protocol(format!(
                "speech task failed: {join}"
            ))),
        }
    }
}

/// Stops the reply after an interruption: ends the speech task, drops queued audio and what
/// the interrupted turn had asked for (a phone read-back, media to start afterwards). After a
/// barge-in or cancel the car is put back to Listening, since the stream stays in use.
async fn stop_speaking(
    interrupt: Interrupt,
    speak: &tokio::task::JoinHandle<Result<(), AssistantError>>,
    stream: &SpeechStream,
    tools: &CarTools,
) -> Answer {
    speak.abort();
    let _ = stream.control.flush_playout().await;
    tools.clear_pending();
    tools.clear_deferred();
    if matches!(interrupt, Interrupt::Barge | Interrupt::Cancel) {
        let _ = stream
            .control
            .set_direction(SpeechDirection::Listening)
            .await;
    }
    interrupt.answer()
}

/// The output recorded for a function call that was not run, or not finished, because the turn
/// was interrupted. The Responses API needs an output for every call in the history.
fn cancelled_output(call_id: &str) -> Value {
    json!({
        "type": "function_call_output",
        "call_id": call_id,
        "output": json!({"ok": false, "kind": "cancelled", "error": "interrupted"}).to_string(),
    })
}

/// The end of a turn in which nothing was heard: an error when the transcriber had reported one
/// (so the driver gets the error tone and a message), plain silence otherwise.
fn silence(early_error: Option<String>) -> Result<Heard, AssistantError> {
    match early_error {
        Some(message) => Err(AssistantError::Protocol(message)),
        None => Ok(Heard::Stop(Stop::Silence)),
    }
}

/// Logs the detector's noise floor and thresholds, once per listen turn, for tuning in the car.
fn log_vad(vad: &EnergyVad, reason: &'static str) {
    let (start, end) = vad.thresholds();
    tracing::info!(
        reason,
        noise_floor = vad.noise_floor(),
        start_threshold = start,
        end_threshold = end,
        "voice detection at the end of listening"
    );
}

/// The signal from the speech task that the first sentence is about to be spoken.
struct Started {
    rx: oneshot::Receiver<()>,
    done: bool,
}

/// Runs `work` until it finishes or the turn is interrupted (shutdown, a call or the car ending
/// the session, a new press, cancel). While waiting, moves the overlay to Speaking as soon as
/// the speech task starts the first sentence.
async fn interruptible<F: Future>(
    work: F,
    ui: &mut Ui,
    started: &mut Started,
    triggers: &mut mpsc::Receiver<VoiceTrigger>,
    shutdown: &mut Shutdown,
    watch: &mut Watch,
) -> Result<F::Output, Interrupt> {
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            _ = shutdown.wait() => return Err(Interrupt::Shutdown),
            () = watch.preempted() => return Err(Interrupt::Preempt),
            interrupt = next_interrupt(triggers) => return Err(interrupt),
            signal = &mut started.rx, if !started.done => {
                started.done = true;
                if signal.is_ok() {
                    ui.update(|s| s.phase = AssistantPhase::Speaking);
                }
            }
            output = &mut work => return Ok(output),
        }
    }
}

/// Speaks sentences in order until the channel closes. Before the first sentence the car is told
/// the direction is Speaking (spec 07 section 7.3: speechMode 1 at the first reply audio) and
/// `started` is signalled.
async fn speak_loop(
    openai: OpenAi,
    mut sentences: mpsc::UnboundedReceiver<String>,
    speaker: mpsc::Sender<PcmChunk>,
    format: AudioFormat,
    control: Arc<dyn SpeechControl>,
    started: oneshot::Sender<()>,
) -> Result<(), AssistantError> {
    let mut tts = match openai.config().tts.mode {
        carlink_core::config::assistant::TtsMode::Realtime => Some(openai.open_tts().await?),
        carlink_core::config::assistant::TtsMode::SpeechEndpoint => None,
    };
    let mut resampler = LinearResampler::new(openai.config().sample_rate, format.sample_rate);
    let mut result = Ok(());
    let mut started = Some(started);
    while let Some(sentence) = sentences.recv().await {
        if let Some(started) = started.take() {
            let _ = control.set_direction(SpeechDirection::Speaking).await;
            let _ = started.send(());
        }
        if let Err(e) = openai
            .speak(tts.as_mut(), &sentence, format, &mut resampler, &speaker)
            .await
        {
            result = Err(e);
            break;
        }
    }
    if let Some(session) = tts {
        session.close().await;
    }
    result
}

/// Asynchronous events that end a conversation: a call in progress, or the car ending the speech
/// session. A closed source stops being watched; if both are gone the event never fires.
struct Watch {
    calls: watch::Receiver<CallState>,
    closed: watch::Receiver<Option<SpeechCloseReason>>,
    calls_open: bool,
    closed_open: bool,
}

impl Watch {
    fn new(
        calls: watch::Receiver<CallState>,
        closed: watch::Receiver<Option<SpeechCloseReason>>,
    ) -> Self {
        Self {
            calls,
            closed,
            calls_open: true,
            closed_open: true,
        }
    }

    /// Resolves at once when a call is active or the speech session has ended.
    async fn preempted(&mut self) {
        loop {
            if self.calls.borrow().status.is_in_call() || self.closed.borrow().is_some() {
                return;
            }
            tokio::select! {
                r = self.calls.changed(), if self.calls_open => {
                    if r.is_err() {
                        self.calls_open = false;
                    }
                }
                r = self.closed.changed(), if self.closed_open => {
                    if r.is_err() {
                        self.closed_open = false;
                    }
                }
                else => std::future::pending::<()>().await,
            }
        }
    }
}

/// True when `id` is the item this listen is following. The first id seen becomes that item.
fn accepts(current: &mut Option<String>, id: &str) -> bool {
    match current {
        None => {
            *current = Some(id.to_string());
            true
        }
        Some(c) => c == id,
    }
}

/// Queues an earcon on the car speaker and returns how long it lasts. Zero when earcons are off
/// or the speaker stays busy.
async fn queue_earcon(stream: &SpeechStream, kind: Earcon, enabled: bool) -> Duration {
    if !enabled {
        return Duration::ZERO;
    }
    let samples = earcon(kind, stream.format);
    let rate = u64::from(stream.format.sample_rate.max(1));
    let len = Duration::from_millis(samples.len() as u64 * 1000 / rate);
    let chunk = PcmChunk::new(stream.format, samples);
    match tokio::time::timeout(Duration::from_millis(500), stream.speaker.send(chunk)).await {
        Ok(Ok(())) => len,
        _ => Duration::ZERO,
    }
}

/// Plays an earcon and waits for it to finish, so the stream is not closed on top of it.
async fn play_earcon_and_wait(stream: &SpeechStream, kind: Earcon, enabled: bool) {
    let len = queue_earcon(stream, kind, enabled).await;
    tokio::time::sleep(len).await;
}

/// Waits until the car has played everything queued, drops the microphone audio captured
/// meanwhile, and returns when the microphone may be used again.
async fn settle_mic(stream: &mut SpeechStream) -> Instant {
    let deadline = TokioInstant::now() + Duration::from_secs(10);
    while stream.control.queued_ms() > 0 && TokioInstant::now() < deadline {
        while stream.mic.try_recv().is_ok() {}
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    while stream.mic.try_recv().is_ok() {}
    Instant::now() + MIC_GUARD
}

async fn next_interrupt(triggers: &mut mpsc::Receiver<VoiceTrigger>) -> Interrupt {
    loop {
        match triggers.recv().await {
            None | Some(VoiceTrigger::Cancel) => return Interrupt::Cancel,
            Some(VoiceTrigger::Activate) => return Interrupt::Barge,
            Some(_) => {}
        }
    }
}

async fn until(deadline: Option<TokioInstant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending::<()>().await,
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Drops the oldest items, keeping the conversation starting at a user message.
pub fn trim_history(history: &mut Vec<Value>, max_items: usize) {
    if history.len() <= max_items {
        return;
    }
    let excess = history.len() - max_items;
    let cut = history[excess..]
        .iter()
        .position(|item| item["role"].as_str() == Some("user"))
        .map_or(history.len(), |p| excess + p);
    history.drain(..cut);
}

/// Splits streamed text into sentences for speech.
///
/// A sentence ends at `.`, `!`, `?` or a newline followed by whitespace, or at a newline. With
/// `incremental` off the whole reply is one sentence, spoken once it is complete.
#[derive(Debug, Clone)]
pub struct SentenceSplitter {
    buf: String,
    incremental: bool,
}

impl SentenceSplitter {
    /// Creates a splitter.
    pub fn new(incremental: bool) -> Self {
        Self {
            buf: String::new(),
            incremental,
        }
    }

    /// Adds text and returns the sentences it completed.
    pub fn push(&mut self, delta: &str) -> Vec<String> {
        self.buf.push_str(delta);
        if !self.incremental {
            return Vec::new();
        }
        let mut out = Vec::new();
        while let Some(cut) = sentence_end(&self.buf) {
            let sentence = self.buf[..cut].trim().to_string();
            self.buf.drain(..cut);
            if !sentence.is_empty() {
                out.push(sentence);
            }
        }
        out
    }

    /// Returns what is left at the end of the reply.
    pub fn finish(&mut self) -> Vec<String> {
        let rest = std::mem::take(&mut self.buf).trim().to_string();
        if rest.is_empty() {
            Vec::new()
        } else {
            vec![rest]
        }
    }
}

fn sentence_end(text: &str) -> Option<usize> {
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\n' {
            return Some(i + c.len_utf8());
        }
        if matches!(c, '.' | '!' | '?')
            && let Some(&(_, next)) = chars.peek()
            && next.is_whitespace()
        {
            return Some(i + c.len_utf8());
        }
    }
    None
}

/// Writes UI state and publishes it on the event bus.
struct Ui {
    state: AssistantUiState,
    events: EventBus,
}

impl Ui {
    fn new(events: EventBus) -> Self {
        Self {
            state: AssistantUiState::default(),
            events,
        }
    }

    fn phase(&mut self, phase: AssistantPhase) {
        self.state.phase = phase;
        self.push();
    }

    fn update(&mut self, change: impl FnOnce(&mut AssistantUiState)) {
        change(&mut self.state);
        self.push();
    }

    fn fail(&mut self, detail: &str) {
        self.state.phase = AssistantPhase::Error;
        self.state.detail = Some(detail.to_string());
        self.state.active_tool = None;
        self.events.toast(ToastLevel::Error, detail);
        self.push();
        self.state.phase = AssistantPhase::Idle;
        self.state.mic_level = 0.0;
        self.push();
    }

    fn push(&self) {
        self.events
            .publish(CoreEvent::Assistant(Arc::new(self.state.clone())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitter_emits_whole_sentences_only() {
        let mut s = SentenceSplitter::new(true);
        assert!(s.push("It is 72 degrees").is_empty());
        assert_eq!(s.push(" and sunny. Drive").len(), 1);
        let rest = s.push("n safely! Done");
        assert_eq!(rest, vec!["Driven safely!".to_string()]);
        assert_eq!(s.finish(), vec!["Done".to_string()]);
    }

    #[test]
    fn splitter_waits_for_whitespace_after_a_period() {
        let mut s = SentenceSplitter::new(true);
        assert!(s.push("Version 3.").is_empty());
        assert_eq!(s.push("5 is out."), Vec::<String>::new());
        assert_eq!(s.finish(), vec!["Version 3.5 is out.".to_string()]);
    }

    #[test]
    fn non_incremental_speaks_once_at_the_end() {
        let mut s = SentenceSplitter::new(false);
        assert!(s.push("One. Two.").is_empty());
        assert_eq!(s.finish(), vec!["One. Two.".to_string()]);
    }

    #[test]
    fn history_trim_keeps_a_user_turn_first() {
        let mut h = vec![
            json!({"role": "user", "content": "a"}),
            json!({"role": "assistant", "content": "b"}),
            json!({"role": "user", "content": "c"}),
            json!({"type": "function_call", "call_id": "x"}),
            json!({"type": "function_call_output", "call_id": "x"}),
            json!({"role": "user", "content": "d"}),
        ];
        trim_history(&mut h, 3);
        assert_eq!(h[0]["content"], json!("d"));
        assert_eq!(h.len(), 1);
    }

    #[test]
    fn history_under_limit_is_untouched() {
        let mut h = vec![json!({"role": "user", "content": "a"})];
        trim_history(&mut h, 10);
        assert_eq!(h.len(), 1);
    }

    #[test]
    fn an_item_is_followed_from_its_first_event() {
        let mut current = None;
        assert!(accepts(&mut current, "item_a"));
        assert!(accepts(&mut current, "item_a"));
        assert!(!accepts(&mut current, "item_b"));
    }
}
