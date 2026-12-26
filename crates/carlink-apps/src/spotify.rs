//! Spotify through the Web API, controlling a Connect device (spec 06 section 2).
//!
//! The owner's own developer app (client id) and refresh token are used. The
//! player on the Pi is a Connect device named `apps.spotify.device_name`:
//! the in-process librespot device when the crate is built with the cargo
//! feature `librespot` (see `connect.rs`), else any other Connect device
//! that carries the name (see the README).
//!
//! Login: [`SpotifyPlayer::begin_login`] returns the authorize URL and opens a
//! loopback listener on the redirect URI. The URL must be opened in the
//! browser **on the Pi** (the redirect goes to `127.0.0.1`, which on a phone
//! would be the phone), or on the phone with the setup page: there the owner
//! copies the address the browser stops at, and
//! [`SpotifyPlayer::give_address`] takes it to the listener. The browser comes back to that listener, the `state`
//! is compared in constant time, the code is exchanged with the PKCE
//! verifier, and the refresh token is written to `refresh_token_file` (mode
//! 0600). Codes, verifiers and tokens are never logged.
//!
//! While the player in this process plays, or when the Web API is not signed
//! in, commands go straight to that player (see [`crate::spotify_local`]).
//!
//! The Web API calls are plain HTTPS with a bearer token. A background poller
//! publishes now-playing while music plays.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use carlink_core::ServiceError;
use carlink_core::ServiceResult;
use carlink_core::ToastLevel;
use carlink_core::apps::{
    AppId, MediaSource, MusicItem, MusicKind, MusicPage, MusicTarget, NowPlaying, PickUp,
    RepeatMode, SeekTo,
};
use carlink_core::config::{Config, SpotifyConfig};
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::fsutil;
use carlink_core::services::MusicPlayer;
use carlink_core::shutdown::Shutdown;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex as AsyncMutex, oneshot, watch};
use tokio::task::JoinHandle;

use crate::accounts::{LoginEnd, LoginStarted, SignIn};
use crate::encode::{base64url, random_bytes, random_token, sha256};
use crate::spotify_device::web_client_id_file;
use crate::spotify_local::{self as local, LocalCommand, LocalPlayer, PlayedList};
use crate::spotify_pages::{self as pages, Catalog, ITEM_COVER, PLAYING_COVER, Pages};
use crate::spotify_pictures::Pictures;
use crate::uri::enc;

/// Scopes the owner grants once (spec 06 section 2.3). `user-library-modify`
/// is beyond the spec list: the "like" tool saves to the library and gets 403
/// without it. The README explains the extra grant.
pub const SCOPES: &str = "user-read-playback-state user-modify-playback-state user-read-currently-playing user-library-read user-library-modify playlist-read-private user-read-recently-played user-top-read";

/// Refresh the access token this long before it expires.
const TOKEN_MARGIN: Duration = Duration::from_secs(60);

/// The most a search request may ask for, per kind.
const SEARCH_PAGE: usize = 10;

/// The most results of one kind a search collects.
const SEARCH_MAX: usize = 50;

/// How long a started login waits for the browser to come back.
pub const LOGIN_TTL: Duration = Duration::from_secs(10 * 60);

/// Longest callback request line accepted, bytes.
const CALLBACK_MAX_BYTES: usize = 4 * 1024;

/// A connection to the callback listener must send its request line within
/// this long. A browser preconnect that never sends anything is dropped then.
pub const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the exchange may take after the owner pasted the address.
const GIVE_ADDRESS_TIMEOUT: Duration = Duration::from_secs(20);

/// Connections to the callback listener read at the same time, at most.
const CALLBACK_MAX_CONNECTIONS: usize = 8;

/// Toast shown when a new refresh token could not be written.
pub const SAVE_FAILED_TOAST: &str = "Spotify sign-in could not be saved";

/// Why the Web API account cannot be used without a client ID.
pub const NO_CLIENT_ID: &str = "Saving songs needs a Spotify client ID: see the setup page";

/// Why a command that only the Web API has is refused.
const NEEDS_WEB_API: &str = "Saving songs needs the second Spotify sign-in: see the setup page";

/// Why there is nothing to look at.
const NOT_CONNECTED: &str =
    "Spotify is not connected: pick the car in the Spotify app on your phone";

/// Stands for the account of the Web API among the kept pages. No Spotify
/// account has a space in its name.
const WEB_ACCOUNT: &str = "web api";

/// Spotify answered 404 to a command.
const NO_DEVICE: &str = "no active Spotify device";

/// Length of a Spotify client ID, hexadecimal digits.
const CLIENT_ID_CHARS: usize = 32;

/// Toast shown at start when Spotify is configured but has no saved login.
pub const NOT_SIGNED_IN_TOAST: &str = "Spotify is not signed in: open Settings";

/// A PKCE code verifier: 43 URL-safe characters.
pub fn code_verifier() -> String {
    base64url(&random_bytes::<32>())
}

/// The PKCE S256 challenge of a verifier.
pub fn code_challenge(verifier: &str) -> String {
    base64url(&sha256(verifier.as_bytes()))
}

/// The browser URL that starts the authorization-code flow for the Web API
/// scopes ([`SCOPES`]).
pub fn authorize_url(
    accounts_base: &str,
    client_id: &str,
    redirect: &str,
    challenge: &str,
    state: &str,
) -> String {
    authorize_url_for(accounts_base, client_id, redirect, SCOPES, challenge, state)
}

/// [`authorize_url`] with an explicit, space-separated scope list.
pub fn authorize_url_for(
    accounts_base: &str,
    client_id: &str,
    redirect: &str,
    scopes: &str,
    challenge: &str,
    state: &str,
) -> String {
    format!(
        "{}/authorize?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge_method=S256&code_challenge={}&state={}",
        accounts_base.trim_end_matches('/'),
        enc(client_id),
        enc(redirect),
        enc(scopes).replace("%20", "+"),
        enc(challenge),
        enc(state)
    )
}

/// `application/x-www-form-urlencoded` body from pairs.
pub fn form_body(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v).replace("%20", "+")))
        .collect::<Vec<_>>()
        .join("&")
}

/// A token endpoint reply.
#[derive(Debug, Clone, PartialEq)]
pub struct TokenReply {
    /// Bearer token for the Web API.
    pub access_token: String,
    /// Lifetime in seconds.
    pub expires_in: u64,
    /// A rotated refresh token, when the service issues one.
    pub refresh_token: Option<String>,
}

/// Parses a token endpoint reply.
pub fn parse_token_reply(v: &Value) -> Option<TokenReply> {
    Some(TokenReply {
        access_token: v.get("access_token")?.as_str()?.to_string(),
        expires_in: v.get("expires_in").and_then(Value::as_u64).unwrap_or(3600),
        refresh_token: v
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// `spotify:<kind>:<22 base62 characters>` to its parts.
pub fn parse_spotify_uri(uri: &str) -> Option<(MusicKind, String)> {
    let mut parts = uri.split(':');
    if parts.next()? != "spotify" {
        return None;
    }
    let kind = match parts.next()? {
        "track" => MusicKind::Track,
        "album" => MusicKind::Album,
        "playlist" => MusicKind::Playlist,
        "artist" => MusicKind::Artist,
        "show" => MusicKind::Show,
        "episode" => MusicKind::Episode,
        _ => return None,
    };
    let id = parts.next()?;
    if parts.next().is_some() || id.len() != 22 || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some((kind, id.to_string()))
}

fn kind_name(kind: MusicKind) -> &'static str {
    match kind {
        MusicKind::Track => "track",
        MusicKind::Album => "album",
        MusicKind::Playlist => "playlist",
        MusicKind::Artist => "artist",
        MusicKind::Show => "show",
        MusicKind::Episode => "episode",
    }
}

fn kind_from_key(key: &str) -> Option<MusicKind> {
    Some(match key {
        "tracks" => MusicKind::Track,
        "albums" => MusicKind::Album,
        "playlists" => MusicKind::Playlist,
        "artists" => MusicKind::Artist,
        "shows" => MusicKind::Show,
        "episodes" => MusicKind::Episode,
        _ => return None,
    })
}

/// The text at a path of object keys.
pub(crate) fn text_at(v: &Value, path: &[&str]) -> Option<String> {
    let found = path.iter().try_fold(v, |v, key| v.get(key))?;
    found.as_str().map(str::to_string)
}

fn first_artist(item: &Value) -> Option<String> {
    let first = item.get("artists").and_then(|a| a.get(0))?;
    text_at(first, &["uri"])
}

/// Artist names joined, or the owner of a playlist.
fn artists_of(item: &Value) -> Option<String> {
    let names: Vec<&str> = item
        .get("artists")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|a| a.get("name").and_then(Value::as_str))
        .collect();
    if names.is_empty() {
        item.get("owner")
            .and_then(|o| o.get("display_name"))
            .and_then(Value::as_str)
            .map(str::to_string)
    } else {
        Some(names.join(", "))
    }
}

/// One item of any kind as a [`MusicItem`]; `None` for a null or unnamed item.
pub fn parse_item(item: &Value, kind: MusicKind) -> Option<MusicItem> {
    if item.is_null() {
        return None;
    }
    let title = item.get("name")?.as_str()?.to_string();
    let uri = item.get("uri")?.as_str()?.to_string();
    let images = item
        .get("images")
        .or_else(|| item.get("album").and_then(|a| a.get("images")));
    let image_url = pages::json_picture(images, ITEM_COVER);
    Some(MusicItem {
        kind,
        uri,
        title,
        subtitle: artists_of(item),
        duration_ms: item.get("duration_ms").and_then(Value::as_u64),
        image_url,
        artist_uri: first_artist(item),
        album_uri: text_at(item, &["album", "uri"]),
    })
}

/// The `search` reply, every requested kind, nulls skipped.
pub fn parse_search(v: &Value) -> Vec<MusicItem> {
    let Some(obj) = v.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (key, page) in obj {
        let Some(kind) = kind_from_key(key) else {
            continue;
        };
        for item in page
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(m) = parse_item(item, kind) {
                out.push(m);
            }
        }
    }
    out
}

/// `(limit, offset)` of the requests that bring `wanted` results of a kind.
fn search_requests(wanted: usize) -> impl Iterator<Item = (usize, usize)> {
    let wanted = wanted.clamp(1, SEARCH_MAX);
    (0..wanted)
        .step_by(SEARCH_PAGE)
        .map(move |offset| (SEARCH_PAGE.min(wanted - offset), offset))
}

/// Whether any kind in a `search` reply has a further page.
fn search_has_more(v: &Value) -> bool {
    v.as_object().is_some_and(|kinds| {
        kinds
            .values()
            .any(|page| page.get("next").is_some_and(Value::is_string))
    })
}

/// Adds a later page: each kind stays together, nothing appears twice.
fn add_search_page(found: &mut Vec<MusicItem>, page: Vec<MusicItem>) {
    for item in page {
        if found.iter().any(|f| f.uri == item.uri) {
            continue;
        }
        let at = found
            .iter()
            .rposition(|f| f.kind == item.kind)
            .map_or(found.len(), |last| last + 1);
        found.insert(at, item);
    }
}

/// `GET /me/player/devices`: `(name, id, active)` per device.
pub fn parse_devices(v: &Value) -> Vec<(String, String, bool)> {
    v.get("devices")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|d| {
            Some((
                d.get("name")?.as_str()?.to_string(),
                d.get("id")?.as_str()?.to_string(),
                d.get("is_active").and_then(Value::as_bool).unwrap_or(false),
            ))
        })
        .collect()
}

/// `GET /me/player`: what is playing, `None` when nothing is loaded.
pub fn parse_now_playing(v: &Value, now_unix_ms: u64) -> Option<NowPlaying> {
    let item = v.get("item").filter(|i| !i.is_null())?;
    let title = item.get("name")?.as_str()?.to_string();
    let album = item
        .get("album")
        .and_then(|a| a.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let images = item.get("album").and_then(|a| a.get("images"));
    let image_url = pages::json_picture(images, PLAYING_COVER);
    Some(NowPlaying {
        source: MediaSource::Spotify,
        title,
        artist: artists_of(item),
        album,
        uri: text_at(item, &["uri"]),
        artist_uri: first_artist(item),
        album_uri: text_at(item, &["album", "uri"]),
        shuffle: v.get("shuffle_state").and_then(Value::as_bool),
        repeat: match text_at(v, &["repeat_state"]).as_deref() {
            Some("track") => Some(RepeatMode::One),
            Some("context") => Some(RepeatMode::All),
            Some("off") => Some(RepeatMode::Off),
            _ => None,
        },
        context_title: None,
        context_uri: None,
        image_url,
        duration_ms: item.get("duration_ms").and_then(Value::as_u64),
        position_ms: v.get("progress_ms").and_then(Value::as_u64),
        playing: v
            .get("is_playing")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        device: v.get("device").and_then(|d| text_at(d, &["name"])),
        volume_pct: v
            .get("device")
            .and_then(|d| d.get("volume_percent"))
            .and_then(Value::as_u64)
            .map(|p| p.min(100) as u8),
        liked: None,
        updated_unix_ms: now_unix_ms,
    })
}

/// What the browser's return to the loopback listener said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Callback {
    /// The owner approved; the code to exchange.
    Code(String),
    /// The owner refused, or Spotify reported an error (the text is not kept).
    Denied,
    /// The `state` did not match the one this login started with.
    StateMismatch,
    /// Not the callback path, or no code.
    Missing,
}

/// `true` when `got` equals `expected`, compared in constant time.
pub fn state_matches(got: &str, expected: &str) -> bool {
    !expected.is_empty() && bool::from(got.as_bytes().ct_eq(expected.as_bytes()))
}

/// Reads the callback request target (`/spotify/callback?code=..&state=..`).
pub fn read_callback(target: &str, path: &str, expected_state: &str) -> Callback {
    let (route, query) = target.split_once('?').unwrap_or((target, ""));
    if route != path {
        return Callback::Missing;
    }
    let mut code = None;
    let mut state = None;
    let mut error = false;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode_str(&value.replace('+', " "))
            .decode_utf8_lossy()
            .into_owned();
        match key {
            "code" => code = Some(value),
            "state" => state = Some(value),
            "error" => error = true,
            _ => {}
        }
    }
    if error {
        return Callback::Denied;
    }
    if !state
        .as_deref()
        .is_some_and(|s| state_matches(s, expected_state))
    {
        return Callback::StateMismatch;
    }
    match code {
        Some(c) if !c.is_empty() => Callback::Code(c),
        _ => Callback::Missing,
    }
}

/// The redirect URI must be plain HTTP on the loopback address; Spotify allows
/// nothing else for a local listener. Returns the path to listen for.
pub fn loopback_redirect_path(redirect: &str) -> Option<String> {
    let url = url::Url::parse(redirect).ok()?;
    let loopback =
        url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port().is_some();
    loopback.then(|| url.path().to_string())
}

/// Replaces an expired-token error message so the caller retries once.
const SESSION_EXPIRED: &str = "Spotify session expired; retry";

/// Spotify does not accept the stored refresh token any more.
const REFUSED: &str = "Spotify refused the saved login; sign in again";

/// How often the poller checks while nothing plays.
const IDLE_POLL: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
struct Token {
    value: Option<(String, Instant)>,
}

/// A sign-in that waits for the browser.
#[derive(Debug)]
pub(crate) struct Login {
    pub(crate) task: JoinHandle<()>,
    /// The `state` the browser has to bring back. Never logged.
    pub(crate) state: String,
}

impl Login {
    /// The `state` of a sign-in that still waits for the browser.
    pub(crate) fn waiting_state(&self) -> Option<String> {
        (!self.task.is_finished()).then(|| self.state.clone())
    }
}

/// The Spotify player. Cheap to share through `Arc`.
pub struct SpotifyPlayer {
    cfg: SpotifyConfig,
    /// The client ID in use: from the setup page, else from the configuration.
    client_id: Mutex<String>,
    /// The player in this process, when there is one.
    local: OnceLock<Arc<dyn LocalPlayer>>,
    root: Arc<Config>,
    client: reqwest::Client,
    events: EventBus,
    token: AsyncMutex<Token>,
    backoff_until: Mutex<Option<Instant>>,
    api_base: String,
    /// The task waiting for the browser to come back, when a login runs.
    login: AsyncMutex<Option<Login>>,
    /// Spotify refused the stored refresh token; ends with the next sign-in.
    refused: watch::Sender<bool>,
    /// Pages of the music screen, for the way back.
    pages: Pages,
    pictures: Pictures,
}

impl std::fmt::Debug for SpotifyPlayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // No tokens in the debug output.
        f.debug_struct("SpotifyPlayer").finish_non_exhaustive()
    }
}

/// Reads the request line of one callback connection. `None` when the peer
/// sent nothing within [`CALLBACK_READ_TIMEOUT`] or closed the connection.
async fn read_request_target(mut stream: TcpStream) -> Option<(String, TcpStream)> {
    let mut line = String::new();
    let read = {
        let mut reader = BufReader::new((&mut stream).take(CALLBACK_MAX_BYTES as u64));
        tokio::time::timeout(CALLBACK_READ_TIMEOUT, reader.read_line(&mut line)).await
    };
    match read {
        Ok(Ok(n)) if n > 0 => {
            let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
            Some((target, stream))
        }
        _ => None,
    }
}

/// How a wait on the callback listener ended.
#[derive(Debug)]
pub(crate) enum CallbackEnd {
    /// The browser came back with a code and the right `state`. The
    /// connection is still open: answer it with [`respond`] after the
    /// exchange.
    Code(String, TcpStream),
    /// The owner refused, or the `state` was wrong. Already answered.
    Refused,
    /// Nobody came back in time.
    TimedOut,
}

/// Serves the loopback callback listener until the browser comes back, the
/// sign-in is refused, or `ttl` passes. Connections are read side by side,
/// each with [`CALLBACK_READ_TIMEOUT`], so a browser preconnect or a stray
/// local connection never takes the place of the real redirect. Requests for
/// other paths get a 404 and the listener keeps going.
pub(crate) async fn wait_for_callback(
    listener: TcpListener,
    path: &str,
    state: &str,
    ttl: Duration,
) -> CallbackEnd {
    let deadline = tokio::time::Instant::now() + ttl;
    let mut reading = FuturesUnordered::new();
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return CallbackEnd::TimedOut,
            accepted = listener.accept(), if reading.len() < CALLBACK_MAX_CONNECTIONS => {
                match accepted {
                    Ok((stream, _)) => reading.push(read_request_target(stream)),
                    // Out of descriptors or similar: do not spin.
                    Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
                }
            }
            Some(request) = reading.next(), if !reading.is_empty() => {
                // A silent or closed connection is simply dropped.
                let Some((target, stream)) = request else {
                    continue;
                };
                match read_callback(&target, path, state) {
                    Callback::Missing => respond(stream, "404 Not Found", FAILED_PAGE).await,
                    Callback::Code(code) => return CallbackEnd::Code(code, stream),
                    Callback::Denied => {
                        respond(stream, "400 Bad Request", FAILED_PAGE).await;
                        return CallbackEnd::Refused;
                    }
                    Callback::StateMismatch => {
                        tracing::warn!("Spotify callback state did not match; sign-in stopped");
                        respond(stream, "400 Bad Request", FAILED_PAGE).await;
                        return CallbackEnd::Refused;
                    }
                }
            }
        }
    }
}

#[async_trait]
impl SignIn for Arc<SpotifyPlayer> {
    async fn begin(&self) -> ServiceResult<LoginStarted> {
        self.begin_login().await
    }

    async fn cancel(&self) {
        self.cancel_login().await;
    }

    async fn signed_in(&self) -> bool {
        SpotifyPlayer::signed_in(self).await
    }

    fn unavailable(&self) -> Option<&'static str> {
        (!self.configured()).then_some(NO_CLIENT_ID)
    }

    async fn give_address(&self, address: &str) -> ServiceResult<()> {
        SpotifyPlayer::give_address(self, address).await
    }
}

/// Answers one callback connection with a static page and closes it.
pub(crate) async fn respond(mut stream: TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Takes the address a browser on another machine stopped at to the listener
/// of a sign-in. It must be the `redirect` address with the `state` of the
/// sign-in that waits; anything else is refused and the sign-in keeps waiting.
pub(crate) async fn give_callback(
    redirect: &str,
    state: Option<String>,
    address: &str,
) -> ServiceResult<()> {
    let wrong = || ServiceError::invalid("That is not the address from the Spotify page");
    let got = url::Url::parse(address.trim()).map_err(|_| wrong())?;
    let want = url::Url::parse(redirect).map_err(|_| wrong())?;
    let same = got.scheme() == want.scheme()
        && got.host_str() == want.host_str()
        && got.port() == want.port()
        && got.username().is_empty();
    let target = format!("{}?{}", got.path(), got.query().unwrap_or_default());
    if !same || target.len() > CALLBACK_MAX_BYTES / 2 {
        return Err(wrong());
    }
    let state =
        state.ok_or_else(|| ServiceError::unavailable("No sign-in is waiting: start it again"))?;
    match read_callback(&target, want.path(), &state) {
        Callback::Missing => return Err(wrong()),
        Callback::StateMismatch => {
            return Err(ServiceError::invalid(
                "That address is from an earlier try: open the Spotify page again",
            ));
        }
        // A refusal goes on too: it ends the sign-in.
        Callback::Code(_) | Callback::Denied => {}
    }
    let port = want.port().ok_or_else(wrong)?;
    let answer = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let request = format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        stream.write_all(request.as_bytes()).await?;
        let mut line = String::new();
        BufReader::new(stream.take(CALLBACK_MAX_BYTES as u64))
            .read_line(&mut line)
            .await?;
        Ok::<_, std::io::Error>(line)
    };
    match tokio::time::timeout(GIVE_ADDRESS_TIMEOUT, answer).await {
        Ok(Ok(line)) if line.starts_with("HTTP/1.1 200") => Ok(()),
        Ok(Ok(line)) if line.starts_with("HTTP/1.1 400") => {
            Err(ServiceError::denied("The sign-in was refused"))
        }
        _ => Err(ServiceError::backend(
            "Spotify did not complete the sign-in: start it again",
        )),
    }
}

impl SpotifyPlayer {
    /// Creates the player; nothing is contacted until a command runs.
    pub fn new(root: Arc<Config>, client: reqwest::Client, events: EventBus) -> Self {
        let cfg = root.apps.spotify.clone();
        let api_base = cfg.api_base.trim_end_matches('/').to_string();
        let given = fsutil::read_optional(&web_client_id_file(&root))
            .ok()
            .flatten()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|text| valid_client_id(&text));
        Self {
            client_id: Mutex::new(given.unwrap_or_else(|| cfg.client_id.trim().to_string())),
            local: OnceLock::new(),
            cfg,
            root,
            client,
            events,
            token: AsyncMutex::new(Token::default()),
            backoff_until: Mutex::new(None),
            api_base,
            login: AsyncMutex::new(None),
            refused: watch::channel(false).0,
            pages: Pages::default(),
            pictures: Pictures::default(),
        }
    }

    /// Turns `true` when Spotify refuses the stored sign-in.
    pub fn refused(&self) -> watch::Receiver<bool> {
        self.refused.subscribe()
    }

    /// `true` when Spotify is enabled and a client id is known.
    pub fn configured(&self) -> bool {
        self.cfg.enabled && !self.client_id().is_empty()
    }

    /// The client ID in use; empty when there is none.
    pub fn client_id(&self) -> String {
        self.client_id
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Stores another client ID, or with `None` goes back to the one in the
    /// configuration. A stored sign-in belongs to its client ID and is dropped
    /// when that changes.
    pub async fn set_client_id(&self, text: Option<&str>) -> ServiceResult<()> {
        let given = match text {
            Some(text) => Some(valid_client_id(text).ok_or_else(|| {
                ServiceError::invalid("a Spotify client ID has 32 digits and letters a to f")
            })?),
            None => None,
        };
        let next = given
            .clone()
            .unwrap_or_else(|| self.cfg.client_id.trim().to_string());
        let changed = next != self.client_id();
        if changed {
            self.cancel_login().await;
        }
        // Under the token lock: no refresh may store a token of the old one.
        let mut token = self.token.lock().await;
        let file = web_client_id_file(&self.root);
        let refresh = changed.then(|| self.refresh_path());
        let stored = tokio::task::spawn_blocking(move || {
            match given {
                Some(id) => {
                    fsutil::write_atomic_private(&file, id.as_bytes()).map_err(|e| e.to_string())?
                }
                None => remove_if_there(&file)?,
            }
            refresh.map_or(Ok(()), |path| remove_if_there(&path))
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        stored.map_err(|e| {
            tracing::warn!(error = %e, "could not store the Spotify client ID");
            ServiceError::backend("The client ID could not be saved")
        })?;
        if changed {
            *self.client_id.lock().unwrap_or_else(|p| p.into_inner()) = next;
            token.value = None;
            self.refused.send_replace(false);
        }
        Ok(())
    }

    /// Gives the player in this process. Only the first one counts.
    pub fn attach_local(&self, player: Arc<dyn LocalPlayer>) {
        let _ = self.local.set(player);
    }

    /// `true` when the Web API can be used.
    async fn web_usable(&self) -> bool {
        self.configured() && self.signed_in().await
    }

    /// The player in this process, when it plays (it answers at once and needs
    /// no Web API) or when nothing else can take the command.
    async fn local(&self) -> Option<&dyn LocalPlayer> {
        let player = self.local.get()?.as_ref();
        if player.now().is_some() || (player.online() && !self.web_usable().await) {
            Some(player)
        } else {
            None
        }
    }

    /// Looks things up through the player in this process.
    fn catalog(&self) -> Option<Arc<dyn Catalog>> {
        self.local.get()?.catalog()
    }

    /// What the player in this process has to do for a target.
    async fn local_command(&self, target: &MusicTarget) -> ServiceResult<LocalCommand> {
        let wrong = || ServiceError::invalid("not a Spotify URI");
        match target {
            MusicTarget::Uri { uri } => {
                if uri != MusicPage::LIKED {
                    parse_spotify_uri(uri).ok_or_else(wrong)?;
                }
                Ok(LocalCommand::Play(uri.clone()))
            }
            MusicTarget::InContext { context, uri } => {
                parse_spotify_uri(uri).ok_or_else(wrong)?;
                if !pages::is_list(context) {
                    return Err(wrong());
                }
                Ok(LocalCommand::PlayIn {
                    context: context.clone(),
                    uri: uri.clone(),
                })
            }
            MusicTarget::Search { query, .. } if query.trim().is_empty() => {
                Err(ServiceError::invalid("empty search"))
            }
            MusicTarget::Search { query, kind } => {
                // A search plays songs; an album or artist has to be found.
                if let Some(kind @ (MusicKind::Album | MusicKind::Artist)) = kind
                    && let Some(catalog) = self.catalog()
                    && let Ok(found) = pages::search(catalog.as_ref(), query, &[*kind], 1).await
                    && let Some(first) = found.into_iter().next()
                {
                    return Ok(LocalCommand::Play(first.uri));
                }
                Ok(LocalCommand::Play(local::search_uri(query)))
            }
        }
    }

    /// Plays on the player in this process and brings Spotify to the front.
    async fn play_locally(
        &self,
        player: &dyn LocalPlayer,
        command: LocalCommand,
    ) -> ServiceResult<NowPlaying> {
        let list = match &command {
            LocalCommand::Play(list) | LocalCommand::PlayIn { context: list, .. } => {
                let known = self.pages.list(list);
                known.map(|(title, songs)| PlayedList {
                    uri: list.clone(),
                    title,
                    songs,
                })
            }
            _ => None,
        };
        player.playing_list(list);
        let now = local::play(player, command.clone()).await?;
        if let LocalCommand::Play(list) | LocalCommand::PlayIn { context: list, .. } = &command {
            self.pages.started(list);
        }
        self.events.publish(CoreEvent::Foreground(AppId::Spotify));
        Ok(now)
    }

    /// A page from the Web API, and whether it is complete.
    async fn web_page(&self, uri: &str) -> ServiceResult<(MusicPage, bool)> {
        let get = |path: String, query: Vec<(&'static str, String)>| async move {
            let got = self.api(reqwest::Method::GET, &path, &query, None).await;
            got.map(Option::unwrap_or_default).map_err(|e| {
                if e.message() == NO_DEVICE {
                    ServiceError::not_found("Spotify does not have that any more")
                } else {
                    e
                }
            })
        };
        // The most that one request may ask for.
        let many = || vec![("limit", "50".to_string())];
        let market = || vec![("market", self.cfg.market.clone())];
        let page = match parse_spotify_uri(uri) {
            None if uri == MusicPage::LIKED => {
                Some(pages::web_liked(&get("/me/tracks".into(), many()).await?))
            }
            None => {
                let lists = get("/me/playlists".into(), many()).await?;
                let mut page = pages::home_page(pages::web_lists(&lists), Vec::new());
                page.uri = uri.to_string();
                Some(page)
            }
            Some((MusicKind::Artist, id)) => {
                let about = get(format!("/artists/{id}"), Vec::new()).await?;
                let mut query = market();
                query.push(("include_groups", "album,single".into()));
                let (albums, top) = tokio::join!(
                    get(format!("/artists/{id}/albums"), query),
                    get(format!("/artists/{id}/top-tracks"), market()),
                );
                // Not every client ID may read these.
                let complete = albums.is_ok();
                let (albums, top) = (albums.unwrap_or_default(), top.unwrap_or_default());
                let page = pages::web_artist(&about, uri, &albums, &top);
                return page
                    .map(|p| (p, complete))
                    .ok_or_else(|| ServiceError::backend("Spotify sent no page"));
            }
            Some((kind, id)) => {
                let path = format!("/{}s/{id}", kind_name(kind));
                pages::web_list(&get(path, market()).await?, uri)
            }
        };
        page.map(|p| (p, true))
            .ok_or_else(|| ServiceError::backend("Spotify sent no page"))
    }

    /// Refuses what only the Web API can do, in words for the owner, when
    /// somebody only signed in the player.
    async fn need_web_api(&self) -> ServiceResult<()> {
        if self.local.get().is_some_and(|p| p.online()) && !self.web_usable().await {
            return Err(ServiceError::not_supported(NEEDS_WEB_API));
        }
        Ok(())
    }

    /// `true` when a refresh token is stored (the file loads) and Spotify has
    /// not refused it since the start.
    pub async fn signed_in(&self) -> bool {
        !*self.refused.borrow() && self.load_refresh().await.is_some()
    }

    /// Stops a sign-in that still waits and frees its port.
    pub async fn cancel_login(&self) {
        if let Some(waiting) = self.login.lock().await.take() {
            waiting.task.abort();
            let _ = waiting.task.await;
        }
    }

    /// Ends the waiting sign-in with the address a browser on another machine
    /// stopped at; see [`give_callback`].
    pub async fn give_address(&self, address: &str) -> ServiceResult<()> {
        let state = {
            let login = self.login.lock().await;
            login.as_ref().and_then(Login::waiting_state)
        };
        give_callback(&self.cfg.redirect_uri, state, address).await
    }

    /// Reads the stored refresh token off the async runtime.
    async fn load_refresh(&self) -> Option<carlink_core::secret::Secret> {
        let root = Arc::clone(&self.root);
        let file = self.cfg.refresh_token_file.clone();
        tokio::task::spawn_blocking(move || root.load_secret(&file).ok())
            .await
            .ok()
            .flatten()
    }

    /// Writes a refresh token (atomic, fsynced, mode 0600) off the async
    /// runtime. A failure is shown on the car screen: the previous token may
    /// already be dead, so the owner has to know the new one was lost.
    async fn save_refresh(&self, token: String) -> ServiceResult<()> {
        let path = self.refresh_path();
        let written = tokio::task::spawn_blocking(move || {
            fsutil::write_atomic_private(&path, token.as_bytes()).map_err(|e| e.to_string())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        written.map_err(|e| {
            tracing::warn!(error = %e, "could not save the Spotify refresh token");
            self.events.toast(ToastLevel::Warning, SAVE_FAILED_TOAST);
            ServiceError::backend(format!("could not save the login: {e}"))
        })
    }

    /// Starts the browser login. Returns the authorize URL, which must be
    /// opened in the browser on the Pi (see [`crate::signin`]): the redirect URI
    /// is `http://127.0.0.1:<port>/...`, so only a browser on this machine
    /// can come back to the listener started here. A login that is still
    /// waiting is cancelled first, so calling this again always works. The
    /// listener gives up after [`LOGIN_TTL`].
    pub async fn begin_login(self: &Arc<Self>) -> ServiceResult<LoginStarted> {
        if !self.cfg.enabled {
            return Err(ServiceError::not_supported("Spotify is disabled"));
        }
        let client_id = self.client_id();
        if client_id.is_empty() {
            return Err(ServiceError::invalid(NO_CLIENT_ID));
        }
        let path = loopback_redirect_path(&self.cfg.redirect_uri).ok_or_else(|| {
            ServiceError::invalid("the Spotify redirect must be http://127.0.0.1:<port>/<path>")
        })?;
        let port = url::Url::parse(&self.cfg.redirect_uri)
            .ok()
            .and_then(|u| u.port())
            .ok_or_else(|| ServiceError::invalid("the Spotify redirect needs a port"))?;

        // One login at a time: the earlier listener is stopped and its port
        // released before the new one binds.
        let mut login = self.login.lock().await;
        if let Some(previous) = login.take() {
            previous.task.abort();
            let _ = previous.task.await;
        }
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .map_err(|e| ServiceError::Unavailable(format!("callback port busy: {}", e.kind())))?;

        let verifier = code_verifier();
        let state = random_token();
        let url = authorize_url(
            &self.cfg.accounts_base,
            &client_id,
            &self.cfg.redirect_uri,
            &code_challenge(&verifier),
            &state,
        );
        let player = Arc::clone(self);
        let redirect = self.cfg.redirect_uri.clone();
        let (ended, done) = oneshot::channel();
        let expected = state.clone();
        let task = tokio::spawn(async move {
            let end = player
                .serve_callback(listener, &path, &expected, &verifier, &redirect)
                .await;
            let _ = ended.send(end);
        });
        *login = Some(Login { task, state });
        tracing::info!("Spotify login started; waiting for the browser to return");
        Ok(LoginStarted { url, done })
    }

    /// Waits for the browser (see [`wait_for_callback`]), exchanges the code
    /// and saves the refresh token.
    async fn serve_callback(
        &self,
        listener: TcpListener,
        path: &str,
        state: &str,
        verifier: &str,
        redirect: &str,
    ) -> LoginEnd {
        match wait_for_callback(listener, path, state, LOGIN_TTL).await {
            CallbackEnd::Code(code, stream) => {
                match self.exchange_code(&code, verifier, redirect).await {
                    Ok(()) => {
                        tracing::info!("Spotify login saved");
                        self.events.toast(ToastLevel::Info, "Spotify signed in");
                        respond(stream, "200 OK", SIGNED_IN_PAGE).await;
                        LoginEnd::SignedIn
                    }
                    Err(e) => {
                        tracing::warn!(kind = e.kind(), "Spotify login failed");
                        respond(stream, "502 Bad Gateway", FAILED_PAGE).await;
                        LoginEnd::Failed(e.message().to_string())
                    }
                }
            }
            CallbackEnd::Refused => {
                tracing::info!("Spotify login was refused");
                LoginEnd::Refused
            }
            CallbackEnd::TimedOut => {
                tracing::warn!("Spotify login timed out before the browser came back");
                LoginEnd::TimedOut
            }
        }
    }

    /// Trades the authorization code for tokens and saves the refresh token.
    async fn exchange_code(&self, code: &str, verifier: &str, redirect: &str) -> ServiceResult<()> {
        let body = form_body(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect),
            ("client_id", self.client_id().as_str()),
            ("code_verifier", verifier),
        ]);
        let url = format!("{}/api/token", self.cfg.accounts_base.trim_end_matches('/'));
        let response = self
            .client
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| {
                ServiceError::Unavailable(format!("Spotify login: {}", e.without_url()))
            })?;
        if !response.status().is_success() {
            return Err(ServiceError::denied("Spotify refused the sign-in code"));
        }
        let v: Value = response
            .json()
            .await
            .map_err(|_| ServiceError::backend("Spotify login reply was not JSON"))?;
        let reply = parse_token_reply(&v)
            .ok_or_else(|| ServiceError::backend("Spotify login reply had no token"))?;
        let refresh = reply
            .refresh_token
            .ok_or_else(|| ServiceError::backend("Spotify sent no refresh token"))?;
        // Under the token lock: a refresh of the old sign-in that is still
        // on its way must not store its token, or its refusal, over this one.
        let mut token = self.token.lock().await;
        self.save_refresh(refresh).await?;
        self.refused.send_replace(false);
        if self.catalog().is_none() {
            self.pages.forget();
        }
        let until = Instant::now() + Duration::from_secs(reply.expires_in);
        token.value = Some((reply.access_token, until));
        Ok(())
    }

    fn refresh_path(&self) -> PathBuf {
        self.root.resolve_secret_path(&self.cfg.refresh_token_file)
    }

    /// A valid access token, refreshed with the stored refresh token when needed.
    async fn access_token(&self) -> ServiceResult<String> {
        let mut token = self.token.lock().await;
        if let Some((value, until)) = token.value.as_ref()
            && Instant::now() + TOKEN_MARGIN < *until
        {
            return Ok(value.clone());
        }
        if !self.cfg.enabled {
            return Err(ServiceError::not_supported("Spotify is disabled"));
        }
        if *self.refused.borrow() {
            // Asking again with the same token gives the same answer, and
            // the poller would ask every few seconds.
            return Err(ServiceError::denied(REFUSED));
        }
        let refresh = self
            .load_refresh()
            .await
            .ok_or_else(|| ServiceError::denied("Spotify is not signed in on this Pi"))?;
        let body = form_body(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh.expose()),
            ("client_id", self.client_id().as_str()),
        ]);
        let url = format!("{}/api/token", self.cfg.accounts_base.trim_end_matches('/'));
        let response = self
            .client
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| {
                ServiceError::Unavailable(format!("Spotify login: {}", e.without_url()))
            })?;
        let status = response.status();
        if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            // Spotify's trouble, not the owner's: the sign-in is still good.
            return Err(ServiceError::Unavailable(format!(
                "Spotify login: HTTP {}",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            self.refused.send_replace(true);
            return Err(ServiceError::denied(REFUSED));
        }
        let v: Value = response
            .json()
            .await
            .map_err(|_| ServiceError::backend("Spotify login reply was not JSON"))?;
        let reply = parse_token_reply(&v)
            .ok_or_else(|| ServiceError::backend("Spotify login reply had no token"))?;
        if let Some(rotated) = reply
            .refresh_token
            .as_deref()
            .filter(|r| *r != refresh.expose())
        {
            // The access token just issued still works for its lifetime, so
            // this call goes on; `save_refresh` has told the owner when the
            // new refresh token could not be stored.
            let _ = self.save_refresh(rotated.to_string()).await;
        }
        let until = Instant::now() + Duration::from_secs(reply.expires_in);
        token.value = Some((reply.access_token.clone(), until));
        Ok(reply.access_token)
    }

    fn check_backoff(&self) -> ServiceResult<()> {
        let guard = self.backoff_until.lock().unwrap_or_else(|p| p.into_inner());
        match *guard {
            Some(until) if until > Instant::now() => Err(ServiceError::Unavailable(format!(
                "Spotify rate limit, retry in {} s",
                until.duration_since(Instant::now()).as_secs() + 1
            ))),
            _ => Ok(()),
        }
    }

    /// One Web API call. A 401 drops the cached token and the call is tried
    /// once more with a fresh one; a second 401 is returned.
    async fn api(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> ServiceResult<Option<Value>> {
        match self
            .api_once(method.clone(), path, query, body.clone())
            .await
        {
            Err(ServiceError::Unavailable(ref m)) if m == SESSION_EXPIRED => {
                self.api_once(method, path, query, body).await
            }
            other => other,
        }
    }

    async fn api_once(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> ServiceResult<Option<Value>> {
        self.check_backoff()?;
        let mut url = format!("{}{}", self.api_base, path);
        if !query.is_empty() {
            let q: Vec<String> = query
                .iter()
                .map(|(k, v)| format!("{k}={}", enc(v)))
                .collect();
            url.push('?');
            url.push_str(&q.join("&"));
        }
        let token = self.access_token().await?;
        let mut request = self.client.request(method, &url).bearer_auth(token);
        if let Some(b) = body {
            request = request.json(&b);
        }
        let response = request
            .send()
            .await
            .map_err(|e| ServiceError::Unavailable(format!("Spotify: {}", e.without_url())))?;
        let status = response.status();
        match status.as_u16() {
            200..=299 => {
                if status.as_u16() == 204 {
                    return Ok(None);
                }
                let bytes = response
                    .bytes()
                    .await
                    .map_err(|_| ServiceError::backend("Spotify reply cut short"))?;
                if bytes.is_empty() {
                    return Ok(None);
                }
                serde_json::from_slice(&bytes)
                    .map(Some)
                    .map_err(|_| ServiceError::backend("Spotify reply was not JSON"))
            }
            401 => {
                self.token.lock().await.value = None;
                Err(ServiceError::Unavailable(SESSION_EXPIRED.into()))
            }
            403 => Err(ServiceError::denied(
                "Spotify refused: Premium or permission needed",
            )),
            404 => Err(ServiceError::unavailable(NO_DEVICE)),
            429 => {
                let secs = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(5);
                *self.backoff_until.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(Instant::now() + Duration::from_secs(secs));
                Err(ServiceError::Unavailable(format!(
                    "Spotify rate limit, retry in {secs} s"
                )))
            }
            code => Err(ServiceError::backend(format!("Spotify answered {code}"))),
        }
    }

    /// Id of the Connect device named in the configuration.
    async fn device_id(&self) -> ServiceResult<String> {
        let v = self
            .api(reqwest::Method::GET, "/me/player/devices", &[], None)
            .await?
            .unwrap_or(Value::Null);
        parse_devices(&v)
            .into_iter()
            .find(|(name, _, _)| name.eq_ignore_ascii_case(&self.cfg.device_name))
            .map(|(_, id, _)| id)
            .ok_or_else(|| {
                ServiceError::Unavailable(format!(
                    "Spotify device '{}' is not online; open Spotify on it once",
                    self.cfg.device_name
                ))
            })
    }

    /// The Spotify URI to start for a target, with its metadata when known.
    async fn resolve(&self, target: MusicTarget) -> ServiceResult<(String, Option<MusicItem>)> {
        match target {
            MusicTarget::Uri { uri } | MusicTarget::InContext { uri, .. } => {
                let (kind, id) = parse_spotify_uri(&uri)
                    .ok_or_else(|| ServiceError::invalid("not a Spotify URI"))?;
                let meta = self
                    .api(
                        reqwest::Method::GET,
                        &format!("/{}s/{}", kind_name(kind), id),
                        &[],
                        None,
                    )
                    .await
                    .ok()
                    .flatten()
                    .and_then(|v| parse_item(&v, kind));
                Ok((uri, meta))
            }
            MusicTarget::Search { query, kind } => {
                let first = self
                    .search_kinds(&query, &kind.into_iter().collect::<Vec<_>>(), 1)
                    .await?
                    .into_iter()
                    .next()
                    .ok_or_else(|| ServiceError::not_found("nothing matched"))?;
                Ok((first.uri.clone(), Some(first)))
            }
        }
    }

    async fn search_kinds(
        &self,
        query: &str,
        kinds: &[MusicKind],
        limit: usize,
    ) -> ServiceResult<Vec<MusicItem>> {
        let wanted: Vec<&str> = if kinds.is_empty() {
            vec!["track", "artist", "album", "playlist"]
        } else {
            kinds.iter().map(|k| kind_name(*k)).collect()
        };
        let mut found = Vec::new();
        for (count, offset) in search_requests(limit) {
            let mut params = vec![
                ("q", query.to_string()),
                ("type", wanted.join(",")),
                ("limit", count.to_string()),
                ("market", self.cfg.market.clone()),
            ];
            if offset > 0 {
                params.push(("offset", offset.to_string()));
            }
            let reply = self
                .api(reqwest::Method::GET, "/search", &params, None)
                .await;
            let v = match reply {
                Ok(v) => v.unwrap_or(Value::Null),
                Err(e) if offset == 0 => return Err(e),
                Err(e) => {
                    // What the first requests brought is still good.
                    tracing::debug!(error = %e, "no further search results");
                    break;
                }
            };
            add_search_page(&mut found, parse_search(&v));
            if !search_has_more(&v) {
                break;
            }
        }
        Ok(found)
    }

    async fn now_playing_json(&self) -> ServiceResult<Option<Value>> {
        self.api(reqwest::Method::GET, "/me/player", &[], None)
            .await
    }

    /// Fetches now-playing and publishes it; a failed fetch publishes nothing.
    async fn refresh_now(&self) {
        if let Ok(v) = self.now_playing_json().await {
            self.publish_now(v.and_then(|v| self.seen_playing(&v)));
        }
    }

    /// What the Web API says plays. Only another device than the car's is named.
    fn seen_playing(&self, v: &Value) -> Option<NowPlaying> {
        let mut now = parse_now_playing(v, Self::now_ms())?;
        let own = |name: &String| name.eq_ignore_ascii_case(&self.cfg.device_name);
        now.device = now.device.filter(|name| !own(name));
        Some(now)
    }

    fn publish_now(&self, np: Option<NowPlaying>) {
        self.events
            .publish(CoreEvent::NowPlaying(np.map(std::sync::Arc::new)));
    }

    fn now_ms() -> u64 {
        carlink_core::time::unix_ms()
    }
}

/// A client ID as Spotify gives them out, without the spaces around it.
fn valid_client_id(text: &str) -> Option<String> {
    let text = text.trim();
    (text.len() == CLIENT_ID_CHARS && text.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| text.to_string())
}

fn remove_if_there(path: &std::path::Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
        _ => Ok(()),
    }
}

/// The page shown after a successful sign-in. Static: no request data is echoed.
pub(crate) const SIGNED_IN_PAGE: &str = "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Signed in</title></head><body><p>Signed in. You can close this tab.</p></body></html>";

/// The page shown when the sign-in did not complete. Static.
pub(crate) const FAILED_PAGE: &str = "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Sign-in failed</title></head><body><p>Sign-in did not complete. Start it again from the car.</p></body></html>";

/// Polls now-playing while music plays, so the car screen and the phone see
/// progress and changes made in the Spotify app. Idle polling is slower. Does
/// nothing when Spotify is disabled.
pub fn spawn_poller(player: Arc<SpotifyPlayer>, mut stop: Shutdown) {
    if !player.cfg.enabled {
        return;
    }
    tokio::spawn(async move {
        let mut was_playing = false;
        loop {
            let playing = match player.now_playing().await {
                Ok(np) => {
                    let playing = np.as_ref().is_some_and(|n| n.playing);
                    if playing || was_playing {
                        player.publish_now(np);
                    }
                    playing
                }
                Err(e) => {
                    tracing::debug!(kind = e.kind(), "Spotify poll skipped");
                    false
                }
            };
            was_playing = playing;
            let wait = if playing {
                Duration::from_millis(player.cfg.poll_interval_ms.max(500))
            } else {
                IDLE_POLL
            };
            tokio::select! {
                _ = stop.wait() => break,
                _ = tokio::time::sleep(wait) => {}
            }
        }
    });
}

/// Body of the Web API's play command. `songs` are those of the list on the
/// screen: only an album or a playlist can be started in the middle, of
/// anything else the songs are sent.
fn web_play_body(context: Option<&str>, uri: &str, songs: &[String]) -> Value {
    let kind = |uri: &str| parse_spotify_uri(uri).map(|(kind, _)| kind);
    match (context, kind(uri)) {
        (None, Some(MusicKind::Track | MusicKind::Episode)) => json!({"uris": [uri]}),
        (None, _) => json!({"context_uri": uri}),
        (Some(list), _) => {
            if let Some(MusicKind::Album | MusicKind::Playlist) = kind(list) {
                return json!({"context_uri": list, "offset": {"uri": uri}});
            }
            match songs.iter().position(|s| s == uri) {
                Some(at) => json!({"uris": songs[at..]}),
                None => json!({"uris": [uri]}),
            }
        }
    }
}

/// The player, when it has something loaded: it ignores buttons otherwise.
fn loaded(player: &dyn LocalPlayer) -> ServiceResult<&dyn LocalPlayer> {
    match player.now() {
        Some(_) => Ok(player),
        None => Err(ServiceError::unavailable("Nothing is playing")),
    }
}

#[async_trait]
impl MusicPlayer for SpotifyPlayer {
    async fn search(
        &self,
        query: &str,
        kinds: &[MusicKind],
        limit: usize,
    ) -> ServiceResult<Vec<MusicItem>> {
        if query.trim().is_empty() {
            return Err(ServiceError::invalid("empty search"));
        }
        let Some(catalog) = self.catalog() else {
            self.need_web_api().await?;
            return self.search_kinds(query, kinds, limit).await;
        };
        if self.web_usable().await
            && let Ok(found) = self.search_kinds(query, kinds, limit).await
        {
            return Ok(found);
        }
        pages::search(catalog.as_ref(), query, kinds, limit).await
    }

    async fn play(&self, target: MusicTarget) -> ServiceResult<MusicItem> {
        // The Web API is only the better one for finding something.
        let player = self.local.get().map(Arc::as_ref);
        if let Some(player) = player.filter(|p| p.online() || p.now().is_some())
            && (!matches!(target, MusicTarget::Search { .. }) || !self.web_usable().await)
        {
            let command = self.local_command(&target).await?;
            let now = self.play_locally(player, command).await?;
            let uri = now.uri.unwrap_or_default();
            return Ok(MusicItem {
                kind: parse_spotify_uri(&uri).map_or(MusicKind::Track, |(kind, _)| kind),
                uri,
                title: now.title,
                subtitle: now.artist,
                duration_ms: now.duration_ms,
                image_url: now.image_url,
                artist_uri: now.artist_uri,
                album_uri: now.album_uri,
            });
        }
        let context = match &target {
            MusicTarget::InContext { context, .. } if !pages::is_list(context) => {
                return Err(ServiceError::invalid("not a Spotify URI"));
            }
            MusicTarget::InContext { context, .. } => Some(context.clone()),
            MusicTarget::Uri { uri } if uri == MusicPage::LIKED => Some(uri.clone()),
            _ => None,
        };
        let (uri, meta) = match target {
            // It has no address in the Web API: its songs are sent.
            MusicTarget::Uri { uri } if uri == MusicPage::LIKED => {
                let first = self.pages.songs(&uri).into_iter().next();
                let first = first.ok_or_else(|| {
                    ServiceError::unavailable("Open the liked songs first, then play them")
                })?;
                (first, None)
            }
            target => self.resolve(target).await?,
        };
        let device = self.device_id().await?;
        let kind = parse_spotify_uri(&uri)
            .map(|(k, _)| k)
            .unwrap_or(MusicKind::Track);
        let songs = context.as_deref().map(|c| self.pages.songs(c));
        let body = web_play_body(context.as_deref(), &uri, &songs.unwrap_or_default());
        self.api(
            reqwest::Method::PUT,
            "/me/player/play",
            &[("device_id", device)],
            Some(body),
        )
        .await?;
        let item = meta.unwrap_or_else(|| MusicItem {
            kind,
            uri: uri.clone(),
            title: uri.clone(),
            subtitle: None,
            duration_ms: None,
            image_url: None,
            artist_uri: None,
            album_uri: None,
        });
        self.pages.started(context.as_deref().unwrap_or(&uri));
        self.events.publish(CoreEvent::Foreground(AppId::Spotify));
        self.refresh_now().await;
        Ok(item)
    }

    async fn pause(&self) -> ServiceResult<()> {
        if let Some(player) = self.local().await {
            return player.send(LocalCommand::Pause);
        }
        let device = self.device_id().await?;
        self.api(
            reqwest::Method::PUT,
            "/me/player/pause",
            &[("device_id", device)],
            None,
        )
        .await?;
        let np = self
            .now_playing_json()
            .await
            .ok()
            .flatten()
            .and_then(|v| parse_now_playing(&v, Self::now_ms()));
        self.publish_now(np);
        Ok(())
    }

    async fn resume(&self) -> ServiceResult<()> {
        if let Some(player) = self.local().await {
            return local::resume(player).await;
        }
        let device = self.device_id().await?;
        self.api(
            reqwest::Method::PUT,
            "/me/player/play",
            &[("device_id", device)],
            None,
        )
        .await?;
        self.refresh_now().await;
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.local.get().is_none_or(|p| p.online())
    }

    fn is_starting(&self) -> bool {
        self.local.get().is_some_and(|p| p.is_starting())
    }

    async fn pick_up(&self, music: PickUp) -> ServiceResult<()> {
        let Some(player) = self.local.get() else {
            // Another device plays for the car. It remembers its own position.
            return self.resume().await;
        };
        if !player.online() {
            return Err(ServiceError::unavailable("Spotify is not connected"));
        }
        let Some(uri) = music.uri else {
            return local::go_on(player.as_ref()).await;
        };
        parse_spotify_uri(&uri).ok_or_else(|| ServiceError::invalid("not a Spotify URI"))?;
        let context = music.context_uri.filter(|c| pages::is_list(c));
        let list = context.as_ref().and_then(|list| {
            let (title, songs) = self.pages.list(list)?;
            Some(PlayedList {
                uri: list.clone(),
                title,
                songs,
            })
        });
        player.playing_list(list);
        let command = LocalCommand::PlayFrom {
            context,
            uri,
            position_ms: u32::try_from(music.position_ms).unwrap_or(0),
        };
        local::pick_up(player.as_ref(), command).await
    }

    async fn restart(&self) -> ServiceResult<Option<PickUp>> {
        let Some(player) = self.local.get() else {
            let text = "Spotify plays on another device: restart it there";
            return Err(ServiceError::not_supported(text));
        };
        let played = player.now().filter(|n| n.playing);
        player.restart();
        Ok(played.map(|played| PickUp {
            uri: played.uri,
            context_uri: played.context_uri,
            position_ms: played.position_ms.unwrap_or(0),
        }))
    }

    async fn is_online(&self) -> bool {
        self.local.get().is_none_or(|player| player.online())
    }

    async fn next(&self) -> ServiceResult<()> {
        if let Some(player) = self.local().await {
            return loaded(player)?.send(LocalCommand::Next);
        }
        let device = self.device_id().await?;
        self.api(
            reqwest::Method::POST,
            "/me/player/next",
            &[("device_id", device)],
            None,
        )
        .await?;
        self.refresh_now().await;
        Ok(())
    }

    async fn previous(&self) -> ServiceResult<()> {
        if let Some(player) = self.local().await {
            return loaded(player)?.send(LocalCommand::Previous);
        }
        let device = self.device_id().await?;
        self.api(
            reqwest::Method::POST,
            "/me/player/previous",
            &[("device_id", device)],
            None,
        )
        .await?;
        self.refresh_now().await;
        Ok(())
    }

    async fn seek(&self, to: SeekTo) -> ServiceResult<()> {
        if let Some(player) = self.local().await {
            let position = loaded(player)?.now().and_then(|n| n.position_ms);
            let ms = match to {
                SeekTo::Absolute { seconds } if !seconds.is_finite() || seconds < 0.0 => {
                    return Err(ServiceError::invalid("seek position must be zero or more"));
                }
                SeekTo::Absolute { seconds } => seconds * 1000.0,
                SeekTo::Relative { seconds } => position.unwrap_or(0) as f64 + seconds * 1000.0,
            };
            return player.send(LocalCommand::Seek(ms.max(0.0) as u32));
        }
        let device = self.device_id().await?;
        let position_ms = match to {
            SeekTo::Absolute { seconds } => {
                if !seconds.is_finite() || seconds < 0.0 {
                    return Err(ServiceError::invalid("seek position must be zero or more"));
                }
                (seconds * 1000.0) as u64
            }
            SeekTo::Relative { seconds } => {
                let now = self.now_playing_json().await?.unwrap_or(Value::Null);
                let current = now
                    .get("progress_ms")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                ((current + seconds * 1000.0).max(0.0)) as u64
            }
        };
        self.api(
            reqwest::Method::PUT,
            "/me/player/seek",
            &[
                ("device_id", device),
                ("position_ms", position_ms.to_string()),
            ],
            None,
        )
        .await?;
        self.refresh_now().await;
        Ok(())
    }

    async fn queue(&self, target: MusicTarget) -> ServiceResult<MusicItem> {
        if let (Some(player), Some(catalog)) = (self.local().await, self.catalog())
            && let MusicTarget::Search { query, kind } = &target
            && matches!(kind, None | Some(MusicKind::Track))
        {
            loaded(player)?;
            let found = pages::search(catalog.as_ref(), query, &[MusicKind::Track], 1).await?;
            let song = found
                .into_iter()
                .next()
                .ok_or_else(|| ServiceError::not_found("Spotify found no such song"))?;
            catalog.queue(&song.uri).await?;
            return Ok(song);
        }
        if let (Some(player), Some(catalog)) = (self.local().await, self.catalog())
            && let MusicTarget::Uri { uri } = &target
            && let Some((kind @ (MusicKind::Track | MusicKind::Episode), _)) =
                parse_spotify_uri(uri)
        {
            loaded(player)?;
            catalog.queue(uri).await?;
            return Ok(MusicItem {
                kind,
                uri: uri.clone(),
                title: uri.clone(),
                subtitle: None,
                duration_ms: None,
                image_url: None,
                artist_uri: None,
                album_uri: None,
            });
        }
        self.need_web_api().await?;
        let (uri, meta) = self.resolve(target).await?;
        let device = self.device_id().await?;
        self.api(
            reqwest::Method::POST,
            "/me/player/queue",
            &[("uri", uri.clone()), ("device_id", device)],
            None,
        )
        .await?;
        let kind = parse_spotify_uri(&uri)
            .map(|(k, _)| k)
            .unwrap_or(MusicKind::Track);
        Ok(meta.unwrap_or(MusicItem {
            kind,
            uri: uri.clone(),
            title: uri,
            subtitle: None,
            duration_ms: None,
            image_url: None,
            artist_uri: None,
            album_uri: None,
        }))
    }

    async fn set_volume(&self, percent: u8) -> ServiceResult<()> {
        if percent > 100 {
            return Err(ServiceError::invalid("volume is 0 to 100"));
        }
        if let Some(player) = self.local().await {
            return loaded(player)?.send(LocalCommand::Volume(percent));
        }
        let device = self.device_id().await?;
        self.api(
            reqwest::Method::PUT,
            "/me/player/volume",
            &[
                ("device_id", device),
                ("volume_percent", percent.to_string()),
            ],
            None,
        )
        .await?;
        self.refresh_now().await;
        Ok(())
    }

    async fn now_playing(&self) -> ServiceResult<Option<NowPlaying>> {
        let now = if let Some(player) = self.local().await {
            player.now()
        } else {
            let v = self.now_playing_json().await?;
            v.and_then(|v| self.seen_playing(&v))
        };
        if let Some(now) = &now {
            self.pages.heard(now);
        }
        Ok(now)
    }

    async fn set_liked(&self, liked: bool) -> ServiceResult<()> {
        if let (Some(player), Some(catalog)) = (self.local().await, self.catalog()) {
            let song = loaded(player)?.now().and_then(|n| n.uri);
            let song = song
                .filter(|u| matches!(parse_spotify_uri(u), Some((MusicKind::Track, _))))
                .ok_or_else(|| ServiceError::not_found("the current item cannot be saved"))?;
            catalog.save(&song, liked).await?;
            player.liked(&song, liked);
            self.pages.library_changed();
            return Ok(());
        }
        self.need_web_api().await?;
        let v = self
            .now_playing_json()
            .await?
            .ok_or_else(|| ServiceError::not_found("nothing is playing"))?;
        let uri = v
            .get("item")
            .and_then(|i| i.get("uri"))
            .and_then(Value::as_str)
            .ok_or_else(|| ServiceError::not_found("the current item cannot be saved"))?
            .to_string();
        // Saving goes through the library endpoint (UNCONFIRMED for 2026: see README).
        let method = if liked {
            reqwest::Method::PUT
        } else {
            reqwest::Method::DELETE
        };
        self.api(method, "/me/library", &[("uris", uri)], None)
            .await?;
        Ok(())
    }

    async fn set_shuffle(&self, on: bool) -> ServiceResult<()> {
        if let Some(player) = self.local().await {
            return loaded(player)?.send(LocalCommand::Shuffle(on));
        }
        let device = self.device_id().await?;
        self.api(
            reqwest::Method::PUT,
            "/me/player/shuffle",
            &[("state", on.to_string()), ("device_id", device)],
            None,
        )
        .await?;
        self.refresh_now().await;
        Ok(())
    }

    async fn set_repeat(&self, mode: RepeatMode) -> ServiceResult<()> {
        if let Some(player) = self.local().await {
            return loaded(player)?.send(LocalCommand::Repeat(mode));
        }
        let state = match mode {
            RepeatMode::Off => "off",
            RepeatMode::All => "context",
            RepeatMode::One => "track",
        };
        let device = self.device_id().await?;
        self.api(
            reqwest::Method::PUT,
            "/me/player/repeat",
            &[("state", state.to_string()), ("device_id", device)],
            None,
        )
        .await?;
        self.refresh_now().await;
        Ok(())
    }

    async fn browse(&self, uri: &str) -> ServiceResult<MusicPage> {
        if !pages::has_page(uri) {
            return Err(ServiceError::invalid("There is no page for this"));
        }
        if let Some(catalog) = self.catalog() {
            let page = self.pages.browse(catalog.as_ref(), uri).await;
            if page.is_err()
                && self.web_usable().await
                && let Ok((page, _)) = self.web_page(uri).await
            {
                return Ok(page);
            }
            return page;
        }
        if !self.web_usable().await {
            return Err(ServiceError::unavailable(NOT_CONNECTED));
        }
        if let Some(page) = self.pages.kept(WEB_ACCOUNT, uri) {
            return Ok(page);
        }
        let (page, complete) = tokio::time::timeout(pages::PAGE_TIME, self.web_page(uri))
            .await
            .map_err(|_| ServiceError::timeout("Spotify did not answer in time"))??;
        Ok(self.pages.keep(WEB_ACCOUNT, page, complete))
    }

    async fn radio(&self, uri: &str) -> ServiceResult<()> {
        let (Some(player), Some(catalog)) = (self.local.get(), self.catalog()) else {
            return Err(ServiceError::unavailable(NOT_CONNECTED));
        };
        let list = pages::radio(catalog.as_ref(), uri).await?;
        self.play_locally(player.as_ref(), LocalCommand::Play(list))
            .await
            .map(drop)
    }

    async fn picture(&self, url: &str) -> ServiceResult<Vec<u8>> {
        if !url.starts_with("spotify:playlist:") {
            return self.pictures.get(&self.client, url).await;
        }
        // A list without a picture shows the cover of its first song.
        let Some(catalog) = self.catalog() else {
            return Err(ServiceError::unavailable(NOT_CONNECTED));
        };
        let cover = pages::list_cover(catalog.as_ref(), url).await?;
        self.pictures.get(&self.client, &cover).await
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn a_player_that_starts_anew_tells_what_played_and_waits_for_nothing() {
        use crate::spotify_local::fake::FakeLocal;
        use crate::spotify_pages::fake::uri;
        for playing in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let base = "http://127.0.0.1:1".to_owned();
            let (player, _port, _events) = login_player(dir.path(), base).await;
            assert!(player.restart().await.is_err(), "another device plays");
            let fake = Arc::new(FakeLocal::new(false));
            player.attach_local(fake.clone());
            fake.load(&uri("track", "s1"), playing);
            assert!(player.is_online().await);
            let played = player.restart().await.unwrap();
            assert!(!player.is_online().await);
            let song = played.clone().and_then(|p| p.uri);
            assert_eq!(song, playing.then(|| uri("track", "s1")));
            // Too early, and then as soon as it is there.
            let Some(played) = played else { continue };
            let early = player.pick_up(played.clone()).await;
            assert!(matches!(early, Err(ServiceError::Unavailable(_))));
            fake.offline
                .store(false, std::sync::atomic::Ordering::SeqCst);
            player.pick_up(played).await.unwrap();
            assert!(matches!(
                fake.sent.lock().unwrap().as_slice(),
                [LocalCommand::PlayFrom { uri: song, .. }] if *song == uri("track", "s1")
            ));
        }
    }

    #[tokio::test]
    async fn music_of_the_last_drive_goes_on_without_taking_the_screen() {
        use crate::spotify_local::fake::FakeLocal;
        use crate::spotify_pages::fake::uri;
        let dir = tempfile::tempdir().unwrap();
        let (player, _port, events) = login_player(dir.path(), "http://127.0.0.1:1".into()).await;
        let fake = Arc::new(FakeLocal::new(false));
        player.attach_local(fake.clone());
        let mut rx = events.subscribe();
        let music = PickUp {
            uri: Some(uri("track", "s1")),
            context_uri: Some(uri("playlist", "p1")),
            position_ms: 61_000,
        };
        player.pick_up(music.clone()).await.unwrap();
        let from = LocalCommand::PlayFrom {
            context: music.context_uri.clone(),
            uri: uri("track", "s1"),
            position_ms: 61_000,
        };
        assert_eq!(*fake.sent.lock().unwrap(), [from]);
        let now = fake.state.lock().unwrap().now().unwrap();
        assert!(now.playing && now.position_ms.unwrap() >= 61_000);
        while let Ok(event) = rx.try_recv() {
            assert!(!matches!(event, CoreEvent::Foreground(_)));
        }
        // What is no list is left out, and what is no item is refused.
        let music = PickUp {
            context_uri: Some("spotify:search:words".into()),
            ..music
        };
        player.pick_up(music.clone()).await.unwrap();
        assert!(matches!(
            fake.sent.lock().unwrap().last(),
            Some(LocalCommand::PlayFrom { context: None, .. })
        ));
        let bad = PickUp {
            uri: Some("file:///etc/passwd".into()),
            ..music
        };
        assert!(player.pick_up(bad).await.is_err());
        // Without an item the player knows best.
        player.pick_up(PickUp::default()).await.unwrap();
        assert_eq!(
            fake.sent.lock().unwrap().last(),
            Some(&LocalCommand::Resume)
        );
    }

    use super::*;

    #[test]
    fn pkce_pair_is_consistent() {
        let v = code_verifier();
        assert_eq!(v.len(), 43);
        assert_eq!(code_challenge(&v).len(), 43);
        assert_eq!(
            code_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn authorize_url_carries_pkce_and_scopes() {
        let u = authorize_url(
            "https://accounts.spotify.com/",
            "cid",
            "http://127.0.0.1:8791/spotify/callback",
            "CH",
            "st",
        );
        assert!(u.starts_with(
            "https://accounts.spotify.com/authorize?response_type=code&client_id=cid"
        ));
        assert!(u.contains("code_challenge_method=S256"));
        assert!(u.contains("scope=user-read-playback-state+user-modify-playback-state"));
        assert!(!u.contains(' '));
    }

    #[test]
    fn callback_needs_the_matching_state() {
        let path = "/spotify/callback";
        assert_eq!(
            read_callback("/spotify/callback?code=C1&state=S1", path, "S1"),
            Callback::Code("C1".into())
        );
        assert_eq!(
            read_callback("/spotify/callback?code=C1&state=S2", path, "S1"),
            Callback::StateMismatch
        );
        assert_eq!(
            read_callback("/spotify/callback?code=C1", path, "S1"),
            Callback::StateMismatch
        );
        assert_eq!(
            read_callback("/spotify/callback?error=access_denied&state=S1", path, "S1"),
            Callback::Denied
        );
        assert_eq!(
            read_callback("/other?code=C1&state=S1", path, "S1"),
            Callback::Missing
        );
        assert_eq!(
            read_callback("/spotify/callback?code=&state=S1", path, "S1"),
            Callback::Missing
        );
        // An empty expected state never matches anything.
        assert!(!state_matches("", ""));
    }

    #[test]
    fn callback_values_are_decoded() {
        assert_eq!(
            read_callback(
                "/spotify/callback?state=a%2Bb&code=x%20y",
                "/spotify/callback",
                "a+b"
            ),
            Callback::Code("x y".into())
        );
    }

    #[test]
    fn redirect_must_be_loopback_http_with_a_port() {
        assert_eq!(
            loopback_redirect_path("http://127.0.0.1:8791/spotify/callback").as_deref(),
            Some("/spotify/callback")
        );
        assert!(loopback_redirect_path("https://127.0.0.1:8791/cb").is_none());
        assert!(loopback_redirect_path("http://car.local:8791/cb").is_none());
        assert!(loopback_redirect_path("http://0.0.0.0:8791/cb").is_none());
        assert!(loopback_redirect_path("http://127.0.0.1/cb").is_none());
    }

    /// A token endpoint on loopback that answers every request with `body`.
    async fn token_endpoint(body: &'static str) -> String {
        token_endpoint_with("200 OK", body).await
    }

    async fn token_endpoint_with(status: &'static str, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    // Read the whole request (head and form body) first.
                    let mut seen = Vec::new();
                    let mut buf = [0u8; 2048];
                    loop {
                        let text = String::from_utf8_lossy(&seen).to_ascii_lowercase();
                        if let Some(head_end) = text.find("\r\n\r\n") {
                            let body_len = text[..head_end]
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            if seen.len() >= head_end + 4 + body_len {
                                break;
                            }
                        }
                        match stream.read(&mut buf).await {
                            Ok(n) if n > 0 => seen.extend_from_slice(&buf[..n]),
                            _ => break,
                        }
                    }
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        format!("http://{addr}")
    }

    /// A port that was free a moment ago.
    async fn free_port() -> u16 {
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        probe.local_addr().unwrap().port()
    }

    async fn login_player(
        dir: &std::path::Path,
        accounts: String,
    ) -> (Arc<SpotifyPlayer>, u16, EventBus) {
        crate::install_test_crypto();
        let port = free_port().await;
        let mut cfg = Config::default();
        cfg.general.secrets_dir = dir.to_path_buf();
        cfg.general.enforce_secret_permissions = false;
        cfg.apps.spotify.client_id = "cid".into();
        cfg.apps.spotify.accounts_base = accounts;
        cfg.apps.spotify.redirect_uri = format!("http://127.0.0.1:{port}/spotify/callback");
        cfg.apps.spotify.refresh_token_file = "spotify_refresh_token".into();
        let events = EventBus::new(16);
        let client = crate::geocode::build_client(Duration::from_secs(5)).unwrap();
        let player = Arc::new(SpotifyPlayer::new(Arc::new(cfg), client, events.clone()));
        (player, port, events)
    }

    fn state_of(authorize: &str) -> String {
        url::Url::parse(authorize)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned())
            .unwrap()
    }

    async fn http_get(port: u16, target: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut reply = String::new();
        let _ = stream.read_to_string(&mut reply).await;
        reply
    }

    const CLIENT: &str = "0123456789abcdef0123456789ABCDEF";

    #[tokio::test]
    async fn the_address_from_the_phone_ends_the_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let accounts =
            token_endpoint(r#"{"access_token":"AT","expires_in":3600,"refresh_token":"RT-1"}"#)
                .await;
        let (player, port, _events) = login_player(dir.path(), accounts).await;
        let base = format!("http://127.0.0.1:{port}/spotify/callback");
        assert!(
            player
                .give_address(&format!("{base}?code=C&state=x"))
                .await
                .is_err()
        );
        let started = player.begin_login().await.unwrap();
        let state = state_of(&started.url);
        for bad in [
            "hello".to_string(),
            format!("{base}?code=C&state=other"),
            format!("{base}?state={state}"),
            format!("http://127.0.0.1:1/spotify/callback?code=C&state={state}"),
            format!("http://evil.example:{port}/spotify/callback?code=C&state={state}"),
            format!("http://127.0.0.1:{port}/other?code=C&state={state}"),
        ] {
            assert!(player.give_address(&bad).await.is_err(), "{bad}");
        }
        // None of them ended the sign-in.
        let good = format!("  {base}?code=C1&state={state}\n");
        player.give_address(&good).await.unwrap();
        assert_eq!(started.done.await, Ok(LoginEnd::SignedIn));
        assert!(player.signed_in().await);
        assert!(player.give_address(&good).await.is_err());
    }

    #[tokio::test]
    async fn a_stored_client_id_wins_and_ends_the_old_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        crate::install_test_crypto();
        let mut cfg = Config::default();
        cfg.general.secrets_dir = dir.path().to_path_buf();
        cfg.general.data_dir = dir.path().join("data");
        cfg.general.enforce_secret_permissions = false;
        cfg.apps.spotify.enabled = true;
        cfg.apps.spotify.client_id = String::new();
        cfg.apps.spotify.refresh_token_file = "rt".into();
        let cfg = Arc::new(cfg);
        let new = || {
            let client = crate::geocode::build_client(Duration::from_secs(5)).unwrap();
            SpotifyPlayer::new(cfg.clone(), client, EventBus::new(4))
        };
        let player = new();
        assert!(!player.configured());
        assert!(player.set_client_id(Some("too short")).await.is_err());
        std::fs::write(dir.path().join("rt"), "RT").unwrap();
        player
            .set_client_id(Some(&format!(" {CLIENT} ")))
            .await
            .unwrap();
        assert_eq!(player.client_id(), CLIENT);
        assert!(!dir.path().join("rt").exists());
        // The same one again keeps the sign-in.
        std::fs::write(dir.path().join("rt"), "RT").unwrap();
        player.set_client_id(Some(CLIENT)).await.unwrap();
        assert!(player.signed_in().await);
        let again = new();
        assert_eq!(again.client_id(), CLIENT);
        again.set_client_id(None).await.unwrap();
        assert!(!again.configured());
        assert!(!new().configured());
    }

    #[tokio::test]
    async fn the_player_in_the_car_works_without_the_web_api() {
        use crate::spotify_local::fake::FakeLocal;
        let dir = tempfile::tempdir().unwrap();
        // Any use of the Web API would fail: nobody is signed in there.
        let (player, _port, events) = login_player(dir.path(), "http://127.0.0.1:1".into()).await;
        let mut rx = events.subscribe();
        let fake = Arc::new(FakeLocal::new(false));
        player.attach_local(fake.clone());
        assert_eq!(player.now_playing().await.unwrap(), None);
        assert!(player.next().await.is_err());
        // Play takes over what the phone had.
        player.resume().await.unwrap();
        let now = player.now_playing().await.unwrap().unwrap();
        assert!(now.playing && now.image_url.is_some());
        player.next().await.unwrap();
        player.previous().await.unwrap();
        player
            .seek(SeekTo::Relative { seconds: 10.0 })
            .await
            .unwrap();
        player
            .seek(SeekTo::Absolute { seconds: 2.0 })
            .await
            .unwrap();
        player.set_volume(40).await.unwrap();
        player.pause().await.unwrap();
        assert!(!player.now_playing().await.unwrap().unwrap().playing);
        let search = MusicTarget::Search {
            query: "road songs".into(),
            kind: None,
        };
        let item = player.play(search).await.unwrap();
        assert_eq!(item.uri, "spotify:search:road+songs");
        assert!(player.browse(MusicPage::HOME).await.is_err());
        assert!(matches!(
            rx.try_recv(),
            Ok(CoreEvent::Foreground(carlink_core::apps::AppId::Spotify))
        ));
        let sent = fake.sent.lock().unwrap().clone();
        assert_eq!(
            [&sent[0], &sent[1], &sent[2], &sent[4], &sent[5], &sent[6]],
            [
                &LocalCommand::TakeOver,
                &LocalCommand::Next,
                &LocalCommand::Previous,
                &LocalCommand::Seek(2_000),
                &LocalCommand::Volume(40),
                &LocalCommand::Pause,
            ]
        );
        assert!(matches!(sent[3], LocalCommand::Seek(10_000..=12_000)));
        // What only the Web API has says so.
        for refused in [
            player.search("x", &[], 5).await.map(drop),
            player.set_liked(true).await,
        ] {
            assert!(matches!(refused, Err(ServiceError::NotSupported(_))));
        }
    }

    #[tokio::test]
    async fn the_music_screen_works_without_the_web_api() {
        use crate::spotify_local::fake::FakeLocal;
        use crate::spotify_pages::fake::{FakeCatalog, uri};
        let dir = tempfile::tempdir().unwrap();
        let (player, _port, _events) = login_player(dir.path(), "http://127.0.0.1:1".into()).await;
        let mut fake = FakeLocal::new(false);
        let songs = vec![uri("track", "s1"), uri("track", "s2")];
        fake.catalog = Some(Arc::new(FakeCatalog {
            songs: songs.clone(),
            ..FakeCatalog::default()
        }));
        let fake = Arc::new(fake);
        player.attach_local(fake.clone());

        let liked = player.browse(MusicPage::LIKED).await.unwrap();
        assert_eq!(liked.sections[0].items[1].uri, songs[1]);
        let target = MusicTarget::InContext {
            context: MusicPage::LIKED.into(),
            uri: songs[1].clone(),
        };
        assert_eq!(player.play(target).await.unwrap().uri, songs[1]);
        player.set_shuffle(true).await.unwrap();
        assert_eq!(
            player.now_playing().await.unwrap().unwrap().shuffle,
            Some(true)
        );
        player.radio(&uri("artist", "Tom")).await.unwrap();
        let all = MusicTarget::Uri {
            uri: MusicPage::LIKED.into(),
        };
        player.play(all).await.unwrap();
        let album = MusicTarget::Search {
            query: "wildflowers".into(),
            kind: Some(MusicKind::Album),
        };
        player.play(album).await.unwrap();
        assert_eq!(
            *fake.sent.lock().unwrap(),
            [
                LocalCommand::PlayIn {
                    context: MusicPage::LIKED.into(),
                    uri: songs[1].clone(),
                },
                LocalCommand::Shuffle(true),
                LocalCommand::Play(uri("playlist", "mix")),
                LocalCommand::Play(MusicPage::LIKED.into()),
                LocalCommand::Play(uri("album", "wild")),
            ]
        );
        assert!(!player.search("tom", &[], 5).await.unwrap().is_empty());
        let nowhere = MusicTarget::InContext {
            context: "spotify:user:me".into(),
            uri: songs[0].clone(),
        };
        assert!(player.play(nowhere).await.is_err());
        assert!(player.browse("spotify:user:me").await.is_err());
        assert!(player.picture("https://evil.example/x").await.is_err());
    }

    #[test]
    fn the_web_api_starts_a_list_at_a_song() {
        let song = |n: &str| format!("spotify:track:{n:0>22}");
        let songs = [song("1"), song("2"), song("3")];
        let album = format!("spotify:album:{:0>22}", 1);
        assert_eq!(
            web_play_body(Some(&album), &songs[1], &songs),
            json!({"context_uri": album, "offset": {"uri": songs[1]}})
        );
        assert_eq!(
            web_play_body(Some(MusicPage::LIKED), &songs[1], &songs),
            json!({"uris": [songs[1], songs[2]]})
        );
        assert_eq!(
            web_play_body(None, &album, &[]),
            json!({"context_uri": album})
        );
        assert_eq!(
            web_play_body(None, &songs[0], &[]),
            json!({"uris": [songs[0]]})
        );
    }

    #[tokio::test]
    async fn idle_connection_does_not_take_the_place_of_the_real_callback() {
        let dir = tempfile::tempdir().unwrap();
        let accounts =
            token_endpoint(r#"{"access_token":"AT","expires_in":3600,"refresh_token":"RT-1"}"#)
                .await;
        let (player, port, _events) = login_player(dir.path(), accounts).await;
        assert!(player.configured());
        assert!(!player.signed_in().await);

        let login = player.begin_login().await.unwrap();
        let state = state_of(&login.url);

        // A browser preconnect: connects first and never sends a byte.
        let idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        // A request for something else is answered and does not end the login.
        let other = http_get(port, "/favicon.ico").await;
        assert!(other.starts_with("HTTP/1.1 404"), "{other}");

        // The real redirect is served long before the idle one times out.
        let reply = tokio::time::timeout(
            CALLBACK_READ_TIMEOUT - Duration::from_secs(1),
            http_get(port, &format!("/spotify/callback?code=C1&state={state}")),
        )
        .await
        .expect("the callback is served while another connection idles");
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        assert!(player.signed_in().await);
        let saved = std::fs::read_to_string(dir.path().join("spotify_refresh_token")).unwrap();
        assert_eq!(saved, "RT-1");
        // The reply page is static: nothing from the request is echoed.
        assert!(!reply.contains("C1") && !reply.contains(&state));
        assert_eq!(login.done.await, Ok(LoginEnd::SignedIn));
        drop(idle);
    }

    #[tokio::test]
    async fn a_second_login_replaces_the_first_and_its_port() {
        let dir = tempfile::tempdir().unwrap();
        let accounts =
            token_endpoint(r#"{"access_token":"AT","expires_in":3600,"refresh_token":"RT-2"}"#)
                .await;
        let (player, port, _events) = login_player(dir.path(), accounts).await;
        let first = player.begin_login().await.unwrap();
        // The first login is still waiting; starting again must not report a busy port.
        let second = player.begin_login().await.unwrap();
        let (old_state, new_state) = (state_of(&first.url), state_of(&second.url));
        assert!(first.done.await.is_err(), "the first one was cancelled");
        assert_ne!(old_state, new_state);
        // Only the second login's state is accepted now.
        let reply = http_get(
            port,
            &format!("/spotify/callback?code=C2&state={new_state}"),
        )
        .await;
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        assert!(player.signed_in().await);
    }

    #[tokio::test]
    async fn wrong_state_ends_the_login_without_saving() {
        let dir = tempfile::tempdir().unwrap();
        let accounts =
            token_endpoint(r#"{"access_token":"AT","expires_in":3600,"refresh_token":"RT-3"}"#)
                .await;
        let (player, port, _events) = login_player(dir.path(), accounts).await;
        let login = player.begin_login().await.unwrap();
        let reply = http_get(port, "/spotify/callback?code=C3&state=forged").await;
        assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
        assert!(!player.signed_in().await);
        assert_eq!(login.done.await, Ok(LoginEnd::Refused));
    }

    #[tokio::test]
    async fn a_cancelled_login_frees_its_port() {
        let dir = tempfile::tempdir().unwrap();
        let (player, port, _events) = login_player(dir.path(), "http://127.0.0.1:9".into()).await;
        let login = player.begin_login().await.unwrap();
        player.cancel_login().await;
        assert!(login.done.await.is_err());
        assert!(TcpListener::bind(("127.0.0.1", port)).await.is_ok());
    }

    #[tokio::test]
    async fn a_refused_token_signs_out_but_an_outage_does_not() {
        for (status, signed_in) in [("400 Bad Request", false), ("503 Unavailable", true)] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("spotify_refresh_token"), "RT").unwrap();
            let accounts = token_endpoint_with(status, "{}").await;
            let (player, _port, _events) = login_player(dir.path(), accounts).await;
            assert!(player.signed_in().await);
            assert!(player.access_token().await.is_err());
            assert_eq!(player.signed_in().await, signed_in, "{status}");
            assert_eq!(*player.refused().borrow(), !signed_in);
        }
    }

    #[tokio::test]
    async fn a_refused_token_is_reported_and_tried_only_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("spotify_refresh_token"), "RT").unwrap();
        let accounts = token_endpoint_with("400 Bad Request", "{}").await;
        let (player, _port, _events) = login_player(dir.path(), accounts).await;
        let mut refused = player.refused();
        assert!(player.access_token().await.is_err());
        assert!(*refused.borrow_and_update());
        // The poller asks again every few seconds.
        let again = player.access_token().await;
        assert!(matches!(again, Err(ServiceError::Denied(_))));
        assert!(!refused.has_changed().unwrap(), "refused a second time");
    }

    #[tokio::test]
    async fn a_new_sign_in_wins_over_a_refresh_that_is_still_running() {
        let dir = tempfile::tempdir().unwrap();
        let accounts =
            token_endpoint(r#"{"access_token":"AT","expires_in":3600,"refresh_token":"NEW"}"#)
                .await;
        let (player, port, _events) = login_player(dir.path(), accounts).await;
        let login = player.begin_login().await.unwrap();
        let target = format!("/spotify/callback?code=C&state={}", state_of(&login.url));
        // A refresh with the old token holds the lock while it waits.
        let refresh = player.token.lock().await;
        let browser = tokio::spawn(async move { http_get(port, &target).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        player.refused.send_replace(true);
        player.save_refresh("ROTATED-OLD".into()).await.unwrap();
        drop(refresh);
        assert!(browser.await.unwrap().starts_with("HTTP/1.1 200"));
        assert!(player.signed_in().await);
        let saved = std::fs::read_to_string(dir.path().join("spotify_refresh_token")).unwrap();
        assert_eq!(saved, "NEW");
    }

    #[tokio::test]
    async fn unsaved_refresh_token_is_reported_on_the_screen() {
        let dir = tempfile::tempdir().unwrap();
        let (player, _port, events) = login_player(dir.path(), "http://127.0.0.1:9".into()).await;
        let mut rx = events.subscribe();
        // The secrets "directory" is a file: nothing can be written below it.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let mut cfg = (*player.root).clone();
        cfg.general.secrets_dir = blocker;
        let client = crate::geocode::build_client(Duration::from_secs(1)).unwrap();
        let broken = SpotifyPlayer::new(Arc::new(cfg), client, events.clone());
        assert!(broken.save_refresh("RT".into()).await.is_err());
        let toast = rx.try_recv().unwrap();
        assert_eq!(
            toast,
            CoreEvent::Toast {
                level: ToastLevel::Warning,
                text: SAVE_FAILED_TOAST.into()
            }
        );
    }

    #[tokio::test]
    async fn login_needs_a_client_id() {
        let dir = tempfile::tempdir().unwrap();
        let (player, _port, events) = login_player(dir.path(), "http://127.0.0.1:9".into()).await;
        let mut cfg = (*player.root).clone();
        cfg.apps.spotify.client_id = String::new();
        let client = crate::geocode::build_client(Duration::from_secs(1)).unwrap();
        let bare = Arc::new(SpotifyPlayer::new(Arc::new(cfg), client, events));
        assert!(!bare.configured());
        assert!(matches!(
            bare.begin_login().await,
            Err(ServiceError::InvalidArgument(_))
        ));
    }

    #[test]
    fn form_bodies_are_encoded() {
        assert_eq!(form_body(&[("a", "x y"), ("b", "c&d")]), "a=x+y&b=c%26d");
    }

    #[test]
    fn token_reply() {
        let v = json!({"access_token": "AT", "token_type": "Bearer", "expires_in": 3600, "refresh_token": "RT2"});
        let r = parse_token_reply(&v).unwrap();
        assert_eq!(r.access_token, "AT");
        assert_eq!(r.refresh_token.as_deref(), Some("RT2"));
        assert!(parse_token_reply(&json!({"error": "invalid_grant"})).is_none());
    }

    #[test]
    fn spotify_uris() {
        assert_eq!(
            parse_spotify_uri("spotify:track:4uLU6hMCjMI75M1A2tKUQC"),
            Some((MusicKind::Track, "4uLU6hMCjMI75M1A2tKUQC".into()))
        );
        assert!(parse_spotify_uri("spotify:user:someone").is_none());
        assert!(parse_spotify_uri("spotify:track:short").is_none());
        assert!(parse_spotify_uri("spotify:track:4uLU6hMCjMI75M1A2tKUQC;rm").is_none());
        assert!(parse_spotify_uri("https://open.spotify.com/track/x").is_none());
    }

    #[test]
    fn a_search_request_never_asks_for_more_than_ten() {
        let requests = |wanted| search_requests(wanted).collect::<Vec<_>>();
        assert_eq!(requests(0), [(1, 0)]);
        assert_eq!(requests(1), [(1, 0)]);
        assert_eq!(requests(10), [(10, 0)]);
        assert_eq!(requests(11), [(10, 0), (1, 10)]);
        assert_eq!(requests(20), [(10, 0), (10, 10)]);
        assert_eq!(requests(500).len(), 5);
    }

    /// Limit and offset of each search that arrived.
    type Asked = Arc<Mutex<Vec<(usize, usize)>>>;

    /// A Web API with `total` songs and one artist, which refuses requests
    /// for more than ten and fails from offset `broken_from` on.
    async fn search_api(total: usize, broken_from: usize) -> (String, Asked) {
        let asked = Asked::default();
        let notes = asked.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut stream = BufReader::new(stream);
                let mut first = String::new();
                stream.read_line(&mut first).await.unwrap();
                let mut line = String::new();
                while stream.read_line(&mut line).await.unwrap() > 2 {
                    line.clear();
                }
                let target = first.split(' ').nth(1).unwrap();
                let url = url::Url::parse(&format!("http://x{target}")).unwrap();
                assert_eq!(url.path(), "/search");
                let number = |key: &str| {
                    let mut pairs = url.query_pairs();
                    pairs
                        .find(|(k, _)| k == key)
                        .map(|(_, v)| v.parse::<usize>().unwrap())
                };
                let limit = number("limit").unwrap();
                let offset = number("offset").unwrap_or(0);
                notes.lock().unwrap().push((limit, offset));
                let end = total.min(offset + limit);
                let songs: Vec<Value> = (offset..end)
                    .map(|n| json!({"name": format!("Song {n}"), "uri": format!("song:{n}")}))
                    .collect();
                let next = (end < total).then_some("more");
                // The same artist on each page, as when results move.
                let body = json!({
                    "artists": {"items": [{"name": "A", "uri": "artist:a"}], "next": null},
                    "tracks": {"items": songs, "next": next},
                })
                .to_string();
                let status = match (limit, offset) {
                    (11.., _) => "400 Bad Request",
                    (_, from) if from >= broken_from => "500 Internal Server Error",
                    _ => "200 OK",
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
                let _ = stream.shutdown().await;
            }
        });
        (base, asked)
    }

    #[tokio::test]
    async fn a_long_search_comes_in_pages() {
        const NEVER: usize = usize::MAX;
        for (wanted, total, broken_from, requests, songs) in [
            (1, 40, NEVER, vec![(1, 0)], 1),
            (10, 40, NEVER, vec![(10, 0)], 10),
            (11, 40, NEVER, vec![(10, 0), (1, 10)], 11),
            (20, 40, NEVER, vec![(10, 0), (10, 10)], 20),
            // There is no more to ask for.
            (20, 7, NEVER, vec![(10, 0)], 7),
            // The first page stays when the second fails.
            (20, 40, 10, vec![(10, 0), (10, 10)], 10),
        ] {
            let (api_base, asked) = search_api(total, broken_from).await;
            let dir = tempfile::tempdir().unwrap();
            let (mut player, _port, _events) = login_player(dir.path(), api_base.clone()).await;
            let inner = Arc::get_mut(&mut player).unwrap();
            inner.api_base = api_base;
            inner.token.get_mut().value =
                Some(("AT".into(), Instant::now() + Duration::from_secs(3600)));
            let found = player.search_kinds("road", &[], wanted).await.unwrap();
            assert_eq!(*asked.lock().unwrap(), requests, "{wanted} of {total}");
            let uris: Vec<&str> = found.iter().map(|i| i.uri.as_str()).collect();
            let mut want = vec!["artist:a".to_string()];
            want.extend((0..songs).map(|n| format!("song:{n}")));
            assert_eq!(uris, want);
        }
    }

    #[test]
    fn a_later_search_page_joins_its_kinds() {
        let page = |album: &str, songs: &[&str]| {
            let items = |uris: &[&str]| -> Vec<Value> {
                uris.iter()
                    .map(|uri| json!({"name": uri, "uri": uri}))
                    .collect()
            };
            parse_search(&json!({
                "albums": {"items": items(&[album])},
                "tracks": {"items": items(songs)},
            }))
        };
        let mut found = page("a1", &["t1"]);
        add_search_page(&mut found, page("a2", &["t1", "t2"]));
        let uris: Vec<&str> = found.iter().map(|i| i.uri.as_str()).collect();
        assert_eq!(uris, ["a1", "a2", "t1", "t2"]);
    }

    #[test]
    fn search_skips_null_items() {
        let v = json!({
            "tracks": {"items": [{"name": "Free Fallin'", "uri": "spotify:track:4uLU6hMCjMI75M1A2tKUQC",
                "duration_ms": 258000, "artists": [{"name": "Tom Petty"}], "album": {"name": "Full Moon Fever", "images": [{"url": "https://i/x.jpg"}]}}]},
            "playlists": {"items": [null, {"name": "Road Trip", "uri": "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M", "owner": {"display_name": "Spotify"}}]}
        });
        let items = parse_search(&v);
        assert_eq!(items.len(), 2);
        let track = items.iter().find(|i| i.kind == MusicKind::Track).unwrap();
        assert_eq!(track.subtitle.as_deref(), Some("Tom Petty"));
        assert_eq!(track.duration_ms, Some(258_000));
        assert_eq!(track.image_url.as_deref(), Some("https://i/x.jpg"));
        let pl = items
            .iter()
            .find(|i| i.kind == MusicKind::Playlist)
            .unwrap();
        assert_eq!(pl.subtitle.as_deref(), Some("Spotify"));
    }

    #[test]
    fn devices_and_now_playing() {
        let d = json!({"devices": [{"id": "abc", "name": "Bronco", "is_active": true}, {"id": "x", "name": "Laptop"}]});
        let devices = parse_devices(&d);
        assert_eq!(devices[0], ("Bronco".into(), "abc".into(), true));
        assert!(!devices[1].2);

        let np = json!({"is_playing": true, "progress_ms": 1200, "device": {"name": "Kitchen", "volume_percent": 40},
            "item": {"name": "Wildflowers", "uri": "spotify:track:4uLU6hMCjMI75M1A2tKUQC", "duration_ms": 200000,
                     "artists": [{"name": "Tom Petty"}, {"name": "Guest"}], "album": {"name": "Wildflowers"}}});
        let now = parse_now_playing(&np, 42).unwrap();
        assert_eq!(now.artist.as_deref(), Some("Tom Petty, Guest"));
        assert_eq!(now.position_ms, Some(1200));
        assert_eq!(now.volume_pct, Some(40));
        assert_eq!(now.device.as_deref(), Some("Kitchen"));
        assert!(now.playing);
        assert!(parse_now_playing(&json!({"item": null}), 0).is_none());
    }
}
