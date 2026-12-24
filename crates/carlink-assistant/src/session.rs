//! The voice session: one button press to the end of a conversation.
//!
//! ```text
//! Idle --Activate--> Opening --> conversation of the backend --> Closing --> Idle
//!                       |                                           ^
//!                       +-------------------------------------------+
//! ```
//!
//! This module is what every backend shares; the backends are `live` (GPT-Live) and `pipeline`,
//! which also takes over the same press when the live session fails before it has said or done
//! anything.
//!
//! * Guards: no back-off, daily budget left, CarPlay session up, no call.
//! * Opening: `SpeechAudio::open` (which takes MainAudio from the media stream) and the backend's
//!   connection, in parallel. Shutdown, a call and cancel are seen while it runs. The live
//!   backend listens as soon as the car stream is open: what the user says while the service is
//!   still connecting is recorded and sent afterwards.
//! * Conversation: the backend works on a `Session` until it returns a [`SessionEnd`]. An
//!   active call or the car ending the speech session closes it at once, whatever the state
//!   (spec 07 section 7.3, spec 08 sections 3.6 and 6.7). `assistant.max_session_s` bounds it.
//! * Closing, however the conversation ended: the speech stream is closed (restoring media), then
//!   the backend's sockets, and `MediaInterrupted(false)` is published. Media actions the model
//!   asked for are started after that, so the music is not cut by the speech stream; they are
//!   dropped instead when the session did not complete (cancel, barge-in, a call, an error, the
//!   time limit).
//!
//! A backend connects without car audio, has `run(&mut self, &mut Session)` and a bounded
//! `close(self)`. `Session` owns the open car stream and the recorded microphone audio.

mod live;
mod pipeline;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use carlink_core::apps::{
    AssistantPhase, AssistantUiState, CallState, DictationPhase, DictationState,
};
use carlink_core::config::assistant::AssistantBackend;
use carlink_core::config::{Config, CurrentConfig};
use carlink_core::event::{EventBus, ToastLevel};
use carlink_core::media::PcmChunk;
use carlink_core::services::{
    SpeechCloseReason, SpeechControl, SpeechKind, SpeechRequest, SpeechStream,
};
use carlink_core::{CoreEvent, Shutdown, VoiceTrigger};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant as TokioInstant;

use crate::audio::{Earcon, earcon};
use crate::budget::SpendMeter;
use crate::openai::{HostPolicy, OpenAi};
use crate::tools::{CarTools, ToolDeps};
use crate::vad::EnergyVad;
use crate::{AssistantDeps, AssistantError};

use live::{Live, LiveStart};
use pipeline::{Heard, Pipeline};
pub use pipeline::{PUSH_TO_TALK_MS, SentenceSplitter, Stop, trim_history};

/// Extra silence after the earcon or the speaker queue empties, before the microphone is used.
/// Covers room echo on the car speakers, which the half-duplex design does not cancel.
const MIC_GUARD: Duration = Duration::from_millis(120);

/// Time allowed for the car to grant the audio stream and for the backend to connect.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest wait for the car to play what is queued at the end of a reply.
const PLAYOUT_WAIT: Duration = Duration::from_secs(10);

/// Longest wait for a tone to come out from behind other audio.
const TONE_WAIT: Duration = Duration::from_secs(2);

/// How long the pipeline serves alone after the service refused the live session.
const LIVE_RETRY: Duration = Duration::from_secs(600);

/// How long presses are refused after a rejected key. Short, because the owner may enable the key
/// again without changing the file.
const KEY_RETRY: Duration = Duration::from_secs(30);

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
    /// `assistant.max_session_s` was reached.
    TimedOut,
}

/// What a backend works with during one conversation. The shell opens and closes it.
struct Session<'a> {
    ui: &'a mut Ui,
    tools: Arc<CarTools>,
    /// The car's microphone and speakers.
    stream: SpeechStream,
    triggers: &'a mut mpsc::Receiver<VoiceTrigger>,
    shutdown: &'a mut Shutdown,
    watch: Watch,
    mic: MicQueue,
}

impl Session<'_> {
    /// Plays the listening earcon. Returns when the microphone may be used: audio before that is
    /// ignored, so the tone never counts as speech.
    async fn start_listening(&mut self, earcons: bool) -> Instant {
        let tone = queue_earcon(&self.stream, Earcon::Listening, earcons).await;
        let open_at = Instant::now() + tone + MIC_GUARD;
        self.mic.open_at = Some(open_at);
        open_at
    }

    /// Runs `work` while recording what the user says meanwhile. Ends early when the session is
    /// interrupted.
    async fn while_recording<F: Future>(&mut self, work: F) -> Result<F::Output, SessionEnd> {
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                _ = self.shutdown.wait() => return Err(SessionEnd::Shutdown),
                () = self.watch.preempted() => return Err(SessionEnd::Preempted),
                trigger = self.triggers.recv() => match trigger {
                    None | Some(VoiceTrigger::Cancel) | Some(VoiceTrigger::Activate) => {
                        return Err(SessionEnd::Cancelled);
                    }
                    Some(VoiceTrigger::Release { held_ms }) if held_ms >= PUSH_TO_TALK_MS => {
                        self.mic.recorded.push(MicInput::Released);
                    }
                    Some(_) => {}
                },
                done = &mut work => return Ok(done),
                input = record(&self.mic.open_at, &mut self.stream.mic) => match input {
                    // The car ended the stream.
                    None => return Err(SessionEnd::Completed),
                    Some(input) => self.mic.recorded.push(input),
                },
            }
        }
    }
}

/// What comes from the microphone side.
#[derive(Debug, Clone)]
enum MicInput {
    Audio(PcmChunk),
    /// Audio from before the microphone was open; its content is dropped.
    Muffled,
    /// The held button came up at this point of the audio.
    Released,
}

/// Microphone input kept in memory, oldest first, up to a total length.
#[derive(Debug, Default)]
struct Recording {
    items: VecDeque<MicInput>,
    ms: u64,
    max_ms: u64,
}

impl Recording {
    fn new(max_ms: u64) -> Self {
        Self {
            max_ms,
            ..Self::default()
        }
    }

    fn push(&mut self, input: MicInput) {
        if matches!(input, MicInput::Muffled) {
            return;
        }
        self.ms += length_ms(&input);
        self.items.push_back(input);
        while self.ms > self.max_ms && self.pop().is_some() {}
    }

    fn pop(&mut self) -> Option<MicInput> {
        let input = self.items.pop_front()?;
        self.ms = self.ms.saturating_sub(length_ms(&input));
        Some(input)
    }

    fn clear(&mut self) {
        self.items.clear();
        self.ms = 0;
    }
}

fn length_ms(input: &MicInput) -> u64 {
    match input {
        MicInput::Audio(pcm) => {
            pcm.samples.len() as u64 * 1000 / u64::from(pcm.format.sample_rate.max(1))
        }
        _ => 0,
    }
}

/// The microphone as a backend sees it: what was recorded first, then the car's stream.
#[derive(Debug)]
struct MicQueue {
    recorded: Recording,
    /// Set once the listening earcon has been queued. Audio from before is dropped.
    open_at: Option<Instant>,
}

impl MicQueue {
    /// The next input; `None` when the car ended the stream. Cancelling it loses nothing.
    async fn next(&mut self, mic: &mut mpsc::Receiver<PcmChunk>) -> Option<MicInput> {
        match self.recorded.pop() {
            Some(input) => Some(input),
            None => record(&self.open_at, mic).await,
        }
    }

    /// Notes that the held button came up. Returns `true` when that applies now, and `false` when
    /// recorded audio comes first: [`next`](Self::next) then reports it in its place.
    fn released(&mut self) -> bool {
        if self.recorded.items.is_empty() {
            return true;
        }
        self.recorded.push(MicInput::Released);
        false
    }

    fn clear(&mut self) {
        self.recorded.clear();
    }
}

async fn record(open_at: &Option<Instant>, mic: &mut mpsc::Receiver<PcmChunk>) -> Option<MicInput> {
    let pcm = mic.recv().await?;
    Some(if open_at.is_none_or(|at| Instant::now() >= at) {
        MicInput::Audio(pcm)
    } else {
        MicInput::Muffled
    })
}

/// Result of opening the car audio and the backend.
enum Opening<B> {
    Ready(SpeechStream, B),
    /// Interrupted before both were ready; nothing is left open.
    Ended(Stop),
}

/// Why new sessions are refused.
#[derive(Debug, Default)]
struct Refusal {
    /// The key was rejected: refuse until then, or until the runtime is rebuilt from a changed key
    /// file.
    key_until: Option<Instant>,
    /// The service refused the live session: use the pipeline until then, or until the runtime is
    /// rebuilt.
    live_until: Option<Instant>,
}

fn is_ahead(until: Option<Instant>, now: Instant) -> bool {
    until.is_some_and(|until| now < until)
}

/// Holds what the assistant needs for the life of the process: the key-bearing client.
#[derive(Clone)]
pub struct Runtime {
    cfg: Arc<Config>,
    /// The same with what the driver has changed since.
    current: CurrentConfig,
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
    pub fn with_client(cfg: impl Into<CurrentConfig>, deps: AssistantDeps, openai: OpenAi) -> Self {
        let current = cfg.into();
        Self {
            cfg: current.get(),
            current,
            deps,
            openai,
            refusal: Arc::new(Mutex::new(Refusal::default())),
        }
    }

    /// Loads the key, checks the endpoint URLs against the production host policy and builds
    /// the client.
    pub fn new(cfg: impl Into<CurrentConfig>, deps: AssistantDeps) -> Result<Self, AssistantError> {
        let current = cfg.into();
        let policy = HostPolicy::from_config(&current.get().assistant);
        Self::with_policy(current, deps, policy)
    }

    /// Like [`Runtime::new`] with an explicit host policy.
    pub fn with_policy(
        cfg: impl Into<CurrentConfig>,
        deps: AssistantDeps,
        policy: HostPolicy,
    ) -> Result<Self, AssistantError> {
        let current = cfg.into();
        let cfg = current.get();
        let key = cfg
            .load_openai_key()
            .map_err(|_| AssistantError::KeyMissing)?;
        let assistant = Arc::new(cfg.assistant.clone());
        let live = (assistant.backend == AssistantBackend::Live).then_some(&assistant.live.url);
        for url in [
            &assistant.responses.url,
            &assistant.transcription.url,
            &assistant.tts.realtime_url,
            &assistant.tts.speech_url,
        ]
        .into_iter()
        .chain(live)
        {
            policy.check(url)?;
        }
        let openai = OpenAi::new(assistant, key, policy)?;
        Ok(Self::with_client(current, deps, openai))
    }

    /// Books the spend on `meter`, so that every runtime of one assistant shares the totals.
    pub(crate) fn metered(mut self, meter: SpendMeter) -> Self {
        self.openai = self.openai.with_meter(meter);
        self
    }

    /// Warms DNS and TLS to the Responses host in the background. The result is ignored.
    pub fn prewarm(&self) {
        let openai = self.openai.clone();
        tokio::spawn(async move { openai.prewarm().await });
    }

    /// Runs one voice session. Returns when the conversation has ended and the media it asked for
    /// has been started, with the press that came meanwhile and asks for something new.
    pub async fn run_session(
        &self,
        triggers: &mut mpsc::Receiver<VoiceTrigger>,
        shutdown: &mut Shutdown,
    ) -> Option<VoiceTrigger> {
        let mut ui = Ui::new(self.deps.events.clone());
        ui.phase(AssistantPhase::Opening);

        if let Some(reason) = self.blocked().await {
            ui.fail(reason);
            return None;
        }

        let tools = Arc::new(CarTools::new(self.current.clone(), self.tool_deps()));
        self.deps.events.publish(CoreEvent::MediaInterrupted(true));
        let end = match self.converse(&mut ui, &tools, triggers, shutdown).await {
            Err(e) => {
                tracing::warn!(error = %e, "assistant session ended with an error");
                self.note_failure(&e);
                ui.fail(e.spoken());
                None
            }
            Ok(SessionEnd::TimedOut) => {
                tracing::info!("assistant session reached its time limit");
                ui.fail("Session time limit reached");
                Some(SessionEnd::TimedOut)
            }
            Ok(end) => {
                tracing::info!(?end, "assistant session ended");
                ui.phase(AssistantPhase::Idle);
                Some(end)
            }
        };
        tools.cancel_running();
        tools.clear_pending();
        self.deps.events.publish(CoreEvent::MediaInterrupted(false));
        let completed = end == Some(SessionEnd::Completed);
        let ((), pressed) = tokio::join!(
            self.openai.meter().save(),
            self.finish_media(&tools, completed, triggers, shutdown),
        );
        pressed
    }

    /// Why nothing can be heard right now, in the user's words.
    async fn blocked(&self) -> Option<&'static str> {
        if let Some(e) = self.refusal() {
            return Some(e.spoken());
        }
        if !self.deps.speech.is_available(SpeechKind::Assistant) {
            return Some("Assistant needs the CarPlay session");
        }
        match self.deps.telephony.call_state().await {
            Ok(state) if state.status.is_in_call() => Some("A call is in progress"),
            _ => None,
        }
    }

    /// Turns one utterance into text for a text field. The text is only published as
    /// [`CoreEvent::Dictation`]: no model reads it, nothing acts on it and it is not logged.
    /// Returns `true` when the voice button asked for the assistant meanwhile.
    pub async fn run_dictation(
        &self,
        triggers: &mut mpsc::Receiver<VoiceTrigger>,
        shutdown: &mut Shutdown,
    ) -> bool {
        let mut ui = Ui::for_dictation(self.deps.events.clone());
        ui.phase(AssistantPhase::Opening);
        if let Some(reason) = self.blocked().await {
            ui.fail(reason);
            return false;
        }
        self.deps.events.publish(CoreEvent::MediaInterrupted(true));
        let result = self.dictate(&mut ui, triggers, shutdown).await;
        self.deps.events.publish(CoreEvent::MediaInterrupted(false));
        let mut assistant = false;
        match result {
            Ok(Heard::Text(text)) => ui.state.user_text = text,
            Ok(Heard::Stop(Stop::Cancelled)) => ui.state.user_text.clear(),
            Ok(Heard::Stop(Stop::Assistant)) => {
                ui.state.user_text.clear();
                assistant = true;
            }
            Ok(Heard::Stop(Stop::NoMic)) => {
                ui.fail(AssistantError::NoMicrophone.spoken());
            }
            // What was heard until then is kept.
            Ok(Heard::Stop(Stop::TranscriptClosed)) => {
                ui.fail(AssistantError::Network(String::new()).spoken());
            }
            Ok(Heard::Stop(reason)) => tracing::info!(?reason, "dictation ended"),
            Err(e) => {
                tracing::warn!(error = %e, "dictation failed");
                self.note_failure(&e);
                ui.fail(e.spoken());
            }
        }
        ui.phase(AssistantPhase::Idle);
        self.openai.meter().save().await;
        assistant
    }

    async fn dictate(
        &self,
        ui: &mut Ui,
        triggers: &mut mpsc::Receiver<VoiceTrigger>,
        shutdown: &mut Shutdown,
    ) -> Result<Heard, AssistantError> {
        let a = &self.cfg.assistant;
        let mut watch = Watch::new(self.deps.telephony.watch_calls());
        let connect = Pipeline::connect_private(self);
        let (stream, mut pipeline) = match self
            .open(connect, true, triggers, shutdown, &mut watch)
            .await?
        {
            Opening::Ready(stream, pipeline) => (stream, pipeline),
            Opening::Ended(reason) => return Ok(Heard::Stop(reason)),
        };
        watch.closed = Some(stream.control.closed());
        let mut session = Session {
            ui,
            tools: Arc::new(CarTools::new(self.current.clone(), self.tool_deps())),
            stream,
            triggers,
            shutdown,
            watch,
            mic: MicQueue {
                recorded: Recording::new(0),
                open_at: None,
            },
        };
        let open_at = session.start_listening(a.earcons).await;
        let wait = Duration::from_millis(a.no_speech_timeout_ms);
        let heard = pipeline.listen(&mut session, wait, open_at).await;
        if heard.is_err() {
            play_earcon_and_wait(&session.stream, Earcon::Error, a.earcons).await;
        }
        let _ = session.stream.control.close().await;
        pipeline.close().await;
        heard
    }

    /// Media actions the model asked for start only now, with the speech stream closed, and only
    /// when the conversation ran to its end and no call has started meanwhile. A call, a shutdown or
    /// a press that comes while they start drops the rest. A press that asks for the assistant or a
    /// dictation is returned.
    async fn finish_media(
        &self,
        tools: &CarTools,
        completed: bool,
        triggers: &mut mpsc::Receiver<VoiceTrigger>,
        shutdown: &mut Shutdown,
    ) -> Option<VoiceTrigger> {
        if !completed || !tools.has_deferred() {
            tools.clear_deferred();
            return None;
        }
        let telephony = &self.deps.telephony;
        let in_call = match telephony.call_state().await {
            Ok(state) => state.status.is_in_call(),
            Err(_) => telephony.watch_calls().borrow().status.is_in_call(),
        };
        if in_call {
            tracing::info!("a call is in progress; deferred media actions are not started");
            tools.clear_deferred();
            return None;
        }
        let mut watch = Watch::new(telephony.watch_calls());
        let starting = tools.run_deferred();
        tokio::pin!(starting);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.wait() => return None,
                () = watch.preempted() => {
                    tracing::info!("a call started; the remaining media actions are dropped");
                    return None;
                }
                Some(trigger) = triggers.recv() => match trigger {
                    VoiceTrigger::Cancel => return None,
                    VoiceTrigger::Activate | VoiceTrigger::Dictate => return Some(trigger),
                    _ => {}
                },
                failed = &mut starting => {
                    if let Some(text) = failed {
                        self.deps.events.toast(ToastLevel::Warning, text);
                    }
                    return None;
                }
            }
        }
    }

    /// The reason new sessions are refused right now, if any.
    fn refusal(&self) -> Option<AssistantError> {
        if is_ahead(lock(&self.refusal).key_until, Instant::now()) {
            return Some(AssistantError::Unauthorized);
        }
        if self.openai.meter().spend().is_exhausted() {
            return Some(AssistantError::BudgetReached);
        }
        None
    }

    /// Remembers a rejected key for a moment. After any other failure the next press simply tries
    /// again.
    fn note_failure(&self, error: &AssistantError) {
        if matches!(error, AssistantError::Unauthorized) {
            lock(&self.refusal).key_until = Some(Instant::now() + KEY_RETRY);
        }
    }

    fn live_refused(&self) -> bool {
        is_ahead(lock(&self.refusal).live_until, Instant::now())
    }

    /// Opens the car audio and the backend, runs the conversation, and closes both again.
    async fn converse(
        &self,
        ui: &mut Ui,
        tools: &Arc<CarTools>,
        triggers: &mut mpsc::Receiver<VoiceTrigger>,
        shutdown: &mut Shutdown,
    ) -> Result<SessionEnd, AssistantError> {
        let max = Duration::from_secs(u64::from(self.cfg.assistant.max_session_s));
        let deadline = TokioInstant::now() + max;
        let mut watch = Watch::new(self.deps.telephony.watch_calls());
        let a = &self.cfg.assistant;
        // The live session starts at once, but a slow or failed start must not end the opening.
        let starting = (a.backend == AssistantBackend::Live && !self.live_refused())
            .then(|| LiveStart::spawn(self, tools));
        let connect = async {
            match &starting {
                Some(_) => Ok(None),
                None => Pipeline::connect(self).await.map(Some),
            }
        };
        let opening = self
            .open(connect, false, triggers, shutdown, &mut watch)
            .await;
        let (stream, mut pipeline) = match opening {
            Ok(Opening::Ready(stream, pipeline)) => (stream, pipeline),
            unopened => {
                if let Some(starting) = starting {
                    starting.close().await;
                }
                return unopened.map(|o| match o {
                    Opening::Ended(Stop::Shutdown) => SessionEnd::Shutdown,
                    Opening::Ended(Stop::Preempted) => SessionEnd::Preempted,
                    Opening::Ended(_) | Opening::Ready(..) => SessionEnd::Cancelled,
                });
            }
        };
        watch.closed = Some(stream.control.closed());
        let mut session = Session {
            ui,
            tools: Arc::clone(tools),
            stream,
            triggers,
            shutdown,
            watch,
            mic: MicQueue {
                recorded: Recording::new(a.max_listen_ms + a.no_speech_timeout_ms),
                open_at: None,
            },
        };

        let mut live = None;
        let talk = self.talk(&mut session, starting, &mut live, &mut pipeline);
        let result = match tokio::time::timeout_at(deadline, talk).await {
            Ok(result) => result,
            Err(_) => {
                let _ = session.stream.control.flush_playout().await;
                Ok(SessionEnd::TimedOut)
            }
        };
        if let Err(e) = &result
            && !matches!(e, AssistantError::Speech(_))
        {
            play_earcon_and_wait(&session.stream, Earcon::Error, a.earcons).await;
        }
        // The car first: a socket on a dead link must not keep it in speech mode.
        let _ = session.stream.control.close().await;
        if let Some(live) = live {
            live.close().await;
        }
        if let Some(pipeline) = pipeline {
            pipeline.close().await;
        }
        result
    }

    /// Runs the conversation: on the live session when one is starting, else (and when that one
    /// fails before anything was said or done) on the pipeline. The backends are left in `live`
    /// and `pipeline` for the caller to close.
    async fn talk<'r>(
        &'r self,
        s: &mut Session<'_>,
        starting: Option<LiveStart>,
        live: &mut Option<Live<'r>>,
        pipeline: &mut Option<Pipeline<'r>>,
    ) -> Result<SessionEnd, AssistantError> {
        let a = &self.cfg.assistant;
        if let Some(starting) = starting {
            s.start_listening(a.earcons).await;
            s.ui.phase(AssistantPhase::Listening);
            let failure = match s.while_recording(starting.ready()).await {
                Err(end) => return Ok(leave(s, end, a.earcons).await),
                Ok(Err(failure)) => failure,
                Ok(Ok(started)) => {
                    let live = live.insert(Live::new(self, started));
                    match live.run(s).await {
                        Ok(end) => return Ok(end),
                        Err(failure) => failure,
                    }
                }
            };
            tracing::warn!(error = %failure.error, rejected = failure.rejected, "live session failed");
            if failure.rejected && a.live.fallback_to_pipeline {
                lock(&self.refusal).live_until = Some(Instant::now() + LIVE_RETRY);
            }
            let untouched = live.as_ref().is_none_or(Live::nothing_said_or_done);
            if !a.live.fallback_to_pipeline
                || !untouched
                || matches!(
                    failure.error,
                    AssistantError::Speech(_) | AssistantError::NoMicrophone
                )
            {
                return Err(failure.error);
            }
            if failure.rejected {
                self.deps.events.toast(
                    ToastLevel::Warning,
                    "GPT-Live refused the session; using the standard voice route",
                );
            }
            if let Some(live) = live.take() {
                let (closing, meter) = (live.into_closing(), self.openai.meter().clone());
                tokio::spawn(async move {
                    closing.await;
                    meter.save().await;
                });
            }
            s.tools.clear_pending();
            let connect = tokio::time::timeout(OPEN_TIMEOUT, Pipeline::connect(self));
            match s.while_recording(connect).await {
                Err(end) => return Ok(leave(s, end, a.earcons).await),
                Ok(Err(_)) => return Err(AssistantError::Timeout("assistant connection")),
                Ok(Ok(connected)) => *pipeline = Some(connected?),
            }
        }
        match pipeline {
            Some(pipeline) => pipeline.run(s).await,
            None => Err(AssistantError::Config("no assistant backend".into())),
        }
    }

    /// Opens the car audio while `connect` connects the backend. Ends early, with whatever was
    /// opened closed again, on the first failure and on a shutdown, a call, cancel or a new press.
    /// With `dictation` its own button counts too, and a press asks for the assistant.
    async fn open<B>(
        &self,
        connect: impl Future<Output = Result<B, AssistantError>>,
        dictation: bool,
        triggers: &mut mpsc::Receiver<VoiceTrigger>,
        shutdown: &mut Shutdown,
        watch: &mut Watch,
    ) -> Result<Opening<B>, AssistantError> {
        let request = SpeechRequest {
            kind: SpeechKind::Assistant,
            preferred_rate: self.cfg.assistant.sample_rate,
        };
        let speech = tokio::time::timeout(OPEN_TIMEOUT, self.deps.speech.open(request));
        let connect = tokio::time::timeout(OPEN_TIMEOUT, connect);
        tokio::pin!(speech);
        tokio::pin!(connect);
        let mut stream: Option<SpeechStream> = None;
        let mut backend: Option<B> = None;
        let ended = loop {
            (stream, backend) = match (stream, backend) {
                (Some(stream), Some(backend)) => return Ok(Opening::Ready(stream, backend)),
                unfinished => unfinished,
            };
            tokio::select! {
                biased;
                _ = shutdown.wait() => break Ok(Stop::Shutdown),
                () = watch.preempted() => break Ok(Stop::Preempted),
                trigger = triggers.recv() => match trigger {
                    Some(VoiceTrigger::Activate) if dictation => break Ok(Stop::Assistant),
                    Some(VoiceTrigger::DictateStop) if dictation => break Ok(Stop::Cancelled),
                    None | Some(VoiceTrigger::Cancel) | Some(VoiceTrigger::Activate) => {
                        break Ok(Stop::Cancelled);
                    }
                    Some(_) => {}
                },
                opened = &mut speech, if stream.is_none() => match opened {
                    Err(_) => break Err(AssistantError::Timeout("car audio")),
                    Ok(Err(e)) => break Err(AssistantError::Speech(e)),
                    Ok(Ok(opened)) => stream = Some(opened),
                },
                connected = &mut connect, if backend.is_none() => match connected {
                    Err(_) => break Err(AssistantError::Timeout("assistant connection")),
                    Ok(Err(e)) => break Err(e),
                    Ok(Ok(connected)) => backend = Some(connected),
                },
            }
        };
        if let Some(stream) = stream {
            let _ = stream.control.close().await;
        }
        ended.map(Opening::Ended)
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
}

/// Asynchronous events that end a conversation: a call in progress, or the car ending the speech
/// session. A source that goes away stops being watched; without any the event never fires.
struct Watch {
    calls: Option<watch::Receiver<CallState>>,
    /// Set once the car stream is open.
    closed: Option<watch::Receiver<Option<SpeechCloseReason>>>,
}

impl Watch {
    fn new(calls: watch::Receiver<CallState>) -> Self {
        Self {
            calls: Some(calls),
            closed: None,
        }
    }

    /// Resolves at once when a call is active or the speech session has ended.
    async fn preempted(&mut self) {
        loop {
            let in_call = |c: &watch::Receiver<CallState>| c.borrow().status.is_in_call();
            if self.calls.as_ref().is_some_and(in_call)
                || self.closed.as_ref().is_some_and(|c| c.borrow().is_some())
            {
                return;
            }
            tokio::select! {
                open = changed(&mut self.calls) => {
                    if !open {
                        self.calls = None;
                    }
                }
                open = changed(&mut self.closed) => {
                    if !open {
                        self.closed = None;
                    }
                }
            }
        }
    }
}

/// Waits for a change; `false` when the sender is gone. Never resolves without a source.
async fn changed<T>(source: &mut Option<watch::Receiver<T>>) -> bool {
    match source {
        Some(rx) => rx.changed().await.is_ok(),
        None => std::future::pending().await,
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
    if !len.is_zero() {
        tokio::time::sleep(len).await;
        // The tone waits behind whatever was still queued.
        let played = played_out(stream.speaker.clone(), Arc::clone(&stream.control));
        let _ = tokio::time::timeout(TONE_WAIT, played).await;
    }
}

/// Waits until the car has been sent everything queued on the speaker, for at most
/// [`PLAYOUT_WAIT`]. Closing the stream before that cuts the end of the reply off.
async fn played_out(speaker: mpsc::Sender<PcmChunk>, control: Arc<dyn SpeechControl>) {
    let deadline = TokioInstant::now() + PLAYOUT_WAIT;
    let mut quiet = 0;
    // Twice: between the channel and the playout queue a chunk is in neither for a moment.
    while quiet < 2 && !speaker.is_closed() && TokioInstant::now() < deadline {
        quiet = if speaker_empty(&speaker, &*control) {
            quiet + 1
        } else {
            0
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// `true` when neither the speaker channel nor the car's playout queue holds audio.
fn speaker_empty(speaker: &mpsc::Sender<PcmChunk>, control: &dyn SpeechControl) -> bool {
    speaker.capacity() == speaker.max_capacity() && control.queued_ms() == 0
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

/// Ends a conversation that was interrupted while connecting.
async fn leave(s: &Session<'_>, end: SessionEnd, earcons: bool) -> SessionEnd {
    if end == SessionEnd::Cancelled {
        play_earcon_and_wait(&s.stream, Earcon::Cancelled, earcons).await;
    }
    end
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reports a dictation that could not start.
pub(crate) fn dictation_failed(events: &EventBus, reason: &str) {
    let mut ui = Ui::for_dictation(events.clone());
    ui.phase(AssistantPhase::Opening);
    ui.fail(reason);
}

/// Writes UI state and publishes it on the event bus.
struct Ui {
    state: AssistantUiState,
    events: EventBus,
    /// Publish as [`CoreEvent::Dictation`], so the assistant's panel stays closed.
    dictation: bool,
}

impl Ui {
    fn new(events: EventBus) -> Self {
        Self {
            state: AssistantUiState::default(),
            events,
            dictation: false,
        }
    }

    fn for_dictation(events: EventBus) -> Self {
        Self {
            dictation: true,
            ..Self::new(events)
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

    fn active_tool(&mut self, tool: Option<String>) {
        if self.state.active_tool != tool {
            self.state.active_tool = tool;
            self.push();
        }
    }

    fn push(&self) {
        if self.dictation {
            let state = DictationState {
                phase: match self.state.phase {
                    AssistantPhase::Opening => DictationPhase::Opening,
                    AssistantPhase::Listening => DictationPhase::Listening,
                    AssistantPhase::Idle | AssistantPhase::Error => DictationPhase::Idle,
                    _ => DictationPhase::Finishing,
                },
                text: self.state.user_text.clone(),
                detail: self.state.detail.clone(),
                mic_level: self.state.mic_level,
            };
            self.events.publish(CoreEvent::Dictation(Arc::new(state)));
            return;
        }
        self.events
            .publish(CoreEvent::Assistant(Arc::new(self.state.clone())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rejected_key_is_tried_again_after_a_moment() {
        let now = Instant::now();
        let until = Some(now + KEY_RETRY);
        assert!(!is_ahead(None, now));
        assert!(is_ahead(until, now));
        assert!(!is_ahead(until, now + KEY_RETRY));
    }
}
