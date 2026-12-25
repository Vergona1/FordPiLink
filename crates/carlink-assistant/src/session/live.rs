//! The live backend: one GPT-Live session that listens, talks and delegates thinking and tools to
//! the Responses model.
//!
//! The service decides by itself when to answer. This side adds what the car needs:
//!
//! * The floor. A local [`EnergyVad`] hears the microphone too. The floor is the user's until he
//!   has been quiet for `assistant.vad.end_silence_ms` or lets go of a held button. Until then
//!   reply audio is held back and calls with an effect wait; read-only calls run at once.
//! * Outdated work. Everything the service sends is marked with the amount of voice heard so far.
//!   What arrived before the user went on speaking is outdated when he is done: its audio is
//!   dropped and its calls with an effect are answered as cancelled instead of being run.
//! * Speaking up while the assistant works. Only the models can tell a correction from an
//!   addition, so the rule is: words are never lost, and actions are thought over. A reply to the
//!   earlier request is still played, lookups go on, and an action that has started is finished.
//!   An action that has not started is refused once, with the user's new words as the reason
//!   ([`thought_over`]): the Responses model makes the call again when it is still wanted (he only
//!   added something) and leaves it when it is not (he corrected or withdrew it). Media waiting
//!   for the end of the conversation is withdrawn, and the voice model is told.
//! * Noise. A sound in which the service hears no words within [`NO_WORDS`] holds nothing back.
//! * Half duplex. While a reply plays the service's input is muted, unless
//!   `assistant.half_duplex` is off; then speaking up stops the reply. The microphone is back as
//!   soon as the speaker is empty, so that a quick answer is heard; more audio mutes it again.
//!   It stays closed between the parts of a reply while the Responses model still works, but
//!   for no longer than [`BETWEEN_PARTS`]: then the user can speak up again.
//! * The button. A press while the assistant speaks or works silences it at once and gives up
//!   the request; the session goes on listening.
//! * The end. Reply audio has no end marker, so a reply is over when the speaker is empty and
//!   nothing audible has arrived for [`REPLY_GAP`].
//!
//! Until the first sound or effect the microphone audio is kept, so that the pipeline can serve
//! the same request when the session fails.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use carlink_core::VoiceTrigger;
use carlink_core::apps::AssistantPhase;
use carlink_core::config::assistant::AssistantConfig;
use carlink_core::media::PcmChunk;
use carlink_core::services::SpeechDirection;
use carlink_core::time::Stamp;
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use serde_json::json;

use super::pipeline::AbortOnDrop;
use super::{
    MIC_GUARD, MicInput, PUSH_TO_TALK_MS, Recording, Runtime, Session, SessionEnd, log_vad,
    play_earcon_and_wait, speaker_empty,
};
use crate::AssistantError;
use crate::audio::{Earcon, LinearResampler, rms};
use crate::bridge::ToolBridge;
use crate::openai::{FunctionCall, LiveEvent, LiveFailure, LiveSession, PING_EVERY, Room};
use crate::prompt;
use crate::tools::{CarTools, asks_first, is_read_only};
use crate::vad::{EnergyVad, VadEvent};

/// Timers are checked this often.
const TICK: Duration = Duration::from_millis(20);

/// A reply is over when nothing audible has arrived for this long.
const REPLY_GAP: Duration = Duration::from_millis(600);

/// How long after a spoken sentence the service may still start work for the same turn.
const SETTLE: Duration = Duration::from_millis(1_500);

/// How long after the end of its work the Responses model's answer may take to be spoken, once
/// something has been said in the turn.
const ANSWER_GRACE: Duration = Duration::from_secs(3);

/// The same when nothing at all has been said: the turn then ends without a reply.
const UNSPOKEN: Duration = Duration::from_secs(8);

/// Audio must reach the session within this time, or the car input is treated as dead.
const FIRST_MIC: Duration = Duration::from_secs(2);

/// After a press, transcripts of what was said before it are ignored for this long.
const OLD_TEXT: Duration = Duration::from_secs(1);

/// Reply audio collected before it is played, so that a late packet does not break a word.
const CUSHION: Duration = Duration::from_millis(300);

/// The user is done when the service has heard no more words for this much longer than
/// `end_silence_ms`, whatever the detector hears in the noise of the car.
const NO_MORE_WORDS: Duration = Duration::from_millis(1_500);

/// What the detector hears while the assistant has something to say or do is no speech when the
/// service has heard no words in it for this long. Longer than its transcripts lag.
const NO_WORDS: Duration = Duration::from_millis(1_200);

/// Words arriving this long after a turn was taken are not the late rest of its transcript.
const LATE_TEXT: Duration = Duration::from_millis(1_500);

/// How long the microphone stays closed in the silence between two parts of a reply.
const BETWEEN_PARTS: Duration = Duration::from_secs(5);

/// How long after the end of its work the answer is taken to be about to be spoken.
const ANSWER_SOON: Duration = Duration::from_millis(1_500);

/// Audio below this level is silence.
const AUDIBLE: f32 = 0.002;

/// Longest reply kept in memory, s. The service sends at about the speed of speech.
const MAX_REPLY_S: usize = 60;

/// Limits on what the service can pile up.
const MAX_WAITING_CALLS: usize = 32;
const MAX_CALLS: usize = 256;
const MAX_DELEGATIONS: usize = 64;
const MAX_TEXT: usize = 4_096;
/// Characters of the user's words quoted to the model.
const MAX_QUOTE: usize = 500;

const INTERRUPTED: &str = "The user interrupted. Stop speaking and listen.";
const UNHEARD: &str = "The user kept talking, so your last reply was not played and he did not \
                       hear it. Answer what he has said now.";
const NOT_DONE: &str = "The user kept talking, so an action asked for before that was not done. If \
                        what he has said now needs an action, delegate his complete request again.";
const WITHDRAWN: &str = "The user spoke again before the media he had asked for was started, and it \
                         will not start by itself. If he only added something, delegate the media \
                         again as well; if he corrected or withdrew it, do not.";

/// The live session being started in the background, while the car opens its audio.
pub(super) struct LiveStart(AbortOnDrop<Result<Started, LiveFailure>>);

/// A started session and the tools it was offered.
pub(super) struct Started {
    link: LiveSession,
    bridge: Arc<ToolBridge>,
}

impl LiveStart {
    pub(super) fn spawn(rt: &Runtime, tools: &Arc<CarTools>) -> Self {
        let (openai, cfg, tools) = (rt.openai.clone(), Arc::clone(&rt.cfg), Arc::clone(tools));
        let instructions = backend_instructions(rt);
        Self(AbortOnDrop(tokio::spawn(async move {
            let r = &cfg.assistant.responses;
            let bridge = ToolBridge::connect(tools, Arc::clone(&cfg)).await?;
            let offered = bridge.responses_tools(r.web_search, &r.web_search_tool_type);
            Ok(Started {
                link: openai.start_live(&instructions, &offered).await?,
                bridge: Arc::new(bridge),
            })
        })))
    }

    /// Waits for the session.
    pub(super) async fn ready(mut self) -> Result<Started, LiveFailure> {
        match (&mut self.0.0).await {
            Ok(started) => started,
            Err(e) => Err(AssistantError::Protocol(format!("live start failed: {e}")).into()),
        }
    }

    /// Gives up: closes the session if it is there already.
    pub(super) async fn close(self) {
        if self.0.0.is_finished()
            && let Ok(started) = self.ready().await
        {
            started.link.close().await;
        }
    }
}

/// The instructions of the Responses model with the vehicle state of this moment.
fn backend_instructions(rt: &Runtime) -> String {
    let cfg = rt.current.get();
    let vehicle = prompt::vehicle_json(&rt.deps.vehicle.snapshot(), &cfg, Stamp::now());
    prompt::instructions(
        &cfg.assistant.responses.instructions,
        cfg.nav.default_app.display_name(),
        cfg.general.units,
        &vehicle,
    )
}

/// One conversation on the live session.
pub(super) struct Live<'a> {
    rt: &'a Runtime,
    link: LiveSession,
    bridge: Arc<ToolBridge>,
    /// Reply audio was played or a tool with an effect was started.
    touched: bool,
}

impl<'a> Live<'a> {
    pub(super) fn new(rt: &'a Runtime, started: Started) -> Self {
        Self {
            rt,
            link: started.link,
            bridge: started.bridge,
            touched: false,
        }
    }

    /// `true` when another backend can still serve the request from the start.
    pub(super) fn nothing_said_or_done(&self) -> bool {
        !self.touched
    }

    /// Closes the session. Bounded: a dead link cannot hold it.
    pub(super) async fn close(self) {
        self.link.close().await;
    }

    /// Like [`close`](Self::close), detached from the runtime.
    pub(super) fn into_closing(self) -> impl Future<Output = ()> + Send + use<> {
        self.link.close()
    }

    /// Runs the conversation on the open car stream until it ends. After a failure with
    /// [`nothing_said_or_done`](Self::nothing_said_or_done) the session's microphone queue holds
    /// the audio of the request again.
    pub(super) async fn run(&mut self, s: &mut Session<'_>) -> Result<SessionEnd, LiveFailure> {
        let mut talk = Talk::new(self.rt, &mut self.link, &self.bridge, s);
        let result = talk.run().await;
        let touched = talk.touched;
        if result.is_err() && !touched {
            let mut request = std::mem::take(&mut talk.request);
            while let Some(input) = talk.s.mic.recorded.pop() {
                request.push(input);
            }
            talk.s.mic.recorded = request;
        } else if result.is_err() {
            // The rest of a broken reply must not delay the error tone.
            let _ = talk.s.stream.control.flush_playout().await;
        }
        self.touched = touched;
        result
    }
}

/// Reply audio that has not been released yet.
struct Held {
    mark: f32,
    samples: Vec<i16>,
}

/// The reply audio arriving at the moment: chunks without an audible gap belong together.
struct Burst {
    mark: f32,
    /// When something audible last arrived.
    at: Instant,
    /// The user stopped it: the rest is not wanted.
    cut: bool,
}

/// A call that has not been started.
struct Waiting {
    delegation: String,
    call: FunctionCall,
    mark: f32,
    /// The user has said more since it was asked for.
    rethink: bool,
}

/// A task of the Responses model.
struct Delegation {
    id: String,
    /// The voice total when it was first seen, or when the user added to it.
    mark: f32,
    /// The user has said more since, and the model does not know that yet.
    rethink: bool,
    /// The model has been told; its next answer takes that into account.
    told: bool,
}

/// What the loop of [`Talk::run`] woke up for.
enum Wake {
    Shutdown,
    Preempted,
    Trigger(Option<VoiceTrigger>),
    Service(Result<LiveEvent, AssistantError>),
    ToolDone(String, String),
    SpeakerClosed,
    Ping,
    Tick,
    Mic(Option<MicInput>),
    Nothing,
}

type ToolRun = BoxFuture<'static, (String, String)>;

struct Talk<'c, 's> {
    rt: &'c Runtime,
    a: &'c AssistantConfig,
    link: &'c mut LiveSession,
    room: Room,
    bridge: &'c Arc<ToolBridge>,
    s: &'c mut Session<'s>,
    touched: bool,
    /// The microphone audio of the first request, until the session is `touched`.
    request: Recording,

    // The user.
    to_service: LinearResampler,
    vad: EnergyVad,
    /// The detector was stuck in "speech" for too long: it is ignored until the reply is over.
    vad_off: bool,
    /// Added to the voice total by a press, so that everything before it is outdated.
    extra_voice: f32,
    talking_since: Option<Instant>,
    /// When the service last transcribed something.
    text_at: Option<Instant>,
    /// The voice total at that moment.
    text_voice: f32,
    /// The user speaks while his last turn has not been answered.
    adds: bool,
    /// The turn being worked on was spoken while the one before it had not been answered.
    added: bool,
    /// Where the words of the current turn start in `user_text`.
    text_from: usize,
    /// When the user's last turn was taken.
    taken_at: Option<Instant>,
    /// The user has said something that has not been answered.
    heard: bool,
    /// The detector heard the current turn, so transcripts say nothing about when it ends.
    vad_turn: bool,
    /// The service has transcribed words in the current turn.
    worded: bool,
    /// The service has transcribed something since the user took the floor.
    words: bool,
    /// The voice total when the user took the floor.
    voice_before: f32,
    /// The user pressed the button to interrupt and has said nothing since: whatever still comes
    /// belongs to the request he gave up.
    interrupted: bool,
    noise_retried: bool,
    /// When the floor passes to the assistant. `None`: the user is speaking.
    floor_at: Option<Instant>,
    /// The floor has passed to the assistant.
    has_floor: bool,
    /// The service has transcribed words of the turn being worked on.
    transcribed: bool,
    /// The service has transcribed something in this session.
    transcribes: bool,
    ignore_text_until: Option<Instant>,
    user_text: String,
    /// `user_text` belongs to a turn that has been answered.
    user_text_old: bool,
    started: Instant,
    mic_seen: bool,
    listen_until: Instant,
    level_at: Instant,

    // The reply.
    to_car: LinearResampler,
    burst: Option<Burst>,
    held: VecDeque<Held>,
    held_text: String,
    out: VecDeque<PcmChunk>,
    /// `out` is kept until then, unless enough has arrived.
    collect_until: Option<Instant>,
    playing: bool,
    muted: bool,
    unmute_at: Instant,
    /// Since when the speaker has been empty while the reply may still go on.
    drained: Option<Instant>,
    /// When the last reply ended.
    reply_end: Option<Instant>,
    /// Reply audio has been played since the last call of a tool that asks first.
    read_back: bool,
    /// The user's last turn waits for an answer, or for the rest of it.
    awaiting: bool,
    /// Something was said in this turn.
    spoke: bool,
    /// The reply was played before the user's turn counted as finished (`hold_reply_until_quiet`
    /// is off).
    answered_early: bool,
    turns: u32,

    // The Responses model and its tools.
    delegations: VecDeque<Delegation>,
    /// Delegations whose current answer contained calls.
    called: HashSet<String>,
    /// Delegations with an answer in progress.
    responding: HashSet<String>,
    /// Work was handed over or resumed, and no answer has started yet.
    starting: bool,
    waiting: VecDeque<Waiting>,
    running: FuturesUnordered<ToolRun>,
    /// Ids and names of the calls in `running`.
    running_ids: Vec<(String, String)>,
    effect_running: bool,
    seen: HashSet<String>,
    resume_due: bool,
    /// The voice model has been told that an action of this turn was not done.
    told_not_done: bool,
    rounds: u32,
    backend_done: Option<Instant>,
    progress_at: Instant,
    /// A rejection the service reported before anything was heard.
    warning: Option<AssistantError>,
}

impl<'c, 's> Talk<'c, 's> {
    fn new(
        rt: &'c Runtime,
        link: &'c mut LiveSession,
        bridge: &'c Arc<ToolBridge>,
        s: &'c mut Session<'s>,
    ) -> Self {
        let a = &rt.cfg.assistant;
        let now = Instant::now();
        let open_at = s.mic.open_at.unwrap_or(now).max(now);
        let car = s.stream.format.sample_rate;
        Self {
            rt,
            a,
            room: link.room(),
            link,
            bridge,
            touched: false,
            request: Recording::new(a.max_listen_ms + a.no_speech_timeout_ms),
            to_service: LinearResampler::new(car, a.sample_rate),
            vad: EnergyVad::new(a.vad, a.sample_rate),
            vad_off: false,
            extra_voice: 0.0,
            talking_since: None,
            text_at: None,
            text_voice: 0.0,
            adds: false,
            added: false,
            text_from: 0,
            taken_at: None,
            heard: false,
            vad_turn: false,
            worded: false,
            words: false,
            voice_before: 0.0,
            interrupted: false,
            noise_retried: false,
            floor_at: Some(open_at + ms(a.vad.end_silence_ms)),
            has_floor: false,
            transcribed: false,
            transcribes: false,
            ignore_text_until: None,
            user_text: String::new(),
            user_text_old: false,
            started: now,
            mic_seen: false,
            listen_until: open_at + Duration::from_millis(a.no_speech_timeout_ms),
            level_at: now,
            to_car: LinearResampler::new(a.sample_rate, car),
            burst: None,
            held: VecDeque::new(),
            held_text: String::new(),
            out: VecDeque::new(),
            collect_until: None,
            playing: false,
            muted: false,
            unmute_at: now,
            drained: None,
            reply_end: None,
            read_back: false,
            awaiting: false,
            spoke: false,
            answered_early: false,
            turns: 0,
            delegations: VecDeque::new(),
            called: HashSet::new(),
            responding: HashSet::new(),
            starting: false,
            waiting: VecDeque::new(),
            running: FuturesUnordered::new(),
            running_ids: Vec::new(),
            effect_running: false,
            seen: HashSet::new(),
            resume_due: false,
            told_not_done: false,
            rounds: 0,
            backend_done: None,
            progress_at: now,
            warning: None,
            s,
        }
    }

    async fn run(&mut self) -> Result<SessionEnd, LiveFailure> {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut ping =
            tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let wake = tokio::select! {
                biased;
                _ = self.s.shutdown.wait() => Wake::Shutdown,
                () = self.s.watch.preempted() => Wake::Preempted,
                trigger = self.s.triggers.recv() => Wake::Trigger(trigger),
                _ = tick.tick() => Wake::Tick,
                event = self.link.next_event() => Wake::Service(event),
                Some((id, output)) = self.running.next(), if !self.running.is_empty() => {
                    Wake::ToolDone(id, output)
                }
                permit = self.s.stream.speaker.reserve(), if self.may_play() => match permit {
                    Err(_) => Wake::SpeakerClosed,
                    Ok(permit) => {
                        if let Some(chunk) = self.out.pop_front() {
                            permit.send(chunk);
                        }
                        Wake::Nothing
                    }
                },
                _ = ping.tick() => Wake::Ping,
                input = async {
                    self.room.ready().await;
                    self.s.mic.next(&mut self.s.stream.mic).await
                } => Wake::Mic(input),
            };
            let end = match wake {
                Wake::Shutdown => Some(self.stop(SessionEnd::Shutdown).await),
                Wake::Preempted => Some(self.stop(SessionEnd::Preempted).await),
                Wake::Trigger(trigger) => self.on_trigger(trigger).await?,
                Wake::Service(event) => self.on_event(event?).await?,
                Wake::ToolDone(id, output) => {
                    self.on_tool_done(&id, &output).await?;
                    None
                }
                Wake::SpeakerClosed => {
                    let closed = carlink_core::ServiceError::unavailable("speaker closed");
                    return Err(AssistantError::Speech(closed).into());
                }
                Wake::Ping => {
                    self.link.ping()?;
                    None
                }
                Wake::Tick => self.on_tick().await?,
                Wake::Mic(None) => Some(SessionEnd::Completed),
                Wake::Mic(Some(input)) => {
                    self.on_mic(input).await?;
                    None
                }
                Wake::Nothing => None,
            };
            if let Some(end) = end {
                return Ok(end);
            }
        }
    }

    fn may_play(&self) -> bool {
        !self.out.is_empty() && self.collect_until.is_none_or(|at| Instant::now() >= at)
    }

    /// Silences the car at the end of the session.
    async fn stop(&mut self, end: SessionEnd) -> SessionEnd {
        self.out.clear();
        let _ = self.s.stream.control.flush_playout().await;
        end
    }

    // ---- the user -------------------------------------------------------------------------

    async fn on_trigger(
        &mut self,
        trigger: Option<VoiceTrigger>,
    ) -> Result<Option<SessionEnd>, AssistantError> {
        match trigger {
            Some(VoiceTrigger::Release { held_ms }) if held_ms >= PUSH_TO_TALK_MS => {
                if self.s.mic.released() {
                    self.on_release();
                }
            }
            Some(VoiceTrigger::Activate) if self.awaiting || self.playing => {
                self.interrupt().await?;
            }
            None | Some(VoiceTrigger::Cancel | VoiceTrigger::Activate) => {
                let end = self.stop(SessionEnd::Cancelled).await;
                play_earcon_and_wait(&self.s.stream, Earcon::Cancelled, self.a.earcons).await;
                return Ok(Some(end));
            }
            Some(_) => {}
        }
        Ok(None)
    }

    /// The held button came up: the user is done, provided he has said something.
    fn on_release(&mut self) {
        if !self.touched {
            self.request.push(MicInput::Released);
        }
        if !self.has_floor && self.heard {
            log_vad(&self.vad, "button released");
            self.vad.reset();
            self.talking_since = None;
            self.floor_at = Some(Instant::now());
        }
    }

    /// A press during the reply or while the assistant is busy: silence, and listen again.
    async fn interrupt(&mut self) -> Result<(), AssistantError> {
        tracing::info!("the user interrupted the assistant");
        // Calls in flight are given up, like the ones that were waiting. All get an answer.
        self.running = FuturesUnordered::new();
        self.s.tools.cancel_running();
        self.effect_running = false;
        for (id, _) in std::mem::take(&mut self.running_ids) {
            self.link.answer(&id, &given_up())?;
        }
        for waiting in std::mem::take(&mut self.waiting) {
            self.link.answer(&waiting.call.call_id, &cancelled())?;
        }
        self.interrupted = true;
        self.extra_voice += self.outdated_ms();
        self.held.clear();
        self.held_text.clear();
        self.stop_reply().await;
        self.s.tools.clear_pending();
        self.s.tools.clear_deferred();
        self.link.instruct(INTERRUPTED)?;
        self.resume_if_answered().await?;
        self.s.ui.active_tool(None);
        self.responding.clear();
        self.starting = false;
        self.awaiting = false;
        self.adds = false;
        self.added = false;
        self.request.clear();
        self.user_text_old = true;
        let now = Instant::now();
        self.ignore_text_until = Some(now + OLD_TEXT);
        self.vad.reset();
        self.listen_again(now);
        self.has_floor = false;
        self.floor_at = Some(now + ms(self.a.vad.end_silence_ms));
        Ok(())
    }

    /// Ends the reply that is playing, if any.
    async fn stop_reply(&mut self) {
        self.out.clear();
        if let Some(burst) = &mut self.burst {
            burst.cut = true;
        }
        let _ = self.s.stream.control.flush_playout().await;
        if self.playing {
            self.reply_over().await;
        }
    }

    async fn on_mic(&mut self, input: MicInput) -> Result<(), AssistantError> {
        self.mic_seen = true;
        let pcm = match input {
            MicInput::Muffled => return Ok(()),
            MicInput::Released => {
                self.on_release();
                return Ok(());
            }
            MicInput::Audio(pcm) => pcm,
        };
        if self.muted {
            return Ok(());
        }
        let mut samples = Vec::with_capacity(pcm.samples.len() * 2);
        self.to_service.process(&pcm.samples, &mut samples);
        if !self.touched {
            self.request.push(MicInput::Audio(pcm));
        }
        if samples.is_empty() {
            return Ok(());
        }
        self.link.append(&samples)?;
        if self.level_at.elapsed() >= Duration::from_millis(150) {
            self.level_at = Instant::now();
            let level = rms(&samples).min(1.0);
            self.s.ui.update(|u| u.mic_level = level);
        }
        if self.vad_off {
            return Ok(());
        }
        match self.vad.push(&samples) {
            Some(VadEvent::SpeechStart) => {
                if self.mic_back() {
                    self.reply_ended(Instant::now()).await;
                }
                if !self.heard {
                    self.adds = self.has_floor && self.owed();
                    self.text_from = self.user_text.len();
                    self.words = false;
                    self.voice_before = self.vad.voiced_before_ms() + self.extra_voice;
                }
                self.has_floor = false;
                self.floor_at = None;
                self.worded = self.heard;
                self.heard = true;
                self.interrupted = false;
                self.answered_early = false;
                self.vad_turn = true;
                self.talking_since = Some(Instant::now());
                if self.playing {
                    // Only without half duplex: the user talks over the reply.
                    self.stop_reply().await;
                    self.s.tools.clear_pending();
                    // It has had an effect, so it counts even without a transcript.
                    self.words = true;
                }
                if !self.adds {
                    self.s.ui.phase(AssistantPhase::Listening);
                }
            }
            Some(VadEvent::SpeechEnd {
                speech_ms,
                noise_only,
            }) => {
                tracing::debug!(speech_ms, noise_only, "end of speech");
                log_vad(&self.vad, "end of speech");
                let now = Instant::now();
                self.talking_since = None;
                self.floor_at = Some(now);
                if noise_only && !self.worded {
                    // Cabin noise. Without a detector transcripts tell whether somebody spoke.
                    self.heard = false;
                    self.vad_turn = false;
                    if !self.noise_retried {
                        self.noise_retried = true;
                        self.listen_until = now + self.listen_time();
                    }
                }
            }
            None => {}
        }
        Ok(())
    }

    /// How long the user may take to say something.
    fn listen_time(&self) -> Duration {
        if self.turns == 0 {
            Duration::from_millis(self.a.no_speech_timeout_ms)
        } else {
            Duration::from_secs(u64::from(self.a.idle_close_s))
        }
    }

    fn listen_again(&mut self, now: Instant) {
        self.vad_off = false;
        self.vad_turn = false;
        self.worded = false;
        self.words = false;
        self.noise_retried = false;
        self.heard = false;
        self.talking_since = None;
        self.listen_until = now + MIC_GUARD + self.listen_time();
        self.s.ui.phase(AssistantPhase::Listening);
    }

    async fn on_user_text(&mut self, delta: &str) {
        let now = Instant::now();
        let old = !self.vad_turn && self.ignore_text_until.is_some_and(|until| now < until);
        if old || delta.trim().is_empty() {
            return;
        }
        if self.mic_back() && !self.vad_turn {
            self.reply_ended(now).await;
        }
        if std::mem::take(&mut self.user_text_old) {
            self.user_text.clear();
            self.text_from = 0;
        }
        let from = self.user_text.len();
        append(&mut self.user_text, delta);
        self.text_at = Some(now);
        self.text_voice = self.voice();
        self.transcribes = true;
        self.transcribed |= self.has_floor;
        self.worded = true;
        self.words = true;
        let text = self.user_text.clone();
        let speaks_up = self.adds && self.heard;
        self.s.ui.update(|u| {
            u.user_text = text;
            if speaks_up {
                // Not before it was more than a noise.
                u.phase = AssistantPhase::Listening;
            }
        });
        let more = self.has_floor && self.taken_at.is_some_and(|at| now >= at + LATE_TEXT);
        if (!self.vad_turn || more) && !self.playing {
            // The service hears a voice that is too quiet for the detector.
            if !self.heard {
                self.adds = self.has_floor && self.owed();
                self.text_from = from;
                self.voice_before = self.voice();
                // What the service starts from now on belongs to these words.
                self.extra_voice += 1.0;
            }
            self.vad_turn = false;
            self.heard = true;
            self.interrupted = false;
            self.has_floor = false;
            self.floor_at = Some(now + ms(self.a.vad.end_silence_ms));
        } else if self.has_floor && self.awaiting && !self.playing {
            // The rest of a turn that has been taken.
            self.s.tools.user_said(&self.user_text);
        }
    }

    /// The user is done (or has said nothing for as long): what was held back can go ahead.
    async fn take_floor(&mut self) -> Result<(), AssistantError> {
        self.has_floor = true;
        let adds = std::mem::take(&mut self.adds) && self.heard && self.words;
        if adds {
            self.keep_work();
        }
        let silent = self.transcribes && self.turns > 0 && self.held.is_empty() && !self.busy();
        if self.heard && !self.words && (self.awaiting || silent) {
            // A horn, a cough or a bump: the service heard no words. What the user asked for
            // goes on, or else the listening. Words that come late start a turn after all.
            tracing::info!("a sound without words was ignored");
            self.heard = false;
            self.vad_turn = false;
            self.forget_voice(self.voice_before);
        }
        if self.heard {
            self.heard = false;
            // Media asked for in a turn the user has added to, and a read-back he never heard.
            if self.s.tools.clear_deferred() > 0 {
                self.link.instruct(WITHDRAWN)?;
            }
            if self.awaiting && !self.spoke {
                self.s.tools.clear_pending();
            }
            let known = self.words && !self.user_text_old;
            let said = if known { self.user_text.as_str() } else { "" };
            self.s.tools.begin_user_turn(said);
            self.turns += 1;
            self.rounds = 0;
            self.awaiting = true;
            self.added = adds;
            self.taken_at = Some(Instant::now());
            self.transcribed = self.words;
            // An answer to what is no longer wanted may never be finished.
            let old = self.delegations.iter().filter(|d| self.outdated(d.mark));
            let old: Vec<String> = old.map(|d| d.id.clone()).collect();
            self.responding.retain(|id| !old.contains(id));
            let answered = std::mem::take(&mut self.answered_early);
            self.spoke = answered;
            self.told_not_done = false;
            self.progress_at = Instant::now();
            self.backend_done = None;
            let chars = self.user_text.chars().count();
            if self.a.log_transcripts {
                tracing::info!(chars, "transcript: {}", self.user_text);
            } else {
                tracing::info!(chars, "user turn finished");
            }
            self.s.ui.update(|u| {
                u.phase = AssistantPhase::Thinking;
                if !answered {
                    u.assistant_text.clear();
                }
                u.detail = None;
            });
        } else if self.awaiting {
            self.s.ui.phase(AssistantPhase::Thinking);
        }
        let held = std::mem::take(&mut self.held);
        let had_reply = !held.is_empty();
        let mut kept = false;
        for reply in held {
            if !self.outdated(reply.mark) {
                kept = true;
                self.play(&reply.samples).await?;
            }
        }
        let text = std::mem::take(&mut self.held_text);
        if kept {
            self.show_reply(&text);
        } else if had_reply {
            tracing::info!("a reply was dropped because the user went on speaking");
            self.link.instruct(UNHEARD)?;
        }
        Ok(())
    }

    /// Voice heard after `mark` that makes what came before it outdated, ms.
    fn outdated_ms(&self) -> f32 {
        self.a.vad.min_speech_ms.max(1) as f32
    }

    fn voice(&self) -> f32 {
        self.vad.voiced_ms() + self.extra_voice
    }

    /// What was heard since the voice total was `before` was no voice.
    fn forget_voice(&mut self, before: f32) {
        self.extra_voice -= (self.voice() - before).max(0.0);
        let most = self.voice();
        let delegations = self.delegations.iter_mut().map(|d| &mut d.mark);
        let calls = self.waiting.iter_mut().map(|w| &mut w.mark);
        let held = self.held.iter_mut().map(|h| &mut h.mark);
        let burst = self.burst.iter_mut().map(|b| &mut b.mark);
        for mark in delegations.chain(calls).chain(held).chain(burst) {
            *mark = mark.min(most);
        }
    }

    /// The user has said more before his last turn was answered. What belongs to that turn stays
    /// wanted, but its actions are thought over first.
    fn keep_work(&mut self) {
        let (before, now, least) = (self.voice_before, self.voice(), self.outdated_ms());
        let wanted = |mark: f32| before - mark + 0.5 < least;
        // What started while he was speaking may be about the new words already.
        let earlier = |mark: f32| wanted(mark) && mark <= before + 0.5;
        for d in self.delegations.iter_mut().filter(|d| earlier(d.mark)) {
            (d.mark, d.rethink, d.told) = (now, true, false);
        }
        for w in self.waiting.iter_mut().filter(|w| earlier(w.mark)) {
            (w.mark, w.rethink) = (now, true);
        }
        let held = self.held.iter_mut().map(|h| &mut h.mark);
        let burst = self.burst.iter_mut().map(|b| &mut b.mark);
        for mark in held.chain(burst).filter(|mark| wanted(**mark)) {
            *mark = now;
        }
    }

    /// `true` when the user has gone on speaking since `mark`.
    fn outdated(&self, mark: f32) -> bool {
        self.voice() - mark + 0.5 >= self.outdated_ms()
    }

    // ---- the service ----------------------------------------------------------------------

    async fn on_event(&mut self, event: LiveEvent) -> Result<Option<SessionEnd>, LiveFailure> {
        match event {
            LiveEvent::Audio(samples) => self.on_audio(samples).await?,
            LiveEvent::UserText(delta) => self.on_user_text(&delta).await,
            LiveEvent::ReplyText(delta) => {
                // The text belongs to the audio arriving now; without any, to the reply to come.
                let unwanted = |b: &Burst| {
                    b.at.elapsed() < REPLY_GAP
                        && (b.cut || (self.has_floor && self.outdated(b.mark)))
                };
                if self.interrupted || self.burst.as_ref().is_some_and(unwanted) {
                    // Text of a reply nobody hears.
                } else if self.has_floor {
                    self.show_reply(&delta);
                } else {
                    append(&mut self.held_text, &delta);
                }
            }
            LiveEvent::Delegated { delegation } => {
                if self.work_started(&delegation) {
                    self.starting = true;
                }
            }
            LiveEvent::ResponseStarted { delegation } => {
                self.starting = false;
                let mut known = self.delegations.iter_mut();
                if let Some(d) = known.find(|d| d.id == delegation && d.told) {
                    (d.rethink, d.told) = (false, false);
                }
                if self.work_started(&delegation) && self.responding.len() < MAX_DELEGATIONS {
                    self.responding.insert(delegation);
                }
            }
            LiveEvent::Progress => self.progress_at = Instant::now(),
            LiveEvent::Call { delegation, call } => self.on_call(delegation, call).await?,
            LiveEvent::ResponseDone { delegation } => {
                self.progress_at = Instant::now();
                self.responding.remove(&delegation);
                if self.called.remove(&delegation) {
                    self.rounds += 1;
                    self.resume_due = true;
                    self.resume_if_answered().await?;
                } else {
                    let mark = self.mark_of(&delegation);
                    if !self.outdated(mark) {
                        self.backend_done = Some(self.progress_at);
                    }
                }
            }
            LiveEvent::Failed(failure) => return Err(failure),
            LiveEvent::Warning(error) => {
                tracing::warn!(%error, "the live session reported an error; continuing");
                if self.turns == 0 {
                    self.warning = Some(error);
                }
            }
            LiveEvent::Closed(reason) => {
                tracing::info!(%reason, "the service ended the live session");
                if self.turns > 0 && !self.awaiting && !self.heard && !self.playing {
                    return Ok(Some(SessionEnd::Completed));
                }
                return Err(match reason.as_str() {
                    "content" => AssistantError::Protocol("the service stopped the session".into()),
                    _ => AssistantError::Network(format!("live session closed: {reason}")),
                }
                .into());
            }
        }
        Ok(None)
    }

    /// Notes that the Responses model works for `delegation`. `false` when that is an outdated
    /// one: nobody waits for it.
    fn work_started(&mut self, delegation: &str) -> bool {
        self.progress_at = Instant::now();
        let mark = self.mark_of(delegation);
        if self.outdated(mark) {
            return false;
        }
        self.backend_done = None;
        if self.has_floor && self.turns > 0 {
            self.awaiting = true;
        }
        true
    }

    /// The voice total when the delegation was first seen. The service names no delegation in
    /// some cases; those count as new each time.
    fn mark_of(&mut self, delegation: &str) -> f32 {
        let now = self.voice();
        if delegation.is_empty() {
            return now;
        }
        if let Some(known) = self.delegations.iter().find(|d| d.id == delegation) {
            return known.mark;
        }
        if self.delegations.len() >= MAX_DELEGATIONS {
            self.delegations.pop_front();
        }
        self.delegations.push_back(Delegation {
            id: delegation.to_string(),
            mark: now,
            rethink: false,
            told: false,
        });
        now
    }

    async fn on_audio(&mut self, samples: Vec<i16>) -> Result<(), AssistantError> {
        if self.interrupted {
            return Ok(());
        }
        let now = Instant::now();
        let audible = rms(&samples) > AUDIBLE;
        let voice = self.voice();
        let mark = match &mut self.burst {
            Some(burst) if now.duration_since(burst.at) < REPLY_GAP => {
                if audible {
                    burst.at = now;
                }
                if burst.cut {
                    return Ok(());
                }
                burst.mark
            }
            // Silence between replies.
            _ if !audible => return Ok(()),
            _ => {
                self.burst = Some(Burst {
                    mark: voice,
                    at: now,
                    cut: false,
                });
                voice
            }
        };
        self.progress_at = now;
        if self.has_floor {
            if !self.outdated(mark) {
                self.play(&samples).await?;
            }
            return Ok(());
        }
        if !self.a.live.hold_reply_until_quiet && !self.outdated(mark) {
            return self.play(&samples).await;
        }
        let held: usize = self.held.iter().map(|h| h.samples.len()).sum();
        if held + samples.len() > MAX_REPLY_S * self.a.sample_rate as usize {
            return if self.outdated(mark) {
                Ok(())
            } else {
                Err(reply_too_long())
            };
        }
        match self.held.back_mut() {
            Some(last) if last.mark == mark => last.samples.extend(samples),
            _ => self.held.push_back(Held { mark, samples }),
        }
        Ok(())
    }

    /// Queues reply audio for the car.
    async fn play(&mut self, samples: &[i16]) -> Result<(), AssistantError> {
        let format = self.s.stream.format;
        let piece = (format.sample_rate as usize / 10).max(1);
        let mut car = Vec::with_capacity(samples.len());
        self.to_car.process(samples, &mut car);
        let queued: usize = self.out.iter().map(|c| c.samples.len()).sum();
        if queued + car.len() > MAX_REPLY_S * format.sample_rate as usize {
            return Err(reply_too_long());
        }
        if !self.playing || (self.out.is_empty() && self.drained.is_some()) {
            self.collect_until = Some(Instant::now() + CUSHION);
        }
        let collected = (queued + car.len()) as u64 * 1_000 / u64::from(format.sample_rate.max(1));
        if u128::from(collected) >= CUSHION.as_millis() {
            self.collect_until = None;
        }
        self.drained = None;
        self.read_back |= rms(samples) > AUDIBLE;
        if self.a.half_duplex && !self.muted {
            self.muted = true;
            self.link.mute(true)?;
        }
        if !self.playing {
            self.playing = true;
            self.spoke = true;
            self.touch();
            self.user_text_old = true;
            // Told before the first audio (spec 07 section 7.3).
            let control = &self.s.stream.control;
            let _ = control.set_direction(SpeechDirection::Speaking).await;
            self.s.ui.update(|u| {
                u.phase = AssistantPhase::Speaking;
                u.mic_level = 0.0;
            });
        }
        self.out
            .extend(car.chunks(piece).map(|c| PcmChunk::new(format, c.to_vec())));
        Ok(())
    }

    /// From now on no other backend may serve the request.
    fn touch(&mut self) {
        self.touched = true;
        self.request.clear();
    }

    fn show_reply(&mut self, delta: &str) {
        self.s.ui.update(|u| append(&mut u.assistant_text, delta));
    }

    /// The car has played the reply, or it was cut off. The microphone comes back.
    async fn reply_over(&mut self) {
        let now = Instant::now();
        self.playing = false;
        self.reply_end = Some(now);
        self.unmute_at = now + MIC_GUARD;
        let control = &self.s.stream.control;
        let _ = control.set_direction(SpeechDirection::Listening).await;
    }

    /// The reply still counts as playing, but the microphone is already back.
    fn mic_back(&self) -> bool {
        self.playing && self.a.half_duplex && !self.muted
    }

    /// The reply has been heard to its end: listens for the answer.
    async fn reply_ended(&mut self, now: Instant) {
        if !self.mic_back() {
            self.vad.reset();
        }
        self.reply_over().await;
        if std::mem::take(&mut self.read_back) {
            self.s.tools.reply_heard();
        }
        if self.has_floor {
            self.user_text_old = true;
            self.listen_again(now);
            if self.awaiting && self.busy() {
                self.s.ui.phase(AssistantPhase::Thinking);
            }
        } else {
            // Played without waiting for the user (hold_reply_until_quiet is off).
            self.answered_early = true;
            self.talking_since = None;
            self.floor_at = Some(now + ms(self.a.vad.end_silence_ms));
        }
    }

    // ---- tools ----------------------------------------------------------------------------

    async fn on_call(
        &mut self,
        delegation: String,
        call: FunctionCall,
    ) -> Result<(), AssistantError> {
        self.progress_at = Instant::now();
        if self.seen.contains(&call.call_id) {
            tracing::warn!("the service repeated a tool call; ignored");
            return Ok(());
        }
        if self.seen.len() >= MAX_CALLS {
            return Err(AssistantError::Protocol("too many tool calls".into()));
        }
        self.seen.insert(call.call_id.clone());
        let mark = self.mark_of(&delegation);
        let known = self.delegations.iter().find(|d| d.id == delegation);
        let rethink = known.is_some_and(|d| d.rethink);
        self.called.insert(delegation.clone());
        let most = u32::from(self.a.responses.max_tool_rounds);
        if self.rounds >= most + 2 {
            return Err(AssistantError::Protocol("too many tool rounds".into()));
        }
        if self.rounds >= most || self.waiting.len() >= MAX_WAITING_CALLS {
            tracing::warn!(tool = %call.name, "tool call refused: too many");
            let refused = json!({"ok": false, "kind": "denied",
                "error": "too many tool calls for one request; answer with what you have"});
            return self.link.answer(&call.call_id, &refused.to_string());
        }
        self.waiting.push_back(Waiting {
            delegation,
            call,
            mark,
            rethink,
        });
        self.start_calls().await
    }

    /// Starts the calls whose turn it is, in the model's order: lookups together and at once, a
    /// call with an effect alone and only when the assistant has the floor.
    async fn start_calls(&mut self) -> Result<(), AssistantError> {
        while let Some(next) = self.waiting.front() {
            let lookup = is_read_only(&next.call.name);
            let go = if lookup {
                !self.effect_running
            } else {
                self.has_floor && self.running.is_empty()
            };
            if !go {
                break;
            }
            let new_words = self.new_words();
            let rethink = !lookup && next.rethink;
            let outdated = !lookup
                && (self.interrupted
                    || self.outdated(next.mark)
                    || (rethink && new_words.is_empty()));
            let Some(Waiting {
                delegation, call, ..
            }) = self.waiting.pop_front()
            else {
                break;
            };
            if outdated {
                tracing::info!(tool = %call.name, "tool call dropped: the user went on speaking");
                self.link.answer(&call.call_id, &cancelled())?;
                // The model of this task cannot know what else was said; the voice model does.
                if !self.interrupted && !std::mem::replace(&mut self.told_not_done, true) {
                    self.link.instruct(NOT_DONE)?;
                }
                continue;
            }
            if rethink {
                tracing::info!(tool = %call.name, "tool call to be thought over: the user said more");
                self.link.answer(&call.call_id, &thought_over(&new_words))?;
                let mut known = self.delegations.iter_mut();
                if let Some(d) = known.find(|d| d.id == delegation) {
                    d.told = true;
                }
                continue;
            }
            tracing::info!(tool = %call.name, "assistant tool call");
            if !lookup {
                self.effect_running = true;
                self.touch();
            }
            self.running_ids
                .push((call.call_id.clone(), call.name.clone()));
            let bridge = Arc::clone(self.bridge);
            self.running.push(Box::pin(async move {
                let output = bridge.call(&call.name, &call.arguments).await;
                (call.call_id, output)
            }));
        }
        self.show_tool();
        self.resume_if_answered().await
    }

    fn show_tool(&mut self) {
        let name = self.running_ids.first().map(|(_, name)| name.clone());
        self.s.ui.active_tool(name);
    }

    async fn on_tool_done(&mut self, id: &str, output: &str) -> Result<(), AssistantError> {
        self.progress_at = Instant::now();
        let asked = |(running, name): &(String, String)| running == id && asks_first(name);
        if self.running_ids.iter().any(asked) {
            self.read_back = false;
        }
        self.running_ids.retain(|(running, _)| running != id);
        if self.running_ids.is_empty() {
            self.effect_running = false;
        }
        self.link.answer(id, output)?;
        self.start_calls().await
    }

    /// Lets the model go on once its answer is complete and every call has its output.
    async fn resume_if_answered(&mut self) -> Result<(), AssistantError> {
        if self.resume_due && self.waiting.is_empty() && self.running_ids.is_empty() {
            self.resume_due = false;
            self.starting = true;
            self.link.resume()?;
        }
        Ok(())
    }

    /// The Responses model or a tool is at work.
    fn busy(&self) -> bool {
        self.starting
            || self.resume_due
            || !self.responding.is_empty()
            || !self.waiting.is_empty()
            || !self.running_ids.is_empty()
    }

    /// The Responses model is done, and its answer has not been spoken yet but should be soon.
    fn answer_due(&self, within: Duration) -> bool {
        let said_at = self.burst.as_ref().map(|b| b.at);
        self.backend_done
            .is_some_and(|done| said_at.is_none_or(|said| said <= done) && done.elapsed() < within)
    }

    /// The user's last turn has not been answered, or not completely.
    fn owed(&self) -> bool {
        self.awaiting && (!self.spoke || self.busy() || self.answer_due(ANSWER_GRACE))
    }

    /// What the user has said in the turn being worked on.
    fn new_words(&self) -> String {
        let said = self.user_text.get(self.text_from..).unwrap_or_default();
        said.trim().chars().take(MAX_QUOTE).collect()
    }

    // ---- time -----------------------------------------------------------------------------

    async fn on_tick(&mut self) -> Result<Option<SessionEnd>, AssistantError> {
        let now = Instant::now();
        let most = Duration::from_millis(self.a.max_listen_ms);
        if self.talking_since.is_some_and(|t| now >= t + most) {
            log_vad(&self.vad, "listen limit");
            self.talking_since = None;
            self.vad.reset();
            self.vad_off = true;
            self.floor_at = Some(now);
        }
        let wordless = ms(self.a.vad.end_silence_ms) + NO_MORE_WORDS;
        if self.words
            && self.talking_since.is_some_and(|t| now >= t + wordless)
            && self.text_at.is_some_and(|t| now >= t + wordless)
        {
            log_vad(&self.vad, "no more words");
            // Otherwise the noise would count as the user talking over the reply.
            self.forget_voice(self.text_voice);
            self.talking_since = None;
            self.vad.reset();
            self.floor_at = Some(now);
        }
        // Noise delays neither the work and its time limits nor the end of the conversation.
        let over = self.transcribes && self.turns > 0 && now >= self.listen_until;
        if (self.awaiting || over)
            && self.heard
            && !self.words
            && self.talking_since.is_some_and(|t| now >= t + NO_WORDS)
        {
            log_vad(&self.vad, "no words");
            self.talking_since = None;
            self.vad.reset();
            self.floor_at = Some(now);
        }
        if !self.has_floor && !self.playing && self.floor_at.is_some_and(|at| now >= at) {
            self.take_floor().await?;
        }
        if self.has_floor && !self.waiting.is_empty() {
            self.start_calls().await?;
        }

        let more = self.a.half_duplex
            && self.has_floor
            && self.awaiting
            && (self.busy() || self.answer_due(ANSWER_SOON))
            && self.drained.is_none_or(|at| now < at + BETWEEN_PARTS);
        let quiet = !more && self.burst.as_ref().is_none_or(|b| now >= b.at + REPLY_GAP);
        let stream = &self.s.stream;
        if self.playing && self.out.is_empty() && speaker_empty(&stream.speaker, &*stream.control) {
            let since = *self.drained.get_or_insert(now);
            if quiet {
                self.reply_ended(now).await;
            } else if !more && self.muted && now >= since + MIC_GUARD {
                // The answer to a question may come before the reply counts as over.
                self.vad.reset();
                self.muted = false;
                self.link.mute(false)?;
            }
        } else {
            self.drained = None;
        }
        if self.muted && !self.playing && now >= self.unmute_at {
            self.muted = false;
            self.link.mute(false)?;
        }
        if self.playing {
            return Ok(None);
        }

        if !self.mic_seen && now >= self.started + FIRST_MIC {
            return Err(AssistantError::NoMicrophone);
        }
        // While the user speaks nothing below applies.
        if !self.has_floor && self.heard {
            return Ok(None);
        }
        if !self.awaiting {
            if now < self.listen_until || self.heard || self.vad.in_speech() {
                return Ok(None);
            }
            log_vad(&self.vad, "no speech");
            // Nobody spoke, or the service could not hear: then its complaint is the reason.
            return match self.warning.take() {
                Some(error) => Err(error),
                None => Ok(Some(SessionEnd::Completed)),
            };
        }
        if self.busy() {
            let think = Duration::from_millis(self.a.think_timeout_ms);
            if self.running_ids.is_empty() && now >= self.progress_at + think {
                return Err(AssistantError::Timeout("model"));
            }
            return Ok(None);
        }
        let said_at = self.burst.as_ref().map(|b| b.at);
        if self.spoke {
            let complete = match (self.backend_done, said_at) {
                (Some(done), Some(said)) => said > done || now >= done + ANSWER_GRACE,
                (_, Some(said)) => {
                    // The reply may have been the one to the request before.
                    let settle = if self.added { ANSWER_GRACE } else { SETTLE };
                    // A reply that was held back has arrived long before it was heard.
                    now >= self.reply_end.map_or(said, |end| end.max(said)) + settle
                }
                (_, None) => true,
            };
            return Ok(if complete {
                self.turn_done(now).await?
            } else {
                None
            });
        }
        if self.backend_done.is_some_and(|done| now >= done + UNSPOKEN) {
            // The work is done and the model saw no need to say so.
            return self.turn_done(now).await;
        }
        if now >= self.progress_at + Duration::from_millis(self.a.think_timeout_ms) {
            if self.transcribed {
                return Err(AssistantError::Timeout("model"));
            }
            tracing::info!("the service heard no words and gave no answer");
            return Ok(Some(SessionEnd::Completed));
        }
        Ok(None)
    }

    /// The turn has been answered. Listens for the next one, if there may be one.
    async fn turn_done(&mut self, now: Instant) -> Result<Option<SessionEnd>, AssistantError> {
        self.awaiting = false;
        // It needs no other backend any more.
        self.request.clear();
        // Media starts after the stream closes; no follow-up listen in between.
        if self.s.tools.has_deferred() || self.turns > u32::from(self.a.max_followups) {
            return Ok(Some(SessionEnd::Completed));
        }
        self.listen_again(now);
        let instructions = backend_instructions(self.rt);
        self.link.update_backend(&instructions)?;
        Ok(None)
    }
}

fn ms(ms: u32) -> Duration {
    Duration::from_millis(u64::from(ms))
}

fn reply_too_long() -> AssistantError {
    AssistantError::Protocol("reply too long".into())
}

/// The answer to a call that was not run because the user took the floor back.
fn cancelled() -> String {
    json!({"ok": false, "kind": "cancelled",
        "error": "not done: the user spoke again first. Do not repeat the call: this task is \
                  over, and what he wants now comes as a new one"})
    .to_string()
}

/// The answer to a call that was not run yet because the user has said more meanwhile. It lets the
/// model decide whether that changes anything.
fn thought_over(words: &str) -> String {
    json!({"ok": false, "kind": "user_spoke_again", "user_said": words,
        "error": "not done yet: the user said more before this was started, see user_said. If he \
                  only added something, make this call again now. If he corrected or withdrew the \
                  request, do not. Anything new he wants comes as a separate task"})
    .to_string()
}

/// The answer to a call that was running when the user interrupted.
fn given_up() -> String {
    json!({"ok": false, "kind": "cancelled",
        "error": "interrupted by the user: it may or may not have been done. This task is over"})
    .to_string()
}

/// Appends up to a limit; the rest of an overlong text is not kept.
fn append(text: &mut String, delta: &str) {
    if text.len() + delta.len() <= MAX_TEXT {
        text.push_str(delta);
    }
}
