//! The pipeline backend: streaming transcription, then the Responses API with the MCP tools, then
//! text to speech.
//!
//! * Listening: the listening earcon plays first and the microphone is ignored until it has
//!   finished (plus a short guard), so the tone never reaches the transcriber. Car microphone PCM
//!   is then resampled to `assistant.sample_rate`, sent to the transcription session, and end of
//!   speech is found with [`EnergyVad`]. Holding the button for at least [`PUSH_TO_TALK_MS`] and
//!   releasing commits the turn at once, provided speech was heard.
//! * Thinking: the Responses API runs with the MCP tools; each function call goes through
//!   the [`ToolBridge`] and its JSON result goes back into the same request chain. Read-only
//!   calls next to each other run at the same time; a call with an effect runs alone.
//! * Speaking: reply text is split into sentences and spoken sentence by sentence, starting
//!   while the model is still streaming, and before the tools of a round run. The car is told the
//!   direction is Speaking just before the first sentence's audio. A new `Activate` is a barge-in:
//!   playback is flushed and the session listens again.

use std::sync::Arc;
use std::time::{Duration, Instant};

use carlink_core::VoiceTrigger;
use carlink_core::apps::AssistantPhase;
use carlink_core::media::{AudioFormat, PcmChunk};
use carlink_core::services::{SpeechControl, SpeechDirection, SpeechStream};
use carlink_core::time::Stamp;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant as TokioInstant;

use super::{
    MIC_GUARD, MicInput, Runtime, Session, SessionEnd, leave, log_vad, play_earcon_and_wait,
    played_out,
};
use crate::AssistantError;
use crate::audio::{Earcon, LinearResampler};
use crate::bridge::ToolBridge;
use crate::openai::{
    FunctionCall, OpenAi, PING_EVERY, ResponsesRequest, TranscriptEvent, TranscriptionSession,
};
use crate::prompt;
use crate::tools::is_read_only;
use crate::vad::{EnergyVad, VadEvent};

/// A press at least this long, released, commits the turn at once (spec 07 §7.3).
pub const PUSH_TO_TALK_MS: u32 = 600;

/// A press-and-release commit needs at least this much audio sent after the microphone opened.
const MIN_COMMIT_MS: u64 = 300;

/// Audio must reach the session within this time of opening, or the car input is treated as dead.
const FIRST_MIC: Duration = Duration::from_secs(2);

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
    /// The assistant was asked for during a dictation.
    Assistant,
    /// The daemon is shutting down.
    Shutdown,
}

/// Result of listening for one user turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Heard {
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

/// Which transcription item the current turn follows.
#[derive(Debug, Default)]
struct Items {
    /// The item of this turn, set by its first event.
    current: Option<String>,
    /// The item of the turn before. Its late events must not be taken for this turn's.
    retired: Option<String>,
}

impl Items {
    fn next_turn(&mut self) {
        // An event without an id cannot be told apart, so it retires nothing.
        if let Some(id) = self.current.take().filter(|id| !id.is_empty()) {
            self.retired = Some(id);
        }
    }

    /// True when `id` is the item this turn is following. The first new id seen becomes that item.
    fn accepts(&mut self, id: &str) -> bool {
        if self.retired.as_deref() == Some(id) {
            return false;
        }
        self.current.get_or_insert_with(|| id.to_string()) == id
    }
}

/// One conversation on the pipeline: the transcription socket and the model's history.
pub(super) struct Pipeline<'a> {
    rt: &'a Runtime,
    transcript: TranscriptionSession,
    history: Vec<Value>,
    items: Items,
}

impl<'a> Pipeline<'a> {
    /// Opens the transcription socket. Needs no car audio, so it runs while the car opens.
    pub(super) async fn connect(rt: &'a Runtime) -> Result<Self, AssistantError> {
        Ok(Self {
            rt,
            transcript: rt.openai.open_transcription().await?,
            history: Vec::new(),
            items: Items::default(),
        })
    }

    /// Like [`connect`](Self::connect), for text that must not be logged.
    pub(super) async fn connect_private(rt: &'a Runtime) -> Result<Self, AssistantError> {
        let mut pipeline = Self::connect(rt).await?;
        pipeline.transcript.keep_private();
        Ok(pipeline)
    }

    /// Closes the socket. Bounded: a dead link cannot hold it.
    pub(super) async fn close(self) {
        self.transcript.close().await;
    }

    /// Runs the conversation on the open car stream until it ends.
    pub(super) async fn run(&mut self, s: &mut Session<'_>) -> Result<SessionEnd, AssistantError> {
        let a = &self.rt.cfg.assistant;
        let bridge = ToolBridge::connect(Arc::clone(&s.tools), Arc::clone(&self.rt.cfg)).await?;

        // The listening earcon plays first; the microphone is ignored until it has finished.
        // After a failed live session it has been played and the user may have spoken already.
        let mut mic_open_at = match s.mic.open_at {
            Some(at) => at.max(Instant::now()),
            None => s.start_listening(a.earcons).await,
        };

        let mut followups: u8 = 0;
        let mut wait = Duration::from_millis(a.no_speech_timeout_ms);
        let mut reopened = false;
        loop {
            let heard = self.listen(s, wait, mic_open_at).await?;
            let text = match heard {
                Heard::Text(text) => text,
                Heard::Stop(Stop::TranscriptClosed) if !self.history.is_empty() && !reopened => {
                    // The transcription socket dropped between turns: open it once more.
                    reopened = true;
                    tracing::info!("transcription socket closed; reopening it");
                    let reopen = self.rt.openai.open_transcription();
                    self.transcript = match s.while_recording(reopen).await {
                        Err(end) => return Ok(leave(s, end, a.earcons).await),
                        Ok(opened) => opened?,
                    };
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
                    play_earcon_and_wait(&s.stream, Earcon::Cancelled, a.earcons).await;
                    return Ok(SessionEnd::Cancelled);
                }
                Heard::Stop(Stop::Preempted) => return Ok(SessionEnd::Preempted),
                Heard::Stop(Stop::Shutdown) => return Ok(SessionEnd::Shutdown),
                Heard::Stop(Stop::NoMic) => return Err(AssistantError::NoMicrophone),
                Heard::Stop(reason) => {
                    tracing::info!(?reason, "assistant listening ended");
                    return Ok(SessionEnd::Completed);
                }
            };
            tracing::info!(chars = text.chars().count(), "user turn transcribed");
            s.tools.begin_user_turn(&text);
            match self.answer(s, &text, &bridge).await? {
                Answer::Cancelled => {
                    play_earcon_and_wait(&s.stream, Earcon::Cancelled, a.earcons).await;
                    return Ok(SessionEnd::Cancelled);
                }
                Answer::Preempted => return Ok(SessionEnd::Preempted),
                Answer::Shutdown => return Ok(SessionEnd::Shutdown),
                Answer::Done if s.tools.has_deferred() => {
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
            mic_open_at = settle_mic(&mut s.stream).await;
            s.mic.clear();
        }
    }

    /// Listens for one user turn: resamples the mic, streams it to the transcriber, and
    /// commits on end of speech or on release of a long press.
    pub(super) async fn listen(
        &mut self,
        s: &mut Session<'_>,
        wait: Duration,
        mic_open_at: Instant,
    ) -> Result<Heard, AssistantError> {
        let a = &self.rt.cfg.assistant;
        let rate = a.sample_rate;
        let chunk_len = (rate as usize * a.transcription.chunk_ms as usize / 1000).max(1);
        let final_wait = Duration::from_millis(a.transcription.final_timeout_ms);
        let min_commit = MIN_COMMIT_MS * u64::from(rate) / 1000;
        let mut resampler = LinearResampler::new(s.stream.format.sample_rate, rate);
        let mut vad = EnergyVad::new(a.vad, rate);
        let mut resampled: Vec<i16> = Vec::new();
        let mut committed = false;
        let mut speech_seen = false;
        let mut mic_seen = false;
        // Samples sent to the transcriber this turn (at the session rate).
        let mut appended: u64 = 0;
        let mut partial = String::new();
        let mut final_at: Option<TokioInstant> = None;
        let mut level_at = Instant::now();
        // The last error the transcriber reported before the commit. Listening goes on (the
        // error may be harmless), but a turn that then hears nothing fails with it instead of
        // ending as if nobody had spoken.
        let mut early_error: Option<String> = None;
        // Steady cabin noise was taken for speech once already this turn.
        let mut noise_retried = false;

        self.items.next_turn();
        s.mic.open_at = Some(mic_open_at);
        s.ui.phase(AssistantPhase::Listening);

        let no_speech = tokio::time::sleep_until(TokioInstant::from_std(mic_open_at + wait));
        let listen_cap = tokio::time::sleep_until(TokioInstant::from_std(
            mic_open_at + Duration::from_millis(a.max_listen_ms),
        ));
        let first_mic =
            tokio::time::sleep_until(TokioInstant::from_std(Instant::now() + FIRST_MIC));
        tokio::pin!(no_speech);
        tokio::pin!(listen_cap);
        tokio::pin!(first_mic);
        // Recorded audio comes in a burst, faster than a slow link takes it.
        let room = self.transcript.room();
        let mut ping = tokio::time::interval_at(TokioInstant::now() + PING_EVERY, PING_EVERY);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            // The button came up after a press long enough to count as holding it.
            let mut released = false;
            tokio::select! {
                biased;
                _ = s.shutdown.wait() => return Ok(Heard::Stop(Stop::Shutdown)),
                () = s.watch.preempted() => return Ok(Heard::Stop(Stop::Preempted)),
                trigger = s.triggers.recv() => match trigger {
                    Some(VoiceTrigger::Activate) if s.ui.dictation => {
                        return Ok(Heard::Stop(Stop::Assistant));
                    }
                    None | Some(VoiceTrigger::Cancel) | Some(VoiceTrigger::Activate) => {
                        return Ok(Heard::Stop(Stop::Cancelled));
                    }
                    Some(VoiceTrigger::DictateStop) if s.ui.dictation && !committed => {
                        if !speech_seen || appended < min_commit {
                            return silence(early_error);
                        }
                        released = true;
                    }
                    Some(VoiceTrigger::Release { held_ms }) if held_ms >= PUSH_TO_TALK_MS => {
                        released = s.mic.released();
                    }
                    Some(_) => {}
                },
                event = self.transcript.next_event() => match event? {
                    TranscriptEvent::Partial { item_id, text } => {
                        if self.items.accepts(&item_id) {
                            partial.push_str(&text);
                            s.ui.update(|u| u.user_text = partial.clone());
                        }
                    }
                    TranscriptEvent::Final { item_id, text } => {
                        // A final before this turn's commit belongs to an earlier turn.
                        if committed && self.items.accepts(&item_id) {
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
                mic = async {
                    room.ready().await;
                    s.mic.next(&mut s.stream.mic).await
                }, if !committed => match mic {
                    None => return Ok(Heard::Stop(Stop::MicLost)),
                    Some(MicInput::Released) => released = true,
                    // Audio captured while the earcon played (or before the guard ended) is dropped.
                    Some(MicInput::Muffled) => mic_seen = true,
                    Some(MicInput::Audio(pcm)) => {
                        mic_seen = true;
                        {
                            resampled.clear();
                            resampler.process(&pcm.samples, &mut resampled);
                            if !resampled.is_empty() {
                                for piece in resampled.chunks(chunk_len) {
                                    self.transcript.append(piece)?;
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
                                        self.transcript.commit()?;
                                        committed = true;
                                        final_at = Some(TokioInstant::now() + final_wait);
                                    }
                                    None => {}
                                }
                                if level_at.elapsed() >= Duration::from_millis(150) {
                                    level_at = Instant::now();
                                    let level = crate::audio::rms(&resampled);
                                    s.ui.update(|u| u.mic_level = level.min(1.0));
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
                    self.transcript.ping()?;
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
                    self.transcript.commit()?;
                    committed = true;
                    final_at = Some(TokioInstant::now() + final_wait);
                },
            }
            if released && !committed {
                // A press released before any speech reached the transcriber is a tap: keep
                // listening and let end-of-speech detection decide.
                if speech_seen && appended >= min_commit {
                    log_vad(&vad, "button released");
                    self.transcript.commit()?;
                    committed = true;
                    final_at = Some(TokioInstant::now() + final_wait);
                } else {
                    tracing::debug!("press released before speech; using end-of-speech detection");
                }
            }
            if committed && s.ui.dictation && s.ui.state.phase == AssistantPhase::Listening {
                s.ui.phase(AssistantPhase::Thinking);
            }
        }
    }

    /// Answers one user turn: runs the model and its tool calls, and speaks the reply.
    async fn answer(
        &mut self,
        s: &mut Session<'_>,
        text: &str,
        bridge: &ToolBridge,
    ) -> Result<Answer, AssistantError> {
        let rt = self.rt;
        let a = &rt.cfg.assistant;
        s.ui.update(|u| {
            u.phase = AssistantPhase::Thinking;
            u.user_text = text.to_string();
            u.assistant_text.clear();
            u.detail = None;
        });
        let history = &mut self.history;
        history.push(json!({"role": "user", "content": text}));
        trim_history(history, usize::from(a.responses.history_turns) * 4);

        let (sent_tx, sent_rx) = mpsc::unbounded_channel::<String>();
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let mut started = Started {
            rx: started_rx,
            done: false,
        };
        let mut speak = AbortOnDrop(tokio::spawn(speak_loop(
            rt.openai.clone(),
            sent_rx,
            s.stream.speaker.clone(),
            s.stream.format,
            Arc::clone(&s.stream.control),
            started_tx,
        )));
        let mut splitter = SentenceSplitter::new(a.tts.incremental);
        let tool_defs =
            bridge.responses_tools(a.responses.web_search, &a.responses.web_search_tool_type);
        let think = Duration::from_millis(a.think_timeout_ms);
        let cfg = rt.current.get();
        let nav_app = cfg.nav.default_app.display_name();
        let units = cfg.general.units;

        let mut rounds: u8 = 0;
        let mut failure: Option<AssistantError> = None;
        let mut interrupted: Option<Interrupt> = None;
        // The model said something after its last tool call.
        let mut concluded = false;

        'rounds: loop {
            if rounds >= a.responses.max_tool_rounds {
                tracing::warn!("assistant stopped after too many tool rounds");
                sent_tx.send("I could not finish that.".to_string()).ok();
                break 'rounds;
            }
            rounds += 1;
            let vehicle = prompt::vehicle_json(&rt.deps.vehicle.snapshot(), &cfg, Stamp::now());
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
            let call = tokio::time::timeout(think, rt.openai.respond(request, &mut on_text));
            let output = match interruptible(call, s, &mut started).await {
                Err(interrupt) => {
                    interrupted = Some(interrupt);
                    break 'rounds;
                }
                Ok(Err(_)) => Err(AssistantError::Timeout("model")),
                Ok(Ok(result)) => result,
            };
            // The message of this round is complete, so its last sentence is too. It is spoken
            // now ("Let me check."), not after the tools have run.
            for sentence in splitter.finish() {
                sent_tx.send(sentence).ok();
            }
            let output = match output {
                Ok(output) => output,
                Err(e) => {
                    failure = Some(e);
                    break 'rounds;
                }
            };
            if !output.text.is_empty() {
                s.ui.update(|u| u.assistant_text = output.text.clone());
            }
            history.extend(output.items);
            if output.calls.is_empty() {
                concluded = !output.text.trim().is_empty();
                break 'rounds;
            }
            for batch in batches(&output.calls) {
                // After an interruption nothing more is run, but every call still needs an
                // output so the history stays valid for a follow-up turn.
                let mut results: Vec<Option<String>> = vec![None; batch.len()];
                if interrupted.is_none() {
                    for call in batch {
                        tracing::info!(tool = %call.name, "assistant tool call");
                    }
                    s.ui.update(|u| u.active_tool = batch.first().map(|c| c.name.clone()));
                    let run = run_batch(bridge, batch, &mut results);
                    if let Err(interrupt) = interruptible(run, s, &mut started).await {
                        tracing::info!(?interrupt, "tool calls interrupted");
                        interrupted = Some(interrupt);
                    }
                }
                for (call, result) in batch.iter().zip(results) {
                    history.push(call_output(&call.call_id, result));
                }
            }
            s.ui.update(|u| u.active_tool = None);
            if interrupted.is_some() {
                break 'rounds;
            }
        }

        if let Some(e) = &failure {
            tracing::warn!(error = %e, "assistant model call failed");
            sent_tx.send(e.spoken().to_string()).ok();
        }
        drop(sent_tx);

        if let Some(interrupt) = interrupted {
            return Ok(stop_speaking(interrupt, speak, s).await);
        }
        // The speech task tells the car the direction is Speaking just before the first
        // sentence's audio; the overlay follows through `started`.
        let spoke = match interruptible(&mut speak.0, s, &mut started).await {
            Err(interrupt) => return Ok(stop_speaking(interrupt, speak, s).await),
            Ok(result) => result,
        };
        // All of it has been handed over, not played: closing now would cut the end off.
        let played = played_out(s.stream.speaker.clone(), Arc::clone(&s.stream.control));
        if let Err(interrupt) = interruptible(played, s, &mut started).await {
            return Ok(stop_speaking(interrupt, speak, s).await);
        }
        let _ = s
            .stream
            .control
            .set_direction(SpeechDirection::Listening)
            .await;
        if let Some(e) = failure {
            // The spoken apology has been played; the session ends on the model error.
            return Err(e);
        }
        match spoke {
            // The reply is already in `history` as the output message item.
            Ok(Ok(())) => {
                if concluded {
                    s.tools.reply_heard();
                }
                Ok(Answer::Done)
            }
            Ok(Err(e)) => Err(e),
            Err(join) => Err(AssistantError::Protocol(format!(
                "speech task failed: {join}"
            ))),
        }
    }
}

/// Splits the calls of one round into groups that run one after the other. Neighbouring
/// read-only calls form one group and run at the same time; a call with an effect is a group of
/// its own, so effects keep the model's order and a read after one sees its result.
fn batches(calls: &[FunctionCall]) -> impl Iterator<Item = &[FunctionCall]> {
    calls.chunk_by(|a, b| is_read_only(&a.name) && is_read_only(&b.name))
}

/// Runs the calls of one group at the same time. Each result is stored as soon as it is there,
/// so an interruption loses only the calls that were still running.
async fn run_batch(bridge: &ToolBridge, batch: &[FunctionCall], results: &mut [Option<String>]) {
    let mut running: FuturesUnordered<_> = batch
        .iter()
        .zip(results)
        .map(|(call, slot)| async move {
            *slot = Some(bridge.call(&call.name, &call.arguments).await);
        })
        .collect();
    while running.next().await.is_some() {}
}

/// Ends the speech task when its owner goes away. Dropping a plain `JoinHandle` would leave it
/// running, and talking.
pub(super) struct AbortOnDrop<T>(pub(super) JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Stops the reply after an interruption: ends the speech task, drops queued audio and what
/// the interrupted turn had asked for (a phone read-back, media to start afterwards). After a
/// barge-in or cancel the car is put back to Listening, since the stream stays in use.
async fn stop_speaking(
    interrupt: Interrupt,
    mut speak: AbortOnDrop<Result<(), AssistantError>>,
    s: &Session<'_>,
) -> Answer {
    speak.0.abort();
    // Once the task is gone nothing can be queued behind the flush. It may have ended before.
    if !speak.0.is_finished() {
        let _ = (&mut speak.0).await;
    }
    let _ = s.stream.control.flush_playout().await;
    s.tools.cancel_running();
    s.tools.clear_pending();
    s.tools.clear_deferred();
    if matches!(interrupt, Interrupt::Barge | Interrupt::Cancel) {
        let _ = s
            .stream
            .control
            .set_direction(SpeechDirection::Listening)
            .await;
    }
    interrupt.answer()
}

/// The history item answering a function call. `None`: the call was not run, or not finished,
/// because the turn was interrupted.
fn call_output(call_id: &str, result: Option<String>) -> Value {
    let output = result.unwrap_or_else(|| {
        json!({"ok": false, "kind": "cancelled",
            "error": "interrupted: it may or may not have been done. Do not repeat it unless the \
                      user asks again"})
        .to_string()
    });
    json!({"type": "function_call_output", "call_id": call_id, "output": output})
}

/// The end of a turn in which nothing was heard: an error when the transcriber had reported one
/// (so the driver gets the error tone and a message), plain silence otherwise.
fn silence(early_error: Option<String>) -> Result<Heard, AssistantError> {
    match early_error {
        Some(message) => Err(AssistantError::Protocol(message)),
        None => Ok(Heard::Stop(Stop::Silence)),
    }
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
    s: &mut Session<'_>,
    started: &mut Started,
) -> Result<F::Output, Interrupt> {
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            _ = s.shutdown.wait() => return Err(Interrupt::Shutdown),
            () = s.watch.preempted() => return Err(Interrupt::Preempt),
            interrupt = next_interrupt(s.triggers) => return Err(interrupt),
            signal = &mut started.rx, if !started.done => {
                started.done = true;
                if signal.is_ok() {
                    s.ui.update(|u| u.phase = AssistantPhase::Speaking);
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

/// Drops the oldest items, keeping the conversation starting at a user message. The last user
/// message always stays.
pub fn trim_history(history: &mut Vec<Value>, max_items: usize) {
    if history.len() <= max_items {
        return;
    }
    let excess = history.len() - max_items;
    let by_user = |item: &Value| item["role"].as_str() == Some("user");
    let cut = history[excess..]
        .iter()
        .position(by_user)
        .map(|p| excess + p)
        .or_else(|| history.iter().rposition(by_user))
        .unwrap_or(history.len());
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
    fn history_trim_never_drops_the_current_question() {
        // `history_turns = 0`: no earlier turns.
        let mut h = vec![
            json!({"role": "user", "content": "a"}),
            json!({"role": "assistant", "content": "b"}),
            json!({"role": "user", "content": "c"}),
        ];
        trim_history(&mut h, 0);
        assert_eq!(h, [json!({"role": "user", "content": "c"})]);
    }

    #[test]
    fn an_item_is_followed_from_its_first_event() {
        let mut items = Items::default();
        assert!(items.accepts("item_a"));
        assert!(items.accepts("item_a"));
        assert!(!items.accepts("item_b"));
    }

    #[test]
    fn a_late_event_of_the_turn_before_is_ignored() {
        let mut items = Items::default();
        assert!(items.accepts("item_a"));
        items.next_turn();
        assert!(!items.accepts("item_a"), "late event of the old turn");
        assert!(items.accepts("item_b"), "the new turn is still free");
        assert!(!items.accepts("item_a"));
        // Events without an id are never retired.
        let mut items = Items::default();
        assert!(items.accepts(""));
        items.next_turn();
        assert!(items.accepts(""));
    }

    #[test]
    fn only_neighbouring_reads_share_a_batch() {
        let calls: Vec<FunctionCall> = [
            "search_places",
            "get_vehicle_state",
            "navigate",
            "spotify_pause",
            "phone_status",
            "no_such_tool",
        ]
        .iter()
        .map(|name| FunctionCall {
            call_id: (*name).into(),
            name: (*name).into(),
            arguments: "{}".into(),
        })
        .collect();
        let sizes: Vec<usize> = batches(&calls).map(<[_]>::len).collect();
        assert_eq!(sizes, [2, 1, 1, 1, 1]);
    }
}
