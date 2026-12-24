//! The in-process Spotify Connect device (spec 06 section 2), built on
//! librespot. Only compiled with the cargo feature `librespot`.
//!
//! **Compiled on the development machine, never built for the Pi or run** (its
//! TLS stack needs a C compiler for the target): this module is written against
//! the librespot 0.8.0 sources and must be built and tried on the Pi. The logic
//! that does not touch librespot lives in `spotify_device.rs` and is tested
//! in every build.
//!
//! What it does:
//!
//! - Signs in with librespot's cached reusable credentials
//!   (`<data_dir>/spotify/credentials.json`). Without them it uses the refresh
//!   token of an earlier device sign-in, and without that it waits for
//!   [`ConnectDevice::begin_login`] (browser on the Pi, PKCE, loopback
//!   redirect). Credentials and tokens are never logged.
//! - Appears as a Connect device named `apps.spotify.device_name`, type
//!   automobile, at the configured bitrate.
//! - Plays 44.1 kHz s16 stereo into a `pw-cat --playback --target
//!   <media.media_sink>` child, so no C audio back end is linked.
//! - Reconnects with a growing delay when the session ends.
//!
//! The device runs on its own thread with a single-threaded runtime: the
//! librespot event loop is kept off the daemon's worker threads, and nothing
//! here needs the librespot futures to be `Send`.
//!
//! Known hazard (see the README): librespot 0.8.0 calls `std::process::exit`
//! in a few places (a non-Premium account, internal player state errors, a
//! sink whose `stop` fails). Inside the daemon that ends the whole process.
//! The sink below therefore never reports a failed `stop`.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use carlink_core::apps::{MediaSource, NowPlaying};
use carlink_core::config::Config;
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::shutdown::Shutdown;
use carlink_core::{ServiceError, ServiceResult, ToastLevel, fsutil};
use librespot_connect::{ConnectConfig, Spirc};
use librespot_core::authentication::Credentials;
use librespot_core::cache::Cache;
use librespot_core::config::DeviceType;
use librespot_core::error::ErrorKind;
use librespot_core::{Session, SessionConfig};
use librespot_metadata::audio::{AudioItem, UniqueFields};
use librespot_oauth::OAuthClientBuilder;
use librespot_playback::audio_backend::{Sink, SinkError, SinkResult};
use librespot_playback::config::{Bitrate, PlayerConfig};
use librespot_playback::convert::Converter;
use librespot_playback::decoder::AudioPacket;
use librespot_playback::mixer::softmixer::SoftMixer;
use librespot_playback::mixer::{Mixer, MixerConfig};
use librespot_playback::player::{Player, PlayerEvent};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, Notify, oneshot};
use tokio::task::JoinHandle;

use crate::accounts::{LoginEnd, LoginStarted, SignIn};
use crate::encode::random_token;
use crate::process::ChildEnv;
use crate::spotify::{
    self, CallbackEnd, FAILED_PAGE, LOGIN_TTL, SIGNED_IN_PAGE, code_challenge, code_verifier,
    form_body, parse_token_reply, respond, wait_for_callback,
};
use crate::spotify_device as plan;

/// How long a stopping `pw-cat` gets to play out its buffer before it is killed.
const SINK_DRAIN: Duration = Duration::from_millis(300);

/// How long the Connect event loop gets to say goodbye at shutdown.
const SPIRC_GOODBYE: Duration = Duration::from_secs(3);

/// librespot's sink: PCM into the stdin of a `pw-cat` child.
struct PwCatSink {
    program: PathBuf,
    args: Vec<String>,
    env: ChildEnv,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    bytes: Vec<u8>,
}

impl PwCatSink {
    fn new(program: PathBuf, sink: &str, env: ChildEnv) -> Self {
        Self {
            program,
            args: plan::pw_cat_args(sink),
            env,
            child: None,
            stdin: None,
            bytes: Vec::new(),
        }
    }

    fn spawn(&mut self) -> std::io::Result<()> {
        self.close();
        let mut child = Command::new(&self.program)
            .args(&self.args)
            .envs(self.env.pairs())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        self.stdin = child.stdin.take();
        self.child = Some(child);
        Ok(())
    }

    /// Ends the child: closes its input so it plays out, then makes sure it
    /// is gone. Never fails (a failed `stop` would end the whole process).
    fn close(&mut self) {
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + SINK_DRAIN;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
    }

    fn write_bytes(&mut self) -> std::io::Result<()> {
        match self.stdin.as_mut() {
            Some(pipe) => pipe.write_all(&self.bytes),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "pw-cat is not running",
            )),
        }
    }
}

impl Sink for PwCatSink {
    fn start(&mut self) -> SinkResult<()> {
        self.spawn()
            .map_err(|e| SinkError::ConnectionRefused(format!("pw-cat did not start: {e}")))
    }

    fn stop(&mut self) -> SinkResult<()> {
        self.close();
        Ok(())
    }

    fn write(&mut self, packet: AudioPacket, converter: &mut Converter) -> SinkResult<()> {
        match packet {
            AudioPacket::Samples(samples) => {
                let pcm = converter.f64_to_s16(&samples);
                plan::s16le_into(&pcm, &mut self.bytes);
            }
            // Only with the passthrough decoder, which is not enabled.
            AudioPacket::Raw(raw) => {
                self.bytes.clear();
                self.bytes.extend_from_slice(&raw);
            }
        }
        if self.write_bytes().is_ok() {
            return Ok(());
        }
        // pw-cat went away (PipeWire restart): start it again once and
        // repeat this packet. A second failure pauses the player.
        self.spawn()
            .and_then(|()| self.write_bytes())
            .map_err(|e| SinkError::OnWrite(format!("pw-cat: {e}")))
    }
}

impl Drop for PwCatSink {
    fn drop(&mut self) {
        self.close();
    }
}

#[async_trait::async_trait]
impl SignIn for Arc<ConnectDevice> {
    async fn begin(&self) -> ServiceResult<LoginStarted> {
        self.begin_login().await
    }

    async fn cancel(&self) {
        self.cancel_login().await;
    }

    async fn signed_in(&self) -> bool {
        ConnectDevice::signed_in(self).await
    }
}

/// How one session ended.
enum SessionEnd {
    /// The daemon is stopping.
    Shutdown,
    /// Spotify refused the credentials.
    AuthFailed,
    /// The session ended or could not be set up; try again later.
    Lost,
}

/// The Connect device. Cheap to share.
pub(crate) struct ConnectDevice {
    cfg: Arc<Config>,
    env: ChildEnv,
    events: EventBus,
    http: reqwest::Client,
    /// Credentials from a sign-in that just completed, for the device thread.
    fresh: Mutex<Option<Credentials>>,
    /// Wakes the device thread when `fresh` was filled.
    signed_in: Notify,
    /// The task waiting for the browser, while a sign-in runs.
    login: AsyncMutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for ConnectDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // No credentials in the debug output.
        f.debug_struct("ConnectDevice").finish_non_exhaustive()
    }
}

impl ConnectDevice {
    /// Starts the device on its own thread. It stops when `shutdown` fires.
    pub(crate) fn spawn(
        cfg: Arc<Config>,
        env: ChildEnv,
        events: EventBus,
        http: reqwest::Client,
        shutdown: Shutdown,
    ) -> Arc<Self> {
        let device = Arc::new(Self {
            cfg,
            env,
            events,
            http,
            fresh: Mutex::new(None),
            signed_in: Notify::new(),
            login: AsyncMutex::new(None),
        });
        let runner = Arc::clone(&device);
        let started = std::thread::Builder::new()
            .name("spotify-connect".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(runner.run(shutdown)),
                    Err(e) => tracing::error!(error = %e, "Spotify device runtime did not start"),
                }
            });
        if let Err(e) = started {
            tracing::error!(error = %e, "Spotify device thread did not start");
        }
        device
    }

    fn dir(&self) -> PathBuf {
        plan::state_dir(&self.cfg)
    }

    /// `true` when reusable credentials or a device refresh token are stored.
    pub(crate) async fn signed_in(&self) -> bool {
        let dir = self.dir();
        tokio::task::spawn_blocking(move || {
            plan::credentials_file(&dir).is_file() || plan::refresh_token_file(&dir).is_file()
        })
        .await
        .unwrap_or(false)
    }

    /// The client id librespot signs in with.
    fn client_id() -> String {
        SessionConfig::default().client_id
    }

    /// Starts the device sign-in and returns the authorize URL, to be opened
    /// in the browser on the Pi. A sign-in that is still waiting is cancelled
    /// first.
    pub(crate) async fn begin_login(self: &Arc<Self>) -> ServiceResult<LoginStarted> {
        let mut login = self.login.lock().await;
        if let Some(previous) = login.take() {
            previous.abort();
            let _ = previous.await;
        }
        let listener = TcpListener::bind(("127.0.0.1", plan::DEVICE_LOGIN_PORT))
            .await
            .map_err(|e| ServiceError::Unavailable(format!("callback port busy: {}", e.kind())))?;
        let verifier = code_verifier();
        let state = random_token();
        let redirect = plan::device_redirect_uri();
        let url = spotify::authorize_url_for(
            &self.cfg.apps.spotify.accounts_base,
            &Self::client_id(),
            &redirect,
            plan::DEVICE_SCOPES,
            &code_challenge(&verifier),
            &state,
        );
        let device = Arc::clone(self);
        let (ended, done) = oneshot::channel();
        *login = Some(tokio::spawn(async move {
            let end = match wait_for_callback(listener, plan::DEVICE_LOGIN_PATH, &state, LOGIN_TTL)
                .await
            {
                CallbackEnd::Code(code, stream) => {
                    match device.exchange_code(&code, &verifier, &redirect).await {
                        Ok(()) => {
                            tracing::info!("Spotify device sign-in completed");
                            respond(stream, "200 OK", SIGNED_IN_PAGE).await;
                            LoginEnd::SignedIn
                        }
                        Err(e) => {
                            tracing::warn!(kind = e.kind(), "Spotify device sign-in failed");
                            respond(stream, "502 Bad Gateway", FAILED_PAGE).await;
                            LoginEnd::Failed(e.message().to_string())
                        }
                    }
                }
                CallbackEnd::Refused => {
                    tracing::info!("Spotify device sign-in was refused");
                    LoginEnd::Refused
                }
                CallbackEnd::TimedOut => {
                    tracing::warn!("Spotify device sign-in timed out");
                    LoginEnd::TimedOut
                }
            };
            let _ = ended.send(end);
        }));
        tracing::info!("Spotify device sign-in started; waiting for the browser to return");
        Ok(LoginStarted { url, done })
    }

    /// Stops a sign-in that still waits and frees its port.
    async fn cancel_login(&self) {
        if let Some(waiting) = self.login.lock().await.take() {
            waiting.abort();
            let _ = waiting.await;
        }
    }

    /// Trades the code for tokens, keeps the refresh token on disk and hands
    /// the access token to the device thread.
    async fn exchange_code(&self, code: &str, verifier: &str, redirect: &str) -> ServiceResult<()> {
        let client_id = Self::client_id();
        let body = form_body(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect),
            ("client_id", client_id.as_str()),
            ("code_verifier", verifier),
        ]);
        let url = format!(
            "{}/api/token",
            self.cfg.apps.spotify.accounts_base.trim_end_matches('/')
        );
        let response = self
            .http
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| {
                ServiceError::Unavailable(format!("Spotify sign-in: {}", e.without_url()))
            })?;
        if !response.status().is_success() {
            return Err(ServiceError::denied("Spotify refused the sign-in code"));
        }
        let v: Value = response
            .json()
            .await
            .map_err(|_| ServiceError::backend("Spotify sign-in reply was not JSON"))?;
        let reply = parse_token_reply(&v)
            .ok_or_else(|| ServiceError::backend("Spotify sign-in reply had no token"))?;
        if let Some(refresh) = reply.refresh_token {
            self.save_refresh(refresh).await;
        }
        self.hand_over(Credentials::with_access_token(reply.access_token));
        Ok(())
    }

    fn hand_over(&self, credentials: Credentials) {
        *self.fresh.lock().unwrap_or_else(|p| p.into_inner()) = Some(credentials);
        self.signed_in.notify_one();
    }

    fn take_fresh(&self) -> Option<Credentials> {
        self.fresh.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    async fn save_refresh(&self, token: String) {
        let path = plan::refresh_token_file(&self.dir());
        let written = tokio::task::spawn_blocking(move || {
            fsutil::write_atomic_private(&path, token.as_bytes()).map_err(|e| e.to_string())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        if let Err(e) = written {
            tracing::warn!(error = %e, "could not save the Spotify device refresh token");
            self.events
                .toast(ToastLevel::Warning, spotify::SAVE_FAILED_TOAST);
        }
    }

    /// A new access token from the stored device refresh token, as
    /// credentials. `None` when there is no token or Spotify refuses it.
    async fn credentials_from_refresh(&self) -> Option<Credentials> {
        let path = plan::refresh_token_file(&self.dir());
        let stored = tokio::task::spawn_blocking(move || std::fs::read_to_string(path).ok())
            .await
            .ok()
            .flatten()?;
        let stored = stored.trim();
        if stored.is_empty() {
            return None;
        }
        let client_id = Self::client_id();
        let redirect = plan::device_redirect_uri();
        let scopes: Vec<&str> = plan::DEVICE_SCOPES.split(' ').collect();
        let client = match OAuthClientBuilder::new(&client_id, &redirect, scopes).build() {
            Ok(client) => client,
            Err(e) => {
                tracing::warn!(error = %e, "Spotify device token client could not be built");
                return None;
            }
        };
        match client.refresh_token_async(stored).await {
            Ok(token) => {
                if !token.refresh_token.is_empty() && token.refresh_token != stored {
                    self.save_refresh(token.refresh_token.clone()).await;
                }
                Some(Credentials::with_access_token(token.access_token))
            }
            Err(_) => {
                // The error text may quote the request: keep it out of the log.
                tracing::warn!("Spotify refused the stored device sign-in");
                None
            }
        }
    }

    fn open_cache(&self) -> Option<Cache> {
        let dir = self.dir();
        match Cache::new(Some(dir.clone()), Some(dir), None, None) {
            Ok(cache) => Some(cache),
            Err(e) => {
                tracing::warn!(error = %e, "Spotify device state directory is not usable");
                None
            }
        }
    }

    /// The device loop: find credentials, run a session, reconnect.
    async fn run(self: Arc<Self>, mut shutdown: Shutdown) {
        let mut failures: u32 = 0;
        let mut told_owner = false;
        loop {
            let cache = self.open_cache();
            let mut credentials = self
                .take_fresh()
                .or_else(|| cache.as_ref().and_then(Cache::credentials));
            if credentials.is_none() {
                credentials = self.credentials_from_refresh().await;
            }
            let Some(credentials) = credentials else {
                if !told_owner {
                    told_owner = true;
                    tracing::warn!("the Spotify Connect device has no sign-in");
                    self.events
                        .toast(ToastLevel::Warning, plan::DEVICE_NOT_SIGNED_IN_TOAST);
                }
                tokio::select! {
                    _ = shutdown.wait() => return,
                    _ = self.signed_in.notified() => continue,
                }
            };
            told_owner = false;

            let started = Instant::now();
            let end = self.session(credentials, cache, &mut shutdown).await;
            match end {
                SessionEnd::Shutdown => return,
                SessionEnd::AuthFailed => {
                    // The stored credentials are dead: forget them, so the
                    // next round uses the refresh token or asks the owner.
                    tracing::warn!("Spotify refused the device credentials");
                    let file = plan::credentials_file(&self.dir());
                    let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(file)).await;
                    failures = failures.saturating_add(1);
                }
                SessionEnd::Lost => {
                    if started.elapsed() >= plan::STABLE_SESSION {
                        failures = 1;
                    } else {
                        failures = failures.saturating_add(1);
                    }
                }
            }
            let wait = plan::reconnect_delay(failures);
            tracing::info!(wait_s = wait.as_secs(), "Spotify device reconnects");
            tokio::select! {
                _ = shutdown.wait() => return,
                _ = tokio::time::sleep(wait) => {}
                _ = self.signed_in.notified() => {}
            }
        }
    }

    /// One Connect session, from sign-in to its end.
    async fn session(
        &self,
        credentials: Credentials,
        cache: Option<Cache>,
        shutdown: &mut Shutdown,
    ) -> SessionEnd {
        let spotify_cfg = &self.cfg.apps.spotify;
        let session_config = SessionConfig {
            device_id: plan::device_id(&spotify_cfg.device_name),
            ..SessionConfig::default()
        };
        let session = Session::new(session_config, cache);

        let mixer: Arc<dyn Mixer> = match SoftMixer::open(MixerConfig::default()) {
            Ok(mixer) => Arc::new(mixer),
            Err(e) => {
                tracing::warn!(error = %e, "Spotify device mixer did not open");
                return SessionEnd::Lost;
            }
        };
        let player_config = PlayerConfig {
            bitrate: match plan::bitrate_kbps(spotify_cfg.bitrate_kbps) {
                320 => Bitrate::Bitrate320,
                160 => Bitrate::Bitrate160,
                _ => Bitrate::Bitrate96,
            },
            normalisation: true,
            ..PlayerConfig::default()
        };
        let program = self.cfg.media.pw_cat_path.clone();
        let target = self.cfg.media.media_sink.clone();
        let env = self.env.clone();
        let player = Player::new(
            player_config,
            session.clone(),
            mixer.get_soft_volume(),
            move || Box::new(PwCatSink::new(program, &target, env)) as Box<dyn Sink>,
        );
        let mut player_events = player.get_player_event_channel();

        let connect_config = ConnectConfig {
            name: spotify_cfg.device_name.clone(),
            device_type: DeviceType::Automobile,
            ..ConnectConfig::default()
        };
        let (spirc, spirc_task) =
            match Spirc::new(connect_config, session.clone(), credentials, player, mixer).await {
                Ok(pair) => pair,
                Err(e) => {
                    // Only the kind: the message can carry account details.
                    tracing::warn!(kind = ?e.kind, "Spotify device could not connect");
                    session.shutdown();
                    return match e.kind {
                        ErrorKind::PermissionDenied | ErrorKind::Unauthenticated => {
                            SessionEnd::AuthFailed
                        }
                        _ => SessionEnd::Lost,
                    };
                }
            };
        tracing::info!(device = %spotify_cfg.device_name, "Spotify Connect device is online");

        tokio::pin!(spirc_task);
        let mut current: Option<Box<AudioItem>> = None;
        loop {
            tokio::select! {
                _ = &mut spirc_task => {
                    tracing::warn!("Spotify Connect session ended");
                    session.shutdown();
                    return SessionEnd::Lost;
                }
                _ = shutdown.wait() => {
                    let _ = spirc.shutdown();
                    let _ = tokio::time::timeout(SPIRC_GOODBYE, &mut spirc_task).await;
                    session.shutdown();
                    return SessionEnd::Shutdown;
                }
                event = player_events.recv() => match event {
                    Some(PlayerEvent::TrackChanged { audio_item }) => current = Some(audio_item),
                    Some(PlayerEvent::Playing { position_ms, .. }) => {
                        self.publish(current.as_deref(), position_ms, true);
                    }
                    Some(PlayerEvent::Paused { position_ms, .. }) => {
                        self.publish(current.as_deref(), position_ms, false);
                    }
                    Some(_) => {}
                    None => {
                        session.shutdown();
                        return SessionEnd::Lost;
                    }
                },
            }
        }
    }

    /// Publishes what the device plays, ahead of the next Web API poll.
    fn publish(&self, item: Option<&AudioItem>, position_ms: u32, playing: bool) {
        let Some(item) = item else {
            return;
        };
        let (artist, album) = match &item.unique_fields {
            UniqueFields::Track { artists, album, .. } => {
                let names: Vec<&str> = artists.iter().map(|a| a.name.as_str()).collect();
                (
                    (!names.is_empty()).then(|| names.join(", ")),
                    Some(album.clone()),
                )
            }
            UniqueFields::Local { artists, album, .. } => (artists.clone(), album.clone()),
            UniqueFields::Episode { show_name, .. } => (Some(show_name.clone()), None),
        };
        let now = NowPlaying {
            source: MediaSource::Spotify,
            title: item.name.clone(),
            artist,
            album,
            uri: Some(item.uri.clone()),
            image_url: item.covers.first().map(|c| c.url.clone()),
            duration_ms: Some(u64::from(item.duration_ms)),
            position_ms: Some(u64::from(position_ms)),
            playing,
            volume_pct: None,
            liked: None,
            updated_unix_ms: carlink_core::time::unix_ms(),
        };
        self.events
            .publish(CoreEvent::NowPlaying(Some(Arc::new(now))));
    }
}
