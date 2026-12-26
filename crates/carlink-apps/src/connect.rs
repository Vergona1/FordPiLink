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
//! - Shows up in the Spotify app of a phone on the same Wi-Fi (see
//!   `discovery.rs`). Picking it there signs it in, also when somebody else is
//!   signed in.
//! - Signs in with librespot's reusable credentials
//!   (`<data_dir>/spotify/credentials.json`, mode 0600). Without them it uses
//!   the refresh token of an earlier device sign-in, and without that it waits
//!   for the Spotify app or for [`ConnectDevice::begin_login`] (browser on the
//!   Pi, PKCE, loopback redirect). Credentials and tokens are never logged.
//! - Keeps a new sign-in only after Spotify said that the account is Premium.
//!   librespot ends the process for any other account; a stored one would
//!   do that at every start.
//! - Takes commands from the car screen directly ([`LocalPlayer`]).
//! - Appears as a Connect device named `apps.spotify.device_name`, type
//!   automobile, at the configured bitrate and always at full volume: the knob
//!   of the car sets how loud it is.
//! - Plays 44.1 kHz s16 stereo into a `pw-cat --playback --target
//!   <media.media_sink>` child, so no C audio back end is linked.
//! - Reconnects with a growing delay when the session ends.
//! - Loads the next songs while one plays. When the connection is lost, the player goes on
//!   with them ([`Coast`]); a new session takes the queue back at the start of a song.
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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use carlink_core::apps::{MediaSource, NowPlaying, RepeatMode};
use carlink_core::config::Config;
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::patience::{Patience, Say};
use carlink_core::shutdown::Shutdown;
use carlink_core::{ServiceError, ServiceResult, ToastLevel, fsutil};
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use librespot_connect::{
    ConnectConfig, LoadContextOptions, LoadRequest, LoadRequestOptions, Options, PlayingTrack,
    Spirc, SpircView,
};
use librespot_core::authentication::Credentials;
use librespot_core::config::DeviceType;
use librespot_core::error::ErrorKind;
use librespot_core::{Session, SessionConfig, SpotifyUri};
use librespot_metadata::audio::{AudioItem, UniqueFields};
use librespot_metadata::image::ImageSize;
use librespot_oauth::OAuthClientBuilder;
use librespot_playback::audio_backend::{Sink, SinkError, SinkResult};
use librespot_playback::config::{Bitrate, PlayerConfig};
use librespot_playback::convert::Converter;
use librespot_playback::decoder::AudioPacket;
use librespot_playback::mixer::softmixer::SoftMixer;
use librespot_playback::mixer::{Mixer, MixerConfig, NoOpVolume};
use librespot_playback::player::{LoadedSong, Player, PlayerEvent, PlayerEventChannel};
use librespot_protocol::authentication::AuthenticationType;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot, watch};

use crate::accounts::{LoginEnd, LoginStarted, SignIn};
use crate::discovery;
use crate::encode::random_token;
use crate::process::ChildEnv;
use crate::spotify::{
    self, CallbackEnd, FAILED_PAGE, LOGIN_TTL, Login, SIGNED_IN_PAGE, code_challenge,
    code_verifier, form_body, parse_token_reply, respond, wait_for_callback,
};
use crate::spotify_catalog::SessionCatalog;
use crate::spotify_device as plan;
use crate::spotify_local::{
    Coast, Elsewhere, Loaded, LocalCommand, LocalPlayer, Playback, PlayedList, Stock,
};
use crate::spotify_pages::{Catalog, PLAYING_COVER, TrackRecord, best_picture};
use crate::spotify_pictures::picture_address;

/// How long a stopping `pw-cat` gets to play out its buffer before it is killed.
const SINK_DRAIN: Duration = Duration::from_millis(300);

/// How often a new sign-in is checked until it can be stored.
const PROOF_POLL: Duration = Duration::from_secs(1);

/// How many songs are loaded after the one that plays. They lie in memory (`/tmp`), about
/// 2.4 MB a minute at the best quality.
const AHEAD: usize = 6;

/// How long a song plays before the next ones are loaded: not for every one that is skipped.
const AHEAD_AFTER_MS: u64 = 8_000;

/// How often the loading ahead is looked after.
const CARE: Duration = Duration::from_secs(5);

/// How long a new session may take to start the next song after the connection was lost.
const ADOPT_WAIT: Duration = Duration::from_secs(6);

/// How long the Connect event loop gets to say goodbye at shutdown.
const SPIRC_GOODBYE: Duration = Duration::from_secs(3);

/// How long Spotify may take to answer a token request.
const TOKEN_BUDGET: Duration = Duration::from_secs(20);

/// Longest wait for a connection to Spotify.
const CONNECT_BUDGET: Duration = Duration::from_secs(40);

/// What the stored refresh token gave.
enum Refreshed {
    Credentials(Credentials),
    /// There is no token, or Spotify refused it.
    SignedOut,
    /// Spotify did not answer; the token may still be good.
    TryAgain,
}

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

    async fn give_address(&self, address: &str) -> ServiceResult<()> {
        let state = {
            let login = self.login.lock().await;
            login.as_ref().and_then(Login::waiting_state)
        };
        spotify::give_callback(&plan::device_redirect_uri(), state, address).await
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
    /// Somebody signed in anew.
    Replaced,
}

/// What was looked up about the playing song.
enum Learned {
    Track(Option<TrackRecord>),
    Liked(String, Option<bool>),
}

/// A sign-in that just happened and is not stored yet.
struct Fresh {
    credentials: Credentials,
    /// Refresh token of a sign-in in the browser on the Pi.
    refresh: Option<String>,
}

/// Without Spotify for longer than this it is worth a warning.
const NETWORK_PATIENCE: Duration = Duration::from_secs(120);

/// The Connect device. Cheap to share.
pub(crate) struct ConnectDevice {
    cfg: Arc<Config>,
    env: ChildEnv,
    events: EventBus,
    http: reqwest::Client,
    /// A sign-in that just completed, for the device thread.
    fresh: Mutex<Option<Fresh>>,
    /// Whether a sign-in is stored. Sent for every sign-in and refusal.
    stored: watch::Sender<bool>,
    /// The network may come long after the daemon.
    patience: Mutex<Patience>,
    /// The running Connect session.
    spirc: Mutex<Option<Spirc>>,
    /// Looks things up through the running session.
    catalog: Mutex<Option<Arc<SessionCatalog>>>,
    /// Outlives a session that lost its connection.
    player: Mutex<Option<Arc<Player>>>,
    /// Gives the events of a new player to whoever follows them.
    players: mpsc::UnboundedSender<PlayerEventChannel>,
    /// The player itself ended.
    broken: Notify,
    /// Set from the loss of the connection until Spotify has the queue again.
    coast: Mutex<Option<Coast>>,
    /// A new session was asked to go on, and with what if it does not.
    adopting: Mutex<Option<(Instant, Coast)>>,
    /// The song is over and no other one came yet.
    ended: AtomicBool,
    /// The last play request that was over.
    over: AtomicU64,
    /// The play request the player is at.
    request: AtomicU64,
    /// What the player has loaded.
    playback: Mutex<Playback>,
    /// Whether it plays.
    playing: watch::Sender<bool>,
    /// Wakes the device thread when `fresh` was filled.
    signed_in: Notify,
    /// The owner wants a new connection.
    anew: Notify,
    /// The task waiting for the browser, while a sign-in runs.
    login: AsyncMutex<Option<Login>>,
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
        let dir = plan::state_dir(&cfg);
        let stored =
            plan::credentials_file(&dir).is_file() || plan::refresh_token_file(&dir).is_file();
        let (players, new_players) = mpsc::unbounded_channel();
        let device = Arc::new(Self {
            player: Mutex::new(None),
            players,
            broken: Notify::new(),
            coast: Mutex::new(None),
            adopting: Mutex::new(None),
            ended: AtomicBool::new(false),
            over: AtomicU64::new(u64::MAX),
            request: AtomicU64::new(u64::MAX),
            stored: watch::channel(stored).0,
            patience: Mutex::new(Patience::new(NETWORK_PATIENCE)),
            spirc: Mutex::new(None),
            catalog: Mutex::new(None),
            playback: Mutex::default(),
            playing: watch::channel(false).0,
            cfg,
            env,
            events,
            http,
            fresh: Mutex::new(None),
            signed_in: Notify::new(),
            anew: Notify::new(),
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
                    Ok(runtime) => runtime.block_on(async {
                        let name = runner.cfg.apps.spotify.device_name.clone();
                        tokio::join!(
                            Arc::clone(&runner).run(shutdown.clone()),
                            runner.follow_player(new_players, shutdown.clone()),
                            discovery::run(&name, |c| runner.picked(c), shutdown),
                        );
                    }),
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

    /// `true` when a sign-in is stored or was just completed.
    pub(crate) async fn signed_in(&self) -> bool {
        *self.stored.borrow() || lock(&self.fresh).is_some()
    }

    /// Whether a sign-in is stored, sent again for every sign-in and refusal.
    pub(crate) fn stored(&self) -> watch::Receiver<bool> {
        self.stored.subscribe()
    }

    /// The owner of a phone picked the car in the Spotify app.
    fn picked(&self, credentials: Credentials) {
        self.hand_over(Fresh {
            credentials,
            refresh: None,
        });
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
            previous.task.abort();
            let _ = previous.task.await;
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
        let expected = state.clone();
        let task = tokio::spawn(async move {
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
        });
        *login = Some(Login {
            task,
            state: expected,
        });
        tracing::info!("Spotify device sign-in started; waiting for the browser to return");
        Ok(LoginStarted { url, done })
    }

    /// Stops a sign-in that still waits and frees its port.
    async fn cancel_login(&self) {
        if let Some(waiting) = self.login.lock().await.take() {
            waiting.task.abort();
            let _ = waiting.task.await;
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
        self.hand_over(Fresh {
            credentials: Credentials::with_access_token(reply.access_token),
            refresh: reply.refresh_token,
        });
        Ok(())
    }

    fn hand_over(&self, fresh: Fresh) {
        *lock(&self.fresh) = Some(fresh);
        self.signed_in.notify_one();
    }

    /// Reads the stored reusable credentials.
    async fn load_credentials(&self) -> Option<Credentials> {
        let file = plan::credentials_file(&self.dir());
        let bytes = tokio::task::spawn_blocking(move || fsutil::read_optional(&file).ok())
            .await
            .ok()
            .flatten()
            .flatten()?;
        serde_json::from_slice(&bytes)
            .inspect_err(|_| tracing::warn!("the stored Spotify credentials are damaged"))
            .ok()
    }

    /// Stores the sign-in of a session, and what came with a new one.
    async fn keep(&self, session: &Session, fresh: Option<Option<String>>) {
        let credentials = Credentials {
            username: Some(session.username()),
            auth_type: AuthenticationType::AUTHENTICATION_STORED_SPOTIFY_CREDENTIALS,
            auth_data: session.auth_data(),
        };
        if fresh.is_none() && self.load_credentials().await.as_ref() == Some(&credentials) {
            return;
        }
        let dir = self.dir();
        let written = tokio::task::spawn_blocking(move || {
            let bytes = serde_json::to_vec(&credentials).map_err(|e| e.to_string())?;
            fsutil::write_atomic_private(&plan::credentials_file(&dir), &bytes)
                .map_err(|e| e.to_string())?;
            if fresh == Some(None) {
                // The refresh token belongs to whoever was signed in before.
                let _ = std::fs::remove_file(plan::refresh_token_file(&dir));
            }
            Ok::<_, String>(fresh.flatten())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        match written {
            Ok(refresh) => {
                if let Some(refresh) = refresh {
                    self.save_refresh(refresh).await;
                }
                tracing::info!("the Spotify sign-in of the player is stored");
                self.stored.send_replace(true);
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not store the Spotify sign-in of the player");
                self.events
                    .toast(ToastLevel::Warning, spotify::SAVE_FAILED_TOAST);
            }
        }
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
    /// credentials.
    async fn credentials_from_refresh(&self) -> Refreshed {
        let path = plan::refresh_token_file(&self.dir());
        let stored = tokio::task::spawn_blocking(move || std::fs::read_to_string(path).ok())
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        let stored = stored.trim();
        if stored.is_empty() {
            return Refreshed::SignedOut;
        }
        let client_id = Self::client_id();
        let redirect = plan::device_redirect_uri();
        let scopes: Vec<&str> = plan::DEVICE_SCOPES.split(' ').collect();
        let client = match OAuthClientBuilder::new(&client_id, &redirect, scopes).build() {
            Ok(client) => client,
            Err(e) => {
                tracing::warn!(error = %e, "Spotify device token client could not be built");
                return Refreshed::SignedOut;
            }
        };
        let answer = tokio::time::timeout(TOKEN_BUDGET, client.refresh_token_async(stored)).await;
        match answer {
            Ok(Ok(token)) => {
                if !token.refresh_token.is_empty() && token.refresh_token != stored {
                    self.save_refresh(token.refresh_token.clone()).await;
                }
                Refreshed::Credentials(Credentials::with_access_token(token.access_token))
            }
            // The error text may quote the request: keep it out of the log.
            Ok(Err(e)) if plan::sign_in_is_void(&e.to_string()) => {
                tracing::warn!("Spotify refused the stored device sign-in");
                Refreshed::SignedOut
            }
            Ok(Err(_)) | Err(_) => {
                match lock(&self.patience).failed(false) {
                    Say::Info => tracing::info!("Spotify cannot be asked about the sign-in yet"),
                    Say::Warn => {
                        tracing::warn!(
                            "Spotify could not be asked about the stored device sign-in"
                        );
                    }
                    Say::Quiet => tracing::debug!("Spotify still cannot be asked"),
                }
                Refreshed::TryAgain
            }
        }
    }

    /// Marks that a new sign-in is being tried, or that this is over. Returns
    /// whether the mark was there.
    async fn mark_trying(&self, on: bool) -> bool {
        let dir = self.dir();
        tokio::task::spawn_blocking(move || {
            let file = plan::trying_file(&dir);
            if on {
                fsutil::write_atomic_private(&file, b"").is_ok()
            } else {
                std::fs::remove_file(file).is_ok()
            }
        })
        .await
        .unwrap_or(false)
    }

    /// The device loop: find credentials, run a session, reconnect.
    async fn run(self: Arc<Self>, mut shutdown: Shutdown) {
        if self.mark_trying(false).await {
            tracing::warn!("the last Spotify sign-in ended the daemon; it was not stored");
            self.events
                .toast(ToastLevel::Warning, plan::NOT_PREMIUM_TOAST);
        }
        let mut failures: u32 = 0;
        let mut told_owner = false;
        loop {
            let fresh = lock(&self.fresh).take();
            let (mut credentials, refresh) = match fresh {
                Some(fresh) => (Some(fresh.credentials), Some(fresh.refresh)),
                None => (self.load_credentials().await, None),
            };
            let mut try_again = false;
            if credentials.is_none() {
                match self.credentials_from_refresh().await {
                    Refreshed::Credentials(new) => credentials = Some(new),
                    Refreshed::SignedOut => {}
                    Refreshed::TryAgain => try_again = true,
                }
            }
            let Some(credentials) = credentials else {
                if try_again {
                    failures = failures.saturating_add(1);
                } else if !told_owner {
                    told_owner = true;
                    tracing::warn!("the Spotify Connect device has no sign-in");
                    let name = &self.cfg.apps.spotify.device_name;
                    self.events
                        .toast(ToastLevel::Info, plan::not_signed_in_toast(name));
                }
                tokio::select! {
                    _ = shutdown.wait() => return,
                    _ = self.signed_in.notified() => continue,
                    _ = self.anew.notified() => continue,
                    _ = tokio::time::sleep(plan::network_delay(failures)), if try_again => continue,
                    _ = self.events.internet_back(), if try_again => {
                        failures = 0;
                        continue;
                    }
                }
            };
            told_owner = false;

            let started = Instant::now();
            let new = refresh.is_some();
            let mut again = None;
            if let Some(refresh) = &refresh {
                self.mark_trying(true).await;
                again = Some(Fresh {
                    credentials: credentials.clone(),
                    refresh: refresh.clone(),
                });
            }
            let end = self.session(credentials, refresh, &mut shutdown).await;
            *lock(&self.catalog) = None;
            self.session_over(matches!(end, SessionEnd::Lost));
            // The mark is still there when the sign-in was not stored yet.
            let unproven = new && self.mark_trying(false).await;
            let lost = matches!(end, SessionEnd::Lost);
            match end {
                SessionEnd::Shutdown => return,
                SessionEnd::Replaced => {
                    failures = 0;
                    continue;
                }
                SessionEnd::AuthFailed if new => {
                    // Says nothing about the sign-in that is stored.
                    tracing::warn!("Spotify refused the new device sign-in");
                    let stored = *self.stored.borrow();
                    self.stored.send_replace(stored);
                    failures = failures.saturating_add(1);
                }
                SessionEnd::AuthFailed => {
                    // The stored credentials are dead: forget them, so the
                    // next round uses the refresh token or asks the owner.
                    tracing::warn!("Spotify refused the device credentials");
                    let dir = self.dir();
                    let left = tokio::task::spawn_blocking(move || {
                        // Credentials made from the refresh token leave no
                        // file: then the token itself leads nowhere.
                        if std::fs::remove_file(plan::credentials_file(&dir)).is_err() {
                            let _ = std::fs::remove_file(plan::refresh_token_file(&dir));
                        }
                        plan::refresh_token_file(&dir).is_file()
                    })
                    .await
                    .unwrap_or(false);
                    self.stored.send_replace(left);
                    failures = failures.saturating_add(1);
                }
                SessionEnd::Lost => {
                    if unproven && let Some(again) = again {
                        // The network failed, not the sign-in: try it again,
                        // unless there is a newer one.
                        lock(&self.fresh).get_or_insert(again);
                    }
                    if started.elapsed() >= plan::STABLE_SESSION {
                        failures = 1;
                    } else {
                        failures = failures.saturating_add(1);
                    }
                }
            }
            let wait = match lost {
                true => plan::network_delay(failures),
                false => plan::reconnect_delay(failures),
            };
            tracing::info!(wait_s = wait.as_secs(), "Spotify device reconnects");
            tokio::select! {
                _ = shutdown.wait() => return,
                _ = tokio::time::sleep(wait) => {}
                _ = self.signed_in.notified() => {}
                _ = self.anew.notified() => {}
                // Not up to a minute later: the music is to go on with the Wi-Fi.
                _ = self.events.internet_back() => failures = 0,
            }
        }
    }

    /// One Connect session, from sign-in to its end. `fresh` is there for a
    /// sign-in that is not stored yet, with its refresh token.
    async fn session(
        &self,
        credentials: Credentials,
        fresh: Option<Option<String>>,
        shutdown: &mut Shutdown,
    ) -> SessionEnd {
        let spotify_cfg = &self.cfg.apps.spotify;
        let session_config = SessionConfig {
            device_id: plan::device_id(&spotify_cfg.device_name),
            ..SessionConfig::default()
        };
        let session = Session::new(session_config, None);

        let mixer: Arc<dyn Mixer> = match SoftMixer::open(MixerConfig::default()) {
            Ok(mixer) => Arc::new(mixer),
            Err(e) => {
                tracing::warn!(error = %e, "Spotify device mixer did not open");
                return SessionEnd::Lost;
            }
        };
        let player = self.player_for(&session);

        let connect_config = ConnectConfig {
            name: spotify_cfg.device_name.clone(),
            device_type: DeviceType::Automobile,
            initial_volume: u16::MAX,
            disable_volume: true,
            // What still plays here is newer than what Spotify remembers.
            wait_for_command: lock(&self.coast).is_some(),
            ..ConnectConfig::default()
        };
        // A network without internet may swallow the connection for minutes.
        let connecting = Spirc::new(connect_config, session.clone(), credentials, player, mixer);
        let Ok(connected) = tokio::time::timeout(CONNECT_BUDGET, connecting).await else {
            if let Say::Warn = lock(&self.patience).failed(false) {
                tracing::warn!("Spotify does not answer");
            }
            session.shutdown();
            return SessionEnd::Lost;
        };
        let (spirc, spirc_task) = match connected {
            Ok(pair) => pair,
            Err(e) => {
                // Only the kind: the message can carry account details.
                let kind = e.kind;
                let refused = matches!(
                    kind,
                    ErrorKind::PermissionDenied | ErrorKind::Unauthenticated
                );
                let say = lock(&self.patience).failed(false);
                match say {
                    _ if refused => tracing::warn!(?kind, "Spotify device could not connect"),
                    Say::Info => tracing::info!(?kind, "Spotify device cannot connect yet"),
                    Say::Warn => tracing::warn!(?kind, "Spotify device could not connect"),
                    Say::Quiet => tracing::debug!(?kind, "Spotify device still cannot connect"),
                }
                session.shutdown();
                return match e.kind {
                    ErrorKind::PermissionDenied | ErrorKind::Unauthenticated => {
                        SessionEnd::AuthFailed
                    }
                    _ => SessionEnd::Lost,
                };
            }
        };
        lock(&self.patience).over();
        tracing::info!(device = %spotify_cfg.device_name, "Spotify Connect device is online");
        *lock(&self.spirc) = Some(spirc);
        *lock(&self.catalog) = Some(Arc::new(SessionCatalog::new(session.clone())));

        tokio::pin!(spirc_task);
        let mut to_keep = Some(fresh);
        let mut proof = tokio::time::interval(PROOF_POLL);
        loop {
            tokio::select! {
                _ = proof.tick(), if to_keep.is_some() => {
                    // librespot sets this after it accepted the account.
                    if session.get_user_attribute("type").as_deref() == Some("premium")
                        && let Some(fresh) = to_keep.take()
                    {
                        let new = fresh.is_some();
                        self.keep(&session, fresh).await;
                        if new {
                            self.mark_trying(false).await;
                        }
                    }
                }
                _ = self.signed_in.notified() => {
                    if lock(&self.fresh).is_none() {
                        // The signal of the sign-in that this session uses.
                        continue;
                    }
                    let same = lock(&self.fresh).as_ref().is_some_and(|f| {
                        f.refresh.is_none() && f.credentials.username == Some(session.username())
                    });
                    if same {
                        // Picked again by the same person: the music goes on.
                        lock(&self.fresh).take();
                        continue;
                    }
                    self.say_goodbye();
                    let _ = tokio::time::timeout(SPIRC_GOODBYE, &mut spirc_task).await;
                    session.shutdown();
                    return SessionEnd::Replaced;
                }
                // The goodbye was said by `restart`.
                _ = self.anew.notified() => {
                    let _ = tokio::time::timeout(SPIRC_GOODBYE, &mut spirc_task).await;
                    session.shutdown();
                    return SessionEnd::Replaced;
                }
                _ = &mut spirc_task => {
                    tracing::warn!("Spotify Connect session ended");
                    session.shutdown();
                    return SessionEnd::Lost;
                }
                _ = shutdown.wait() => {
                    self.say_goodbye();
                    let _ = tokio::time::timeout(SPIRC_GOODBYE, &mut spirc_task).await;
                    session.shutdown();
                    return SessionEnd::Shutdown;
                }
                _ = self.broken.notified() => {
                    session.shutdown();
                    return SessionEnd::Lost;
                }
            }
        }
    }

    /// The player for a new session. One that still has music goes on with it.
    fn player_for(&self, session: &Session) -> Arc<Player> {
        let mut kept = lock(&self.player);
        if let Some(player) = kept.as_ref().filter(|p| !p.is_invalid()) {
            player.set_session(session.clone());
            return Arc::clone(player);
        }
        let config = PlayerConfig {
            bitrate: match plan::bitrate_kbps(self.cfg.apps.spotify.bitrate_kbps) {
                320 => Bitrate::Bitrate320,
                160 => Bitrate::Bitrate160,
                _ => Bitrate::Bitrate96,
            },
            normalisation: false,
            ..PlayerConfig::default()
        };
        let program = self.cfg.media.pw_cat_path.clone();
        let target = self.cfg.media.media_sink.clone();
        let env = self.env.clone();
        let player = Player::new(
            config,
            session.clone(),
            // Always full: the volume knob of the car is the one that counts.
            Box::new(NoOpVolume),
            move || Box::new(PwCatSink::new(program, &target, env)) as Box<dyn Sink>,
        );
        let _ = self.players.send(player.get_player_event_channel());
        *kept = Some(Arc::clone(&player));
        player
    }

    /// The session ended. What is loaded plays on when only the connection was `lost`.
    fn session_over(&self, lost: bool) {
        let view = lock(&self.spirc).take().map(|spirc| spirc.view());
        let loaded = lock(&self.playback).now().is_some();
        let healthy = lock(&self.player).as_ref().is_some_and(|p| !p.is_invalid());
        if lost && loaded && healthy {
            // The new session had no time to take the queue.
            let back = lock(&self.adopting).take().map(|(_, coast)| coast);
            let mut coast = lock(&self.coast);
            if coast.is_none() {
                let active = view.filter(|view| view.active);
                *coast = back.or(active.map(|view| Coast::new(view.context_uri, view.next)));
            }
            let coasts = coast.is_some();
            let dry = coast.as_ref().is_some_and(|coast| coast.dry);
            drop(coast);
            if coasts {
                tracing::info!("Spotify lost its connection; what is loaded plays on");
                // Each try to connect ends here: what is over stays over.
                if self.ended.load(Ordering::SeqCst) && !dry {
                    self.advance(None);
                }
                return;
            }
        }
        *lock(&self.adopting) = None;
        let player = lock(&self.player).take();
        if let Some(player) = player {
            player.stop();
            // Its end waits for what it still loads, and without a network that can take
            // minutes. The next session must not wait for it.
            let end = std::thread::Builder::new().name("spotify-player-end".into());
            if let Err(e) = end.spawn(move || drop(player)) {
                tracing::debug!(error = %e, "the old Spotify player ended at once");
            }
        }
        self.stopped();
    }

    /// Follows the player, whatever becomes of the sessions.
    async fn follow_player(
        &self,
        mut players: mpsc::UnboundedReceiver<PlayerEventChannel>,
        mut shutdown: Shutdown,
    ) {
        // The other end is gone until there is a player.
        let mut events = mpsc::unbounded_channel().1;
        let mut open = false;
        let mut lookups: FuturesUnordered<BoxFuture<'static, Learned>> = FuturesUnordered::new();
        let mut care = tokio::time::interval(CARE);
        care.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.wait() => return,
                Some(new) = players.recv() => (events, open) = (new, true),
                _ = care.tick() => self.look_after(),
                Some(found) = lookups.next(), if !lookups.is_empty() => {
                    let now = {
                        let mut state = lock(&self.playback);
                        match found {
                            Learned::Track(track) => track.and_then(|t| state.learned(&t)),
                            Learned::Liked(uri, liked) => {
                                liked.and_then(|liked| state.liked(&uri, liked))
                            }
                        }
                    };
                    if let Some(now) = now {
                        self.events
                            .publish(CoreEvent::NowPlaying(Some(Arc::new(now))));
                    }
                }
                event = events.recv(), if open => {
                    let Some(event) = event else {
                        open = false;
                        if lock(&self.player).as_ref().is_some_and(|p| p.is_invalid()) {
                            self.broken.notify_one();
                        }
                        continue;
                    };
                    let catalog = lock(&self.catalog).clone();
                    if let PlayerEvent::TrackChanged { audio_item } = &event
                        && audio_item.uri.starts_with("spotify:track:")
                        && let Some(catalog) = catalog
                    {
                        let (also, uri) = (Arc::clone(&catalog), audio_item.uri.clone());
                        let song = uri.clone();
                        lookups.push(Box::pin(async move {
                            Learned::Track(catalog.playing_track(uri).await)
                        }));
                        lookups.push(Box::pin(async move {
                            let liked = also.is_saved(&song).await;
                            Learned::Liked(song, liked)
                        }));
                    }
                    self.on_player(event);
                }
            }
        }
    }

    /// Loads the next songs, and sees that music goes on after a new connection.
    fn look_after(&self) {
        let late = {
            let mut adopting = lock(&self.adopting);
            let late = |(at, _): &mut (Instant, Coast)| at.elapsed() >= ADOPT_WAIT;
            adopting.take_if(late).map(|(_, coast)| coast)
        };
        if let Some(coast) = late {
            // It answered at first and then did not. What is loaded goes on.
            *lock(&self.coast) = Some(coast);
            if self.ended.load(Ordering::SeqCst) {
                self.advance(None);
            } else if let Some(player) = lock(&self.player).as_ref() {
                // It was paused in the middle of a song.
                player.play();
            }
            return;
        }
        let Some(view) = lock(&self.spirc).as_ref().map(Spirc::view) else {
            return;
        };
        self.settle(&view);
        let plays = lock(&self.playback).now().is_some_and(|now| {
            now.playing && now.position_ms.is_some_and(|at| at >= AHEAD_AFTER_MS)
        });
        if !view.active || !plays || lock(&self.coast).is_some() {
            return;
        }
        let stock = self.stock();
        let mut next = view.next;
        next.truncate(AHEAD);
        if next.iter().all(|uri| stock.has(uri)) {
            return;
        }
        let next = next.iter().filter_map(|uri| SpotifyUri::from_uri(uri).ok());
        if let Some(player) = lock(&self.player).as_ref() {
            player.preload_ahead(next.collect());
        }
    }

    /// Forgets the old queue once the player follows Spotify again: also when the phone
    /// started other music here, which does not come by [`Self::send_coasting`].
    fn settle(&self, view: &SpircView) {
        let at = self.request.load(Ordering::SeqCst);
        if view.active && view.play_request_id.is_some_and(|own| own >= at) {
            *lock(&self.coast) = None;
        }
    }

    /// Goes to the next song after the connection was lost: through a new session if there
    /// is one, else with what is loaded. The caller holds no lock but that of `spirc`.
    fn advance(&self, spirc: Option<&Spirc>) {
        let stock = self.stock();
        let mut held = lock(&self.coast);
        let Some(coast) = held.as_mut() else {
            return;
        };
        if let Some(spirc) = spirc
            && let Some(uri) = coast.following().cloned()
        {
            let context = coast.context.clone();
            let kept = held.take().unwrap_or_default();
            drop(held);
            *lock(&self.adopting) = Some((Instant::now(), kept));
            self.adopt(spirc, context, uri, 0);
            return;
        }
        let next = coast.advance(&stock);
        let torn = stock.playing.filter(|song| next.is_none() && !song.whole);
        if let Some(song) = &torn {
            // It broke off in the middle, and is heard from its start later.
            coast.first(song.uri.clone());
        }
        drop(held);
        if torn.is_some()
            && let Some(player) = lock(&self.player).as_ref()
        {
            player.pause();
        }
        match next.and_then(|uri| SpotifyUri::from_uri(&uri).ok()) {
            Some(uri) => {
                if let Some(player) = lock(&self.player).as_ref() {
                    player.load(uri, true, 0);
                }
            }
            None => self.ran_dry(),
        }
    }

    /// Gives the queue back to Spotify, at this song.
    fn adopt(&self, spirc: &Spirc, context: Option<String>, uri: String, position_ms: u32) {
        tracing::info!("Spotify is connected again and goes on");
        let loaded = match context {
            Some(context) => self.load(spirc, &context, Some(uri), position_ms),
            None => self.load(spirc, &uri, None, position_ms),
        };
        if let Err(e) = loaded {
            tracing::debug!(kind = ?e.kind, "the new session did not take the queue");
        }
    }

    /// Nothing more is loaded. The last song stays on the screen, at its end.
    fn ran_dry(&self) {
        tracing::info!("the loaded songs are over");
        let now = {
            let mut state = lock(&self.playback);
            let end = state.now().and_then(|now| now.duration_ms).unwrap_or(0);
            state.moved(u32::try_from(end).unwrap_or(0), false)
        };
        if let Some(now) = now {
            self.events
                .publish(CoreEvent::NowPlaying(Some(Arc::new(now))));
        }
        self.set_playing(false);
    }

    /// Does what it can without Spotify, or with a session that does not have the queue yet.
    /// `None` for what only a session can do.
    fn send_coasting(
        &self,
        spirc: Option<&Spirc>,
        command: &LocalCommand,
    ) -> Option<ServiceResult<()>> {
        if let Some(spirc) = spirc {
            self.settle(&spirc.view());
        }
        if matches!(command, LocalCommand::Pause)
            && let Some((_, mut coast)) = lock(&self.adopting).take()
        {
            // Without this the music would start after the pause, when Spotify is late.
            coast.pause(self.ended.load(Ordering::SeqCst));
            *lock(&self.coast) = Some(coast);
            return None;
        }
        let player = lock(&self.player).clone()?;
        let (dry, context) = {
            let held = lock(&self.coast);
            let coast = held.as_ref()?;
            (coast.dry, coast.context.clone())
        };
        let over = || ServiceError::unavailable("No internet, and nothing more is loaded");
        match command {
            LocalCommand::Resume if dry => {
                if spirc.is_none() {
                    return Some(Err(over()));
                }
                self.advance(spirc);
            }
            LocalCommand::Resume => {
                let now = lock(&self.playback).now().filter(|now| !now.playing);
                let at = now.and_then(|now| Some((now.uri?, now.position_ms.unwrap_or(0))));
                match (spirc, at) {
                    // Silent anyway: the best moment.
                    (Some(spirc), Some((uri, at))) => {
                        let coast = lock(&self.coast).take().unwrap_or_default();
                        *lock(&self.adopting) = Some((Instant::now(), coast));
                        self.adopt(spirc, context, uri, u32::try_from(at).unwrap_or(0));
                    }
                    _ => player.play(),
                }
            }
            LocalCommand::Pause => player.pause(),
            LocalCommand::Seek(ms) => player.seek(*ms),
            LocalCommand::Previous => player.seek(0),
            LocalCommand::Next if spirc.is_none() && !self.stock().goes_on() => {
                return Some(Err(over()));
            }
            LocalCommand::Next => self.advance(spirc),
            _ if spirc.is_none() => return Some(Err(over())),
            LocalCommand::Shuffle(_) | LocalCommand::Repeat(_) | LocalCommand::Volume(_) => {
                return Some(Err(ServiceError::unavailable(
                    "Spotify can do that from the next song on",
                )));
            }
            // Other music: the old queue is over.
            _ => {
                *lock(&self.coast) = None;
                return None;
            }
        }
        Some(Ok(()))
    }

    fn say_goodbye(&self) {
        if let Some(spirc) = lock(&self.spirc).as_ref() {
            let _ = spirc.shutdown();
        }
    }

    /// Follows the player and publishes what changed, ahead of the next Web
    /// API poll and also without one.
    fn on_player(&self, event: PlayerEvent) {
        match &event {
            PlayerEvent::PlayRequestIdChanged { play_request_id } => {
                self.request.store(*play_request_id, Ordering::SeqCst);
            }
            // A song for later that cannot be had stops nothing.
            PlayerEvent::Unavailable { .. } if self.stock().playing.is_some() => {}
            PlayerEvent::EndOfTrack {
                play_request_id, ..
            }
            | PlayerEvent::Unavailable {
                play_request_id, ..
            } => {
                self.ended.store(true, Ordering::SeqCst);
                // A song that breaks off says so again until another one plays.
                if self.over.swap(*play_request_id, Ordering::SeqCst) != *play_request_id {
                    let spirc = lock(&self.spirc);
                    if let Some(spirc) = spirc.as_ref() {
                        self.settle(&spirc.view());
                    }
                    self.advance(spirc.as_ref());
                }
            }
            PlayerEvent::Playing { .. } => {
                self.ended.store(false, Ordering::SeqCst);
                *lock(&self.adopting) = None;
            }
            _ => {}
        }
        let changed = {
            let mut state = lock(&self.playback);
            match event {
                PlayerEvent::TrackChanged { audio_item } => {
                    state.loaded(describe(&audio_item));
                    None
                }
                PlayerEvent::Playing { position_ms, .. } => state.moved(position_ms, true),
                PlayerEvent::Paused { position_ms, .. } => state.moved(position_ms, false),
                PlayerEvent::Seeked { position_ms, .. }
                | PlayerEvent::PositionCorrection { position_ms, .. } => state.sought(position_ms),
                PlayerEvent::VolumeChanged { volume } => {
                    state.volume(volume);
                    state.now()
                }
                PlayerEvent::ShuffleChanged { shuffle } => state.shuffled(shuffle),
                PlayerEvent::RepeatChanged { context, track } => state.repeated(context, track),
                PlayerEvent::Stopped { .. } | PlayerEvent::SessionDisconnected { .. } => {
                    drop(state);
                    self.stopped();
                    None
                }
                _ => None,
            }
        };
        if let Some(now) = changed {
            let playing = now.playing;
            self.events
                .publish(CoreEvent::NowPlaying(Some(Arc::new(now))));
            self.set_playing(playing);
        }
    }

    /// Nothing is loaded in this player any more.
    fn stopped(&self) {
        *lock(&self.coast) = None;
        self.ended.store(false, Ordering::SeqCst);
        if let Some(player) = lock(&self.player).as_ref() {
            // They take room.
            player.preload_ahead(Vec::new());
        }
        let had = {
            let mut state = lock(&self.playback);
            let had = state.now().is_some();
            state.stopped();
            had
        };
        if had {
            self.events.publish(CoreEvent::NowPlaying(None));
        }
        self.set_playing(false);
    }

    /// Plays a context, from one of its songs on when that is given, and its
    /// first item from a position on.
    fn load(
        &self,
        spirc: &Spirc,
        context: &str,
        track: Option<String>,
        seek_to: u32,
    ) -> Result<(), librespot_core::Error> {
        let shuffle = lock(&self.playback).shuffle_for(context);
        let options = LoadRequestOptions {
            start_playing: true,
            seek_to,
            context_options: Some(LoadContextOptions::Options(Options {
                shuffle,
                ..Options::default()
            })),
            playing_track: track.map(PlayingTrack::Uri),
        };
        let uri = match lock(&self.catalog).as_ref() {
            Some(catalog) => catalog.context_uri(context),
            None => context.to_string(),
        };
        // Without effect when this is the active device already.
        spirc.activate()?;
        spirc.load(LoadRequest::from_context_uri(uri, options))
    }

    fn set_playing(&self, playing: bool) {
        self.playing.send_if_modified(|was| {
            let changed = *was != playing;
            *was = playing;
            changed
        });
    }
}

impl LocalPlayer for ConnectDevice {
    fn online(&self) -> bool {
        lock(&self.spirc).is_some()
    }

    fn now(&self) -> Option<NowPlaying> {
        lock(&self.playback).now()
    }

    fn is_starting(&self) -> bool {
        lock(&self.adopting).is_some()
    }

    fn send(&self, command: LocalCommand) -> ServiceResult<()> {
        let guard = lock(&self.spirc);
        if let Some(done) = self.send_coasting(guard.as_ref(), &command) {
            return done;
        }
        let spirc = guard
            .as_ref()
            .ok_or_else(|| ServiceError::unavailable("Spotify is not connected"))?;
        let sent = match command {
            LocalCommand::Resume => spirc.play(),
            LocalCommand::Pause => spirc.pause(),
            LocalCommand::Next => spirc.next(),
            LocalCommand::Previous => spirc.prev(),
            LocalCommand::Seek(ms) => spirc.set_position_ms(ms),
            LocalCommand::Volume(_) => {
                return Err(ServiceError::unavailable(
                    "Spotify always plays at full volume: use the volume knob of the car",
                ));
            }
            LocalCommand::TakeOver => spirc.transfer(None),
            LocalCommand::Shuffle(on) => spirc.shuffle(on),
            LocalCommand::Repeat(mode) => spirc
                .repeat(mode != RepeatMode::Off)
                .and_then(|()| spirc.repeat_track(mode == RepeatMode::One)),
            LocalCommand::Play(uri) => self.load(spirc, &uri, None, 0),
            LocalCommand::PlayIn { context, uri } => self.load(spirc, &context, Some(uri), 0),
            LocalCommand::PlayFrom {
                context,
                uri,
                position_ms,
            } => match context {
                Some(context) => self.load(spirc, &context, Some(uri), position_ms),
                None => self.load(spirc, &uri, None, position_ms),
            },
        };
        sent.map_err(|_| ServiceError::unavailable("Spotify is not connected"))
    }

    fn playing(&self) -> watch::Receiver<bool> {
        self.playing.subscribe()
    }

    fn restart(&self) {
        tracing::info!("the owner starts Spotify anew");
        self.say_goodbye();
        *lock(&self.spirc) = None;
        if lock(&self.coast).take().is_some()
            && let Some(player) = lock(&self.player).as_ref()
        {
            player.stop();
        }
        self.anew.notify_one();
    }

    fn catalog(&self) -> Option<Arc<dyn Catalog>> {
        let catalog = lock(&self.catalog).clone()?;
        Some(catalog)
    }

    fn playing_list(&self, list: Option<PlayedList>) {
        lock(&self.playback).playing_list(list);
    }

    fn elsewhere(&self) -> Option<Elsewhere> {
        let view = lock(&self.spirc).as_ref()?.view();
        let there = view.elsewhere.filter(|_| !view.active)?;
        Some(Elsewhere {
            uri: there.uri,
            context_uri: there.context_uri,
            playing: there.playing,
        })
    }

    fn prepare(&self, uri: &str) {
        if let (Some(player), Ok(uri)) = (lock(&self.player).as_ref(), SpotifyUri::from_uri(uri)) {
            player.preload_ahead(vec![uri]);
        }
    }

    fn stock(&self) -> Stock {
        let Some(songs) = lock(&self.player).as_ref().map(|p| p.loaded()) else {
            return Stock::default();
        };
        let loaded = |song: &LoadedSong| Loaded {
            uri: song.uri.to_uri().unwrap_or_default(),
            title: song.name.clone(),
            whole: song.is_whole(),
        };
        Stock {
            playing: songs.playing.as_ref().map(loaded),
            ahead: songs.ahead.iter().map(loaded).collect(),
            dry: lock(&self.coast).as_ref().is_some_and(Coast::is_missed),
        }
    }

    fn liked(&self, uri: &str, liked: bool) {
        let now = lock(&self.playback).liked(uri, liked);
        if let Some(now) = now {
            self.events
                .publish(CoreEvent::NowPlaying(Some(Arc::new(now))));
        }
    }
}

/// The data of these small locks is consistent even after a panic.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// An item as the car screen shows it.
fn describe(item: &AudioItem) -> NowPlaying {
    let artist_uri = match &item.unique_fields {
        UniqueFields::Track { artists, .. } => artists.first().and_then(|a| a.id.to_uri().ok()),
        _ => None,
    };
    let covers = item.covers.iter().map(|c| {
        let width = match (c.width, c.size) {
            (known @ 1.., _) => known.unsigned_abs(),
            (_, ImageSize::SMALL) => 64,
            (_, ImageSize::DEFAULT) => 300,
            (_, ImageSize::LARGE) => 640,
            (_, ImageSize::XLARGE) => 1000,
        };
        (width, c.url.clone())
    });
    let cover = best_picture(covers.collect(), PLAYING_COVER);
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
    NowPlaying {
        source: MediaSource::Spotify,
        title: item.name.clone(),
        artist,
        album,
        uri: Some(item.uri.clone()),
        artist_uri,
        album_uri: None,
        shuffle: None,
        repeat: None,
        context_title: None,
        context_uri: None,
        image_url: cover.and_then(|c| picture_address(&c)).map(String::from),
        duration_ms: Some(u64::from(item.duration_ms)),
        position_ms: None,
        playing: false,
        device: None,
        volume_pct: None,
        liked: None,
        updated_unix_ms: carlink_core::time::unix_ms(),
    }
}
