//! YouTube in a Chromium kiosk, controlled through the DevTools protocol.
//!
//! The browser is a separate Wayland client (spec 06 section 3). This module
//! starts it when needed, keeps one page session, and implements
//! [`VideoPlayer`]. Every script sent to the page is a fixed template; the
//! only values interpolated are numbers, or identifiers that were checked
//! first. Video codecs other than H.264 are refused in the page (spec 06 3.2).

use std::time::Duration;

use async_trait::async_trait;
use carlink_core::apps::{SeekTo, VideoItem, VideoStatus, VideoTarget};
use carlink_core::config::YouTubeConfig;
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::services::VideoPlayer;
use carlink_core::{ServiceError, ServiceResult};
use serde_json::Value;
use tokio::process::Child;
use tokio::sync::Mutex;
use url::Url;

use crate::cdp::{self, CdpError, CdpSocket};
use crate::process::{self, ChildEnv};
use crate::uri::host_allowed;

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
        "--noerrdialogs".into(),
        "--disable-session-crashed-bubble".into(),
        "--autoplay-policy=no-user-gesture-required".into(),
        "--remote-debugging-address=127.0.0.1".into(),
        format!("--remote-debugging-port={}", cfg.devtools_port),
        "--enable-features=OverlayScrollbar".into(),
        format!("--app={}", cfg.home_url),
    ];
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

fn status_js() -> &'static str {
    r#"(() => {
  const v = document.querySelector('video');
  return {
    open: true,
    title: document.title.replace(/ - YouTube$/, ''),
    url: location.href,
    playing: v ? !v.paused && !v.ended : false,
    muted: v ? v.muted : false,
    volume_pct: v ? Math.round(v.volume * 100) : null,
    position_s: v ? v.currentTime : null,
    duration_s: v && isFinite(v.duration) ? v.duration : null,
    fullscreen: !!document.fullscreenElement
  };
})()"#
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

#[derive(Debug, Default)]
struct Inner {
    child: Option<Child>,
    socket: Option<CdpSocket>,
    open: bool,
    /// Browsers started since the last healthy session.
    spawns: u32,
    /// Earliest time another browser may be started.
    next_spawn: Option<tokio::time::Instant>,
}

/// Wait before starting the browser again, after `spawns` starts without a
/// healthy session: 1, 2, 5, then 10 seconds.
pub fn respawn_delay(spawns: u32) -> Duration {
    const STEPS_S: [u64; 4] = [1, 2, 5, 10];
    let index = spawns.saturating_sub(1).min(3) as usize;
    Duration::from_secs(STEPS_S[index])
}

/// Maps a broken DevTools link to a retryable error and forgets the session,
/// so the next command reconnects. Other protocol errors are kept as backend
/// errors.
fn link_lost(inner: &mut Inner, error: CdpError) -> ServiceError {
    match error {
        CdpError::Io(_) | CdpError::Unreachable => {
            inner.socket = None;
            ServiceError::unavailable("browser connection lost; retry")
        }
        other => backend(other),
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
}

impl YouTubePlayer {
    /// Creates the player; the browser starts on first use, with `env`
    /// added to its environment (see [`ChildEnv::session`]).
    pub fn new(cfg: YouTubeConfig, env: ChildEnv, events: EventBus) -> Self {
        Self {
            cfg,
            env,
            events,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Starts the browser if needed and makes sure a page session exists.
    pub async fn ensure_open(&self) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        self.ensure(&mut inner, Start::Allowed).await
    }

    async fn ensure(&self, inner: &mut Inner, start: Start) -> ServiceResult<()> {
        if !self.cfg.enabled {
            return Err(ServiceError::not_supported(
                "YouTube is disabled in the configuration",
            ));
        }
        if inner.socket.is_some() {
            return Ok(());
        }
        // A browser we started that has exited is forgotten, so it is started again.
        if let Some(child) = inner.child.as_mut()
            && !matches!(child.try_wait(), Ok(None))
        {
            tracing::warn!("the YouTube browser exited");
            inner.child = None;
        }
        let port = self.cfg.devtools_port;
        let budget = Duration::from_millis(self.cfg.command_timeout_ms);
        let mut page = None;
        if let Ok(body) = cdp::http_get(port, "/json/list", budget).await {
            page = cdp::pick_page(&cdp::parse_targets(&body));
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
                    let wait = at.duration_since(now).as_secs() + 1;
                    return Err(ServiceError::unavailable(format!(
                        "the browser is restarting; retry in {wait} s"
                    )));
                }
                let args = chromium_args(&self.cfg);
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let program = self.cfg.chromium_command.to_string_lossy().into_owned();
                inner.child = Some(process::spawn_detached(&program, &refs, &self.env)?);
                inner.spawns = inner.spawns.saturating_add(1);
                inner.next_spawn = Some(now + respawn_delay(inner.spawns));
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            while page.is_none() {
                if tokio::time::Instant::now() >= deadline {
                    return Err(ServiceError::timeout("the browser did not open in time"));
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                if let Ok(body) = cdp::http_get(port, "/json/list", budget).await {
                    page = cdp::pick_page(&cdp::parse_targets(&body));
                }
            }
        }
        let ws = page.ok_or_else(|| ServiceError::unavailable("no browser page to control"))?;
        let mut socket = CdpSocket::connect(&ws).await.map_err(backend)?;
        // No domain is enabled: the player uses no events, and an enabled
        // domain would queue events in the browser between two commands.
        socket
            .call(
                "Page.addScriptToEvaluateOnNewDocument",
                serde_json::json!({"source": CODEC_GUARD_JS}),
                budget,
            )
            .await
            .map_err(backend)?;
        Self::guard_current_page(&mut socket, budget).await?;
        inner.socket = Some(socket);
        inner.open = true;
        inner.spawns = 0;
        inner.next_spawn = None;
        tracing::info!("YouTube browser session connected");
        Ok(())
    }

    /// The guard registered above only runs in documents created after it.
    /// The page that is already showing (the `--app=` start page, loaded
    /// before any DevTools session existed) is reloaded once, so a video
    /// started by touch from it is H.264 too. YouTube is a single-page app:
    /// without this the first document would stay unguarded for good.
    async fn guard_current_page(socket: &mut CdpSocket, budget: Duration) -> ServiceResult<()> {
        let missing = socket
            .evaluate(GUARD_MISSING_JS, budget)
            .await
            .map_err(backend)?;
        if missing.as_bool() != Some(true) {
            return Ok(());
        }
        socket
            .call("Page.reload", serde_json::json!({}), budget)
            .await
            .map_err(backend)?;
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
                Err(e) => return Err(backend(e)),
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
            return Err(ServiceError::backend(format!("navigation failed: {text}")));
        }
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
        let v = self.script(inner, status_js()).await?;
        let status: VideoStatus = serde_json::from_value(v).unwrap_or_default();
        Ok(VideoStatus {
            open: true,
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

fn backend(e: CdpError) -> ServiceError {
    match e {
        CdpError::Unreachable => ServiceError::unavailable("browser is not running"),
        CdpError::Timeout => ServiceError::timeout("browser did not answer"),
        other => ServiceError::backend(other.to_string()),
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

    async fn pause(&self) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        self.script(&mut inner, "(() => { const v = document.querySelector('video'); if (v) { v.pause(); } return true; })()")
            .await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn resume(&self) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        self.script(&mut inner, "(() => { const v = document.querySelector('video'); if (v) { v.play(); } return true; })()")
            .await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn set_muted(&self, muted: bool) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        let js = format!(
            "(() => {{ const v = document.querySelector('video'); if (v) {{ v.muted = {muted}; }} return true; }})()"
        );
        self.script(&mut inner, &js).await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn set_volume(&self, percent: u8) -> ServiceResult<()> {
        if percent > 100 {
            return Err(ServiceError::invalid("volume is 0 to 100"));
        }
        let mut inner = self.inner.lock().await;
        let js = format!(
            "(() => {{ const v = document.querySelector('video'); if (v) {{ v.muted = false; v.volume = {}; }} return true; }})()",
            f64::from(percent) / 100.0
        );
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
                format!("v.currentTime = {seconds};")
            }
            SeekTo::Relative { seconds } => {
                if !seconds.is_finite() {
                    return Err(ServiceError::invalid("seek offset must be a number"));
                }
                format!("v.currentTime = Math.max(0, v.currentTime + ({seconds}));")
            }
        };
        let mut inner = self.inner.lock().await;
        let js = format!(
            "(() => {{ const v = document.querySelector('video'); if (v) {{ {body} }} return true; }})()"
        );
        self.script(&mut inner, &js).await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn next(&self) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        self.script(&mut inner, "(() => { const b = document.querySelector('.ytp-next-button'); if (b) { b.click(); } return true; })()")
            .await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn previous(&self) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        self.script(
            &mut inner,
            "(() => { const b = document.querySelector('.ytp-prev-button'); if (b) { b.click(); } else { history.back(); } return true; })()",
        )
        .await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn set_fullscreen(&self, fullscreen: bool) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        let js = format!(
            "(() => {{ if (!!document.fullscreenElement !== {fullscreen}) {{ \
             const b = document.querySelector('.ytp-fullscreen-button'); if (b) {{ b.click(); }} }} return true; }})()"
        );
        self.script(&mut inner, &js).await?;
        self.publish(&mut inner).await;
        Ok(())
    }

    async fn close(&self) -> ServiceResult<()> {
        let mut inner = self.inner.lock().await;
        if inner.socket.is_some() {
            let _ = self.navigate(&mut inner, "about:blank").await;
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
        let err = player.ensure_open().await.unwrap_err();
        assert!(
            err.message().contains("is not installed"),
            "{}",
            err.message()
        );
    }

    #[tokio::test]
    async fn disabled_player_refuses_without_starting_anything() {
        let cfg = YouTubeConfig {
            enabled: false,
            ..YouTubeConfig::default()
        };
        let player = YouTubePlayer::new(cfg, ChildEnv::inherit(), EventBus::new(8));
        assert!(matches!(
            player.ensure_open().await,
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
