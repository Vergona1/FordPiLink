//! The browser window of a sign-in page.
//!
//! A sign-in needs a browser on the Pi, because it ends with a redirect to
//! `127.0.0.1`. It gets its own Chromium process with its own profile: the
//! YouTube window, its page and its host allow-list are left alone, and the
//! whole browser goes away when the sign-in ends.
//!
//! The window starts on an empty page and is sent to the sign-in page through
//! DevTools, so the address (which carries the PKCE challenge and `state`)
//! never appears in a process list or a log. The same session keeps the
//! window on the sign-in sites: it has no address bar, and a link must not
//! turn it into an open browser on the car's screen.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use carlink_core::config::YouTubeConfig;
use carlink_core::{ServiceError, ServiceResult, TextField};
use serde_json::{Value, json};
use tokio::process::Child;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use url::Url;

use crate::cdp::{self, CdpError, CdpSocket, Event};
use crate::field::{self, After};
use crate::process::{self, ChildEnv};

/// Spotify's sign-in host.
pub const SPOTIFY_ACCOUNTS_HOST: &str = "accounts.spotify.com";

/// Sites a sign-in may pass through (with their subdomains): Spotify itself
/// and the services it offers to continue with.
const SIGN_IN_SITES: [&str; 4] = ["spotify.com", "google.com", "facebook.com", "apple.com"];

/// How long the browser may take to open its window.
const OPEN_BUDGET: Duration = Duration::from_secs(20);

/// How long one DevTools command may take.
const COMMAND_BUDGET: Duration = Duration::from_secs(6);

/// File Chromium writes its DevTools port to, in the profile directory.
const PORT_FILE: &str = "DevToolsActivePort";

/// The first page: nothing, on the shell's dark background.
const BLANK_PAGE: &str = "data:text/html,<title>Sign in</title><body style=background:%23111>";

/// Command line of the sign-in window. It holds no address.
pub fn sign_in_args(cfg: &YouTubeConfig, profile: &Path) -> Vec<String> {
    let mut args = vec![
        "--ozone-platform=wayland".to_string(),
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".into(),
        "--noerrdialogs".into(),
        "--disable-session-crashed-bubble".into(),
        // A second window would not be kept on the sign-in sites.
        "--block-new-web-contents".into(),
        "--remote-debugging-address=127.0.0.1".into(),
        // Chromium picks a free port and writes it to `PORT_FILE`.
        "--remote-debugging-port=0".into(),
        format!("--app={BLANK_PAGE}"),
    ];
    args.extend(cfg.chromium_args.iter().cloned());
    args
}

/// The profile of the sign-in window, next to the player's.
pub fn sign_in_profile(cfg: &YouTubeConfig) -> PathBuf {
    let mut name = cfg
        .profile_dir
        .file_name()
        .unwrap_or_else(|| "chromium".as_ref())
        .to_os_string();
    name.push("-signin");
    cfg.profile_dir.with_file_name(name)
}

/// Checks an address that is to be opened: https on one of `hosts`.
pub fn checked_sign_in_url(raw: &str, hosts: &[String]) -> ServiceResult<Url> {
    // The text is never put into the error: it may carry a `state`.
    let url = Url::parse(raw).map_err(|_| ServiceError::denied("not a sign-in page"))?;
    let plain = url.username().is_empty() && url.password().is_none() && url.port().is_none();
    if plain && crate::uri::host_allowed(&url, hosts) {
        Ok(url)
    } else {
        Err(ServiceError::denied("not a sign-in page"))
    }
}

/// `true` when the window itself may show `raw`: a sign-in site over https,
/// or one of the loopback listeners the sign-in returns to.
pub fn page_allowed(raw: &str, return_ports: &[u16]) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    match url.scheme() {
        "https" => SIGN_IN_SITES.iter().any(|site| {
            host.strip_suffix(site)
                .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
        }),
        "http" => host == "127.0.0.1" && url.port().is_some_and(|p| return_ports.contains(&p)),
        _ => false,
    }
}

/// The answer to a paused document request: the command and its parameters.
/// `frame` is the window's own frame; frames inside the page (a captcha) may
/// load any https page.
fn fence(event: &Event, frame: &str, return_ports: &[u16]) -> Option<(&'static str, Value)> {
    if event.method != "Fetch.requestPaused" {
        return None;
    }
    let id = event.params.get("requestId")?.as_str()?;
    let url = event.params["request"]["url"].as_str().unwrap_or_default();
    let inner = event.params["frameId"].as_str().is_some_and(|f| f != frame);
    if page_allowed(url, return_ports) || (inner && url.starts_with("https://")) {
        Some(("Fetch.continueRequest", json!({"requestId": id})))
    } else {
        Some((
            "Fetch.failRequest",
            json!({"requestId": id, "errorReason": "BlockedByClient"}),
        ))
    }
}

/// Connects to the window on `port`, puts up the fence and sends the window
/// to `url`. Returns the session and the id of the window's frame.
async fn attach(port: u16, url: &Url) -> Result<(CdpSocket, String), CdpError> {
    let mut socket = page_session(port).await?;
    let tree = socket
        .call("Page.getFrameTree", json!({}), COMMAND_BUDGET)
        .await?;
    let frame = tree["frameTree"]["frame"]["id"]
        .as_str()
        .ok_or_else(|| CdpError::Protocol("the window has no frame".into()))?
        .to_string();
    socket
        .call(
            "Fetch.enable",
            json!({"patterns": [{"urlPattern": "*", "resourceType": "Document"}]}),
            COMMAND_BUDGET,
        )
        .await?;
    // Not awaited: the navigation is itself paused until the fence answers.
    socket
        .send("Page.navigate", json!({"url": url.as_str()}))
        .await?;
    Ok((socket, frame))
}

/// Answers the paused requests until the browser is gone.
async fn guard(mut socket: CdpSocket, frame: String, return_ports: Vec<u16>) {
    while let Ok(event) = socket.next_event().await {
        if let Some((method, params)) = fence(&event, &frame, &return_ports) {
            if method == "Fetch.failRequest" {
                tracing::info!("the sign-in window was kept on the sign-in pages");
            }
            if socket.send(method, params).await.is_err() {
                return;
            }
        }
    }
}

#[derive(Debug)]
struct Window {
    /// Killed when dropped.
    browser: Option<Child>,
    guard: JoinHandle<()>,
    /// DevTools port.
    port: u16,
    /// Session for the keyboard, apart from the guard's: that one must answer
    /// at once. Opened when first needed.
    keys: Option<CdpSocket>,
}

impl Window {
    /// The keyboard's session, taken out: it is put back only after a command
    /// that went well, so a broken or half-used one is never used again.
    async fn take_keys(&mut self) -> Result<CdpSocket, CdpError> {
        match self.keys.take() {
            Some(keys) => Ok(keys),
            None => page_session(self.port).await,
        }
    }
}

/// A session with the page of the window on `port`.
async fn page_session(port: u16) -> Result<CdpSocket, CdpError> {
    let body = cdp::http_get(port, "/json/list", COMMAND_BUDGET).await?;
    let ws = cdp::pick_page(&cdp::parse_targets(&body)).ok_or(CdpError::Unreachable)?;
    CdpSocket::connect(&ws).await
}

fn no_answer(_: CdpError) -> ServiceError {
    ServiceError::unavailable("the sign-in page does not answer")
}

/// The sign-in window. At most one is open.
#[derive(Debug)]
pub struct SignInWindow {
    cfg: YouTubeConfig,
    env: ChildEnv,
    hosts: Vec<String>,
    return_ports: Vec<u16>,
    window: Mutex<Option<Window>>,
    open: Arc<watch::Sender<bool>>,
}

impl SignInWindow {
    /// A closed window. `cfg` gives the browser command, its extra arguments
    /// and the profile location; `hosts` are the hosts a sign-in may start
    /// on; `return_ports` the loopback ports it may come back to.
    pub fn new(
        cfg: YouTubeConfig,
        env: ChildEnv,
        hosts: Vec<String>,
        return_ports: Vec<u16>,
    ) -> Self {
        Self {
            cfg,
            env,
            hosts,
            return_ports,
            window: Mutex::new(None),
            open: Arc::new(watch::channel(false).0),
        }
    }

    /// `true` while the window is open; follows a browser that ends itself.
    pub fn watch(&self) -> watch::Receiver<bool> {
        self.open.subscribe()
    }

    /// `true` while the window is open.
    pub fn is_open(&self) -> bool {
        *self.open.borrow()
    }

    /// Opens `url` in a new window; an open one is replaced.
    pub async fn show(&self, url: &str) -> ServiceResult<()> {
        let url = checked_sign_in_url(url, &self.hosts)?;
        let mut window = self.window.lock().await;
        self.end(&mut window).await;
        let profile = sign_in_profile(&self.cfg);
        let port_file = profile.join(PORT_FILE);
        // A file left by the last window would name a dead port.
        let _ = tokio::fs::remove_file(&port_file).await;
        let args = sign_in_args(&self.cfg, &profile);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let program = self.cfg.chromium_command.to_string_lossy().into_owned();
        let mut browser = process::spawn_owned(&program, &refs, &self.env)?;
        // One budget for everything, a DevTools port that never answers too.
        let opening = tokio::time::timeout(OPEN_BUDGET, async {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if !matches!(browser.try_wait(), Ok(None)) {
                    return Err(ServiceError::unavailable("the browser did not start"));
                }
                if let Some(port) = read_port(&port_file).await
                    && let Ok(session) = attach(port, &url).await
                {
                    return Ok((port, session));
                }
            }
        })
        .await
        .unwrap_or_else(|_| Err(ServiceError::timeout("the browser did not open in time")));
        match opening {
            Ok((port, session)) => {
                *window = Some(self.guarded(Some(browser), port, session));
                Ok(())
            }
            Err(e) => {
                let _ = browser.kill().await;
                Err(e)
            }
        }
    }

    fn guarded(
        &self,
        browser: Option<Child>,
        port: u16,
        (socket, frame): (CdpSocket, String),
    ) -> Window {
        self.open.send_replace(true);
        let open = self.open.clone();
        let ports = self.return_ports.clone();
        Window {
            browser,
            port,
            keys: None,
            guard: tokio::spawn(async move {
                guard(socket, frame, ports).await;
                open.send_replace(false);
            }),
        }
    }

    /// The text field the user tapped on the page.
    pub async fn field(&self) -> ServiceResult<Option<TextField>> {
        let mut window = self.window.lock().await;
        let Some(window) = window.as_mut().filter(|_| self.is_open()) else {
            return Ok(None);
        };
        let mut keys = window.take_keys().await.map_err(no_answer)?;
        let found = field::focused(&mut keys, COMMAND_BUDGET)
            .await
            .map_err(no_answer)?;
        window.keys = Some(keys);
        Ok(found)
    }

    /// Replaces the text of the tapped field, and sends the form when nothing
    /// in it is left empty.
    pub async fn type_text(&self, text: &str) -> ServiceResult<()> {
        if text.is_empty() {
            return Err(ServiceError::invalid("nothing to type"));
        }
        let mut window = self.window.lock().await;
        let window = window
            .as_mut()
            .filter(|_| self.is_open())
            .ok_or_else(|| ServiceError::invalid("no sign-in page is open"))?;
        let mut keys = window.take_keys().await.map_err(no_answer)?;
        let after = After::SubmitWhenComplete;
        let typed = field::type_text(&mut keys, text, None, after, COMMAND_BUDGET)
            .await
            .map_err(no_answer)?;
        window.keys = Some(keys);
        if typed {
            Ok(())
        } else {
            Err(ServiceError::not_found("tap a text field first"))
        }
    }

    /// Takes the focus off the page's field.
    pub async fn leave_field(&self) -> ServiceResult<()> {
        let mut window = self.window.lock().await;
        let Some(window) = window.as_mut().filter(|_| self.is_open()) else {
            return Ok(());
        };
        let mut keys = window.take_keys().await.map_err(no_answer)?;
        field::leave(&mut keys, COMMAND_BUDGET)
            .await
            .map_err(no_answer)?;
        window.keys = Some(keys);
        Ok(())
    }

    /// Closes the window; does nothing when none is open.
    pub async fn close(&self) {
        let mut window = self.window.lock().await;
        self.end(&mut window).await;
    }

    async fn end(&self, window: &mut Option<Window>) {
        if let Some(old) = window.take() {
            old.guard.abort();
            // Awaited, so it cannot report the next window as closed.
            let _ = old.guard.await;
            if let Some(mut browser) = old.browser {
                // Waits for the exit: while the old browser holds the
                // profile, a new one hands its start over to it and ends.
                let _ = browser.kill().await;
            }
            self.open.send_replace(false);
        }
    }
}

/// The DevTools port Chromium wrote, once the file is there.
async fn read_port(file: &Path) -> Option<u16> {
    let text = tokio::fs::read_to_string(file).await.ok()?;
    text.lines().next()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::FakeBrowser;

    const LOGIN: &str = "https://accounts.spotify.com/authorize?state=SECRET";

    fn window() -> SignInWindow {
        let cfg = YouTubeConfig {
            chromium_command: "carlink-test-no-such-browser".into(),
            ..YouTubeConfig::default()
        };
        SignInWindow::new(
            cfg,
            ChildEnv::inherit(),
            vec![SPOTIFY_ACCOUNTS_HOST.into()],
            vec![8791],
        )
    }

    #[test]
    fn only_https_sign_in_hosts_can_be_opened() {
        let hosts = [SPOTIFY_ACCOUNTS_HOST.to_string()];
        assert!(checked_sign_in_url(LOGIN, &hosts).is_ok());
        for bad in [
            "http://accounts.spotify.com/authorize",
            "https://accounts.spotify.com.evil.example/authorize",
            "https://user@accounts.spotify.com/authorize",
            "https://accounts.spotify.com:8443/authorize",
            "https://www.youtube.com/",
            "file:///etc/passwd",
            "SECRET",
        ] {
            let err = checked_sign_in_url(bad, &hosts).unwrap_err();
            assert!(matches!(err, ServiceError::Denied(_)), "{bad}: {err:?}");
            assert!(!err.message().contains("SECRET"));
        }
    }

    #[test]
    fn the_window_stays_on_sign_in_pages_and_the_return_address() {
        for ok in [
            LOGIN,
            "https://challenge.spotify.com/c/1",
            "https://accounts.google.com/o/oauth2",
            "https://appleid.apple.com/auth",
            "http://127.0.0.1:8791/spotify/callback?code=1",
        ] {
            assert!(page_allowed(ok, &[8791]), "{ok}");
        }
        for bad in [
            "https://notspotify.com/",
            "https://spotify.com.evil.example/",
            "http://accounts.spotify.com/",
            "http://127.0.0.1:9222/json",
            "http://localhost:8791/",
            "file:///etc/passwd",
            "chrome://settings",
        ] {
            assert!(!page_allowed(bad, &[8791]), "{bad}");
        }
    }

    #[test]
    fn command_line_and_profile_are_separate_from_the_player() {
        let cfg = YouTubeConfig {
            profile_dir: "/var/lib/carlink/chromium".into(),
            ..YouTubeConfig::default()
        };
        let profile = sign_in_profile(&cfg);
        assert_eq!(profile, Path::new("/var/lib/carlink/chromium-signin"));
        let args = sign_in_args(&cfg, &profile);
        assert!(args.iter().any(|a| a == "--remote-debugging-port=0"));
        assert!(!args.iter().any(|a| a.contains("spotify")));
    }

    fn reply(method: &str, _: &Value) -> Value {
        match method {
            "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "F1"}}}),
            _ => json!({}),
        }
    }

    fn paused(id: &str, frame: &str, url: &str) -> Value {
        json!({"requestId": id, "frameId": frame, "request": {"url": url}})
    }

    #[tokio::test]
    async fn the_page_is_opened_behind_the_fence() {
        let browser = FakeBrowser::start(Box::new(reply)).await;
        let w = window();
        let url = Url::parse(LOGIN).unwrap();
        let session = attach(browser.port(), &url).await.unwrap();
        *w.window.lock().await = Some(w.guarded(None, browser.port(), session));
        assert!(w.is_open());
        browser.wait_for(|m, _| m == "Page.navigate").await;
        let methods: Vec<String> = browser.calls().into_iter().map(|(m, _)| m).collect();
        let at = |m: &str| methods.iter().position(|x| x == m).unwrap();
        assert!(at("Fetch.enable") < at("Page.navigate"));

        let send = |id: &str, frame: &str, url: &str| {
            browser.emit("Fetch.requestPaused", paused(id, frame, url));
        };
        send("R1", "F1", LOGIN);
        send("R2", "F1", "https://www.example.com/");
        send("R3", "SUB", "https://www.example.com/captcha");
        send("R4", "SUB", "file:///etc/passwd");
        let verdict = async |id: &'static str| {
            browser
                .wait_for(move |_, p| p["requestId"] == id)
                .await
                .get("errorReason")
                .is_none()
        };
        assert!(verdict("R1").await);
        assert!(!verdict("R2").await);
        assert!(verdict("R3").await);
        assert!(!verdict("R4").await);

        // A browser that ends is noticed.
        let mut open = w.watch();
        browser.drop_connections();
        tokio::time::timeout(Duration::from_secs(5), open.wait_for(|o| !*o))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn typing_sends_the_form_only_when_nothing_is_left_empty() {
        for (unfinished, enters) in [(true, 0), (false, 2)] {
            let browser = FakeBrowser::start(Box::new(move |method, params| {
                let script = params["expression"].as_str().unwrap_or_default();
                let value = if script.contains("return report()") {
                    json!({"secret": true, "text": ""})
                } else if script.contains("e.form.elements") {
                    json!(unfinished)
                } else {
                    json!("line")
                };
                match method {
                    "Runtime.evaluate" => json!({"result": {"value": value}}),
                    _ => reply(method, params),
                }
            }))
            .await;
            let w = window();
            assert_eq!(w.field().await.unwrap(), None);
            assert!(w.type_text("hunter2").await.is_err());
            let url = Url::parse(LOGIN).unwrap();
            let session = attach(browser.port(), &url).await.unwrap();
            *w.window.lock().await = Some(w.guarded(None, browser.port(), session));

            assert!(w.field().await.unwrap().unwrap().secret);
            w.type_text("hunter2").await.unwrap();
            w.leave_field().await.unwrap();
            let calls = browser.calls();
            let count = |m: &str| calls.iter().filter(|(name, _)| name == m).count();
            assert_eq!(count("Input.dispatchKeyEvent"), enters);
            let holding: Vec<_> = calls
                .iter()
                .filter(|(_, p)| p.to_string().contains("hunter2"))
                .collect();
            assert_eq!(holding.len(), 1, "the text is in no script");
            assert_eq!(holding[0].0, "Input.insertText");
            assert_eq!(browser.connections(), 2, "the guard keeps its own session");
            assert!(!format!("{w:?}").contains("hunter2"));
        }
    }

    #[tokio::test]
    async fn a_missing_browser_and_a_foreign_page_are_errors() {
        let w = window();
        assert!(matches!(
            w.show("https://www.youtube.com/").await,
            Err(ServiceError::Denied(_))
        ));
        assert!(w.show(LOGIN).await.is_err());
        assert!(!w.is_open());
        w.close().await;
    }
}
