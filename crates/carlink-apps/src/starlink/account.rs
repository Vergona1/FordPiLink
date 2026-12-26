//! The browser window with the Starlink account.
//!
//! It is a Chromium process of its own with a profile of its own, so YouTube and its page
//! go on undisturbed, and the sign-in is kept over restarts. The owner types the password
//! on the car's screen; nothing here stores, reads back or logs what is typed.
//!
//! The window has no address bar, so one DevTools session watches it all the time (the
//! *guard*): it keeps the window on the Starlink site and on what a payment leads
//! through, opens pages here that wanted a window of their own, shows a calm page while
//! there is no internet, and answers the boxes that a site can hold up a page with.
//!
//! Chromium writes new cookies down about every 30 seconds and when it is asked to end.
//! It is asked whenever the window closes, so only a power cut within half a minute after
//! signing in loses the sign-in.

use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use carlink_core::config::{StarlinkConfig, YouTubeConfig};
use carlink_core::{
    AppId, CoreEvent, EventBus, ServiceError, ServiceResult, Shutdown, TextField, ToastLevel,
};
use serde_json::{Value, json};
use tokio::process::Child;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Mutex, OwnedMutexGuard, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use url::Url;

use crate::cdp::{self, CdpError, CdpSocket, Event};
use crate::field::{self, After};
use crate::process::{self, ChildEnv};
use crate::signin::free_port;

/// How long the browser may take to open its window.
const OPEN_BUDGET: Duration = Duration::from_secs(20);

/// How long one DevTools command may take.
const COMMAND_BUDGET: Duration = Duration::from_secs(6);

/// How long the browser may take to end after it was asked to.
const END_BUDGET: Duration = Duration::from_secs(3);

/// How often a page is tried again that could not be loaded.
const AGAIN: Duration = Duration::from_secs(20);

/// The same message is not said again for this long.
const SAID_AGAIN: Duration = Duration::from_secs(6);

/// Back from a page that sends the browser on at once: a second Back within this time
/// leaves the site.
const BACK_AGAIN: Duration = Duration::from_secs(12);

const PAGE_JS: &str = include_str!("page.js");
const OFFLINE_HTML: &str = include_str!("offline.html");

/// The sites of Starlink, each with everything below it.
const OUR_SITES: [&str; 2] = ["starlink.com", "spacex.com"];

/// Who takes payments for shops. A payment may leave the Starlink site, and from there
/// it may lead through any bank.
const PAYMENT_SITES: [&str; 5] = [
    "stripe.com",
    "stripe.network",
    "paypal.com",
    "adyen.com",
    "cardinalcommerce.com",
];

/// What the browser does not offer in the car. Only written into a new profile.
const FIRST_PREFERENCES: &str = r#"{"credentials_enable_service":false,
"profile":{"password_manager_enabled":false},
"autofill":{"profile_enabled":false,"credit_card_enabled":false},
"translate":{"enabled":false}}"#;

/// The frame of a payment has the focus. What is in it nobody here can see, so it counts
/// as a secret.
const PAYMENT_FRAME_JS: &str = r#"
  const frame = document.activeElement;
  if (frame && frame.tagName === 'IFRAME') {
    try {
      const host = new URL(frame.src).hostname;
      if (__SITES__.some(s => host === s || host.endsWith('.' + s))) {
        return { secret: true, text: '' };
      }
    } catch (e) {}
  }
  return null;
"#;

/// `host` is `site` or below it.
fn is_on(host: &str, site: &str) -> bool {
    host.strip_suffix(site)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

fn on_one_of(url: &str, sites: &[&str]) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    url.scheme() == "https"
        && url.port().is_none()
        && url
            .host_str()
            .is_some_and(|host| sites.iter().any(|site| is_on(host, site)))
}

/// Checks the configured address: https, on a site of Starlink.
fn checked_home(raw: &str) -> ServiceResult<Url> {
    Url::parse(raw)
        .ok()
        .filter(|_| on_one_of(raw, &OUR_SITES))
        .ok_or_else(|| ServiceError::invalid("apps.starlink.account_url is no Starlink page"))
}

/// Command line of the window. `port` is the DevTools port, never 0: that is how test
/// tools start Chromium, which then tells every page that it is automated.
pub fn account_args(
    cfg: &StarlinkConfig,
    browser: &YouTubeConfig,
    home: &Url,
    port: u16,
) -> Vec<String> {
    let mut args = vec![
        "--ozone-platform=wayland".to_string(),
        format!("--user-data-dir={}", cfg.profile_dir.display()),
        "--no-first-run".into(),
        "--noerrdialogs".into(),
        // No desktop keyring: its password prompt, which nobody sees, would hold
        // up every page for ever. The sign-in is kept in the profile (mode 0700).
        "--password-store=basic".into(),
        "--disable-session-crashed-bubble".into(),
        // A sign-in that the site keeps for one session only lasts too, and over a power
        // cut. With `--app` no old page comes back.
        "--restore-last-session".into(),
        // Another window would have no guard.
        "--block-new-web-contents".into(),
        // Nobody could answer a question about the camera or the position.
        "--deny-permission-prompts".into(),
        // It must not speak over the music.
        "--mute-audio".into(),
        "--remote-debugging-address=127.0.0.1".into(),
        format!("--remote-debugging-port={port}"),
        "--enable-features=OverlayScrollbar".into(),
        "--touch-events=enabled".into(),
        format!(
            "--force-device-scale-factor={:.2}",
            f32::from(cfg.page_scale_pct.clamp(50, 300)) / 100.0
        ),
        // The compositor knows the window by the host in this address.
        format!("--app={home}"),
    ];
    if cfg.dark {
        args.push("--force-dark-mode".into());
    }
    args.extend(browser.chromium_args.iter().cloned());
    args
}

/// Makes the profile and turns off what the car has no use for. One that exists stays
/// as it is.
async fn prepare_profile(profile: &Path) -> std::io::Result<()> {
    let folder = profile.join("Default");
    let mut make = tokio::fs::DirBuilder::new();
    make.recursive(true);
    #[cfg(unix)]
    make.mode(0o700);
    make.create(&folder).await?;
    let file = folder.join("Preferences");
    if !tokio::fs::try_exists(&file).await? {
        tokio::fs::write(&file, FIRST_PREFERENCES).await?;
    }
    Ok(())
}

/// What a paused document may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Go,
    /// It leads to another website.
    Stop,
}

/// Decides which documents the window may show.
#[derive(Debug)]
struct Fence {
    /// The window's own frame; a frame inside the page may load any https page.
    frame: String,
    /// The window is on its way through a payment.
    paying: bool,
}

impl Fence {
    fn decide(&mut self, url: &str, method: &str, frame: Option<&str>) -> Verdict {
        let https = url.starts_with("https://");
        if frame.is_some_and(|f| f != self.frame) {
            return if https { Verdict::Go } else { Verdict::Stop };
        }
        if on_one_of(url, &OUR_SITES) {
            self.paying = false;
            return Verdict::Go;
        }
        // A form that is sent to another site is how a bank asks for its code.
        self.paying |= https && (on_one_of(url, &PAYMENT_SITES) || method == "POST");
        if https && self.paying {
            Verdict::Go
        } else {
            Verdict::Stop
        }
    }
}

/// What the guard tells the rest of the window.
#[derive(Debug, Default)]
struct View {
    /// A box asks something and holds up the page.
    asks: bool,
    /// The page could not be loaded.
    offline: bool,
}

/// The same page of a Starlink site over https, for an address without it. An old link,
/// or one step of a sign-in, may still have such an address.
fn made_safe(url: &str) -> Option<String> {
    let safe = format!("https://{}", url.strip_prefix("http://")?);
    on_one_of(&safe, &OUR_SITES).then_some(safe)
}

fn lock<T>(of: &StdMutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The guard's session with the window.
struct Attached {
    socket: CdpSocket,
    /// WebSocket address of the window's page.
    page: String,
    frame: String,
}

/// Connects to the window on `port`, puts up the fence and loads `home` behind it.
async fn attach(port: u16, home: &Url, dark: bool) -> Result<Attached, CdpError> {
    let body = cdp::http_get(port, "/json/list", COMMAND_BUDGET).await?;
    let page = cdp::pick_page(&cdp::parse_targets(&body), |u| on_one_of(u, &OUR_SITES))
        .ok_or(CdpError::Unreachable)?;
    let mut socket = CdpSocket::connect(&page).await?;
    let tree = socket
        .call("Page.getFrameTree", json!({}), COMMAND_BUDGET)
        .await?;
    let frame = tree["frameTree"]["frame"]["id"]
        .as_str()
        .ok_or_else(|| CdpError::Protocol("the window has no frame".into()))?
        .to_string();
    let script = PAGE_JS.replace("__CARLINK_HOME__", &json!(home.as_str()).to_string());
    let mut steps = vec![
        (
            // Both on the way out and when the answer, or none, is there.
            "Fetch.enable",
            json!({"patterns": [
                {"urlPattern": "*", "resourceType": "Document", "requestStage": "Request"},
                {"urlPattern": "*", "resourceType": "Document", "requestStage": "Response"},
            ]}),
        ),
        // Chromium runs the script only while the Page domain is on.
        ("Page.enable", json!({})),
        (
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source": script}),
        ),
    ];
    if dark {
        // Lasts as long as this session, across navigations.
        let dark = json!({"name": "prefers-color-scheme", "value": "dark"});
        steps.push(("Emulation.setEmulatedMedia", json!({"features": [dark]})));
    }
    for (method, params) in steps {
        socket.call(method, params, COMMAND_BUDGET).await?;
    }
    // None of these is awaited: the guard must see the windows announced before the
    // reply, and the navigation is itself paused until the fence answers. A browser that
    // does not know one of them goes on without it.
    for (method, params) in [
        ("Inspector.enable", json!({})),
        (
            "Page.setInterceptFileChooserDialog",
            json!({"enabled": true}),
        ),
        (
            "Browser.setDownloadBehavior",
            json!({"behavior": "deny", "eventsEnabled": true}),
        ),
        ("Target.setDiscoverTargets", json!({"discover": true})),
        // The first page began to load before there was a fence and without the script.
        ("Page.navigate", json!({"url": home.as_str()})),
    ] {
        socket.send(method, params).await?;
    }
    Ok(Attached {
        socket,
        page,
        frame,
    })
}

/// Watches the window until the browser is gone.
struct Guard {
    socket: CdpSocket,
    fence: Fence,
    /// DevTools id of the window's page.
    target: String,
    home: Url,
    view: Arc<StdMutex<View>>,
    /// Back was pressed while a box asks something.
    refusals: mpsc::Receiver<()>,
    events: EventBus,
    /// The first page is there: what was loaded before the fence is forgotten.
    begun: bool,
    /// What a page that could not be loaded is tried with again.
    again: String,
    said: Option<(&'static str, Instant)>,
}

impl Guard {
    async fn run(mut self) {
        let mut back = Box::pin(self.events.internet_back());
        let mut retry = tokio::time::interval(AGAIN);
        loop {
            let offline = lock(&self.view).offline;
            let event = tokio::select! {
                event = self.socket.next_event() => match event {
                    Ok(event) => event,
                    Err(_) => return,
                },
                () = &mut back => {
                    back = Box::pin(self.events.internet_back());
                    if offline && self.load_again().await.is_err() {
                        return;
                    }
                    continue;
                }
                Some(()) = self.refusals.recv() => {
                    // Only the session that was told of the box can answer it.
                    let no = json!({"accept": false});
                    if self.socket.send("Page.handleJavaScriptDialog", no).await.is_err() {
                        return;
                    }
                    continue;
                }
                _ = retry.tick(), if offline => {
                    if self.load_again().await.is_err() {
                        return;
                    }
                    continue;
                }
            };
            if self.answer(&event).await.is_err() {
                return;
            }
            if !offline && lock(&self.view).offline {
                retry.reset();
            }
        }
    }

    async fn load_again(&mut self) -> Result<(), CdpError> {
        let again = json!({"url": self.again});
        self.socket.send("Page.navigate", again).await
    }

    /// Says something over the page, but not again and again.
    fn say(&mut self, text: &'static str) {
        let now = Instant::now();
        let said = self
            .said
            .is_some_and(|(last, at)| last == text && now - at < SAID_AGAIN);
        if !said {
            self.said = Some((text, now));
            // A warning, because only those are shown over an app.
            self.events.toast(ToastLevel::Warning, text);
        }
    }

    async fn answer(&mut self, event: &Event) -> Result<(), CdpError> {
        let params = &event.params;
        let (method, params) = match event.method.as_str() {
            "Fetch.requestPaused" => match self.paused(params) {
                Some(answer) => answer,
                None => return Ok(()),
            },
            // A second page would have no guard.
            "Target.targetCreated" => {
                let info = &params["targetInfo"];
                let id = info["targetId"].as_str().unwrap_or_default();
                if info["type"] != "page" || id == self.target {
                    return Ok(());
                }
                ("Target.closeTarget", json!({"targetId": id}))
            }
            "Page.frameNavigated" => {
                let own = params["frame"]["id"] == self.fence.frame;
                if self.begun || !own {
                    return Ok(());
                }
                self.begun = true;
                ("Page.resetNavigationHistory", json!({}))
            }
            "Page.javascriptDialogOpening" => match params["type"].as_str() {
                // Its text is not for the log.
                Some("alert") => {
                    let text: String = params["message"]
                        .as_str()
                        .unwrap_or_default()
                        .chars()
                        .take(120)
                        .collect();
                    if !text.trim().is_empty() {
                        self.events.toast(ToastLevel::Warning, text);
                    }
                    ("Page.handleJavaScriptDialog", json!({"accept": true}))
                }
                // Who goes back wants to go back.
                Some("beforeunload") => ("Page.handleJavaScriptDialog", json!({"accept": true})),
                // A question is the owner's. Back says no.
                _ => {
                    lock(&self.view).asks = true;
                    return Ok(());
                }
            },
            "Page.javascriptDialogClosed" => {
                lock(&self.view).asks = false;
                return Ok(());
            }
            "Page.fileChooserOpened" => {
                self.say("Files cannot be sent from the car");
                return Ok(());
            }
            "Browser.downloadWillBegin" => {
                self.say("Files cannot be saved in the car. Use your phone");
                return Ok(());
            }
            "Inspector.targetCrashed" => {
                tracing::warn!("the page of the Starlink account crashed; loading it again");
                ("Page.reload", json!({}))
            }
            _ => return Ok(()),
        };
        self.socket.send(method, params).await
    }

    /// The answer to a document that waits: before it is asked for, and after.
    fn paused(&mut self, params: &Value) -> Option<(&'static str, Value)> {
        let id = params["requestId"].as_str()?;
        let request = &params["request"];
        let url = request["url"].as_str().unwrap_or_default();
        let method = request["method"].as_str().unwrap_or("GET");
        let frame = params["frameId"].as_str();
        let own = frame.is_none_or(|f| f == self.fence.frame);
        let go = || ("Fetch.continueRequest", json!({"requestId": id}));
        if let Some(reason) = params["responseErrorReason"].as_str() {
            // Something else was tapped meanwhile, or it was stopped here.
            if !own || matches!(reason, "Aborted" | "BlockedByClient") {
                return Some(go());
            }
            tracing::info!(reason, "a page of the Starlink account did not load");
            lock(&self.view).offline = true;
            // What was sent with a form is not sent a second time.
            self.again = if method == "GET" && on_one_of(url, &OUR_SITES) {
                url.to_owned()
            } else {
                self.home.to_string()
            };
            let again = json!(self.again).to_string().replace('"', "&quot;");
            let page = OFFLINE_HTML.replace("__CARLINK_AGAIN__", &again);
            return Some((
                "Fetch.fulfillRequest",
                json!({
                    "requestId": id,
                    "responseCode": 200,
                    "responseHeaders": [
                        {"name": "Content-Type", "value": "text/html; charset=utf-8"},
                        {"name": "Cache-Control", "value": "no-store"},
                    ],
                    "body": base64::engine::general_purpose::STANDARD.encode(page),
                }),
            ));
        }
        if params["responseStatusCode"].is_number() {
            if own {
                lock(&self.view).offline = false;
            }
            return Some(go());
        }
        if let Some(safe) = made_safe(url).filter(|_| own && method == "GET") {
            return Some((
                "Fetch.fulfillRequest",
                json!({
                    "requestId": id,
                    "responseCode": 307,
                    "responseHeaders": [{"name": "Location", "value": safe}],
                }),
            ));
        }
        match self.fence.decide(url, method, frame) {
            Verdict::Go => Some(go()),
            Verdict::Stop => {
                if own {
                    tracing::info!("the account window was kept on the Starlink site");
                    self.say("This leads to another website. Only Starlink opens here");
                }
                // "Aborted" leaves the page as it is. Other reasons replace it with an
                // error page, and there is no way back.
                Some((
                    "Fetch.failRequest",
                    json!({"requestId": id, "errorReason": "Aborted"}),
                ))
            }
        }
    }
}

struct Window {
    /// Killed when dropped.
    browser: Option<Child>,
    port: u16,
    guard: JoinHandle<()>,
    view: Arc<StdMutex<View>>,
    refuse: mpsc::Sender<()>,
    /// WebSocket address of the window's page.
    page: String,
    /// Session for the keyboard and Back, apart from the guard's: that one must answer
    /// at once. Opened when first needed.
    keys: Option<CdpSocket>,
    /// Where Back was pressed last, and when.
    left: Option<(String, Instant)>,
}

impl Window {
    /// The keyboard's session, taken out: it is put back only after a command that went
    /// well, so a broken or half-used one is never used again.
    async fn take_keys(&mut self) -> Result<CdpSocket, CdpError> {
        match self.keys.take() {
            Some(keys) => Ok(keys),
            None => CdpSocket::connect(&self.page).await,
        }
    }

    /// See [`AccountWindow::back`].
    async fn back(&mut self) -> Result<bool, CdpError> {
        let (asks, offline) = {
            let view = lock(&self.view);
            (view.asks, view.offline)
        };
        if asks {
            return Ok(self.refuse.try_send(()).is_ok());
        }
        let mut keys = self.take_keys().await?;
        let history = keys
            .call("Page.getNavigationHistory", json!({}), COMMAND_BUDGET)
            .await?;
        let entries = history["entries"].as_array();
        let at = history["currentIndex"].as_u64().unwrap_or(0) as usize;
        let entry = |i: usize| entries.and_then(|all| all.get(i));
        let here = entry(at).and_then(|e| e["url"].as_str()).unwrap_or("");
        // A page before this one may lead here again at once. Then Back would end nowhere.
        let again = self
            .left
            .as_ref()
            .is_some_and(|(url, when)| url == here && when.elapsed() < BACK_AGAIN);
        let before = at.checked_sub(1).and_then(entry);
        let Some(before) = before.filter(|_| !offline && !again) else {
            self.keys = Some(keys);
            self.left = None;
            return Ok(false);
        };
        let id = before["id"].clone();
        self.left = Some((here.to_owned(), Instant::now()));
        keys.call(
            "Page.navigateToHistoryEntry",
            json!({"entryId": id}),
            COMMAND_BUDGET,
        )
        .await?;
        self.keys = Some(keys);
        Ok(true)
    }
}

fn no_answer(_: CdpError) -> ServiceError {
    ServiceError::unavailable("the Starlink page does not answer")
}

/// The window, while one has it for himself.
type Held = OwnedMutexGuard<Option<Window>>;

/// Asks the browser to end, and waits for that.
async fn end(window: &mut Option<Window>, open: &watch::Sender<bool>) {
    let Some(old) = window.take() else {
        return;
    };
    old.guard.abort();
    // Awaited, so it cannot report the next window as closed.
    let _ = old.guard.await;
    // Asked first: a browser that is killed loses its newest cookies.
    let asked = async {
        let body = cdp::http_get(old.port, "/json/version", END_BUDGET).await?;
        let version: Value =
            serde_json::from_str(&body).map_err(|e| CdpError::Protocol(e.to_string()))?;
        let ws = version["webSocketDebuggerUrl"].as_str();
        let mut browser = CdpSocket::connect(ws.ok_or(CdpError::Unreachable)?).await?;
        browser.call("Browser.close", json!({}), END_BUDGET).await
    };
    let _ = tokio::time::timeout(END_BUDGET, asked).await;
    if let Some(mut browser) = old.browser
        && tokio::time::timeout(END_BUDGET, browser.wait())
            .await
            .is_err()
    {
        // Waits for the exit: while the old browser holds the profile, a new one
        // hands its start over to it and ends.
        let _ = browser.kill().await;
    }
    open.send_replace(false);
}

/// The window with the Starlink account. At most one is open.
pub struct AccountWindow {
    cfg: StarlinkConfig,
    browser: YouTubeConfig,
    env: ChildEnv,
    events: EventBus,
    window: Arc<Mutex<Option<Window>>>,
    open: Arc<watch::Sender<bool>>,
}

impl std::fmt::Debug for AccountWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountWindow")
            .field("open", &self.is_open())
            .finish_non_exhaustive()
    }
}

impl AccountWindow {
    /// A closed window. `browser` gives the browser command and its extra arguments.
    pub fn new(
        cfg: StarlinkConfig,
        browser: YouTubeConfig,
        env: ChildEnv,
        events: EventBus,
    ) -> Self {
        Self {
            cfg,
            browser,
            env,
            events,
            window: Arc::default(),
            open: Arc::new(watch::channel(false).0),
        }
    }

    /// `true` while the window is open.
    pub fn is_open(&self) -> bool {
        *self.open.borrow()
    }

    /// Opens the window. One that is open keeps its page.
    pub async fn show(&self) -> ServiceResult<()> {
        if !self.cfg.enabled {
            return Err(ServiceError::unavailable("Starlink is turned off"));
        }
        let home = checked_home(&self.cfg.account_url)?;
        let mut window = self.window.clone().lock_owned().await;
        if window.is_some() && self.is_open() {
            return Ok(());
        }
        if window.is_some() {
            window = self.ended(window).await;
        }
        if let Err(e) = prepare_profile(&self.cfg.profile_dir).await {
            // The browser makes its own, or says what is wrong.
            tracing::warn!(error = %e, "the profile of the Starlink account was not prepared");
        }
        let port = free_port()?;
        let args = account_args(&self.cfg, &self.browser, &home, port);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let program = self.browser.chromium_command.to_string_lossy().into_owned();
        let mut browser = process::spawn_owned(&program, &refs, &self.env)?;
        // One budget for everything, a DevTools port that never answers too.
        let opening = tokio::time::timeout(OPEN_BUDGET, async {
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if !matches!(browser.try_wait(), Ok(None)) {
                    return Err(ServiceError::unavailable("the browser did not start"));
                }
                if let Ok(attached) = attach(port, &home, self.cfg.dark).await {
                    return Ok(attached);
                }
            }
        })
        .await
        .unwrap_or_else(|_| Err(ServiceError::timeout("the browser did not open in time")));
        match opening {
            Ok(attached) => {
                *window = Some(self.guarded(Some(browser), port, &home, attached));
                Ok(())
            }
            Err(e) => {
                let _ = browser.kill().await;
                Err(e)
            }
        }
    }

    fn guarded(&self, browser: Option<Child>, port: u16, home: &Url, attached: Attached) -> Window {
        let view = Arc::new(StdMutex::new(View::default()));
        let (refuse, refusals) = mpsc::channel(1);
        let guard = Guard {
            socket: attached.socket,
            fence: Fence {
                frame: attached.frame,
                paying: false,
            },
            target: (attached.page.rsplit('/').next().unwrap_or_default()).to_string(),
            home: home.clone(),
            view: view.clone(),
            refusals,
            events: self.events.clone(),
            begun: false,
            again: home.to_string(),
            said: None,
        };
        self.open.send_replace(true);
        let open = self.open.clone();
        Window {
            browser,
            port,
            view,
            refuse,
            page: attached.page,
            keys: None,
            left: None,
            guard: tokio::spawn(async move {
                guard.run().await;
                open.send_replace(false);
            }),
        }
    }

    /// One page back. `false`: there is none, or the page is of no use; the driver then
    /// belongs on our own Starlink page.
    pub async fn back(&self) -> ServiceResult<bool> {
        let mut window = self.window.lock().await;
        let Some(window) = window.as_mut().filter(|_| self.is_open()) else {
            return Ok(false);
        };
        // A page that hangs must not hold the driver either.
        Ok(window.back().await.unwrap_or(false))
    }

    /// The text field that was tapped on the page.
    pub async fn field(&self) -> ServiceResult<Option<TextField>> {
        let mut window = self.window.lock().await;
        let Some(window) = window.as_mut().filter(|_| self.is_open()) else {
            return Ok(None);
        };
        if lock(&window.view).asks {
            // The page does not answer until the box is gone.
            return Ok(None);
        }
        let mut keys = window.take_keys().await.map_err(no_answer)?;
        let mut found = field::focused(&mut keys, COMMAND_BUDGET)
            .await
            .map_err(no_answer)?;
        if found.is_none() {
            let script = PAYMENT_FRAME_JS.replace("__SITES__", &json!(PAYMENT_SITES).to_string());
            found = field::reported(&mut keys, &script, COMMAND_BUDGET)
                .await
                .map_err(no_answer)?;
        }
        window.keys = Some(keys);
        Ok(found)
    }

    /// Replaces the text of the tapped field, and sends the form when nothing in it is
    /// left empty. A field in a frame of the page (a payment) only gets the text.
    pub async fn type_text(&self, text: &str) -> ServiceResult<()> {
        if text.is_empty() {
            return Err(ServiceError::invalid("nothing to type"));
        }
        let mut window = self.window.lock().await;
        let window = window
            .as_mut()
            .filter(|_| self.is_open())
            .ok_or_else(|| ServiceError::invalid("the Starlink account is not open"))?;
        let mut keys = window.take_keys().await.map_err(no_answer)?;
        let after = After::SubmitWhenComplete;
        let typed = field::type_text(&mut keys, text, None, after, COMMAND_BUDGET)
            .await
            .map_err(no_answer)?
            || field::type_into_frame(&mut keys, text, COMMAND_BUDGET)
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
        for left in [
            field::leave(&mut keys, COMMAND_BUDGET).await,
            field::leave_frame(&mut keys, COMMAND_BUDGET).await,
        ] {
            left.map_err(no_answer)?;
        }
        window.keys = Some(keys);
        Ok(())
    }

    /// Makes the page larger or smaller.
    pub async fn set_zoom(&self, percent: u16) -> ServiceResult<()> {
        let mut window = self.window.lock().await;
        let Some(window) = window.as_mut().filter(|_| self.is_open()) else {
            return Ok(());
        };
        let mut keys = window.take_keys().await.map_err(no_answer)?;
        field::zoom(&mut keys, percent, COMMAND_BUDGET)
            .await
            .map_err(no_answer)?;
        window.keys = Some(keys);
        Ok(())
    }

    /// Closes the window; does nothing when none is open. The sign-in stays.
    ///
    /// It goes on when the caller is dropped because the driver has tapped something
    /// else: a browser that is killed loses its newest cookies.
    pub async fn close(&self) {
        let (window, open) = (self.window.clone(), self.open.clone());
        let work = async move { end(&mut *window.lock().await, &open).await };
        let _ = tokio::spawn(work).await;
    }

    /// The same for one who holds the window already. Nobody else gets it before the end.
    async fn ended(&self, mut window: Held) -> Held {
        let open = self.open.clone();
        let work = async move {
            end(&mut window, &open).await;
            window
        };
        match tokio::spawn(work).await {
            Ok(window) => window,
            Err(_) => self.window.clone().lock_owned().await,
        }
    }

    /// Closes the window when nobody has looked at it for a while, which gives its
    /// memory back, and at shutdown. A window that is suddenly gone is replaced with our
    /// Starlink page. `news` must have been subscribed before the window can open.
    pub async fn run(self: Arc<Self>, mut news: Receiver<CoreEvent>, mut stop: Shutdown) {
        let after = Duration::from_secs(u64::from(self.cfg.close_after_min.max(1)) * 60);
        let mut open = self.open.subscribe();
        let mut front = false;
        let mut left: Option<Instant> = None;
        loop {
            let unused = async {
                match left {
                    Some(at) => tokio::time::sleep_until(at + after).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = stop.wait() => return self.close().await,
                () = unused => {
                    left = None;
                    tracing::info!("the Starlink account was not used for a while; closing it");
                    self.close().await;
                }
                event = news.recv() => match event {
                    Ok(CoreEvent::Foreground(app)) => {
                        let now = app == AppId::StarlinkAccount;
                        if now {
                            left = None;
                        } else if front {
                            left = Some(Instant::now());
                        }
                        front = now;
                    }
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                },
                changed = open.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let opened = *open.borrow_and_update();
                    if opened {
                        // It may never come to the front.
                        left = (!front).then(Instant::now);
                    } else {
                        left = None;
                        if front {
                            front = false;
                            tracing::warn!("the browser of the Starlink account is gone");
                            self.events.publish(CoreEvent::Foreground(AppId::Starlink));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
