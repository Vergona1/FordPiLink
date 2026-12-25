//! The Android container (Waydroid): session, app launch, intents, input and
//! the mock GPS fix (spec 06 section 4, spec 09 section 3).
//!
//! Commands that need root on the host (`waydroid shell`, `am`, `input`,
//! `cmd location`) go through the helper binary `carlink-intent`, run with
//! `sudo -n` and a single sudoers line. The daemon never runs `waydroid shell`
//! itself.
//!
//! Locking: the `state` mutex is only held for short reads and writes, never
//! across a sleep or a child process. Starts are serialised by a separate
//! `starting` lock, so [`AndroidHost::is_ready`] never waits behind a start.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use carlink_core::ServiceError;
use carlink_core::config::WaydroidConfig;
use carlink_core::nav::{GeoPoint, NavApp};
use tokio::process::Child;
use tokio::sync::Mutex as AsyncMutex;

use crate::app_link::LinkToken;
use crate::process::{self, APP_LIST_CAPTURE, ChildEnv, CmdOutput};
use crate::uri;

/// Where the root helper is installed (see `src/bin/carlink-intent.rs`).
pub const HELPER_PATH: &str = "/usr/libexec/carlink-intent";

/// Our location app (`android/location-helper`). The root helper grants
/// rights to this package only, whatever the configuration names.
pub const COMPANION_PACKAGE: &str = "org.fordpilink.location";

/// Timeout for quick `waydroid` queries.
const QUICK: Duration = Duration::from_secs(8);

/// Timeout for launches, intents and helper calls. The helper bounds its own
/// work to 15 s (see `FIRE_BUDGET` in `src/bin/carlink-intent.rs`), so it has
/// always finished before this expires and `sudo` is never killed under it.
const LAUNCH: Duration = Duration::from_secs(20);

/// Longest piece of the helper's error text kept for the log.
const HELPER_DETAIL_CHARS: usize = 200;

/// The helper's own words about a failure (its stderr), shortened for a log
/// line. Empty when it said nothing.
pub fn helper_detail(stderr: &str) -> String {
    stderr
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(HELPER_DETAIL_CHARS)
        .collect()
}

/// A session that ended while it was awaited is started again this long after
/// its last start: without a session bus or compositor it ends at once.
const SESSION_RETRY: Duration = Duration::from_secs(3);

/// How often Android is asked again for its size while it starts, a second apart.
const SIZE_TRIES: u32 = 8;

/// Pause between two tries to launch an app while Android is still starting.
const LAUNCH_RETRY: Duration = Duration::from_secs(2);

/// Readiness seen this long ago is no longer trusted.
pub const READY_FRESH: Duration = Duration::from_secs(30);

/// Session and container state from `waydroid status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionStatus {
    /// `Session: RUNNING`.
    pub session_running: bool,
    /// `Container: RUNNING`.
    pub container_running: bool,
    /// `Container: FROZEN`: the container sleeps until an app is launched.
    pub frozen: bool,
}

impl SessionStatus {
    /// Apps can be started. A frozen container counts: `app launch` thaws it.
    pub const fn ready(self) -> bool {
        self.session_running && (self.container_running || self.frozen)
    }
}

/// Parses the `Session:` and `Container:` lines of `waydroid status`.
pub fn parse_status(text: &str) -> SessionStatus {
    let mut status = SessionStatus::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Session" => status.session_running = value.eq_ignore_ascii_case("RUNNING"),
            "Container" => {
                status.container_running = value.eq_ignore_ascii_case("RUNNING");
                status.frozen = value.eq_ignore_ascii_case("FROZEN");
            }
            _ => {}
        }
    }
    status
}

/// Google Play.
pub const STORE_PACKAGE: &str = "com.android.vending";

/// What the driver reads when a command could not be run or did not end; the
/// technical words go to the log.
fn plain(error: ServiceError) -> ServiceError {
    tracing::warn!(%error, "an Android command failed");
    match error {
        ServiceError::Timeout(_) => ServiceError::timeout("Android did not answer. Try again"),
        ServiceError::Unavailable(_) => ServiceError::unavailable("Android is not installed"),
        _ => ServiceError::backend("Android had a problem. Try again"),
    }
}

/// Longest title of a tile, characters.
const MAX_TITLE: usize = 40;

/// Package names from `waydroid app list` (lines `packageName: x`).
pub fn parse_app_list(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("packageName:"))
        .map(|p| p.trim().to_string())
        .filter(|p| valid_package(p))
        .collect()
}

/// Apps with a tile of their own: what the owner installed, as `(package, title)`,
/// Google Play first.
pub fn parse_app_tiles(text: &str) -> Vec<(String, String)> {
    let mut title = "";
    let mut tiles = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix("Name:") {
            title = name.trim();
        } else if let Some(package) = line.strip_prefix("packageName:") {
            let package = package.trim();
            if valid_package(package) && has_tile(package) {
                let title: String = title.chars().take(MAX_TITLE).collect();
                tiles.push((package.to_owned(), title));
            }
            title = "";
        }
    }
    for (package, title) in &mut tiles {
        if package == STORE_PACKAGE {
            *title = "Google Play".to_owned();
        }
    }
    tiles.sort_by_key(|(package, title)| (package != STORE_PACKAGE, title.to_lowercase()));
    tiles.dedup_by(|a, b| a.0 == b.0);
    tiles
}

/// `false` for what comes with the Android image and for apps that are here anyway.
fn has_tile(package: &str) -> bool {
    const SYSTEM: [&str; 4] = [
        "com.android.",
        "org.lineageos.",
        "org.fordpilink.",
        "android.",
    ];
    const HIDDEN: [&str; 11] = [
        "com.waze",
        "com.google.android.apps.maps",
        "com.google.android.googlequicksearchbox",
        "com.google.android.gms",
        "com.google.android.dialer",
        "com.google.android.contacts",
        "com.google.android.contactkeys",
        "com.google.android.apps.messaging",
        "com.google.android.apps.restore",
        "com.google.android.safetycore",
        "com.google.android.verifier",
    ];
    package == STORE_PACKAGE
        || !(SYSTEM.iter().any(|s| package.starts_with(s)) || HIDDEN.contains(&package))
}

/// Android package names: at least two dot-separated segments of ASCII
/// letters, digits and underscores, each starting with a letter.
pub fn valid_package(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 {
        return false;
    }
    let segments: Vec<&str> = name.split('.').collect();
    segments.len() >= 2
        && segments.iter().all(|s| {
            s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// Text the helper may type into an Android field (keyboard fallback).
pub fn valid_typed_text(text: &str) -> bool {
    !text.is_empty()
        && text.chars().count() <= 200
        && text.chars().all(|c| c.is_ascii_graphic() || c == ' ')
}

/// Keys the keyboard fallback can send (spec 09 section 4.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AndroidKey {
    /// `KEYCODE_ENTER` (66).
    Enter,
    /// `KEYCODE_DEL` (67).
    Backspace,
}

impl AndroidKey {
    /// Name the helper accepts.
    pub const fn helper_name(self) -> &'static str {
        match self {
            Self::Enter => "enter",
            Self::Backspace => "backspace",
        }
    }
}

/// Converts a navigation URI to the form transport B (`waydroid app intent`)
/// accepts. That path has no package targeting, so only URIs whose scheme
/// names the app are allowed: `waze://` and `google.navigation:`.
/// Waze `https://waze.com/ul?...` links become `waze://?...`.
pub fn transport_b_uri(app: NavApp, uri_text: &str) -> Result<String, ServiceError> {
    let lower = uri_text.to_ascii_lowercase();
    match app {
        NavApp::Waze => {
            if lower.starts_with("waze://") {
                return Ok(uri_text.to_string());
            }
            let query = uri_text
                .strip_prefix("https://waze.com/ul?")
                .or_else(|| uri_text.strip_prefix("https://www.waze.com/ul?"))
                .ok_or_else(|| ServiceError::not_supported("this link needs the am start path"))?;
            Ok(format!("waze://?{query}"))
        }
        NavApp::GoogleMaps => {
            if lower.starts_with("google.navigation:") {
                Ok(uri_text.to_string())
            } else {
                Err(ServiceError::not_supported(
                    "this link needs the am start path",
                ))
            }
        }
    }
}

/// The container controls the rest of the service uses. Implemented by
/// [`Waydroid`]; tests use a recording fake.
#[async_trait]
pub trait AndroidHost: Send + Sync + std::fmt::Debug {
    /// The container answered recently as ready (no process is started).
    async fn is_ready(&self) -> bool;
    /// Starts an installed app in the single Android window.
    async fn launch(&self, package: &str) -> Result<(), ServiceError>;
    /// The apps the owner installed, as `(package, title)`.
    fn tiles(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Opens the page of an app in Google Play, to install it.
    async fn open_store(&self, _package: &str) -> Result<(), ServiceError> {
        Err(ServiceError::not_supported("there is no store here"))
    }
    /// Stops an app.
    async fn force_stop(&self, package: &str) -> Result<(), ServiceError>;
    /// Fires a navigation intent (spec 09 section 3.3).
    async fn fire_intent(&self, app: NavApp, uri_text: &str) -> Result<(), ServiceError>;
    /// Types text into the focused field.
    async fn type_text(&self, text: &str) -> Result<(), ServiceError>;
    /// Gives Android the whole screen, or leaves room for the dock.
    async fn set_full_screen(&self, _on: bool) -> Result<(), ServiceError> {
        Ok(())
    }
    /// Makes what Android draws larger or smaller; 100 is the usual size.
    async fn set_zoom(&self, _percent: u16) -> Result<(), ServiceError> {
        Ok(())
    }
    /// Presses a key in the focused field.
    async fn press(&self, key: AndroidKey) -> Result<(), ServiceError>;
    /// Feeds one position to Android as the mock GPS fix. Returns the first
    /// words of Android's reply, for the log.
    async fn set_location(&self, point: GeoPoint, accuracy_m: f64) -> Result<String, ServiceError>;
    /// `true` when our location app is installed.
    async fn companion_installed(&self) -> Result<bool, ServiceError>;
    /// Gives our location app its rights and starts its service, which then
    /// reads the position from `feed` (see [`crate::location_feed`]). With a
    /// `token` it also links to [`crate::app_link`] on that address.
    async fn start_companion(
        &self,
        feed: Ipv4Addr,
        token: Option<&LinkToken>,
    ) -> Result<CompanionStart, ServiceError>;
    /// Switches the accessibility service of our location app off again, and
    /// makes the app forget its token. Services of other apps stay on.
    async fn unlink_companion(&self) -> Result<(), ServiceError> {
        Ok(())
    }
}

/// How our location app was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompanionStart {
    /// It has what it was given.
    Started,
    /// It runs, but this version cannot read other apps: it never links.
    NoScreenService,
}

#[derive(Debug, Default)]
struct State {
    apps: Option<Vec<String>>,
    session: Option<Child>,
    ui: Option<Child>,
    ready_seen: Option<Instant>,
    /// The size of the screen, px; `None` until it is known.
    screen: Option<(u32, u32)>,
    /// The session has that size, or was started again for it once.
    fitted: bool,
    /// Android has the whole screen.
    full: bool,
    /// How large Android draws, per cent; `None` until the owner chose.
    zoom: Option<u16>,
    /// The apps with a tile, also while Android is off.
    tiles: Vec<(String, String)>,
    /// Where they are kept.
    tiles_file: Option<PathBuf>,
}

/// Controller of the Android container. Cheap to share.
#[derive(Debug)]
pub struct Waydroid {
    cfg: WaydroidConfig,
    /// Session environment (compositor socket) for every `waydroid` command.
    env: ChildEnv,
    /// No additions: used for the `sudo -n carlink-intent` calls.
    helper_env: ChildEnv,
    /// Stands in for the root helper.
    #[cfg(test)]
    fake_helper: Option<PathBuf>,
    state: StdMutex<State>,
    starting: AsyncMutex<()>,
}

impl Waydroid {
    /// Creates the controller; nothing is started yet. `env` is added to
    /// every `waydroid` command (see [`ChildEnv::session`]); the root helper
    /// is always run with the inherited environment only.
    pub fn new(cfg: WaydroidConfig, env: ChildEnv) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            env,
            helper_env: ChildEnv::inherit(),
            #[cfg(test)]
            fake_helper: None,
            state: StdMutex::new(State::default()),
            starting: AsyncMutex::new(()),
        })
    }

    /// `true` when the configuration allows Waydroid at all.
    pub fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    /// `true` when the configuration asks for a mock GPS feed.
    pub fn mock_location(&self) -> bool {
        self.cfg.mock_location
    }

    /// `true` when the configuration asks for a start at boot.
    pub fn start_at_boot(&self) -> bool {
        self.cfg.start_at_boot
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Runs the root helper.
    async fn help(&self, args: &[&str]) -> Result<CmdOutput, ServiceError> {
        self.help_with(args, None).await
    }

    /// Runs the root helper with text on its stdin.
    async fn help_with(
        &self,
        args: &[&str],
        stdin: Option<&str>,
    ) -> Result<CmdOutput, ServiceError> {
        #[cfg(test)]
        if let Some(fake) = &self.fake_helper {
            let fake = fake.to_string_lossy();
            return process::run(&fake, args, &self.helper_env, stdin, LAUNCH).await;
        }
        let args = [&["-n", HELPER_PATH], args].concat();
        process::run("sudo", &args, &self.helper_env, stdin, LAUNCH).await
    }

    fn command(&self) -> String {
        self.cfg.command.to_string_lossy().into_owned()
    }

    fn mark_ready(&self) {
        self.lock().ready_seen = Some(Instant::now());
    }

    fn mark_not_ready(&self) {
        self.lock().ready_seen = None;
    }

    /// `true` while the last ready answer is younger than [`READY_FRESH`].
    fn recently_ready(&self) -> bool {
        self.lock()
            .ready_seen
            .is_some_and(|t| t.elapsed() < READY_FRESH)
    }

    /// Queries the session state.
    pub async fn status(&self) -> Result<SessionStatus, ServiceError> {
        let out = process::run(&self.command(), &["status"], &self.env, None, QUICK).await?;
        Ok(parse_status(&out.stdout))
    }

    /// Asks the container for its state and updates the readiness mark.
    /// Called on a timer by the service, so readiness tracks reality.
    pub async fn refresh(&self) -> bool {
        match self.status().await {
            Ok(s) if s.ready() => {
                self.mark_ready();
                true
            }
            _ => {
                self.mark_not_ready();
                false
            }
        }
    }

    /// Starts the session if needed and waits until apps can run.
    pub async fn ensure_ready(&self) -> Result<(), ServiceError> {
        if !self.cfg.enabled {
            return Err(ServiceError::not_supported("Android apps are turned off"));
        }
        // One start at a time. Callers that queue here do not block is_ready().
        let _turn = self.starting.lock().await;
        self.bring_up().await?;
        let screen = {
            let st = self.lock();
            if st.fitted { None } else { st.screen }
        };
        if let Some(size) = screen {
            // Android answers slowly while it starts.
            let mut other = self.has_other_size(size).await;
            for _ in 0..SIZE_TRIES {
                if other.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                other = self.has_other_size(size).await;
            }
            match other {
                Some(true) => {
                    tracing::info!(?size, "Android starts again with the size of the screen");
                    self.end_session().await;
                    self.bring_up().await?;
                }
                Some(false) => {}
                None => tracing::warn!("Android did not tell its size"),
            }
            let mut fits = self.fit_area().await;
            for _ in 0..SIZE_TRIES {
                if fits {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                fits = self.fit_area().await;
            }
            self.lock().fitted = fits && other.is_some();
        }
        Ok(())
    }

    /// The size of the car's screen. `true` when it is a new one.
    pub fn set_screen(&self, size: (u32, u32)) -> bool {
        let mut st = self.lock();
        let new = st.screen != Some(size);
        if new {
            (st.screen, st.fitted) = (Some(size), false);
        }
        new
    }

    /// Stores the size for the next session. `true` when it was another one, `None` when
    /// Android does not answer.
    async fn has_other_size(&self, size: (u32, u32)) -> Option<bool> {
        let mut other = false;
        for (name, value) in [("width", size.0), ("height", size.1)] {
            let (name, value) = (format!("persist.waydroid.{name}"), value.to_string());
            let get = ["prop", "get", &name];
            let stored = async || {
                let now = process::run(&self.command(), &get, &self.env, None, QUICK).await;
                let now = now.ok().filter(|out| out.success)?;
                Some(now.stdout.trim() == value)
            };
            if stored().await? {
                continue;
            }
            // While Android starts, `prop set` reports success and stores nothing.
            let set = ["prop", "set", &name, &value];
            let _ = process::run(&self.command(), &set, &self.env, None, QUICK).await;
            if stored().await != Some(true) {
                return None;
            }
            other = true;
        }
        Some(other)
    }

    /// Leaves room for the dock: the window lies half of it to the right (see
    /// `deploy/labwc/rc.xml`), and Android centres a narrower picture in it.
    async fn fit_area(&self) -> bool {
        let (screen, full) = {
            let st = self.lock();
            (st.screen, st.full)
        };
        let Some((width, height)) = screen else {
            return true;
        };
        let dock = if full { 0 } else { self.cfg.dock_px };
        let (width, height) = (width.saturating_sub(dock).to_string(), height.to_string());
        let args = ["-n", HELPER_PATH, "area", &width, &height];
        match process::run("sudo", &args, &self.helper_env, None, LAUNCH).await {
            Ok(out) if out.success => {
                // The density belongs to the size.
                let zoom = self.lock().zoom.unwrap_or(100);
                return self.zoom(zoom).await.is_ok();
            }
            Ok(out) => {
                let detail = helper_detail(&out.stderr);
                tracing::warn!(%detail, "Android kept its size");
            }
            Err(e) => tracing::warn!(error = %e, "Android kept its size"),
        }
        false
    }

    async fn zoom(&self, percent: u16) -> Result<(), ServiceError> {
        let out = self.help(&["zoom", &percent.to_string()]).await;
        let out = out.map_err(plain)?;
        if !out.success {
            tracing::warn!(detail = %helper_detail(&out.stderr), "Android kept its zoom");
            return Err(ServiceError::backend("Android did not change the size"));
        }
        Ok(())
    }

    /// Gives Android the whole screen, or leaves room for the dock. A session
    /// that is not there yet gets it when it starts.
    pub async fn set_full_screen(&self, on: bool) -> Result<(), ServiceError> {
        self.lock().full = on;
        if self.recently_ready() {
            self.fit_area().await;
        } else {
            self.lock().fitted = false;
        }
        Ok(())
    }

    /// Starts the session if needed and waits until apps can run.
    async fn bring_up(&self) -> Result<(), ServiceError> {
        // A failed query says nothing: the start below settles it.
        if let Ok(s) = self.status().await
            && s.ready()
        {
            self.mark_ready();
            return self.show_ui(s.frozen);
        }
        self.mark_not_ready();
        self.start_session()?;
        let mut started = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(u64::from(self.cfg.ready_timeout_s));
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            // A failed query while the session is still starting is not fatal.
            if let Ok(s) = self.status().await
                && s.ready()
            {
                self.mark_ready();
                tracing::info!("Waydroid container is ready");
                return self.show_ui(s.frozen);
            }
            if Instant::now() >= deadline {
                self.stop_stuck_session().await;
                return Err(ServiceError::timeout("Android did not start. Try again"));
            }
            if started.elapsed() >= SESSION_RETRY {
                self.start_session()?;
                started = Instant::now();
            }
        }
    }

    /// Ends a session that never became ready, so the next start is a new one.
    async fn stop_stuck_session(&self) {
        tracing::warn!("Waydroid did not become ready; stopping its session");
        self.end_session().await;
    }

    async fn end_session(&self) {
        let args = ["session", "stop"];
        if let Err(e) = process::run(&self.command(), &args, &self.env, None, QUICK).await {
            tracing::warn!(error = %e, "the Waydroid session could not be stopped");
        }
        let session = self.lock().session.take();
        if let Some(mut session) = session {
            let _ = tokio::time::timeout(QUICK, session.kill()).await;
        }
    }

    /// Starts the session process unless the one started before still runs.
    fn start_session(&self) -> Result<(), ServiceError> {
        let command = self.command();
        let mut st = self.lock();
        let gone = match st.session.as_mut() {
            Some(child) => child.try_wait().map(|s| s.is_some()).unwrap_or(true),
            None => true,
        };
        if gone {
            let session = process::spawn_detached(&command, &["session", "start"], &self.env);
            st.session = Some(session.map_err(plain)?);
            // A new session may have different apps; forget the cached list.
            st.apps = None;
            st.fitted = false;
            st.ui = None;
        }
        Ok(())
    }

    /// Opens the single fullscreen window of the Android UI once per session:
    /// every time its status bar flashes over the app. A frozen container is
    /// thawed by it.
    fn show_ui(&self, frozen: bool) -> Result<(), ServiceError> {
        let command = self.command();
        let mut st = self.lock();
        if st.ui.is_none() || frozen {
            let ui = process::spawn_detached(&command, &["show-full-ui"], &self.env);
            st.ui = Some(ui.map_err(plain)?);
        }
        Ok(())
    }

    /// Installed package names. The list is cached; a miss in
    /// [`Waydroid::ensure_installed`] and a session restart both drop it.
    pub async fn installed(&self) -> Result<Vec<String>, ServiceError> {
        if let Some(apps) = self.lock().apps.clone() {
            return Ok(apps);
        }
        let out = process::run_capped(
            &self.command(),
            &["app", "list"],
            &self.env,
            None,
            QUICK,
            APP_LIST_CAPTURE,
        )
        .await
        .map_err(plain)?;
        let apps = parse_app_list(&out.stdout);
        if !out.success || apps.is_empty() {
            return Err(ServiceError::Unavailable(
                "could not list the Android apps".into(),
            ));
        }
        self.lock().apps = Some(apps.clone());
        Ok(apps)
    }

    /// Keeps the list of tiles in this file, and starts with what is there.
    pub fn keep_tiles_in(&self, file: PathBuf) {
        let stored = std::fs::read(&file)
            .ok()
            .and_then(|text| serde_json::from_slice::<Vec<(String, String)>>(&text).ok())
            .unwrap_or_default();
        let mut st = self.lock();
        st.tiles = stored;
        st.tiles.retain(|(package, _)| valid_package(package));
        st.tiles_file = Some(file);
    }

    /// The apps the owner installed, as `(package, title)`.
    pub fn tiles(&self) -> Vec<(String, String)> {
        self.lock().tiles.clone()
    }

    /// Looks for apps that were installed or removed.
    pub async fn look_for_apps(&self) {
        let args = ["app", "list"];
        let cmd = self.command();
        let list = process::run_capped(&cmd, &args, &self.env, None, QUICK, APP_LIST_CAPTURE);
        let Ok(out) = list.await else { return };
        // While Android starts, its list is short: the store comes late.
        let packages = parse_app_list(&out.stdout);
        if !out.success || !packages.iter().any(|p| p == STORE_PACKAGE) {
            return;
        }
        let tiles = parse_app_tiles(&out.stdout);
        let file = {
            let mut st = self.lock();
            st.apps = Some(packages);
            if st.tiles == tiles {
                return;
            }
            st.tiles.clone_from(&tiles);
            st.tiles_file.clone()
        };
        tracing::info!(apps = tiles.len(), "the installed Android apps changed");
        if let (Some(file), Ok(text)) = (file, serde_json::to_vec(&tiles))
            && let Err(e) = carlink_core::fsutil::write_atomic(&file, &text)
        {
            tracing::warn!(error = %e, "the list of Android apps was not stored");
        }
    }

    /// `true` when `package` is installed.
    async fn is_installed(&self, package: &str) -> Result<bool, ServiceError> {
        if self.installed().await?.iter().any(|p| p == package) {
            return Ok(true);
        }
        // The owner may have installed the app since the list was read: ask
        // the container once more before answering "not installed".
        self.lock().apps = None;
        Ok(self.installed().await?.iter().any(|p| p == package))
    }

    /// Fails with `NotFound` when `package` is not installed.
    async fn ensure_installed(&self, package: &str, name: &str) -> Result<(), ServiceError> {
        if self.is_installed(package).await? {
            Ok(())
        } else {
            Err(ServiceError::not_found(format!(
                "{name} is not installed yet"
            )))
        }
    }

    /// Starts our location app through the helper. Like
    /// [`Waydroid::set_location`] it does not start the container. The token
    /// travels on the helper's stdin: every user can read an argument list.
    pub async fn start_companion(
        &self,
        feed: Ipv4Addr,
        token: Option<&LinkToken>,
    ) -> Result<CompanionStart, ServiceError> {
        if self.cfg.companion_package != COMPANION_PACKAGE {
            return Err(ServiceError::not_supported(format!(
                "only {COMPANION_PACKAGE} can be started; start the configured package by hand"
            )));
        }
        if !self.recently_ready() {
            return Err(ServiceError::unavailable("Waydroid is not ready"));
        }
        let line = token.map(|t| format!("{}\n", t.reveal()));
        let args = ["companion", &feed.to_string()];
        let out = self.help_with(&args, line.as_deref()).await?;
        if out.success {
            match out.stdout.trim() {
                "" | "screen=on" => {}
                "screen=absent" => {
                    tracing::info!("the Android helper app is too old to read navigation apps");
                    return Ok(CompanionStart::NoScreenService);
                }
                _ => tracing::warn!("Android did not let the helper app read navigation apps"),
            }
            Ok(CompanionStart::Started)
        } else {
            Err(ServiceError::backend(format!(
                "the location app was refused: {}",
                helper_detail(&out.stderr)
            )))
        }
    }

    /// See [`AndroidHost::unlink_companion`].
    pub async fn unlink_companion(&self) -> Result<(), ServiceError> {
        if !self.recently_ready() {
            return Err(ServiceError::unavailable("Waydroid is not ready"));
        }
        let out = self.help(&["companion-off"]).await?;
        match out.stdout.trim() {
            "screen=off" | "screen=absent" if out.success => Ok(()),
            _ => Err(ServiceError::unavailable(
                "Android did not switch the screen service off",
            )),
        }
    }

    /// The name of an app as the launcher shows it.
    fn app_name(&self, package: &str) -> String {
        if let Some(app) = [NavApp::Waze, NavApp::GoogleMaps]
            .into_iter()
            .find(|a| a.package() == package)
        {
            return app.display_name().to_owned();
        }
        let extra = self.cfg.extra_apps.iter().find(|(p, _)| p == package);
        if let Some((_, title)) = extra {
            return title.clone();
        }
        let mut tiles = self.tiles().into_iter();
        let tile = tiles.find(|(p, _)| p == package);
        tile.map_or_else(|| "The app".to_owned(), |(_, title)| title)
    }

    /// Starts an installed app in the single Android window. The container
    /// runs long before Android in it has started, so a launch that fails is
    /// tried again for `ready_timeout_s`.
    pub async fn launch(&self, package: &str) -> Result<(), ServiceError> {
        if !valid_package(package) {
            return Err(ServiceError::invalid("bad Android package name"));
        }
        self.ensure_ready().await?;
        let name = self.app_name(package);
        let deadline = Instant::now() + Duration::from_secs(u64::from(self.cfg.ready_timeout_s));
        loop {
            match self.help(&["open", package]).await {
                Ok(out) if out.success && out.stdout.trim() == "opened" => return Ok(()),
                Ok(out) if out.success => {
                    // While Android starts, its list is short: the store comes late.
                    let whole = self.is_installed(STORE_PACKAGE).await;
                    if whole.unwrap_or(false) || Instant::now() >= deadline {
                        return Err(ServiceError::not_found(format!(
                            "{name} is not installed yet"
                        )));
                    }
                }
                Ok(out) => {
                    let detail = helper_detail(&out.stderr);
                    tracing::info!(package, %detail, "an Android app did not start");
                }
                Err(e) => tracing::info!(package, error = %e, "an Android app did not start"),
            }
            if Instant::now() >= deadline {
                return Err(ServiceError::backend(format!(
                    "{name} did not open. Tap to try again"
                )));
            }
            tokio::time::sleep(LAUNCH_RETRY).await;
        }
    }

    /// Opens the page of an app in Google Play.
    pub async fn open_store(&self, package: &str) -> Result<(), ServiceError> {
        if !valid_package(package) {
            return Err(ServiceError::invalid("bad Android package name"));
        }
        self.launch(STORE_PACKAGE).await?;
        // Without its page the store itself is still open.
        match self.help(&["store", package]).await {
            Ok(out) if out.success => {}
            Ok(out) => {
                let detail = helper_detail(&out.stderr);
                tracing::info!(package, %detail, "the store page did not open");
            }
            Err(e) => tracing::info!(package, error = %e, "the store page did not open"),
        }
        Ok(())
    }

    /// Stops an app (cancels navigation: the app loses its route).
    pub async fn force_stop(&self, package: &str) -> Result<(), ServiceError> {
        if !valid_package(package) {
            return Err(ServiceError::invalid("bad Android package name"));
        }
        if !self.recently_ready() {
            return Ok(());
        }
        let out = process::run(
            "sudo",
            &["-n", HELPER_PATH, "stop", package],
            &self.helper_env,
            None,
            LAUNCH,
        )
        .await
        .map_err(plain)?;
        if out.success {
            Ok(())
        } else {
            Err(ServiceError::backend("could not stop the app"))
        }
    }

    /// Fires a navigation intent into the app (spec 09 section 3.3).
    pub async fn fire_intent(&self, app: NavApp, uri_text: &str) -> Result<(), ServiceError> {
        uri::check_fire(app, uri_text).map_err(|e| ServiceError::invalid(e.to_string()))?;
        self.ensure_ready().await?;
        self.ensure_installed(app.package(), app.display_name())
            .await?;
        if self.status().await.map_err(plain)?.frozen {
            // Transport A needs an awake container: `app launch` thaws it.
            self.launch(app.package()).await?;
        }
        if self.cfg.use_am_start {
            let tag = match app {
                NavApp::Waze => "waze",
                NavApp::GoogleMaps => "gmaps",
            };
            let out = process::run(
                "sudo",
                &["-n", HELPER_PATH, "fire", tag, uri_text],
                &self.helper_env,
                None,
                LAUNCH,
            )
            .await
            .map_err(plain)?;
            if out.success {
                Ok(())
            } else {
                tracing::warn!(
                    detail = %helper_detail(&out.stderr),
                    "the intent helper refused a destination"
                );
                Err(ServiceError::backend(format!(
                    "{} did not accept the destination",
                    app.display_name()
                )))
            }
        } else {
            let uri = transport_b_uri(app, uri_text)?;
            let out = process::run(
                &self.command(),
                &["app", "intent", "android.intent.action.VIEW", &uri],
                &self.env,
                None,
                LAUNCH,
            )
            .await
            .map_err(plain)?;
            if out.success {
                Ok(())
            } else {
                Err(ServiceError::backend(format!(
                    "{} did not accept the destination",
                    app.display_name()
                )))
            }
        }
    }

    /// Types text into the focused Android field through the helper. The text
    /// travels on the helper's stdin, never in its argument list.
    pub async fn type_text(&self, text: &str) -> Result<(), ServiceError> {
        if !valid_typed_text(text) {
            return Err(ServiceError::invalid(
                "only plain letters, digits and signs can be typed",
            ));
        }
        self.ensure_ready().await?;
        let out = process::run(
            "sudo",
            &["-n", HELPER_PATH, "type"],
            &self.helper_env,
            Some(text),
            LAUNCH,
        )
        .await
        .map_err(plain)?;
        if out.success {
            Ok(())
        } else {
            Err(ServiceError::backend("typing into Android failed"))
        }
    }

    /// Presses Enter or Backspace in the focused Android field.
    pub async fn press(&self, key: AndroidKey) -> Result<(), ServiceError> {
        self.ensure_ready().await?;
        let out = process::run(
            "sudo",
            &["-n", HELPER_PATH, "key", key.helper_name()],
            &self.helper_env,
            None,
            LAUNCH,
        )
        .await
        .map_err(plain)?;
        if out.success {
            Ok(())
        } else {
            Err(ServiceError::backend("key press into Android failed"))
        }
    }

    /// Feeds one position to Android as a mock GPS fix (spec 06 1.3.7, option
    /// L2). Does not start the container: the caller checks readiness first,
    /// so this can run once a second.
    pub async fn set_location(
        &self,
        point: GeoPoint,
        accuracy_m: f64,
    ) -> Result<String, ServiceError> {
        if !self.recently_ready() {
            return Err(ServiceError::unavailable("Waydroid is not ready"));
        }
        let out = process::run(
            "sudo",
            &[
                "-n",
                HELPER_PATH,
                "location",
                &format!("{:.6}", point.lat),
                &format!("{:.6}", point.lon),
                &format!("{:.1}", accuracy_m.clamp(1.0, 1000.0)),
            ],
            &self.helper_env,
            None,
            LAUNCH,
        )
        .await?;
        if out.success {
            Ok(out.stdout)
        } else {
            // The helper's stderr carries Android's own words (the `cmd
            // location` syntax is UNCONFIRMED), so the feed can log them.
            let detail = helper_detail(&out.stderr);
            Err(ServiceError::backend(if detail.is_empty() {
                "the mock location was refused".to_string()
            } else {
                format!("the mock location was refused: {detail}")
            }))
        }
    }
}

#[async_trait]
impl AndroidHost for Waydroid {
    async fn is_ready(&self) -> bool {
        self.recently_ready()
    }

    async fn launch(&self, package: &str) -> Result<(), ServiceError> {
        Waydroid::launch(self, package).await
    }

    async fn open_store(&self, package: &str) -> Result<(), ServiceError> {
        Waydroid::open_store(self, package).await
    }

    fn tiles(&self) -> Vec<(String, String)> {
        Waydroid::tiles(self)
    }

    async fn force_stop(&self, package: &str) -> Result<(), ServiceError> {
        Waydroid::force_stop(self, package).await
    }

    async fn fire_intent(&self, app: NavApp, uri_text: &str) -> Result<(), ServiceError> {
        Waydroid::fire_intent(self, app, uri_text).await
    }

    async fn type_text(&self, text: &str) -> Result<(), ServiceError> {
        Waydroid::type_text(self, text).await
    }

    async fn set_full_screen(&self, on: bool) -> Result<(), ServiceError> {
        Waydroid::set_full_screen(self, on).await
    }

    async fn set_zoom(&self, percent: u16) -> Result<(), ServiceError> {
        self.zoom(percent).await?;
        self.lock().zoom = Some(percent);
        Ok(())
    }

    async fn press(&self, key: AndroidKey) -> Result<(), ServiceError> {
        Waydroid::press(self, key).await
    }

    async fn set_location(&self, point: GeoPoint, accuracy_m: f64) -> Result<String, ServiceError> {
        Waydroid::set_location(self, point, accuracy_m).await
    }

    async fn companion_installed(&self) -> Result<bool, ServiceError> {
        if self.cfg.companion_package != COMPANION_PACKAGE {
            return self.is_installed(&self.cfg.companion_package).await;
        }
        // Without an icon it is not in the list of apps.
        let out = self.help(&["has-companion"]).await?;
        match out.stdout.trim() {
            "yes" if out.success => Ok(true),
            "no" if out.success => Ok(false),
            _ => Err(ServiceError::unavailable(helper_detail(&out.stderr))),
        }
    }

    async fn start_companion(
        &self,
        feed: Ipv4Addr,
        token: Option<&LinkToken>,
    ) -> Result<CompanionStart, ServiceError> {
        Waydroid::start_companion(self, feed, token).await
    }

    async fn unlink_companion(&self) -> Result<(), ServiceError> {
        Waydroid::unlink_companion(self).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_apps_get_a_tile_and_those_of_the_system_do_not() {
        let list = "Name: Clock\npackageName: com.android.deskclock\ncategories:\n\tx\n\
                    Name: Zoo\npackageName: org.example.zoo\n\
                    Name: Waze\npackageName: com.waze\n\
                    Name: Google Play Store\npackageName: com.android.vending\n\
                    Name: Audio books\npackageName: org.example.books\n\
                    Name: Bad\npackageName: ../etc\n";
        let tile = |package: &str, title: &str| (package.to_owned(), title.to_owned());
        assert_eq!(
            parse_app_tiles(list),
            [
                tile("com.android.vending", "Google Play"),
                tile("org.example.books", "Audio books"),
                tile("org.example.zoo", "Zoo"),
            ]
        );
    }

    #[test]
    fn status_lines() {
        let s = parse_status("Session:\tRUNNING\nContainer:\tRUNNING\nVendor:\tofficial\n");
        assert!(s.ready());
        assert!(!s.frozen);
        assert!(!parse_status("Session:\tSTOPPED\n").session_running);
        assert_eq!(parse_status(""), SessionStatus::default());
    }

    #[test]
    fn frozen_container_is_ready_and_marked() {
        let f = parse_status("Session:\tRUNNING\nContainer:\tFROZEN\n");
        assert!(f.session_running);
        assert!(f.frozen);
        assert!(!f.container_running);
        assert!(f.ready(), "a frozen container is thawed by app launch");
        let stopped = parse_status("Session:\tRUNNING\nContainer:\tSTOPPED\n");
        assert!(!stopped.ready());
    }

    #[test]
    fn app_list_parsing() {
        let text = "Name: Waze\npackageName: com.waze\nversion: 1\n\nName: Maps\npackageName: com.google.android.apps.maps\n";
        assert_eq!(
            parse_app_list(text),
            vec![
                "com.waze".to_string(),
                "com.google.android.apps.maps".to_string()
            ]
        );
        assert!(parse_app_list("packageName: bad;rm\n").is_empty());
    }

    #[test]
    fn package_names() {
        assert!(valid_package("com.waze"));
        assert!(valid_package("com.google.android.apps.maps"));
        assert!(!valid_package("waze"));
        assert!(valid_package("com.google.android.GoogleCamera"));
        assert!(!valid_package("com.1waze"));
        assert!(!valid_package("com.waze;reboot"));
        assert!(!valid_package("com. waze"));
        assert!(!valid_package(""));
    }

    #[test]
    fn typed_text_is_restricted() {
        assert!(valid_typed_text("Franklin Barbecue 2"));
        assert!(valid_typed_text("a'b;c$(d)%s"));
        assert!(!valid_typed_text("a\nb"));
        assert!(!valid_typed_text("caf\u{e9}"));
        assert!(!valid_typed_text(""));
        assert!(!valid_typed_text(&"a".repeat(201)));
    }

    #[test]
    fn transport_b_speaks_waze_and_gmaps_schemes_only() {
        assert_eq!(
            transport_b_uri(
                NavApp::Waze,
                "https://waze.com/ul?ll=30.1%2C-97.2&navigate=yes"
            )
            .unwrap(),
            "waze://?ll=30.1%2C-97.2&navigate=yes"
        );
        assert_eq!(
            transport_b_uri(NavApp::Waze, "waze://?q=Austin").unwrap(),
            "waze://?q=Austin"
        );
        assert_eq!(
            transport_b_uri(NavApp::GoogleMaps, "google.navigation:q=1,2&mode=d").unwrap(),
            "google.navigation:q=1,2&mode=d"
        );
        assert!(transport_b_uri(NavApp::GoogleMaps, "geo:0,0?q=1,2").is_err());
        assert!(transport_b_uri(NavApp::Waze, "geo:1,2").is_err());
        assert!(transport_b_uri(NavApp::Waze, "https://evil.example/ul?x=1").is_err());
    }

    #[test]
    fn helper_detail_is_short_and_printable() {
        assert_eq!(
            helper_detail("  carlink-intent: refused\n"),
            "carlink-intent: refused"
        );
        assert_eq!(helper_detail("a\u{1b}[31mb"), "a[31mb");
        assert_eq!(helper_detail(&"x".repeat(900)).chars().count(), 200);
        assert_eq!(helper_detail(" \n"), "");
    }

    #[test]
    fn key_names_map_to_helper_arguments() {
        assert_eq!(AndroidKey::Enter.helper_name(), "enter");
        assert_eq!(AndroidKey::Backspace.helper_name(), "backspace");
    }

    #[tokio::test]
    async fn invalid_package_is_refused_before_any_process() {
        let w = Waydroid::new(WaydroidConfig::default(), ChildEnv::inherit());
        assert!(matches!(
            w.launch("com.x;y").await,
            Err(ServiceError::InvalidArgument(_))
        ));
        assert!(matches!(
            w.force_stop("nope").await,
            Err(ServiceError::InvalidArgument(_))
        ));
    }

    #[tokio::test]
    async fn bad_uri_is_refused_before_any_process() {
        let w = Waydroid::new(WaydroidConfig::default(), ChildEnv::inherit());
        assert!(matches!(
            w.fire_intent(NavApp::Waze, "https://waze.com/ul?q=a'b")
                .await,
            Err(ServiceError::InvalidArgument(_))
        ));
    }

    #[tokio::test]
    async fn only_our_own_location_app_is_started() {
        let cfg = WaydroidConfig {
            companion_package: "com.example.other".into(),
            ..WaydroidConfig::default()
        };
        let w = Waydroid::new(cfg, ChildEnv::inherit());
        w.mark_ready();
        assert!(matches!(
            w.start_companion(Ipv4Addr::new(192, 168, 240, 1), None)
                .await,
            Err(ServiceError::NotSupported(_))
        ));
        assert_eq!(
            WaydroidConfig::default().companion_package,
            COMPANION_PACKAGE
        );
    }

    #[tokio::test]
    async fn readiness_is_not_claimed_without_a_recent_answer() {
        let w = Waydroid::new(WaydroidConfig::default(), ChildEnv::inherit());
        assert!(!w.is_ready().await);
        w.mark_ready();
        assert!(w.is_ready().await);
        w.mark_not_ready();
        assert!(!w.is_ready().await);
    }

    /// A `waydroid` whose first session ends at once, as without a session bus.
    fn waydroid_that_needs_two_starts(dir: &std::path::Path) -> std::path::PathBuf {
        #[cfg(windows)]
        let (name, script) = (
            "waydroid.cmd",
            "@echo off\r\n\
             if \"%1\"==\"session\" if exist \"%~dp0one\" echo x>\"%~dp0two\"\r\n\
             if \"%1\"==\"session\" echo x>\"%~dp0one\"\r\n\
             if \"%1\"==\"status\" if exist \"%~dp0two\" echo Session: RUNNING\r\n\
             if \"%1\"==\"status\" if exist \"%~dp0two\" echo Container: RUNNING\r\n",
        );
        #[cfg(not(windows))]
        let (name, script) = (
            "waydroid",
            "#!/bin/sh\nd=$(dirname \"$0\")\n\
             if [ \"$1\" = session ]; then [ -e \"$d/one\" ] && : >\"$d/two\"; : >\"$d/one\"; fi\n\
             if [ \"$1\" = status ] && [ -e \"$d/two\" ]; then\n\
             echo 'Session: RUNNING'; echo 'Container: RUNNING'; fi\n",
        );
        install_script(dir, name, script)
    }

    fn install_script(dir: &std::path::Path, name: &str, script: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    #[tokio::test]
    async fn a_session_that_ended_is_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = WaydroidConfig {
            enabled: true,
            command: waydroid_that_needs_two_starts(dir.path()),
            ready_timeout_s: 30,
            ..WaydroidConfig::default()
        };
        let w = Waydroid::new(cfg, ChildEnv::inherit());
        w.ensure_ready().await.unwrap();
        assert!(w.is_ready().await);
    }

    /// A `waydroid` whose first query fails, and which lists the store.
    fn waydroid_that_still_boots(dir: &std::path::Path) -> std::path::PathBuf {
        #[cfg(windows)]
        let (name, script) = (
            "waydroid.cmd",
            "@echo off\r\n\
             if \"%1\"==\"status\" if exist \"%~dp0asked\" echo Session: RUNNING\r\n\
             if \"%1\"==\"status\" if exist \"%~dp0asked\" echo Container: RUNNING\r\n\
             if \"%1\"==\"status\" echo x>\"%~dp0asked\"\r\n\
             if \"%2\"==\"list\" echo packageName: com.android.vending\r\n",
        );
        #[cfg(not(windows))]
        let (name, script) = (
            "waydroid",
            "#!/bin/sh\nd=$(dirname \"$0\")\n\
             if [ \"$1\" = status ]; then\n\
             [ -e \"$d/asked\" ] && echo 'Session: RUNNING' && echo 'Container: RUNNING'\n\
             : >\"$d/asked\"; fi\n\
             if [ \"$2\" = list ]; then echo 'packageName: com.android.vending'; fi\n",
        );
        install_script(dir, name, script)
    }

    /// A root helper whose Android takes a second launch.
    fn helper_that_needs_two_tries(dir: &std::path::Path) -> std::path::PathBuf {
        #[cfg(windows)]
        let (name, script) = (
            "helper.cmd",
            "@echo off\r\n\
             if \"%2\"==\"org.example.gone\" echo absent\r\n\
             if \"%2\"==\"org.example.gone\" exit /b 0\r\n\
             if exist \"%~dp0tried\" echo opened\r\n\
             if exist \"%~dp0tried\" exit /b 0\r\n\
             echo x>\"%~dp0tried\"\r\n\
             exit /b 1\r\n",
        );
        #[cfg(not(windows))]
        let (name, script) = (
            "helper",
            "#!/bin/sh\nd=$(dirname \"$0\")\n\
             if [ \"$2\" = org.example.gone ]; then echo absent; exit 0; fi\n\
             if [ -e \"$d/tried\" ]; then echo opened; exit 0; fi\n\
             : >\"$d/tried\"; exit 1\n",
        );
        install_script(dir, name, script)
    }

    #[tokio::test]
    async fn an_app_is_launched_again_while_android_starts() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = WaydroidConfig {
            enabled: true,
            command: waydroid_that_still_boots(dir.path()),
            ready_timeout_s: 30,
            extra_apps: vec![("org.example.gone".into(), "Radio".into())],
            ..WaydroidConfig::default()
        };
        let mut w = Waydroid::new(cfg, ChildEnv::inherit());
        Arc::get_mut(&mut w).unwrap().fake_helper = Some(helper_that_needs_two_tries(dir.path()));
        w.launch("com.waze").await.unwrap();
        assert!(dir.path().join("tried").exists());
        // An app that is not there is not waited for.
        let err = w.launch("org.example.gone").await.unwrap_err();
        assert_eq!(err, ServiceError::not_found("Radio is not installed yet"));
    }

    #[tokio::test]
    async fn the_token_reaches_the_helper_on_stdin_only() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let (name, script) = (
            "helper.cmd",
            "@echo off\r\n\
             echo %*>\"%~dp0args\"\r\n\
             findstr \"^\">\"%~dp0stdin\"\r\n",
        );
        #[cfg(not(windows))]
        let (name, script) = (
            "helper",
            "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$@\" >\"$d/args\"\ncat >\"$d/stdin\"\n",
        );
        let mut w = Waydroid::new(WaydroidConfig::default(), ChildEnv::inherit());
        let helper = install_script(dir.path(), name, script);
        Arc::get_mut(&mut w).unwrap().fake_helper = Some(helper);
        w.mark_ready();
        let token = LinkToken::parse(&"5a".repeat(32)).unwrap();
        let feed = Ipv4Addr::new(192, 168, 240, 1);
        w.start_companion(feed, Some(&token)).await.unwrap();
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("args").trim(), "companion 192.168.240.1");
        assert_eq!(read("stdin").trim(), token.reveal());
    }

    #[tokio::test]
    async fn a_session_that_never_gets_ready_is_ended() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let command = install_script(dir.path(), "waydroid.cmd", "@exit /b 0\r\n");
        #[cfg(not(windows))]
        let command = install_script(dir.path(), "waydroid", "#!/bin/sh\nexit 0\n");
        let cfg = WaydroidConfig {
            enabled: true,
            command,
            ready_timeout_s: 0,
            ..WaydroidConfig::default()
        };
        let w = Waydroid::new(cfg, ChildEnv::inherit());
        let err = w.launch("com.waze").await.unwrap_err();
        assert_eq!(err.message(), "Android did not start. Try again");
        assert!(w.lock().session.is_none());
    }

    #[test]
    fn a_failed_command_is_told_in_plain_words() {
        for error in [
            ServiceError::timeout("waydroid did not finish"),
            ServiceError::unavailable("waydroid is not installed"),
            ServiceError::backend("waydroid: broken pipe"),
        ] {
            let told = plain(error.clone());
            assert_eq!(told.kind(), error.kind());
            assert!(!told.message().contains("waydroid"));
        }
    }

    #[tokio::test]
    async fn stale_readiness_expires() {
        let w = Waydroid::new(WaydroidConfig::default(), ChildEnv::inherit());
        {
            let mut st = w.lock();
            st.ready_seen = Some(Instant::now() - READY_FRESH - Duration::from_secs(1));
        }
        assert!(!w.is_ready().await);
    }
}
