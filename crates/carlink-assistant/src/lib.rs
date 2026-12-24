//! OpenAI voice assistant: GPT-Live, transcription, Responses tool loop, text-to-speech, MCP tool server and bridge.
//!
//! The assistant turns a steering-wheel voice press into a spoken conversation:
//!
//! 1. [`session`] owns the voice-session state machine: the GPT-Live conversation, and the
//!    pipeline (transcription, Responses, speech) as its fallback.
//! 2. [`openai`] talks to OpenAI: GPT-Live, streaming transcription, the Responses API with function
//!    tools and hosted web search, and text to speech.
//! 3. [`tools`] implements the car tools on the `carlink-core` service traits and serves them
//!    as an in-process MCP server; [`bridge`] is the MCP client that runs the model's calls
//!    with timeouts and truncation.
//! 4. [`budget`] adds up the estimated spend against `assistant.daily_budget_usd`.
//! 5. [`prompt`] builds the instructions with the vehicle state; [`vad`], [`audio`] and
//!    [`schema`] are the pure helpers (end-of-speech detection, resampling and tones,
//!    argument validation).
//!
//! The public entry points are [`Assistant::new`], [`Assistant::run`], [`key_status`] and
//! [`spend()`].
//! Nothing in this crate prints the API key.

pub mod audio;
pub mod bridge;
pub mod budget;
pub mod openai;
pub mod prompt;
pub mod schema;
pub mod session;
pub mod tools;
pub mod vad;

use std::sync::Arc;
use std::time::SystemTime;

use carlink_core::config::assistant::AssistantBackend;
use carlink_core::config::{Config, CurrentConfig};
use carlink_core::event::EventBus;
use carlink_core::services::{
    AppLauncher, MusicPlayer, Navigator, SpeechAudio, Telephony, VideoPlayer,
};
use carlink_core::{ServiceError, Shutdown, ToastLevel, VehicleBus, VoiceTrigger};

pub use crate::budget::spend;

use crate::budget::SpendMeter;
use crate::openai::HostPolicy;
use tokio::sync::mpsc;

/// Errors of the assistant. Each one has a short spoken form ([`AssistantError::spoken`]).
#[derive(Debug, thiserror::Error)]
pub enum AssistantError {
    /// The configuration cannot work (bad URL, bad header value, client build failed).
    #[error("configuration: {0}")]
    Config(String),
    /// No usable API key file.
    #[error("the assistant key is not configured")]
    KeyMissing,
    /// OpenAI rejected the key (401).
    #[error("OpenAI rejected the key")]
    Unauthorized,
    /// The key may not do this (403): a model the project has no access to, or the region. Says
    /// nothing about other requests.
    #[error("OpenAI does not allow this request")]
    Forbidden,
    /// Rate limit or quota (429).
    #[error("OpenAI rate limit or quota reached")]
    RateLimited,
    /// The OpenAI account has no credit left (429 with `insufficient_quota`).
    #[error("the OpenAI account has no credit left")]
    NoCredit,
    /// The estimated spend of the day reached `assistant.daily_budget_usd`.
    #[error("the daily assistant budget is used up")]
    BudgetReached,
    /// A network or HTTP failure. The text never contains the key.
    #[error("network: {0}")]
    Network(String),
    /// Something took too long.
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
    /// The service sent something unexpected.
    #[error("protocol: {0}")]
    Protocol(String),
    /// A URL outside `assistant.allowed_hosts` (or not TLS) was refused.
    #[error("refused: {0}")]
    Blocked(String),
    /// The car opened its audio session but sent no microphone audio.
    #[error("no microphone audio from the car")]
    NoMicrophone,
    /// The car's audio session failed.
    #[error("car audio: {0}")]
    Speech(#[from] ServiceError),
}

impl AssistantError {
    /// What the driver hears.
    pub fn spoken(&self) -> &'static str {
        match self {
            Self::Config(_) | Self::KeyMissing => "The assistant key is not set up.",
            Self::Unauthorized => "The assistant key is not valid.",
            Self::Forbidden => "OpenAI refused the request.",
            Self::RateLimited => "The assistant limit has been reached. Try again later.",
            Self::NoCredit => {
                "The OpenAI account has no credit left. Add credit on platform.openai.com."
            }
            Self::BudgetReached => "The assistant budget for today is used up.",
            Self::Network(_) => "I lost the connection. Please try again.",
            Self::Timeout(_) => "The connection is slow. Please try again.",
            Self::Protocol(_) => "Something went wrong. Please try again.",
            Self::Blocked(_) => "That service is not allowed.",
            Self::NoMicrophone => "The car's microphone sends no sound",
            Self::Speech(_) => "The car audio is not available right now.",
        }
    }
}

/// Everything the assistant uses from the rest of the daemon. All of them are
/// `carlink-core` traits or handles, so this crate compiles without the sibling crates.
#[derive(Clone)]
pub struct AssistantDeps {
    /// Duplex car audio (MainAudio speech stream), implemented by `carlink-airplay`.
    pub speech: Arc<dyn SpeechAudio>,
    /// Navigation, implemented by `carlink-apps`.
    pub navigator: Arc<dyn Navigator>,
    /// Spotify, implemented by `carlink-apps`.
    pub music: Arc<dyn MusicPlayer>,
    /// YouTube, implemented by `carlink-apps`.
    pub video: Arc<dyn VideoPlayer>,
    /// Calls and contacts, implemented by `carlink-phone`.
    pub telephony: Arc<dyn Telephony>,
    /// Screens and apps, implemented by `carlink-apps`.
    pub launcher: Arc<dyn AppLauncher>,
    /// Latest vehicle state, fed by `carlink-vehicle` and the CarPlay link.
    pub vehicle: VehicleBus,
    /// Daemon event bus; assistant state and toasts are published here.
    pub events: EventBus,
}

impl std::fmt::Debug for AssistantDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssistantDeps").finish_non_exhaustive()
    }
}

/// What identifies one version of the key file: its modification time, its length and, where
/// there is one, its inode number. The last two notice a replacement that keeps the time.
type KeyStamp = (SystemTime, u64, u64);

/// The voice assistant service.
#[derive(Debug)]
pub struct Assistant {
    cfg: Arc<Config>,
    /// The same with what the driver has changed since.
    current: CurrentConfig,
    deps: AssistantDeps,
    policy: HostPolicy,
    /// Shared by every runtime, so a changed key file does not forget unsaved totals.
    meter: SpendMeter,
}

impl Assistant {
    /// Never fails for a missing key: the assistant then answers every trigger with a toast.
    pub fn new(cfg: impl Into<CurrentConfig>, deps: AssistantDeps) -> Self {
        let current = cfg.into();
        let cfg = current.get();
        let policy = HostPolicy::from_config(&cfg.assistant);
        let meter = SpendMeter::from_config(&cfg.assistant);
        Self {
            cfg,
            current,
            deps,
            policy,
            meter,
        }
    }

    /// Replaces the host policy. The default ([`HostPolicy::from_config`]) only lets the key
    /// go to `assistant.allowed_hosts` over TLS; this exists for tests and bench set-ups that
    /// run against a loopback mock of the service.
    pub fn with_host_policy(mut self, policy: HostPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Makes sure `runtime` holds a client built from the key file as it is now: builds it when
    /// missing, rebuilds it when the key file changed (which also forgets a rejected key).
    /// On failure `runtime` is left empty and the error is returned.
    fn refresh_runtime(
        &self,
        runtime: &mut Option<session::Runtime>,
        key_stamp: &mut Option<KeyStamp>,
    ) -> Result<(), AssistantError> {
        let stamp = key_stamp_of(&self.cfg);
        if runtime.is_some() && stamp.is_some() && stamp == *key_stamp {
            return Ok(());
        }
        if runtime.is_some() {
            tracing::info!("the assistant key file changed; loading it again");
        }
        *runtime = None;
        let rt = session::Runtime::with_policy(
            self.current.clone(),
            self.deps.clone(),
            self.policy.clone(),
        )?;
        *runtime = Some(rt.metered(self.meter.clone()));
        *key_stamp = stamp;
        Ok(())
    }

    /// Runs the voice-session state machine until shutdown. Each `Activate` starts one
    /// session; the others are handled inside the session.
    ///
    /// The runtime (and with it the key) is built on the first press or prewarm and rebuilt
    /// whenever the key file changes, so a key that is fixed or added later works without a
    /// restart.
    pub async fn run(
        self,
        mut triggers: mpsc::Receiver<VoiceTrigger>,
        mut shutdown: Shutdown,
    ) -> Result<(), AssistantError> {
        let a = &self.cfg.assistant;
        if a.backend == AssistantBackend::Realtime {
            tracing::warn!("assistant.backend = realtime is not implemented; using the pipeline");
            self.deps.events.toast(
                ToastLevel::Warning,
                "The realtime assistant backend is not available; using the pipeline",
            );
        }
        if !a.half_duplex && a.backend != AssistantBackend::Live {
            tracing::warn!(
                "assistant.half_duplex = false only works with the live backend; the microphone stays closed while the assistant speaks"
            );
        }
        let mut runtime: Option<session::Runtime> = None;
        let mut key_stamp: Option<KeyStamp> = None;
        // A press that ended a session or a dictation and asks for the next one.
        let mut pressed: Option<VoiceTrigger> = None;
        loop {
            let trigger = if pressed.is_some() {
                pressed.take()
            } else {
                tokio::select! {
                    _ = shutdown.wait() => break,
                    trigger = triggers.recv() => trigger,
                }
            };
            let Some(trigger) = trigger else { break };
            match trigger {
                VoiceTrigger::Activate => {
                    if !self.cfg.assistant.enabled {
                        self.deps
                            .events
                            .toast(ToastLevel::Info, "The assistant is turned off");
                        continue;
                    }
                    if let Err(e) = self.refresh_runtime(&mut runtime, &mut key_stamp) {
                        tracing::warn!(error = %e, "assistant is not ready");
                        self.deps.events.toast(ToastLevel::Error, e.spoken());
                        continue;
                    }
                    if let Some(rt) = &runtime {
                        pressed = rt.run_session(&mut triggers, &mut shutdown).await;
                    }
                }
                VoiceTrigger::Prewarm => {
                    if !self.cfg.assistant.enabled {
                        continue;
                    }
                    // Also on the first press after boot, when DNS and TLS are cold. A
                    // failure here is silent: the press itself reports it.
                    match self.refresh_runtime(&mut runtime, &mut key_stamp) {
                        Ok(()) => {
                            if let Some(rt) = &runtime {
                                rt.prewarm();
                            }
                        }
                        Err(e) => tracing::debug!(error = %e, "prewarm skipped"),
                    }
                }
                VoiceTrigger::Dictate => {
                    let ready = if self.cfg.assistant.enabled {
                        self.refresh_runtime(&mut runtime, &mut key_stamp)
                            .map_err(|e| e.spoken())
                    } else {
                        Err("The assistant is turned off")
                    };
                    if let Err(reason) = ready {
                        session::dictation_failed(&self.deps.events, reason);
                        continue;
                    }
                    if let Some(rt) = &runtime {
                        pressed = rt
                            .run_dictation(&mut triggers, &mut shutdown)
                            .await
                            .then_some(VoiceTrigger::Activate);
                    }
                }
                VoiceTrigger::DictateStop
                | VoiceTrigger::PrewarmExpired
                | VoiceTrigger::Release { .. }
                | VoiceTrigger::Cancel => {}
            }
        }
        Ok(())
    }
}

/// The stamp of the API key file, used to notice a changed key. The file is looked up where
/// the key is loaded from (`$CREDENTIALS_DIRECTORY`, then `general.secrets_dir`), not in the
/// working directory. `None` when the file cannot be read.
fn key_stamp_of(cfg: &Config) -> Option<KeyStamp> {
    let path = cfg.resolve_secret_path(&cfg.assistant.api_key_file);
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = 0;
    Some((meta.modified().ok()?, meta.len(), inode))
}

/// `"configured (ends in ...)"` with the last four characters of the key, or `None` when the key
/// cannot be read. For `SettingsSnapshot.openai_key`; the key itself is never returned.
pub fn key_status(cfg: &Config) -> Option<String> {
    cfg.load_openai_key().ok().map(|key| key.hint())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_stamp_follows_the_resolved_secret_path() {
        let dir = std::env::temp_dir().join(format!(
            "carlink-assistant-stamp-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut cfg = Config::default();
        cfg.general.secrets_dir = dir.clone();
        // The default name is relative: it must be looked up in the secrets directory.
        assert!(cfg.assistant.api_key_file.is_relative());
        assert_eq!(key_stamp_of(&cfg), None, "no file yet");

        let file = dir.join(&cfg.assistant.api_key_file);
        std::fs::write(&file, "sk-test-AAAAAAAAAAAA").expect("write");
        let first = key_stamp_of(&cfg).expect("stamp of the key file");
        assert_eq!(first.1, 20);

        // A rewrite with another length is a different stamp even within one clock tick.
        std::fs::write(&file, "sk-test-BBBBBBBBBBBBBBBB").expect("rewrite");
        let second = key_stamp_of(&cfg).expect("stamp after the rewrite");
        assert_ne!(first, second);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
