//! YouTube in a Chromium kiosk, controlled through the DevTools protocol.
//!
//! The browser is a separate Wayland client (spec 06 section 3). This module
//! starts it when needed, keeps one page session, and implements
//! [`VideoPlayer`]. Every script sent to the page is a fixed template; the
//! only values interpolated are numbers, or identifiers that were checked
//! first. Video codecs other than H.264 are refused in the page (spec 06 3.2).

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::apps::{SeekTo, VideoItem, VideoStatus, VideoTarget};
use carlink_core::config::YouTubeConfig;
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::services::VideoPlayer;
use carlink_core::{ServiceError, ServiceResult};
use serde_json::Value;
use tokio::process::Child;
use tokio::sync::{Mutex, watch};
use url::Url;

use crate::cdp::{self, CdpError, CdpSocket};
use crate::field::{self, After, with_field};
use crate::process::{self, ChildEnv};
use crate::uri::host_allowed;

mod autoplay;
mod full_screen;
#[cfg(test)]
mod page_tests;
mod window;

pub use full_screen::FULL_SCREEN_JS;

/// Page-side guard: refuses VP9, VP8 and AV1 so the software decoder only
/// sees H.264 (spec 06 section 3.2). Injected before any page script runs.
pub const CODEC_GUARD_JS: &str = r#"
(() => {
  // Marks this document as guarded, so a later DevTools session can tell
  // whether the page it found was loaded before the guard existed.
  try { Object.defineProperty(window, '__carlinkCodecGuard', { value: true }); } catch (e) {}
  const deny = (t) => typeof t === 'string' && /vp0?9|av01/i.test(t);
  // typeof, not a bare name: an undefined global must not throw and stop
  // the rest of the guard from installing.
  const ms = typeof MediaSource !== 'undefined' ? MediaSource : undefined;
  const isType = ms && ms.isTypeSupported;
  if (isType) {
    ms.isTypeSupported = function (t) { return deny(t) ? false : isType.call(this, t); };
  }
  if (typeof HTMLMediaElement !== 'undefined') {
    const canPlay = HTMLMediaElement.prototype.canPlayType;
    HTMLMediaElement.prototype.canPlayType = function (t) { return deny(t) ? '' : canPlay.call(this, t); };
  }
})();
"#;

/// Page-side style, injected with the guard: no mouse pointer on a touch
/// screen, and no voice button of the site, which needs a Google speech
/// service that Chromium builds do not have. An adopted style sheet is not
/// subject to the site's content policy.
pub const PAGE_STYLE_JS: &str = r#"
(() => {
  try {
    const sheet = new CSSStyleSheet();
    sheet.replaceSync('*{cursor:none!important}#voice-search-button{display:none!important}');
    document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
  } catch (e) {}
})();
"#;

/// Injected into every page: no menu on a long press. Its "Open link in new
/// tab" would open a window that nobody controls.
pub(crate) const NO_MENU_JS: &str =
    "addEventListener('contextmenu', e => e.preventDefault(), true);";

/// Leaves fullscreen, or goes one entry back in the site's own history (which
/// restores the list's scroll position). Answers `false` on the first page.
const BACK_JS: &str = r#"(() => {
  if (window.__carlinkFull?.full?.()) { __carlinkFull.leave(); return true; }
  if (document.fullscreenElement) { document.exitFullscreen(); return true; }
  const can = typeof navigation !== 'undefined' ? navigation.canGoBack : history.length > 1;
  if (can) { history.back(); }
  return can;
})()"#;

/// The next video, or the next Short on a page of Shorts.
const NEXT_JS: &str = r#"(async () => {
  if (window.__carlinkFull?.look().kind === 'short') {
    await __carlinkFull.turn(1, 4000);
    return true;
  }
  const b = document.querySelector('.ytp-next-button');
  if (b) { b.click(); }
  return true;
})()"#;

/// The one before it.
const PREVIOUS_JS: &str = r#"(async () => {
  if (window.__carlinkFull?.look().kind === 'short') {
    await __carlinkFull.turn(-1, 4000);
    return true;
  }
  const b = document.querySelector('.ytp-prev-button');
  if (b) { b.click(); } else { history.back(); }
  return true;
})()"#;

/// Where typed words go when no field was tapped: a search on the site.
const SEARCH_BOX_JS: &str = "document.querySelector('input[name=\"search_query\"]')";

/// `true` when the current document is a real page that was loaded before
/// the codec guard was registered (the first `--app=` page, or a page found
/// in a browser that was already running).
pub const GUARD_MISSING_JS: &str =
    "(() => location.href !== 'about:blank' && window.__carlinkCodecGuard !== true)()";

/// How long one browser command may take at most.
const SCRIPT_BUDGET: Duration = Duration::from_secs(6);

/// How long the one reload that installs the codec guard may take.
const GUARD_RELOAD_BUDGET: Duration = Duration::from_secs(15);

/// Whether a command may start the browser. Only launching, searching and
/// playing may; status reads and transport commands attach to a running
/// browser or report that the player is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Start {
    /// Start the browser when none is running.
    Allowed,
    /// Attach to a running browser only.
    Never,
}

fn not_open() -> ServiceError {
    ServiceError::unavailable("YouTube is not open")
}

/// The quality range the player is asked for, for a height cap.
pub fn quality_for_height(max_height: u32) -> &'static str {
    match max_height {
        0..=144 => "tiny",
        145..=240 => "small",
        241..=360 => "medium",
        361..=480 => "large",
        481..=720 => "hd720",
        721..=1080 => "hd1080",
        _ => "highres",
    }
}

/// Command line of the kiosk browser (spec 06 section 3.1, without automation flags).
pub fn chromium_args(cfg: &YouTubeConfig) -> Vec<String> {
    let mut args = vec![
        "--ozone-platform=wayland".to_string(),
        format!("--user-data-dir={}", cfg.profile_dir.display()),
        "--no-first-run".into(),
        // Its window may fill the screen without a word about the Esc key (`youtube/window.rs`).
        "--kiosk".into(),
        "--noerrdialogs".into(),
        // No desktop keyring: its password prompt, which nobody sees, would hold
        // up every page for ever. Sign-ins are kept in the profile (mode 0700).
        "--password-store=basic".into(),
        "--disable-session-crashed-bubble".into(),
        // A link to another site would open a window that nobody controls.
        "--block-new-web-contents".into(),
        "--autoplay-policy=no-user-gesture-required".into(),
        "--remote-debugging-address=127.0.0.1".into(),
        format!("--remote-debugging-port={}", cfg.devtools_port),
        "--enable-features=OverlayScrollbar".into(),
        "--touch-events=enabled".into(),
        format!(
            "--force-device-scale-factor={:.2}",
            f32::from(cfg.page_scale_pct.clamp(50, 300)) / 100.0
        ),
        format!("--app={}", cfg.home_url),
    ];
    if cfg.dark {
        args.push("--force-dark-mode".into());
    }
    args.extend(cfg.chromium_args.iter().cloned());
    args
}

/// A YouTube video id: eleven URL-safe characters.
pub fn valid_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Seconds from a result's length label ("3:05", "1:02:33").
pub fn parse_duration_text(text: &str) -> Option<u32> {
    let parts: Vec<u32> = text
        .trim()
        .split(':')
        .map(|p| p.trim().parse::<u32>())
        .collect::<Result<_, _>>()
        .ok()?;
    match parts.as_slice() {
        [m, s] => Some(m * 60 + s),
        [h, m, s] => Some(h * 3600 + m * 60 + s),
        _ => None,
    }
}

/// Checks a URL the player may open: https, an allowed host, a YouTube path.
pub fn checked_url(raw: &str, allowed: &[String]) -> ServiceResult<Url> {
    let url = Url::parse(raw).map_err(|_| ServiceError::invalid("not a valid URL"))?;
    if !host_allowed(&url, allowed) {
        return Err(ServiceError::denied(
            "that site is not allowed in the player",
        ));
    }
    Ok(url)
}

/// The video the driver means. The site keeps the player of the last page beside
/// a Short, so the first one is often not the one that plays. The one that was
/// heard last is remembered, so that it is the one that goes on. Only a Short that is
/// silent from its beginning, because a call came, is not that one: there it is the one
/// that shows.
const VIDEO_JS: &str = r#"(() => {
  const heard = [...document.querySelectorAll('video')]
    .find(v => !v.paused && !v.ended && !v.muted && v.volume > 0);
  if (heard) { window.__carlinkVideo = heard; }
  const last = heard ?? window.__carlinkFull?.short?.() ?? window.__carlinkVideo;
  return last && last.isConnected ? last : document.querySelector('video');
})()"#;

/// Runs `call` on that video, `v`.
fn on_video_js(call: &str) -> String {
    format!("(() => {{ const v = {VIDEO_JS}; if (v) {{ {call}; }} return true; }})()")
}

fn status_js() -> String {
    let body = r#"
  return {
    open: true,
    title: document.title.replace(/ - YouTube$/, ''),
    url: location.href,
    playing: v ? !v.paused && !v.ended : false,
    muted: v ? v.muted : false,
    volume_pct: v ? Math.round(v.volume * 100) : null,
    position_s: v ? v.currentTime : null,
    duration_s: v && isFinite(v.duration) ? v.duration : null,
    fullscreen: window.__carlinkFull?.full?.() ?? !!document.fullscreenElement,
    text_field: report()
  };
"#;
    with_field(&format!("const v = {VIDEO_JS};{body}"))
}

fn results_js(limit: usize) -> String {
    format!(
        r#"[...document.querySelectorAll('ytd-video-renderer')].slice(0, {limit}).map(r => {{
  const a = r.querySelector('a#video-title');
  const c = r.querySelector('ytd-channel-name #text, #channel-name #text');
  const len = r.querySelector('ytd-thumbnail-overlay-time-status-renderer #text, span.ytd-thumbnail-overlay-time-status-renderer');
  return {{ href: a ? a.href : '', title: a ? (a.title || a.textContent.trim()) : '',
           channel: c ? c.textContent.trim() : null, length: len ? len.textContent.trim() : null }};
}})"#
    )
}

/// Whether a page is ours, or the blank one a close leaves behind.
pub(crate) fn is_our_page(url: &str, allowed: &[String]) -> bool {
    url == "about:blank" || Url::parse(url).is_ok_and(|u| host_allowed(&u, allowed))
}

#[derive(Debug, Default)]
struct Inner {
    child: Option<Child>,
    socket: Option<CdpSocket>,
    /// Moves the window for the page. Replaced with each new session.
    keeper: Option<window::WindowKeeper>,
    open: bool,
    /// Browsers started since the last healthy session.
    spawns: u32,
    /// Earliest time another browser may be started.
    next_spawn: Option<tokio::time::Instant>,
    /// The page did not answer (it crashed or hangs) and has not since. When
    /// a new session does not get through either, the browser is replaced.
    silent: bool,
}

/// Wait before starting the browser again, after `spawns` starts without a
/// healthy session: 1, 2, 5, then 10 seconds.
pub fn respawn_delay(spawns: u32) -> Duration {
    const STEPS_S: [u64; 4] = [1, 2, 5, 10];
    let index = spawns.saturating_sub(1).min(3) as usize;
    Duration::from_secs(STEPS_S[index])
}

/// Whether the page itself is dead or hangs. The browser may still run and
/// accept new sessions, all of them just as useless.
fn page_is_silent(error: &CdpError) -> bool {
    match error {
        CdpError::Timeout => true,
        CdpError::Protocol(text) => text.to_ascii_lowercase().contains("crashed"),
        CdpError::Io(_) | CdpError::Unreachable => false,
    }
}

/// Maps a broken DevTools link or a dead page to an error the driver can read,
/// and forgets the session, so the next command reconnects. Other protocol
/// errors keep it.
fn link_lost(inner: &mut Inner, error: CdpError) -> ServiceError {
    let silent = page_is_silent(&error);
    if silent || !matches!(error, CdpError::Protocol(_)) {
        inner.socket = None;
        inner.silent |= silent;
    }
    tracing::warn!(%error, "a YouTube browser command failed");
    match error {
        CdpError::Unreachable | CdpError::Io(_) => {
            ServiceError::unavailable("YouTube lost its connection. Try again")
        }
        CdpError::Timeout => ServiceError::timeout("YouTube did not answer. Try again"),
        CdpError::Protocol(_) => ServiceError::backend("YouTube had a problem. Try again"),
    }
}

/// The YouTube player. Commands are serialised by one lock.
#[derive(Debug)]
pub struct YouTubePlayer {
    cfg: YouTubeConfig,
    /// Session environment (compositor socket) for the browser process.
    env: ChildEnv,
    events: EventBus,
    inner: Mutex<Inner>,
    /// Whether the next Short comes by itself.
    autoplay: watch::Sender<bool>,
    /// Something else has the sound of the car.
    held: AtomicBool,
}

impl YouTubePlayer {
    /// Creates the player; the browser starts on first use, with `env`
    /// added to its environment (see [`ChildEnv::session`]).
    pub fn new(cfg: YouTubeConfig, env: ChildEnv, events: EventBus) -> Self {
        Self {
            autoplay: watch::Sender::new(cfg.shorts_autoplay),
            held: AtomicBool::new(false),
            cfg,
            env,
            events,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Opens YouTube, or brings it back: starts the browser when none runs,
    /// otherwise only asks for its page to be shown. A page that is open
    /// keeps its state and goes on playing; only the blank page that
    /// [`VideoPlayer::close`] leaves behind is replaced by the start page.
    pub async fn open(&self) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        self.ensure(&mut inner, Start::Allowed).await?;
        if let Err(first) = self.show_page(&mut inner).await {
            // The session was of a browser that has gone since: connect
            // again (which starts a new browser when needed) and retry once.
            if inner.socket.is_some() {
                return Err(first);
            }
            self.ensure(&mut inner, Start::Allowed).await?;
            self.show_page(&mut inner).await?;
        }
        self.publish(&mut inner).await;
        Ok(())
    }

    /// Ends the browser with everything in it, and starts a new one with the start page.
    pub async fn restart(&self) -> ServiceResult<()> {
        if !self.cfg.enabled {
            return Err(ServiceError::not_supported("YouTube is turned off"));
        }
        self.end().await;
        self.open().await
    }

    /// Ends the browser with everything in it. The next look at YouTube starts another.
    pub async fn end(&self) {
        {
            let mut inner = self.inner.lock().await;
            self.stop_browser(&mut inner).await;
            inner.open = false;
        }
        self.events
            .publish(CoreEvent::Video(VideoStatus::default()));
    }

    async fn show_page(&self, inner: &mut Inner) -> ServiceResult<()> {
        let blank = self
            .script(inner, "location.href === 'about:blank'")
            .await?
            .as_bool()
            == Some(true);
        if blank {
            let home = self.cfg.home_url.clone();
            self.navigate(inner, &home).await?;
        }
        let socket = inner
            .socket
            .as_mut()
            .ok_or_else(|| ServiceError::unavailable("browser session missing"))?;
        if let Err(e) = socket
            .call("Page.bringToFront", serde_json::json!({}), SCRIPT_BUDGET)
            .await
        {
            return Err(link_lost(inner, e));
        }
        inner.open = true;
        Ok(())
    }

    async fn ensure(&self, inner: &mut Inner, start: Start) -> ServiceResult<()> {
        if !self.cfg.enabled {
            return Err(ServiceError::not_supported("YouTube is turned off"));
        }
        if inner.socket.is_some() {
            return Ok(());
        }
        let was_silent = inner.silent;
        match self.connect(inner, start).await {
            Err(_) if was_silent && inner.silent && start == Start::Allowed => {
                tracing::warn!("the YouTube page is dead; starting the browser again");
                self.stop_browser(inner).await;
                self.connect(inner, start).await
            }
            done => done,
        }
    }

    /// Ends the browser, also one that this process did not start. A newer tap
    /// may cut this short, so the child is forgotten only when it is gone.
    async fn stop_browser(&self, inner: &mut Inner) {
        const POLITE: Duration = Duration::from_secs(2);
        const EXIT: Duration = Duration::from_secs(3);
        let port = self.cfg.devtools_port;
        inner.socket = None;
        // Asked first: a browser that is killed may lose its newest cookies.
        if let Ok(body) = cdp::http_get(port, "/json/version", POLITE).await
            && let Ok(version) = serde_json::from_str::<Value>(&body)
            && let Some(ws) = version["webSocketDebuggerUrl"].as_str()
            && let Ok(mut browser) = CdpSocket::connect(ws).await
        {
            let _ = browser
                .call("Browser.close", serde_json::json!({}), POLITE)
                .await;
        }
        if let Some(child) = inner.child.as_mut() {
            if tokio::time::timeout(EXIT, child.wait()).await.is_err() {
                // Killed and reaped, so that the profile is free again.
                let _ = tokio::time::timeout(EXIT, child.kill()).await;
            }
        } else {
            let gone = async {
                while cdp::http_get(port, "/json/version", POLITE).await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            };
            let _ = tokio::time::timeout(EXIT, gone).await;
        }
        inner.child = None;
        inner.silent = false;
    }

    /// Finds the page, starting the browser when that is allowed, and opens a
    /// session with it.
    async fn connect(&self, inner: &mut Inner, start: Start) -> ServiceResult<()> {
        // A browser we started that has exited is forgotten, so it is started again.
        if let Some(child) = inner.child.as_mut()
            && !matches!(child.try_wait(), Ok(None))
        {
            tracing::warn!("the YouTube browser exited");
            inner.child = None;
        }
        let port = self.cfg.devtools_port;
        let budget = Duration::from_millis(self.cfg.command_timeout_ms);
        let ours = |url: &str| is_our_page(url, &self.cfg.allowed_hosts);
        let mut page = None;
        if let Ok(body) = cdp::http_get(port, "/json/list", budget).await {
            page = cdp::pick_page(&cdp::parse_targets(&body), ours);
        }
        if page.is_none() {
            if start == Start::Never {
                return Err(not_open());
            }
            if inner.child.is_none() {
                let now = tokio::time::Instant::now();
                if let Some(at) = inner.next_spawn
                    && now < at
                {
                    let wait_s = at.duration_since(now).as_secs() + 1;
                    tracing::info!(wait_s, "the YouTube browser is not started again yet");
                    return Err(ServiceError::unavailable(
                        "YouTube is restarting. Try again in a moment",
                    ));
                }
                let args = chromium_args(&self.cfg);
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let program = self.cfg.chromium_command.to_string_lossy().into_owned();
                let child = process::spawn_detached(&program, &refs, &self.env).map_err(|e| {
                    tracing::warn!(error = %e, "the YouTube browser did not start");
                    match e {
                        ServiceError::Unavailable(_) => {
                            ServiceError::unavailable("The YouTube browser is not installed")
                        }
                        _ => ServiceError::backend("YouTube did not open. Tap to try again"),
                    }
                })?;
                inner.child = Some(child);
                inner.spawns = inner.spawns.saturating_add(1);
                inner.next_spawn = Some(now + respawn_delay(inner.spawns));
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            while page.is_none() {
                if tokio::time::Instant::now() >= deadline {
                    // A stuck browser never recovers: the next tap starts a new one.
                    tracing::warn!("the YouTube browser did not open in time; ending it");
                    self.stop_browser(inner).await;
                    return Err(ServiceError::timeout(
                        "YouTube did not open. Tap to try again",
                    ));
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                if let Ok(body) = cdp::http_get(port, "/json/list", budget).await {
                    page = cdp::pick_page(&cdp::parse_targets(&body), ours);
                }
            }
        }
        let ws = page.ok_or_else(not_open)?;
        let (socket, keeper) = match self.attach(&ws, budget).await {
            Ok(session) => session,
            Err(e) => return Err(link_lost(inner, e)),
        };
        inner.socket = Some(socket);
        inner.keeper = Some(keeper);
        inner.open = true;
        inner.spawns = 0;
        inner.next_spawn = None;
        inner.silent = false;
        tracing::info!("YouTube browser session connected");
        Ok(())
    }

    /// Opens a session with the page and prepares it.
    async fn attach(
        &self,
        ws: &str,
        budget: Duration,
    ) -> Result<(CdpSocket, window::WindowKeeper), CdpError> {
        let mut socket = CdpSocket::connect(ws).await?;
        let keeper = window::WindowKeeper::start(ws).await?;
        // Chromium runs the scripts below only while the Page domain is on. Its
        // few events are skipped by the next command.
        socket
            .call("Page.enable", serde_json::json!({}), budget)
            .await?;
        socket
            .call(
                "Page.addScriptToEvaluateOnNewDocument",
                serde_json::json!({"source": format!("{CODEC_GUARD_JS}\n{PAGE_STYLE_JS}\n{NO_MENU_JS}\n{FULL_SCREEN_JS}")}),
                budget,
            )
            .await?;
        if self.cfg.dark {
            // Lasts as long as this session, across navigations. The flag alone
            // depends on the desktop's theme support.
            socket
                .call(
                    "Emulation.setEmulatedMedia",
                    serde_json::json!({"features": [
                        {"name": "prefers-color-scheme", "value": "dark"}
                    ]}),
                    budget,
                )
                .await?;
        }
        Self::guard_current_page(&mut socket, budget).await?;
        // The page of a browser that outlived an older version of this program.
        match socket.evaluate(FULL_SCREEN_JS, budget).await {
            Err(e @ CdpError::Protocol(_)) => {
                tracing::warn!(error = %e, "the YouTube page has no full screen of ours");
            }
            done => {
                done?;
            }
        }
        Ok((socket, keeper))
    }

    /// The guard registered above only runs in documents created after it.
    /// The page that is already showing (the `--app=` start page, loaded
    /// before any DevTools session existed) is reloaded once, so a video
    /// started by touch from it is H.264 too. YouTube is a single-page app:
    /// without this the first document would stay unguarded for good.
    async fn guard_current_page(socket: &mut CdpSocket, budget: Duration) -> Result<(), CdpError> {
        let missing = socket.evaluate(GUARD_MISSING_JS, budget).await?;
        if missing.as_bool() != Some(true) {
            return Ok(());
        }
        socket
            .call("Page.reload", serde_json::json!({}), budget)
            .await?;
        let deadline = tokio::time::Instant::now() + GUARD_RELOAD_BUDGET;
        loop {
            tokio::time::sleep(Duration::from_millis(300)).await;
            match socket
                .evaluate(
                    "(() => document.readyState === 'complete' && window.__carlinkCodecGuard === true)()",
                    budget,
                )
                .await
            {
                Ok(v) if v.as_bool() == Some(true) => return Ok(()),
                // The old document is going away: not ready yet.
                Ok(_) | Err(CdpError::Protocol(_)) | Err(CdpError::Timeout) => {}
                Err(e) => return Err(e),
            }
            if tokio::time::Instant::now() >= deadline {
                // A slow network must not block the player; the guard is
                // registered and applies to the next document.
                tracing::warn!(
                    "the YouTube start page did not finish reloading with the codec guard"
                );
                return Ok(());
            }
        }
    }

    /// Runs a script in the open page; never starts the browser. On a broken
    /// link the session is dropped for the next try.
    async fn script(&self, inner: &mut Inner, expression: &str) -> ServiceResult<Value> {
        self.ensure(inner, Start::Never).await?;
        let socket = inner
            .socket
            .as_mut()
            .ok_or_else(|| ServiceError::unavailable("browser session missing"))?;
        match socket.evaluate(expression, SCRIPT_BUDGET).await {
            Ok(v) => Ok(v),
            Err(e) => Err(link_lost(inner, e)),
        }
    }

    /// Opens a URL, starting the browser when needed (search, play).
    async fn navigate(&self, inner: &mut Inner, url: &str) -> ServiceResult<()> {
        self.ensure(inner, Start::Allowed).await?;
        let socket = inner
            .socket
            .as_mut()
            .ok_or_else(|| ServiceError::unavailable("browser session missing"))?;
        let reply = match socket
            .call(
                "Page.navigate",
                serde_json::json!({"url": url}),
                SCRIPT_BUDGET,
            )
            .await
        {
            Ok(reply) => reply,
            Err(e) => return Err(link_lost(inner, e)),
        };
        // Page.navigate reports a failed load in errorText, not as a protocol error.
        if let Some(text) = reply.get("errorText").and_then(Value::as_str) {
            tracing::warn!(error = text, "a YouTube page did not load");
            return Err(ServiceError::backend(
                "YouTube could not load the page. Check the internet connection",
            ));
        }
        // Also after a close, which leaves the browser running on a blank
        // page; `close` clears the flag itself.
        inner.open = true;
        Ok(())
    }

    /// Polls `document.readyState` and a predicate until both hold.
    async fn wait_for(
        &self,
        inner: &mut Inner,
        predicate: &str,
        seconds: u64,
    ) -> ServiceResult<bool> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
        loop {
            let ready = self
                .script(
                    inner,
                    &format!("(() => document.readyState === 'complete' && ({predicate}))()"),
                )
                .await?;
            if ready.as_bool() == Some(true) {
                return Ok(true);
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }

    async fn publish(&self, inner: &mut Inner) {
        if let Ok(status) = self.read_status(inner).await {
            self.events.publish(CoreEvent::Video(status));
        }
    }

    /// Publishes what the page does now. A page that is heard is open, also when
    /// this process did not open it.
    pub(crate) async fn announce(&self, heard: bool) {
        let mut inner = self.inner.lock().await;
        let was_open = inner.open;
        inner.open |= heard;
        let Ok(mut status) = self.read_status(&mut inner).await else {
            return;
        };
        // The driver may have closed it since: then it stays closed.
        inner.open = was_open || status.is_heard();
        if !inner.open {
            status = VideoStatus::default();
        }
        self.events.publish(CoreEvent::Video(status));
    }

    async fn read_status(&self, inner: &mut Inner) -> ServiceResult<VideoStatus> {
        if !inner.open {
            return Ok(VideoStatus::default());
        }
        // A status read never starts the browser: without a session it only
        // attaches to a browser that is still running, and reports a closed
        // player when there is none (it crashed or was never started).
        if inner.socket.is_none() && self.ensure(inner, Start::Never).await.is_err() {
            return Ok(VideoStatus::default());
        }
        let v = self
            .script(inner, &self.with_autoplay(&status_js()))
            .await?;
        let going = self.take_autoplay(&v);
        let status: VideoStatus = serde_json::from_value(v).unwrap_or_default();
        Ok(VideoStatus {
            open: true,
            playing: status.playing || going,
            ..status
        })
    }

    async fn apply_quality(&self, inner: &mut Inner) {
        let q = quality_for_height(self.cfg.max_height);
        let js = format!(
            "(() => {{ const p = document.getElementById('movie_player'); \
             if (p && p.setPlaybackQualityRange) {{ p.setPlaybackQualityRange('{q}', '{q}'); }} return true; }})()"
        );
        let _ = self.script(inner, &js).await;
    }

    async fn search_inner(
        &self,
        inner: &mut Inner,
        query: &str,
        limit: usize,
    ) -> ServiceResult<Vec<VideoItem>> {
        let url = format!(
            "https://www.youtube.com/results?search_query={}",
            crate::uri::enc(query)
        );
        self.navigate(inner, &url).await?;
        self.wait_for(
            inner,
            "document.querySelector('ytd-video-renderer') !== null",
            12,
        )
        .await?;
        let rows = self.script(inner, &results_js(limit.clamp(1, 20))).await?;
        let mut out = Vec::new();
        for row in rows.as_array().into_iter().flatten() {
            let href = row.get("href").and_then(Value::as_str).unwrap_or_default();
            let Some(id) = Url::parse(href).ok().and_then(|u| {
                u.query_pairs()
                    .find(|(k, _)| k == "v")
                    .map(|(_, v)| v.into_owned())
            }) else {
                continue;
            };
            if !valid_video_id(&id) {
                continue;
            }
            out.push(VideoItem {
                url: format!("https://www.youtube.com/watch?v={id}"),
                id,
                title: row
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                channel: row
                    .get("channel")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                duration_s: row
                    .get("length")
                    .and_then(Value::as_str)
                    .and_then(parse_duration_text),
            });
        }
        Ok(out)
    }

    async fn play_inner(&self, inner: &mut Inner, target: VideoTarget) -> ServiceResult<VideoItem> {
        // A new address ends it; the picture that was asked for has it again.
        let filled = self.fills(inner).await;
        let (url, id_hint) = match target {
            VideoTarget::Id { id } => {
                if !valid_video_id(&id) {
                    return Err(ServiceError::invalid("not a YouTube video id"));
                }
                (format!("https://www.youtube.com/watch?v={id}"), Some(id))
            }
            VideoTarget::Url { url } => {
                let parsed = checked_url(&url, &self.cfg.allowed_hosts)?;
                (parsed.to_string(), None)
            }
            VideoTarget::Search { query } => {
                let first = self
                    .search_inner(inner, &query, 1)
                    .await?
                    .into_iter()
                    .next()
                    .ok_or_else(|| ServiceError::not_found("no video matched"))?;
                (first.url.clone(), Some(first.id.clone()))
            }
        };
        self.navigate(inner, &url).await?;
        self.wait_for(inner, "document.querySelector('video') !== null", 15)
            .await?;
        self.script(inner, "(() => { const v = document.querySelector('video'); if (v) { v.play(); } return true; })()")
            .await?;
        self.apply_quality(inner).await;
        inner.open = true;
        if filled && let Err(e) = self.enter_full_screen(inner).await {
            tracing::info!(error = %e, "the next video stays on its page");
        }
        let status = self.read_status(inner).await?;
        Ok(VideoItem {
            id: id_hint.unwrap_or_default(),
            title: status.title.unwrap_or_default(),
            channel: None,
            duration_s: status.duration_s.map(|d| d as u32),
            url: status.url.unwrap_or(url),
        })
    }
}

impl YouTubePlayer {
    /// Makes the page larger or smaller.
    pub async fn set_zoom(&self, percent: u16) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        self.script(&mut inner, &crate::field::zoom_script(percent))
            .await?;
        Ok(())
    }
}

#[async_trait]
impl VideoPlayer for YouTubePlayer {
    async fn search(&self, query: &str, limit: usize) -> ServiceResult<Vec<VideoItem>> {
        if query.trim().is_empty() {
            return Err(ServiceError::invalid("empty search"));
        }
        let mut inner = self.inner.lock().await;
        self.search_inner(&mut inner, query, limit).await
    }

    async fn play(&self, target: VideoTarget) -> ServiceResult<VideoItem> {
        let mut inner = self.inner.lock().await;
        let item = self.play_inner(&mut inner, target).await?;
        self.publish(&mut inner).await;
        Ok(item)
    }

    fn set_shorts_autoplay(&self, on: bool) {
        self.keep_autoplay(on);
    }

    async fn pause(&self) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        self.hush(&mut inner, true).await?;
        self.script(&mut inner, &on_video_js("v.pause()")).await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn resume(&self) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        self.hush(&mut inner, false).await?;
        self.script(&mut inner, &on_video_js("v.play()")).await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn set_muted(&self, muted: bool) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        let js = on_video_js(&format!("v.muted = {muted}"));
        self.script(&mut inner, &js).await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn set_volume(&self, percent: u8) -> ServiceResult<()> {
        if percent > 100 {
            return Err(ServiceError::invalid("volume is 0 to 100"));
        }
        let mut inner = self.inner.lock().await;
        let volume = f64::from(percent) / 100.0;
        let js = on_video_js(&format!("v.muted = false; v.volume = {volume}"));
        self.script(&mut inner, &js).await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn seek(&self, to: SeekTo) -> ServiceResult<()> {
        let body = match to {
            SeekTo::Absolute { seconds } => {
                if !seconds.is_finite() || seconds < 0.0 {
                    return Err(ServiceError::invalid("seek position must be zero or more"));
                }
                format!("v.currentTime = {seconds}")
            }
            SeekTo::Relative { seconds } => {
                if !seconds.is_finite() {
                    return Err(ServiceError::invalid("seek offset must be a number"));
                }
                format!("v.currentTime = Math.max(0, v.currentTime + ({seconds}))")
            }
        };
        let mut inner = self.inner.lock().await;
        let js = on_video_js(&body);
        self.script(&mut inner, &js).await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn next(&self) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        self.script(&mut inner, NEXT_JS).await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn previous(&self) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        self.script(&mut inner, PREVIOUS_JS).await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn back(&self) -> ServiceResult<bool> {
        let mut inner = self.inner.lock().await;
        let went = self.script(&mut inner, BACK_JS).await?.as_bool() == Some(true);
        self.publish(&mut inner).await;
        Ok(went)
    }

    async fn type_text(&self, text: &str) -> ServiceResult<()> {
        if text.is_empty() {
            return Err(ServiceError::invalid("nothing to type"));
        }
        let mut inner = self.inner.lock().await;
        self.ensure(&mut inner, Start::Never).await?;
        let page = inner
            .socket
            .as_mut()
            .ok_or_else(|| ServiceError::unavailable("browser session missing"))?;
        match field::type_text(
            page,
            text,
            Some(SEARCH_BOX_JS),
            After::Submit,
            SCRIPT_BUDGET,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => return Err(ServiceError::not_found("tap a text field first")),
            Err(e) => return Err(link_lost(&mut inner, e)),
        }
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn leave_field(&self) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        self.ensure(&mut inner, Start::Never).await?;
        let page = inner
            .socket
            .as_mut()
            .ok_or_else(|| ServiceError::unavailable("browser session missing"))?;
        if let Err(e) = field::leave(page, SCRIPT_BUDGET).await {
            return Err(link_lost(&mut inner, e));
        }
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn set_fullscreen(&self, fullscreen: bool) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        if fullscreen {
            self.enter_full_screen(&mut inner).await?;
        } else {
            self.leave_full_screen(&mut inner).await?;
        }
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn close(&self) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        // Twice, because the session may have been lost while the browser
        // went on playing; without a browser this ends at once.
        for _ in 0..2 {
            if self.ensure(&mut inner, Start::Never).await.is_err()
                || self.navigate(&mut inner, "about:blank").await.is_ok()
            {
                break;
            }
        }
        inner.open = false;
        self.events
            .publish(CoreEvent::Video(VideoStatus::default()));
        Ok(())
    }

    async fn status(&self) -> ServiceResult<VideoStatus> {
        let mut inner = self.inner.lock().await;
        self.read_status(&mut inner).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn height_cap_maps_to_quality_names() {
        assert_eq!(quality_for_height(720), "hd720");
        assert_eq!(quality_for_height(480), "large");
        assert_eq!(quality_for_height(1080), "hd1080");
        assert_eq!(quality_for_height(4320), "highres");
        assert_eq!(quality_for_height(0), "tiny");
    }

    #[test]
    fn chromium_flags_bind_devtools_to_loopback() {
        let args = chromium_args(&YouTubeConfig::default());
        assert!(args.contains(&"--remote-debugging-address=127.0.0.1".to_string()));
        assert!(args.contains(&"--remote-debugging-port=9222".to_string()));
        assert!(args.iter().any(|a| a == "--app=https://www.youtube.com/"));
        // Automation markers must not appear (sign-in is refused by Google otherwise).
        assert!(!args.iter().any(|a| a.contains("automation")));
        // No second window beside the one that is controlled.
        assert!(args.iter().any(|a| a == "--block-new-web-contents"));
        // A keyring prompt would hold up every page.
        assert!(args.iter().any(|a| a == "--password-store=basic"));
    }

    #[test]
    fn the_page_is_dark_touchable_and_enlarged() {
        let args = chromium_args(&YouTubeConfig::default());
        for flag in [
            "--force-dark-mode",
            "--touch-events=enabled",
            "--force-device-scale-factor=1.50",
        ] {
            assert!(args.iter().any(|a| a == flag), "{flag}");
        }
        let light = YouTubeConfig {
            dark: false,
            page_scale_pct: 5,
            ..YouTubeConfig::default()
        };
        let args = chromium_args(&light);
        assert!(!args.iter().any(|a| a == "--force-dark-mode"));
        assert!(args.iter().any(|a| a == "--force-device-scale-factor=0.50"));
    }

    #[tokio::test]
    async fn dark_mode_is_set_before_the_page_is_reloaded() {
        let probed = std::sync::atomic::AtomicBool::new(false);
        let browser = crate::testkit::FakeBrowser::start(Box::new(move |_, params| {
            let probe = params["expression"] == GUARD_MISSING_JS;
            let first = probe && !probed.swap(true, std::sync::atomic::Ordering::SeqCst);
            let blank = params["expression"] == "location.href === 'about:blank'";
            serde_json::json!({"result": {"value": first || (!probe && !blank)}})
        }))
        .await;
        let player = player_on(&browser, EventBus::new(8)).await;
        player.open().await.unwrap();
        let calls = browser.calls();
        let at = |m: &str| calls.iter().position(|(x, _)| x == m).unwrap();
        assert!(at("Emulation.setEmulatedMedia") < at("Page.reload"));
        let media = &calls[at("Emulation.setEmulatedMedia")].1["features"][0];
        assert_eq!(media["name"], "prefers-color-scheme");
        assert_eq!(media["value"], "dark");
        let source = &calls[at("Page.addScriptToEvaluateOnNewDocument")].1["source"];
        assert!(source.as_str().unwrap().contains("#voice-search-button"));
        assert!(source.as_str().unwrap().contains("contextmenu"));
        assert!(at("Page.enable") < at("Page.addScriptToEvaluateOnNewDocument"));
    }

    #[tokio::test]
    async fn back_says_whether_there_was_a_page_to_go_back_to() {
        for expected in [true, false] {
            let browser = crate::testkit::FakeBrowser::start(Box::new(move |_, params| {
                let value = params["expression"] == BACK_JS && expected;
                serde_json::json!({"result": {"value": value}})
            }))
            .await;
            let player = player_on(&browser, EventBus::new(8)).await;
            player.open().await.unwrap();
            assert_eq!(player.back().await.unwrap(), expected);
        }
        // Back never starts a browser.
        let closed = YouTubePlayer::new(unspawnable(), ChildEnv::inherit(), EventBus::new(8));
        assert!(closed.back().await.is_err());
        assert_eq!(closed.inner.lock().await.spawns, 0);
    }

    #[tokio::test]
    async fn typing_replaces_the_field_and_submits_one_line_fields_only() {
        for (kind, enters) in [("line", 2), ("area", 0)] {
            let browser = crate::testkit::FakeBrowser::start(Box::new(move |_, params| {
                let script = params["expression"].as_str().unwrap_or_default();
                let value = if script.contains("e.select()") {
                    Value::from(kind)
                } else {
                    Value::Bool(false)
                };
                serde_json::json!({"result": {"value": value}})
            }))
            .await;
            let player = player_on(&browser, EventBus::new(8)).await;
            player.open().await.unwrap();
            player.type_text("it's \"quixotic\"").await.unwrap();
            let calls = browser.calls();
            let count = |m: &str| calls.iter().filter(|(name, _)| name == m).count();
            assert_eq!(count("Input.dispatchKeyEvent"), enters, "{kind}");
            let typed: Vec<_> = calls
                .iter()
                .filter(|(_, p)| p.to_string().contains("quixotic"))
                .collect();
            assert_eq!(typed.len(), 1, "the text is in no script");
            assert_eq!(typed[0].0, "Input.insertText");
            assert_eq!(typed[0].1["text"], "it's \"quixotic\"");
        }
    }

    #[tokio::test]
    async fn typing_without_a_field_types_nothing() {
        let browser = crate::testkit::FakeBrowser::start(Box::new(|_, params| {
            let script = params["expression"].as_str().unwrap_or_default();
            let value = if script.contains("e.select()") {
                Value::Null
            } else {
                Value::Bool(false)
            };
            serde_json::json!({"result": {"value": value}})
        }))
        .await;
        let player = player_on(&browser, EventBus::new(8)).await;
        player.open().await.unwrap();
        let err = player.type_text("hello").await.unwrap_err();
        assert!(matches!(err, ServiceError::NotFound(_)), "{err:?}");
        assert!(!browser.calls().iter().any(|(m, _)| m.starts_with("Input.")));
    }

    #[test]
    fn a_password_never_leaves_the_page() {
        let status: VideoStatus = serde_json::from_value(serde_json::json!({
            "open": true, "text_field": {"secret": false, "text": "private words"}
        }))
        .unwrap();
        assert!(!format!("{status:?}").contains("private"));
    }

    #[test]
    fn video_ids_are_strict() {
        assert!(valid_video_id("dQw4w9WgXcQ"));
        assert!(!valid_video_id("dQw4w9WgXc"));
        assert!(!valid_video_id("dQw4w9WgXc'Q"));
        assert!(!valid_video_id("dQw4w9WgX;Q"));
    }

    #[test]
    fn duration_labels() {
        assert_eq!(parse_duration_text("3:05"), Some(185));
        assert_eq!(parse_duration_text("1:02:33"), Some(3753));
        assert_eq!(parse_duration_text("LIVE"), None);
        assert_eq!(parse_duration_text(""), None);
    }

    #[test]
    fn only_allowed_hosts_open() {
        let allowed = YouTubeConfig::default().allowed_hosts;
        assert!(checked_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ", &allowed).is_ok());
        assert!(checked_url("https://youtu.be/dQw4w9WgXcQ", &allowed).is_ok());
        assert!(checked_url("http://www.youtube.com/", &allowed).is_err());
        assert!(checked_url("https://evil.example/", &allowed).is_err());
        assert!(checked_url("javascript:alert(1)", &allowed).is_err());
    }

    #[test]
    fn codec_guard_mentions_the_three_codecs() {
        assert!(CODEC_GUARD_JS.contains("vp0?9|av01"));
        assert!(CODEC_GUARD_JS.contains("canPlayType"));
    }

    #[test]
    fn guard_marks_the_document_and_the_probe_reads_the_mark() {
        assert!(CODEC_GUARD_JS.contains("__carlinkCodecGuard"));
        assert!(GUARD_MISSING_JS.contains("__carlinkCodecGuard"));
        assert!(GUARD_MISSING_JS.contains("about:blank"));
    }

    /// A program name that cannot exist: a test that reaches a spawn fails
    /// with "not installed" instead of starting a real browser.
    fn unspawnable() -> YouTubeConfig {
        YouTubeConfig {
            chromium_command: "carlink-test-no-such-browser".into(),
            // A port nothing listens on.
            devtools_port: 1,
            command_timeout_ms: 300,
            ..YouTubeConfig::default()
        }
    }

    #[tokio::test]
    async fn status_and_transport_commands_never_start_the_browser() {
        let player = YouTubePlayer::new(unspawnable(), ChildEnv::inherit(), EventBus::new(8));
        // Nothing was opened: a status read answers "closed" without any I/O.
        let status = player.status().await.unwrap();
        assert!(!status.open);
        // The browser "crashed": the player believes a page is open but has
        // no session. Status still answers "closed" and starts nothing.
        player.inner.lock().await.open = true;
        let status = player.status().await.unwrap();
        assert!(!status.open);
        assert_eq!(player.inner.lock().await.spawns, 0);
        // Pause does not start a browser either.
        let err = player.pause().await.unwrap_err();
        assert_eq!(err.message(), "YouTube is not open");
        assert_eq!(player.inner.lock().await.spawns, 0);
        // Launching may: with this configuration the spawn itself fails.
        let err = player.open().await.unwrap_err();
        assert!(
            err.message().contains("is not installed"),
            "{}",
            err.message()
        );
    }

    async fn player_on(browser: &crate::testkit::FakeBrowser, events: EventBus) -> YouTubePlayer {
        let cfg = YouTubeConfig {
            devtools_port: browser.port(),
            ..unspawnable()
        };
        YouTubePlayer::new(cfg, ChildEnv::inherit(), events)
    }

    /// Answers like a page that plays a video at `url`.
    fn playing_page(url: &'static str) -> crate::testkit::BrowserReply {
        Box::new(move |method, params| {
            let script = params["expression"].as_str().unwrap_or_default();
            let value = if method != "Runtime.evaluate" {
                return serde_json::json!({});
            } else if script.contains("position_s") {
                serde_json::json!({"open": true, "url": url, "playing": true, "title": "Bronco"})
            } else if script == "location.href === 'about:blank'" {
                Value::Bool(url == "about:blank")
            } else if script == GUARD_MISSING_JS {
                Value::Bool(false)
            } else {
                Value::Bool(true)
            };
            serde_json::json!({"result": {"value": value}})
        })
    }

    #[tokio::test]
    async fn opening_a_running_player_only_raises_it() {
        let browser =
            crate::testkit::FakeBrowser::start(playing_page("https://www.youtube.com/watch?v=x"))
                .await;
        let events = EventBus::new(8);
        let mut rx = events.subscribe();
        let player = player_on(&browser, events).await;
        player.open().await.unwrap();
        player.open().await.unwrap();
        let calls = browser.calls();
        let count = |m: &str| calls.iter().filter(|(name, _)| name == m).count();
        assert_eq!(count("Page.bringToFront"), 2);
        assert_eq!(count("Page.navigate"), 0, "playback must not be touched");
        assert_eq!(count("Page.reload"), 0);
        assert_eq!(count("Page.addScriptToEvaluateOnNewDocument"), 1);
        // Apart from the script that every page gets and that only waits for a finger.
        assert!(
            !calls
                .iter()
                .filter(|(m, p)| m == "Runtime.evaluate" && p["expression"] != FULL_SCREEN_JS)
                .any(|(_, p)| p.to_string().contains(".play()")
                    || p.to_string().contains(".pause()"))
        );
        assert!(matches!(rx.try_recv(), Ok(CoreEvent::Video(s)) if s.open && s.playing));
    }

    #[tokio::test]
    async fn a_late_word_of_a_video_does_not_open_a_closed_player() {
        for (playing, open) in [(false, false), (true, true)] {
            let page = move |method: &str, params: &Value| {
                let script = params["expression"].as_str().unwrap_or_default();
                let value = if method != "Runtime.evaluate" {
                    return serde_json::json!({});
                } else if script.contains("position_s") {
                    serde_json::json!({"open": true, "playing": playing})
                } else {
                    Value::Bool(false)
                };
                serde_json::json!({"result": {"value": value}})
            };
            let browser = crate::testkit::FakeBrowser::start(Box::new(page)).await;
            let events = EventBus::new(8);
            let mut rx = events.subscribe();
            let player = player_on(&browser, events).await;
            VideoPlayer::close(&player).await.unwrap();
            let _ = rx.try_recv();
            player.announce(true).await;
            assert!(matches!(rx.try_recv(), Ok(CoreEvent::Video(s)) if s.open == open));
            assert_eq!(player.status().await.unwrap().open, open);
        }
    }

    #[tokio::test]
    async fn every_command_is_for_the_video_that_the_status_tells_of() {
        let browser = crate::testkit::FakeBrowser::start(playing_page("https://x/")).await;
        let player = player_on(&browser, EventBus::new(8)).await;
        player.open().await.unwrap();
        player.set_muted(true).await.unwrap();
        player.set_volume(40).await.unwrap();
        player
            .seek(SeekTo::Relative { seconds: 10.0 })
            .await
            .unwrap();
        player.pause().await.unwrap();
        player.resume().await.unwrap();
        for call in [
            "v.muted = true",
            "v.volume = 0.4",
            "v.currentTime + (10)",
            "v.pause()",
            "v.play()",
        ] {
            assert!(
                browser.calls().iter().any(|(_, p)| {
                    let script = p["expression"].as_str().unwrap_or_default();
                    script.contains(call) && script.contains(VIDEO_JS)
                }),
                "{call}"
            );
        }
    }

    #[tokio::test]
    async fn opening_after_a_close_loads_the_start_page_again() {
        let browser = crate::testkit::FakeBrowser::start(playing_page("about:blank")).await;
        let player = player_on(&browser, EventBus::new(8)).await;
        player.open().await.unwrap();
        VideoPlayer::close(&player).await.unwrap();
        assert!(!player.status().await.unwrap().open);
        player.open().await.unwrap();
        assert!(player.status().await.unwrap().open);
        let last = browser
            .calls()
            .into_iter()
            .rfind(|(m, _)| m == "Page.navigate")
            .unwrap();
        assert_eq!(last.1["url"], "https://www.youtube.com/");
    }

    #[tokio::test]
    async fn a_page_loaded_before_the_guard_is_reloaded_once() {
        // The first probe finds an unguarded page; every later one is guarded.
        let probed = std::sync::atomic::AtomicBool::new(false);
        let browser = crate::testkit::FakeBrowser::start(Box::new(move |method, params| {
            if method != "Runtime.evaluate" {
                return serde_json::json!({});
            }
            let missing = params["expression"] == GUARD_MISSING_JS
                && !probed.swap(true, std::sync::atomic::Ordering::SeqCst);
            let blank = params["expression"] == "location.href === 'about:blank'";
            let value = if params["expression"] == GUARD_MISSING_JS {
                missing
            } else {
                !blank
            };
            serde_json::json!({"result": {"value": value}})
        }))
        .await;
        let player = player_on(&browser, EventBus::new(8)).await;
        player.open().await.unwrap();
        let methods: Vec<String> = browser.calls().into_iter().map(|(m, _)| m).collect();
        let at = |m: &str| methods.iter().position(|x| x == m).unwrap();
        assert!(at("Page.addScriptToEvaluateOnNewDocument") < at("Page.reload"));
        assert_eq!(methods.iter().filter(|m| *m == "Page.reload").count(), 1);
    }

    #[tokio::test]
    async fn a_lost_connection_is_made_again() {
        let browser =
            crate::testkit::FakeBrowser::start(playing_page("https://www.youtube.com/")).await;
        let player = player_on(&browser, EventBus::new(8)).await;
        player.open().await.unwrap();
        browser.drop_connections();
        // The first command after the loss reports it; opening recovers alone.
        player.open().await.unwrap();
        assert!(player.status().await.unwrap().playing);
        // Two for each session: the second one moves the window.
        assert_eq!(browser.connections(), 4);
        browser.drop_connections();
        let err = player.pause().await.unwrap_err();
        assert!(matches!(err, ServiceError::Unavailable(_)), "{err:?}");
        player.pause().await.unwrap();
        assert_eq!(browser.connections(), 6);
    }

    #[tokio::test]
    async fn a_dead_page_gets_a_new_browser() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dead = std::sync::Arc::new(AtomicBool::new(false));
        let (state, page) = (dead.clone(), playing_page("https://www.youtube.com/"));
        let browser = crate::testkit::FakeBrowser::start(Box::new(move |method, params| {
            if method == "Browser.close" {
                state.store(false, Ordering::SeqCst);
            } else if state.load(Ordering::SeqCst) {
                return serde_json::json!({"error": {"message": "Target crashed"}});
            }
            page(method, params)
        }))
        .await;
        let player = player_on(&browser, EventBus::new(8)).await;
        player.open().await.unwrap();
        dead.store(true, Ordering::SeqCst);
        // A status read or a pause never ends the browser.
        assert!(player.pause().await.is_err());
        assert!(player.pause().await.is_err());
        let closed = || {
            let calls = browser.calls();
            calls.iter().filter(|(m, _)| m == "Browser.close").count()
        };
        assert_eq!(closed(), 0);
        player.open().await.unwrap();
        assert_eq!(closed(), 1);
        assert!(player.status().await.unwrap().playing);
    }

    #[tokio::test]
    async fn a_page_that_does_not_answer_loses_its_session() {
        let browser =
            crate::testkit::FakeBrowser::start(playing_page("https://www.youtube.com/")).await;
        let player = player_on(&browser, EventBus::new(8)).await;
        player.open().await.unwrap();
        let mut inner = player.inner.lock().await;
        // An ordinary script error keeps it.
        link_lost(&mut inner, CdpError::Protocol("script raised".into()));
        assert!(inner.socket.is_some() && !inner.silent);
        let told = link_lost(&mut inner, CdpError::Timeout);
        assert!(matches!(told, ServiceError::Timeout(_)));
        assert!(inner.socket.is_none() && inner.silent);
    }

    /// A browser that runs for a while without ever opening its port.
    fn stuck_browser(dir: &std::path::Path) -> YouTubePlayer {
        #[cfg(windows)]
        let (name, script) = ("browser.cmd", "@ping -n 20 127.0.0.1 >nul\r\n");
        #[cfg(not(windows))]
        let (name, script) = ("browser", "#!/bin/sh\nexec sleep 20\n");
        let program = dir.join(name);
        std::fs::write(&program, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cfg = YouTubeConfig {
            chromium_command: program,
            ..unspawnable()
        };
        YouTubePlayer::new(cfg, ChildEnv::inherit(), EventBus::new(8))
    }

    #[tokio::test(start_paused = true)]
    async fn a_newer_tap_does_not_lose_a_browser_that_is_being_ended() {
        let dir = tempfile::tempdir().unwrap();
        let player = stuck_browser(dir.path());
        let mut inner = player.inner.lock().await;
        let program = player.cfg.chromium_command.to_string_lossy().into_owned();
        inner.child = Some(process::spawn_detached(&program, &[], &player.env).unwrap());
        inner.silent = true;
        let cut = tokio::time::timeout(Duration::from_secs(1), player.stop_browser(&mut inner));
        assert!(cut.await.is_err());
        assert!(inner.child.is_some() && inner.silent);
        player.stop_browser(&mut inner).await;
        assert!(inner.child.is_none() && !inner.silent);
    }

    #[tokio::test(start_paused = true)]
    async fn a_browser_that_never_opens_is_ended() {
        let dir = tempfile::tempdir().unwrap();
        let player = stuck_browser(dir.path());
        for spawns in 1..=2 {
            let err = player.open().await.unwrap_err();
            assert_eq!(err.message(), "YouTube did not open. Tap to try again");
            let inner = player.inner.lock().await;
            assert!(inner.child.is_none());
            assert_eq!(inner.spawns, spawns);
        }
    }

    #[tokio::test]
    async fn closing_stops_the_video_after_a_lost_connection_too() {
        let browser =
            crate::testkit::FakeBrowser::start(playing_page("https://www.youtube.com/")).await;
        let player = player_on(&browser, EventBus::new(8)).await;
        player.open().await.unwrap();
        browser.drop_connections();
        VideoPlayer::close(&player).await.unwrap();
        let left = browser
            .calls()
            .into_iter()
            .any(|(m, p)| m == "Page.navigate" && p["url"] == "about:blank");
        assert!(left, "the video goes on playing");
        assert!(!player.status().await.unwrap().open);
    }

    #[tokio::test]
    async fn disabled_player_refuses_without_starting_anything() {
        let cfg = YouTubeConfig {
            enabled: false,
            ..YouTubeConfig::default()
        };
        let player = YouTubePlayer::new(cfg, ChildEnv::inherit(), EventBus::new(8));
        assert!(matches!(
            player.open().await,
            Err(ServiceError::NotSupported(_))
        ));
        assert!(matches!(
            player
                .play(VideoTarget::Id {
                    id: "dQw4w9WgXcQ".into()
                })
                .await,
            Err(ServiceError::NotSupported(_))
        ));
    }
}
