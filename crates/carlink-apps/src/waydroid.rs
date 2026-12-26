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
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use carlink_core::config::{MapQuality, ThemeMode, WaydroidConfig};
use carlink_core::nav::{GeoPoint, NavApp};
use carlink_core::{AndroidStatus, ServiceError};
use tokio::process::Child;
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::android_health::{Health, Phase};
use crate::android_size::scale_for;
use crate::app_link::LinkToken;
use crate::process::{self, APP_LIST_CAPTURE, ChildEnv, CmdOutput};
use crate::sharpness::{Memory, Sharpness};
use crate::uri;
use crate::windows::AndroidPlace;

mod adopt;
mod files;
mod heal;
mod opening;
mod quiet;
mod sharp;

/// Where the root helper is installed (see `src/bin/carlink-intent.rs`).
pub const HELPER_PATH: &str = "/usr/libexec/carlink-intent";

/// Our location app (`android/location-helper`). The root helper grants
/// rights to this package only, whatever the configuration names.
pub const COMPANION_PACKAGE: &str = "org.fordpilink.location";

/// Timeout for quick `waydroid` queries.
const QUICK: Duration = Duration::from_secs(8);

/// Timeout for launches, intents and helper calls. The helper bounds its own
/// work to 24 s (see `FIRE_BUDGET` in `src/bin/carlink-intent.rs`), so it has
/// always finished before this expires and `sudo` is never killed under it.
const LAUNCH: Duration = Duration::from_secs(27);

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
const REOPEN_TRIES: u32 = 3;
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

/// The helper's answer is this word; more may follow on other lines.
fn says(out: &CmdOutput, word: &str) -> bool {
    out.stdout.lines().next().is_some_and(|l| l.trim() == word)
}

/// The size of Android's window out of `session=1920x882`.
fn parse_session(answer: &str) -> Option<(u32, u32)> {
    let line = answer
        .lines()
        .find_map(|l| l.trim().strip_prefix("session="))?;
    let (width, height) = line.split_once('x')?;
    Some((width.parse().ok()?, height.parse().ok()?))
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

/// What the Spotify app in Android does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AndroidMusic {
    /// It plays.
    Playing,
    /// It has something loaded and does not play.
    Paused,
    /// It has nothing loaded, or does not run.
    #[default]
    Nothing,
}

/// What came of a navigation intent that Android took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fired {
    /// The app is in front.
    Opened,
    /// The app was not seen in front yet. The intent is not sent again.
    Opening,
}

/// The container controls the rest of the service uses. Implemented by
/// [`Waydroid`]; tests use a recording fake.
#[async_trait]
pub trait AndroidHost: Send + Sync + std::fmt::Debug {
    /// The container answered recently as ready (no process is started).
    async fn is_ready(&self) -> bool;
    /// Starts an installed app in the single Android window.
    async fn launch(&self, package: &str) -> Result<(), ServiceError>;
    /// The same for an app that stays behind our own screens: the car screen is not
    /// told that it opens.
    async fn launch_behind(&self, package: &str) -> Result<(), ServiceError> {
        self.launch(package).await
    }
    /// What the car screen was told last of Android, see [`crate::android_start`].
    fn shown_status(&self) -> AndroidStatus {
        AndroidStatus::default()
    }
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
    /// Fires a navigation intent (spec 09 section 3.3), once.
    async fn fire_intent(&self, app: NavApp, uri_text: &str) -> Result<(), ServiceError>;
    /// The same, and tells whether the app is in front by now.
    async fn send_link(&self, app: NavApp, uri_text: &str) -> Result<Fired, ServiceError> {
        let fired = self.fire_intent(app, uri_text).await;
        fired.map(|()| Fired::Opened)
    }
    /// Types text into the focused field.
    async fn type_text(&self, text: &str) -> Result<(), ServiceError>;
    /// Makes what Android draws larger or smaller; 100 is the usual size.
    async fn set_zoom(&self, _percent: u16) -> Result<(), ServiceError> {
        Ok(())
    }
    /// How fine the maps are drawn. When apps are open it changes later, and the driver is
    /// told when (see `android_watch.rs`).
    async fn set_map_quality(&self, _quality: MapQuality) {}
    /// How fine Android draws now, per cent; `None` before it has a size.
    fn map_scale(&self) -> Option<u16> {
        None
    }
    /// Starts Android anew, with every app in it. Returns before it is back.
    fn restart(&self) -> Result<(), ServiceError> {
        Err(ServiceError::not_supported("there is no Android here"))
    }
    /// The colours the owner chose for the car screen. Android gets the same a
    /// little later, see [`Waydroid::night`].
    fn set_theme(&self, _theme: ThemeMode) {}
    /// The app may have run since Android started, also when that was before this
    /// daemon.
    fn may_have_run(&self, _app: NavApp) -> bool {
        true
    }
    /// Makes good copies of the small files that hold a sign-in, a key or settings, of the
    /// apps, the browser and of our own, for the day a power cut damages them. No app
    /// notices. `anew` is the first time in this stay in P.
    /// Tells when it is worth the next look.
    async fn keep_files(&self, _anew: bool) -> Duration {
        Duration::from_secs(3600)
    }
    /// Presses a key in the focused field.
    async fn press(&self, key: AndroidKey) -> Result<(), ServiceError>;
    /// What the Spotify app does. Android tells no position in the song.
    async fn music(&self) -> Result<AndroidMusic, ServiceError> {
        Err(ServiceError::not_supported("Android tells nothing here"))
    }
    /// Lets the Spotify app go on where it stopped. `false` while it is not the
    /// app that Android gives the play key to: then nothing was pressed.
    async fn play_music(&self) -> Result<bool, ServiceError> {
        Err(ServiceError::not_supported("Android tells nothing here"))
    }
    /// Pauses the Spotify app. `true` when it was playing.
    async fn pause_music(&self) -> Result<bool, ServiceError> {
        Err(ServiceError::not_supported("Android tells nothing here"))
    }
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
    /// Gives our location app the right to read notifications, or takes it away.
    /// `false` when the app is of a version that has no use for it.
    async fn allow_turns(&self, _on: bool) -> Result<bool, ServiceError> {
        Ok(false)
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

/// The car's screen, px.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Screen {
    /// What we may draw on now.
    size: (u32, u32),
    /// The size of Android's window: large enough for every part of the screen the
    /// car may give us, because only a new session gets another one.
    session: (u32, u32),
    /// The size is the one of the last drive: no car has told it yet. The car may
    /// give us a larger part of its screen than it did then.
    guess: bool,
}

#[derive(Debug, Default)]
struct State {
    apps: Option<Vec<String>>,
    session: Option<Child>,
    ui: Option<Child>,
    ready_seen: Option<Instant>,
    /// Android was ready in this session.
    was_ready: bool,
    /// The container slept when it was last asked.
    frozen: bool,
    /// An app was opened in this session, so it must not be ended any more.
    opened: bool,
    /// Waze and Spotify may run on behind other apps in this session.
    kept: bool,
    /// The app that was opened last in this session.
    last: Option<String>,
    /// Counts the marks of `opening.rs`.
    marks: u64,
    /// Whoever opens the app that is announced.
    announced: Weak<opening::Announced>,
    /// The process of Waze when it was last opened.
    waze_pid: Option<u32>,
    /// `None` until it is known.
    screen: Option<Screen>,
    /// The session size that is stored for the next start, or a smaller one that it was
    /// found to do for.
    stored: Option<(u32, u32)>,
    /// The size to store when this session ends, see [`Waydroid::end_session`].
    store_at_end: Option<(u32, u32)>,
    /// Width, height, zoom and scale that Android has.
    applied: Option<(u32, u32, u16, u16)>,
    /// Android has what `screen` needs.
    fitted: bool,
    /// The scale may change now although an app is open.
    scale_is_free: bool,
    /// The size of Android's window, which it got when the session started.
    physical: Option<(u32, u32)>,
    /// The settings that come before the first app are made, see `heal.rs`.
    prepared: bool,
    prepare_tries: u32,
    /// The files of Waze were checked, see `files.rs`.
    mended: bool,
    mend_tries: u32,
    /// What the log says already of their good copies in this stay in P.
    kept_words: String,
    /// The same for the files of everything else, and when they are looked at next.
    others_words: String,
    others_due: Option<Instant>,
    /// Android was told about banners and floating maps, see `quiet.rs`.
    quieted: bool,
    quiet_tries: u32,
    /// The map apps in the list of installed apps when it was last looked at.
    map_apps: Vec<NavApp>,
    /// How large Android draws, per cent; `None` until the owner chose.
    zoom: Option<u16>,
    /// How fine Android draws; `None` until the owner chose.
    quality: Option<MapQuality>,
    /// The map app that was opened last, or is expected first: "Automatic" has a scale
    /// for each.
    map: Option<NavApp>,
    /// Android did not take its scale the last time.
    scale_refused: bool,
    /// Where those scales are kept.
    scales_file: Option<PathBuf>,
    /// The colours the owner chose; `None` counts as the default.
    theme: Option<ThemeMode>,
    /// What the car said last. The car screen is dark until then; Android keeps what
    /// it has.
    car_night: Option<bool>,
    /// What this session of Android was told.
    night_told: Option<bool>,
    /// The navigation apps that are known not to run in this session of Android.
    unused: Vec<NavApp>,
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
    health: StdMutex<Health>,
    /// The phase of `health`, for those who wait for it.
    phase: watch::Sender<Phase>,
    /// Held while Android gets a size.
    fitting: AsyncMutex<()>,
    /// Where Android's window belongs; sent after each change of its size.
    place: watch::Sender<Option<AndroidPlace>>,
    /// The app that opens, and the one that has not drawn yet, see `opening.rs`.
    opening: watch::Sender<opening::Mark>,
    drawing: watch::Sender<opening::Mark>,
    /// See [`AndroidHost::shown_status`].
    shown: watch::Sender<AndroidStatus>,
    /// The car screen is dark; `None` until that is known.
    night: watch::Sender<Option<bool>>,
    /// Counts the choices of the map quality.
    quality_news: watch::Sender<u64>,
    /// Counts the damaged maps that were removed, see `files.rs`.
    cures: watch::Sender<u32>,
    /// Counts the times that "Automatic" may want another scale than before.
    scale_news: watch::Sender<u64>,
    /// Finds the scales of "Automatic". Never locked together with `state`.
    sharpness: StdMutex<Sharpness>,
    unsaved_scales: Arc<sharp::Unsaved>,
    /// The app in front that gets a new scale, see `sharp.rs`.
    refitting: watch::Sender<opening::Mark>,
}

impl Waydroid {
    /// Creates the controller; nothing is started yet. `env` is added to
    /// every `waydroid` command (see [`ChildEnv::session`]); the root helper
    /// is always run with the inherited environment only.
    pub fn new(cfg: WaydroidConfig, env: ChildEnv) -> Arc<Self> {
        let (usual, wide) = (cfg.render_scale_pct, cfg.render_scale_wide_pct);
        Arc::new(Self {
            cfg,
            env,
            helper_env: ChildEnv::inherit(),
            #[cfg(test)]
            fake_helper: None,
            state: StdMutex::new(State::default()),
            starting: AsyncMutex::new(()),
            health: StdMutex::default(),
            phase: watch::Sender::new(Phase::Off),
            fitting: AsyncMutex::new(()),
            place: watch::Sender::new(None),
            opening: watch::Sender::new(None),
            drawing: watch::Sender::new(None),
            shown: watch::Sender::new(AndroidStatus::default()),
            night: watch::Sender::new(None),
            quality_news: watch::Sender::new(0),
            cures: watch::Sender::new(0),
            scale_news: watch::Sender::new(0),
            sharpness: StdMutex::new(Sharpness::new(Memory::default(), usual, wide)),
            unsaved_scales: Arc::default(),
            refitting: watch::Sender::new(None),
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
        let (program, args) = self.helper_call(args);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        match program {
            Some(program) => process::run(&program, &args, &self.helper_env, stdin, LAUNCH).await,
            None => Ok(heal::no_answer()),
        }
    }

    /// The program that runs the helper with these arguments. A test has a fake one
    /// or none: it never gets to the root rights of the computer it runs on.
    fn helper_call(&self, args: &[&str]) -> (Option<String>, Vec<String>) {
        let args = args.iter().map(|a| (*a).to_owned());
        #[cfg(test)]
        return (
            self.fake_helper
                .as_ref()
                .map(|f| f.to_string_lossy().into_owned()),
            args.collect(),
        );
        #[cfg(not(test))]
        {
            let sudo = ["-n", HELPER_PATH].map(str::to_owned);
            (
                Some("sudo".to_owned()),
                sudo.into_iter().chain(args).collect(),
            )
        }
    }

    fn command(&self) -> String {
        self.cfg.command.to_string_lossy().into_owned()
    }

    fn mark_ready(&self) {
        let mut st = self.lock();
        st.ready_seen = Some(Instant::now());
        st.was_ready = true;
    }

    fn mark_not_ready(&self) {
        self.lock().ready_seen = None;
    }

    /// `true` while the last ready answer is younger than [`READY_FRESH`], and
    /// Android in the container is not known to start or to be lost.
    fn recently_ready(&self) -> bool {
        let seen = self.lock().ready_seen;
        seen.is_some_and(|t| t.elapsed() < READY_FRESH) && self.may_be_up()
    }

    /// Android was ready and its session still runs. Then it is never ended: the
    /// driver would lose his route with it.
    fn is_up(&self) -> bool {
        let mut st = self.lock();
        let lives = match st.session.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            // Started before this daemon was.
            None => true,
        };
        st.was_ready && lives
    }

    /// Queries the session state. An error says nothing about it.
    pub async fn status(&self) -> Result<SessionStatus, ServiceError> {
        let out = process::run(&self.command(), &["status"], &self.env, None, QUICK).await?;
        if !out.success {
            return Err(ServiceError::unavailable("waydroid did not tell its state"));
        }
        Ok(parse_status(&out.stdout))
    }

    /// Asks the container for its state and updates the readiness mark.
    /// Called on a timer by the service, so readiness tracks reality.
    pub async fn refresh(&self) -> bool {
        match self.status().await {
            Ok(s) if s.ready() => {
                self.mark_ready();
                self.recently_ready()
            }
            Ok(_) => {
                if *self.phase.borrow() == Phase::Up && self.goes_on().await {
                    self.mark_ready();
                    return self.recently_ready();
                }
                self.mark_not_ready();
                self.note_ended();
                false
            }
            Err(_) => self.recently_ready(),
        }
    }

    /// Starts the session if needed and waits until apps can run.
    pub async fn ensure_ready(&self) -> Result<(), ServiceError> {
        if !self.cfg.enabled {
            return Err(ServiceError::not_supported("Android apps are turned off"));
        }
        // One start at a time. Callers that queue here do not block is_ready().
        let _turn = self.starting.lock().await;
        self.get_up().await?;
        let wanted = {
            let mut st = self.lock();
            // Only a session of our own, in which nothing was opened yet. When another
            // one runs already, the process we start ends at once.
            let ours = st.session.as_mut();
            let ours = ours.is_some_and(|s| matches!(s.try_wait(), Ok(None)));
            let may_restart = ours && !st.opened;
            let screen = st.screen.filter(|_| !st.fitted);
            let known = |s: Screen| {
                let suits = |stored| self.suits(stored, s.session, s.guess);
                st.stored.is_some_and(suits)
            };
            screen.map(|s| (s, known(s), may_restart))
        };
        let Some((screen, mut known, may_restart)) = wanted else {
            self.prepare().await;
            return Ok(());
        };
        let mut restarted = false;
        // Side by side: the first app waits for both.
        let (mut fits, ()) = tokio::join!(self.fit_soon(), self.prepare());
        if !known && may_restart {
            known = self.window_suits(screen);
        }
        if !known && may_restart {
            // Android answers slowly while it starts.
            let mut grows = self.store_size(screen.session).await;
            for _ in 0..SIZE_TRIES {
                if grows.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                grows = self.store_size(screen.session).await;
            }
            known = grows.is_some();
            if grows.is_none() {
                tracing::warn!("Android did not tell its size");
            }
            if grows == Some(true) && !self.lock().opened {
                let size = screen.session;
                tracing::info!(?size, "Android starts again with the size of the screen");
                self.end_session().await;
                self.get_up().await?;
                (fits, ()) = tokio::join!(self.fit_soon(), self.prepare());
                restarted = true;
            }
        }
        // The size may have been stored long before, but for a later start than this.
        let small = {
            let st = self.lock();
            let (width, height) = screen.session;
            let small = st.physical.is_some_and(|p| p.0 < width || p.1 < height);
            small && known && may_restart && !restarted && !st.opened
        };
        if small {
            tracing::info!("Android starts again: its window is smaller than the screen");
            self.end_session().await;
            self.get_up().await?;
            (fits, ()) = tokio::join!(self.fit_soon(), self.prepare());
        }
        let mut st = self.lock();
        if !known && (!may_restart || st.opened) {
            // Newer images of Waydroid take a stored size at once, and Android's
            // graphics can break down over it with an app open.
            st.store_at_end = Some(screen.session);
            known = true;
        }
        if st.screen == Some(screen) {
            st.fitted = fits && known;
        }
        Ok(())
    }

    /// The size of the car's screen, and of the largest part of it the car may
    /// give us. `true` when one of them is new.
    ///
    /// The first call comes before any car: without `largest` it is the size of the
    /// last drive, and a wider window that is stored for the next start stays.
    pub fn set_screen(&self, size: (u32, u32), largest: Option<(u32, u32)>) -> bool {
        let mut st = self.lock();
        let guess = st.screen.is_none() && largest.is_none();
        let largest = largest.unwrap_or(size);
        let session = (size.0.max(largest.0), size.1.max(largest.1));
        let screen = Some(Screen {
            size,
            session,
            guess,
        });
        let new = st.screen != screen;
        if new {
            (st.screen, st.fitted) = (screen, false);
        }
        new
    }

    /// Where Android's window belongs. Sent again after each change of size.
    pub fn window_place(&self) -> watch::Receiver<Option<AndroidPlace>> {
        self.place.subscribe()
    }

    /// Fits Android's picture. While it starts it may take a few tries.
    async fn fit_soon(&self) -> bool {
        for _ in 0..SIZE_TRIES {
            if self.fit_area().await {
                return true;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        self.fit_area().await
    }

    /// Stores the size for the next session. `true` when this one is too small, `None`
    /// when Android does not answer. A wider one stays when the window has a place for
    /// it: then the car can show its wide part again without another start.
    async fn store_size(&self, size: (u32, u32)) -> Option<bool> {
        if self.stores_wider(size).await? {
            self.lock().stored = Some(size);
            return Some(false);
        }
        let mut grows = false;
        for (name, value) in [("width", size.0), ("height", size.1)] {
            let (name, wanted) = (format!("persist.waydroid.{name}"), value);
            let value = value.to_string();
            let get = ["prop", "get", &name];
            let stored = async || {
                let now = process::run(&self.command(), &get, &self.env, None, QUICK).await;
                let now = now.ok().filter(|out| out.success)?;
                Some(now.stdout.trim().to_owned())
            };
            let before = stored().await?;
            if before == value {
                continue;
            }
            // While Android starts, `prop set` reports success and stores nothing.
            let set = ["prop", "set", &name, &value];
            let _ = process::run(&self.command(), &set, &self.env, None, QUICK).await;
            if stored().await? != value {
                return None;
            }
            grows |= before.parse().is_ok_and(|b: u32| b < wanted) || before.is_empty();
        }
        self.lock().stored = Some(size);
        Some(grows)
    }

    /// A window as high as this and not narrower is stored for the next start.
    async fn stores_wider(&self, size: (u32, u32)) -> Option<bool> {
        let mut stored = [None; 2];
        for (name, value) in ["width", "height"].into_iter().zip(&mut stored) {
            let args = ["prop", "get", &format!("persist.waydroid.{name}")];
            let out = process::run(&self.command(), &args, &self.env, None, QUICK).await;
            let out = out.ok().filter(|out| out.success)?;
            *value = out.stdout.trim().parse::<u32>().ok();
        }
        let [Some(width), Some(height)] = stored else {
            return Some(false);
        };
        let guess = self.lock().screen.is_some_and(|s| s.guess);
        Some(self.suits((width, height), size, guess))
    }

    /// A window of this size will do for a screen that wants `size`.
    fn suits(&self, (width, height): (u32, u32), size: (u32, u32), guess: bool) -> bool {
        let app = size.0.saturating_sub(self.cfg.dock_px);
        let fits = guess || AndroidPlace::fits(self.cfg.dock_px, width, app);
        height == size.1 && (width == size.0 || (width > size.0 && fits))
    }

    /// The window that Android has got will do. A session of our own has the size that
    /// was stored when it started, so nobody has to ask what is stored: that takes four
    /// more processes while an app waits. Not when another size was stored since.
    /// Remembered like an answer of [`Self::store_size`], or the end of a lost Android
    /// would wait for one.
    fn window_suits(&self, screen: Screen) -> bool {
        let mut st = self.lock();
        let suits = |window: &_| self.suits(*window, screen.session, screen.guess);
        let window = st.physical.filter(suits);
        if st.stored.is_some() || window.is_none() {
            return false;
        }
        // The window itself: the size of the last drive may be a smaller one.
        st.stored = window;
        true
    }

    /// Gives Android's picture the size of the screen beside the dock, and does
    /// nothing when it has that: apps build their screen anew for each change.
    /// Android centres the picture in its window, and the window is moved so that
    /// the picture is beside the dock (see `deploy/labwc/rc.xml`).
    async fn fit_area(&self) -> bool {
        let _one = self.fitting.lock().await;
        // A window smaller than the screen: the picture stays whole, only smaller.
        // The size of the window is known after the first answer.
        for _ in 0..2 {
            let stays = self.scale_stays();
            let (screen, zoom, applied, physical) = {
                let st = self.lock();
                let zoom = st.zoom.unwrap_or(100);
                (st.screen, zoom, st.applied, st.physical)
            };
            let Some(screen) = screen else {
                return true;
            };
            let window = physical.unwrap_or(screen.session);
            let width = screen.size.0.min(window.0).saturating_sub(self.cfg.dock_px);
            let height = screen.size.1.min(window.1);
            let (usual, wide) = self.scales();
            // With an app open the scale stays: another one changes the density, and
            // a map app that starts anew for that may lose its route. Only its width
            // changes then, as the driver asked for.
            let kept = match applied {
                Some(a) => (stays && a.2 == zoom).then_some(a.3),
                None => match self.scale_from_before((width, height), zoom).await {
                    Ok(scale) => scale,
                    Err(()) => return false,
                },
            };
            let scale = kept.unwrap_or_else(|| scale_for(width, usual, wide));
            let wanted = (width, height, zoom, scale);
            if applied == Some(wanted) {
                return true;
            }
            let [w, h] = [width, height].map(|edge| edge.to_string());
            let [z, s] = [zoom, scale].map(|percent| percent.to_string());
            match self.help(&["area", &w, &h, &z, &s]).await {
                Ok(out) if out.success => {
                    let session = parse_session(&out.stdout);
                    let window = session.unwrap_or(window);
                    tracing::info!(
                        width,
                        height,
                        zoom,
                        scale,
                        ?window,
                        "Android has a new size"
                    );
                    {
                        let mut st = self.lock();
                        st.applied = Some(wanted);
                        st.physical = session.or(st.physical);
                    }
                    let place = AndroidPlace::of(self.cfg.dock_px, window.0, width);
                    self.place.send_replace(Some(place));
                    if applied.is_some() {
                        self.redraw().await;
                    }
                }
                Ok(out) => {
                    let detail = helper_detail(&out.stderr);
                    tracing::warn!(%detail, "Android kept its size");
                    return false;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "Android kept its size");
                    return false;
                }
            }
        }
        true
    }

    /// The scales of the usual and of the wide part of the screen, per cent.
    fn scales(&self) -> (u16, u16) {
        let quality = self.lock().quality.unwrap_or(MapQuality::Balanced);
        if quality == MapQuality::Automatic {
            return self.found_scales();
        }
        self.scales_of(quality)
    }

    fn scales_of(&self, quality: MapQuality) -> (u16, u16) {
        quality.scales(self.cfg.render_scale_pct, self.cfg.render_scale_wide_pct)
    }

    /// See [`AndroidHost::set_map_quality`].
    pub async fn set_map_quality(&self, quality: MapQuality) {
        let before = self.lock().quality.replace(quality);
        if quality == MapQuality::Automatic && before.is_some_and(|q| q != quality) {
            self.find_scales_anew();
        }
        if !self.recently_ready() {
            // It gets the scale when it starts.
            self.lock().fitted = false;
            return;
        }
        if !self.scale_stays() {
            self.fit_area().await;
        }
        self.quality_news.send_modify(|n| *n += 1);
    }

    /// Changes when the owner has chosen a map quality.
    pub(crate) fn quality_news(&self) -> watch::Receiver<u64> {
        self.quality_news.subscribe()
    }

    /// The map app that was opened last, if the last app was one.
    pub(crate) fn last_map(&self) -> Option<NavApp> {
        let st = self.lock();
        let last = st.last.as_deref()?;
        [NavApp::Waze, NavApp::GoogleMaps]
            .into_iter()
            .find(|app| app.package() == last)
    }

    /// The map app that may be in front inside Android, also behind our own screens.
    /// Before this daemon has opened one, that is any.
    pub(crate) fn maps_in_front(&self) -> Vec<NavApp> {
        if self.lock().last.is_none() {
            return vec![NavApp::Waze, NavApp::GoogleMaps];
        }
        self.last_map().into_iter().collect()
    }

    /// After a change of size a map app is hidden and shown again inside Android, if the
    /// owner turned that on: its map may stay empty when its surface changes while it
    /// draws. That this helps is not proven, and Android's home screen is seen meanwhile.
    async fn redraw(&self) {
        let Some(app) = self.last_map().filter(|_| self.cfg.redraw_after_resize) else {
            return;
        };
        // An app that opens gets a new surface by itself.
        if self.opening.borrow().is_some() {
            return;
        }
        let app = app.package();
        let answer = self.help(&["redraw", app]).await;
        let said = |word| matches!(&answer, Ok(out) if out.success && says(out, word));
        if said("redrawn") {
            tracing::info!(app, "a map draws anew");
            return;
        }
        if said("other") || matches!(&answer, Ok(out) if heal::is_too_old(out)) {
            tracing::info!(app, "not in front: its map was not drawn anew");
            return;
        }
        tracing::warn!(app, "a map app that was hidden did not come back");
        for _ in 0..REOPEN_TRIES {
            let opened = self.help(&["open", app]).await;
            if matches!(&opened, Ok(out) if out.success && says(out, "opened")) {
                tracing::info!(app, "opened again");
                return;
            }
            tokio::time::sleep(LAUNCH_RETRY).await;
        }
        tracing::warn!(app, "it could not be opened again");
        self.doubt();
    }

    /// See [`AndroidHost::restart`].
    pub fn restart(&self) -> Result<(), ServiceError> {
        if !self.cfg.enabled {
            return Err(ServiceError::not_supported("Android apps are turned off"));
        }
        tracing::info!("the owner starts Android anew");
        self.health(|h, now| h.restart(now));
        Ok(())
    }

    /// Makes what Android draws larger or smaller. A session that is not there
    /// yet gets it when it starts.
    pub async fn set_zoom(&self, percent: u16) -> Result<(), ServiceError> {
        self.lock().zoom = Some(percent);
        if !self.recently_ready() {
            self.lock().fitted = false;
            return Ok(());
        }
        if self.fit_area().await {
            Ok(())
        } else {
            Err(ServiceError::backend("Android did not change the size"))
        }
    }

    /// Lets Waze and Spotify run on behind other apps, once for each start of
    /// Android. Called on a timer: while Android starts it refuses.
    pub async fn keep_apps(&self) {
        if self.lock().kept || !self.recently_ready() {
            return;
        }
        match self.help(&["keep"]).await {
            Ok(out) if out.success => {
                self.lock().kept = true;
                tracing::info!("Waze and Spotify may run on behind other apps");
            }
            Ok(out) => {
                let detail = helper_detail(&out.stderr);
                tracing::debug!(%detail, "Android does not keep the apps running yet");
            }
            Err(e) => tracing::debug!(error = %e, "Android does not keep the apps running yet"),
        }
    }

    /// Whether Android should be dark: what the car screen shows. `None` until the
    /// car has said it. This changes at once; `follow_night` in `lib.rs` decides when
    /// Android is told.
    pub fn night(&self) -> watch::Receiver<Option<bool>> {
        self.night.subscribe()
    }

    /// The colours the owner chose for the car screen.
    pub fn set_theme(&self, theme: ThemeMode) {
        let mut st = self.lock();
        st.theme = Some(theme);
        self.note_night(&st);
    }

    /// Day or night, as the car says.
    pub fn set_car_night(&self, night: bool) {
        let mut st = self.lock();
        st.car_night = Some(night);
        self.note_night(&st);
    }

    fn note_night(&self, st: &State) {
        let night = match st.theme.unwrap_or_default() {
            ThemeMode::Auto => st.car_night,
            ThemeMode::Light => Some(false),
            ThemeMode::Dark => Some(true),
        };
        self.night
            .send_if_modified(|now| std::mem::replace(now, night) != night);
    }

    /// Android runs and has not been told this yet.
    pub fn needs_night(&self, night: bool) -> bool {
        self.recently_ready() && self.lock().night_told != Some(night)
    }

    /// See [`AndroidHost::may_have_run`].
    pub fn may_have_run(&self, app: NavApp) -> bool {
        !self.lock().unused.contains(&app)
    }

    /// An app is about to be opened.
    fn note_opened(&self, package: &str) {
        let mut st = self.lock();
        st.opened = true;
        st.unused.retain(|app| app.package() != package);
    }

    /// Dark or light colours for the apps that follow Android. Apps may build
    /// their screen anew for it. `false` when Android did not take it.
    pub async fn tell_night(&self, night: bool) -> bool {
        match self
            .help(&["night", if night { "yes" } else { "no" }])
            .await
        {
            Ok(out) if out.success => {
                self.lock().night_told = Some(night);
                tracing::info!(night, "Android has the colours of the screen");
                return true;
            }
            Ok(out) => {
                let detail = helper_detail(&out.stderr);
                tracing::debug!(%detail, "Android kept its colours");
            }
            Err(e) => tracing::debug!(error = %e, "Android kept its colours"),
        }
        false
    }

    /// Logs which process Waze has, from the answer of the helper, and how the
    /// one before ended when it is another one.
    fn note_waze(&self, answer: &str) {
        let part = |name: &str| answer.lines().find_map(|l| l.trim().strip_prefix(name));
        let Some(pid) = part("pid=") else { return };
        let pid = pid.parse::<u32>().ok();
        let before = std::mem::replace(&mut self.lock().waze_pid, pid);
        if before.is_some() && before != pid {
            let ended = part("ended=").unwrap_or("not known");
            tracing::warn!(?before, ?pid, ended, "the process of Waze had ended");
        } else {
            tracing::info!(?pid, "the process of Waze");
        }
    }

    /// Starts the session if needed and waits until apps can run.
    async fn bring_up(&self) -> Result<(), ServiceError> {
        // `waydroid` has said at least once that Android does not run.
        let mut told = false;
        match self.status().await {
            Ok(s) if s.ready() => {
                self.mark_ready();
                self.show_ui(s.frozen)?;
                return self.wait_up().await;
            }
            Ok(_) => told = true,
            // Not known. What comes next finds out.
            Err(_) if self.is_up() && self.may_be_up() => return Ok(()),
            Err(_) => {}
        }
        if told && !self.still_starts() && self.goes_on().await {
            // Its window is there: nothing has to be shown.
            tracing::info!("Waydroid has forgotten its session, and Android goes on");
            self.mark_ready();
            return self.wait_up().await;
        }
        self.mark_not_ready();
        if told {
            self.make_room().await;
        }
        self.need_screen().await?;
        self.start_session(told)?;
        let mut started = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(u64::from(self.cfg.ready_timeout_s));
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            // A failed query while the session is still starting is not fatal.
            match self.status().await {
                Ok(s) if s.ready() => {
                    self.mark_ready();
                    tracing::info!("Waydroid container is ready");
                    self.show_ui(s.frozen)?;
                    return self.wait_up().await;
                }
                Ok(_) => told = true,
                Err(_) => {}
            }
            if Instant::now() >= deadline {
                if told && !self.is_up() {
                    self.stop_stuck_session().await;
                    self.health(|h, now| h.no_start(now));
                }
                return Err(ServiceError::timeout("Android did not start. Try again"));
            }
            if started.elapsed() >= SESSION_RETRY {
                self.start_session(told)?;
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
        let later = self.lock().store_at_end.take();
        if let Some(size) = later {
            // An Android that is lost may not answer.
            let _ = tokio::time::timeout(QUICK, self.store_size(size)).await;
        }
        let args = ["session", "stop"];
        let limit = heal::SESSION_STOP;
        if let Err(e) = process::run(&self.command(), &args, &self.env, None, limit).await {
            tracing::warn!(error = %e, "the Waydroid session could not be stopped");
        }
        let left = {
            let mut st = self.lock();
            (st.was_ready, st.mended, st.mend_tries) = (false, false, 0);
            [st.session.take(), st.ui.take()]
        };
        for mut child in left.into_iter().flatten() {
            let _ = tokio::time::timeout(QUICK, child.kill()).await;
        }
    }

    /// Starts the session process unless the one started before still runs. `down`
    /// says that Android is known not to run; else it may run with apps in it.
    fn start_session(&self, down: bool) -> Result<(), ServiceError> {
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
            st.ui = None;
            (st.fitted, st.applied) = (false, None);
            (st.was_ready, st.opened, st.kept) = (false, false, false);
            st.night_told = None;
            st.unused = if down {
                vec![NavApp::Waze, NavApp::GoogleMaps]
            } else {
                Vec::new()
            };
            (st.waze_pid, st.last) = (None, None);
            (st.physical, st.prepared, st.prepare_tries) = (None, false, 0);
            (st.quieted, st.quiet_tries) = (false, 0);
            drop(st);
            let socket = self.socket();
            self.health(|h, now| h.started(socket, now));
        }
        Ok(())
    }

    /// Opens the single fullscreen window of the Android UI once per session:
    /// every time its status bar flashes over the app. A frozen container is
    /// thawed by it.
    fn show_ui(&self, frozen: bool) -> Result<(), ServiceError> {
        let command = self.command();
        let mut st = self.lock();
        st.frozen = frozen;
        if st.ui.is_none() || frozen {
            let ui = process::spawn_detached(&command, &["show-full-ui"], &self.env);
            st.ui = Some(ui.map_err(plain)?);
        }
        Ok(())
    }

    /// Installed package names. The list is cached; a miss in
    /// `is_installed` and a session restart both drop it.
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
        // Before the tiles are compared: the map apps have none.
        self.look_for_map_apps(&packages);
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

    /// See [`AndroidHost::allow_turns`].
    pub async fn allow_turns(&self, on: bool) -> Result<bool, ServiceError> {
        if !self.recently_ready() {
            return Err(ServiceError::unavailable("Waydroid is not ready"));
        }
        let (word, done) = if on {
            ("on", "turns=on")
        } else {
            ("off", "turns=off")
        };
        let out = self.help(&["turns", word]).await?;
        match out.stdout.trim() {
            "turns=absent" if out.success => Ok(false),
            answer if out.success && answer == done => Ok(true),
            _ => Err(ServiceError::unavailable(
                "Android did not change the right to read notifications",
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
    /// tried again for `ready_timeout_s`. The car screen is told of it.
    pub async fn launch(&self, package: &str) -> Result<(), ServiceError> {
        let _told = valid_package(package).then(|| self.announce(package));
        self.launch_behind(package).await
    }

    /// See [`AndroidHost::launch_behind`].
    pub async fn launch_behind(&self, package: &str) -> Result<(), ServiceError> {
        if !valid_package(package) {
            return Err(ServiceError::invalid("bad Android package name"));
        }
        self.hurry();
        let asked = Instant::now();
        self.ensure_ready().await?;
        self.mend_before(package).await;
        let ready_ms = asked.elapsed().as_millis();
        let name = self.app_name(package);
        let deadline = Instant::now() + Duration::from_secs(u64::from(self.cfg.ready_timeout_s));
        loop {
            if !self.may_be_up() {
                // It was lost meanwhile.
                self.ensure_ready().await?;
            }
            self.expect(package).await;
            self.note_opened(package);
            // It may not have taken its size while it started. Later the app would
            // have to build its screen anew.
            self.fit_area().await;
            match self.help(&["open", package]).await {
                Ok(out) if out.success && says(&out, "opened") => {
                    let after_ms = asked.elapsed().as_millis();
                    tracing::info!(package, ready_ms, after_ms, "an Android app is open");
                    self.note_waze(&out.stdout);
                    self.note_open(package, &out.stdout);
                    return Ok(());
                }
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
            self.doubt();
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
        let out = self.help(&["stop", package]).await.map_err(plain)?;
        if out.success {
            let mut st = self.lock();
            if package == NavApp::Waze.package() {
                st.waze_pid = None;
                (st.mended, st.mend_tries) = (false, 0);
            }
            // The next time it starts from nothing.
            st.last.take_if(|last| last == package);
            Ok(())
        } else {
            Err(ServiceError::backend("could not stop the app"))
        }
    }

    /// Fires a navigation intent into the app (spec 09 section 3.3), once.
    pub async fn send_link(&self, app: NavApp, uri_text: &str) -> Result<Fired, ServiceError> {
        uri::check_fire(app, uri_text).map_err(|e| ServiceError::invalid(e.to_string()))?;
        let _told = self.announce(app.package());
        self.hurry();
        self.ensure_ready().await?;
        self.mend_before(app.package()).await;
        let listed = self.is_installed(app.package()).await.unwrap_or(false);
        if self.lock().frozen || !listed {
            // Opening the app thaws Android, waits until it has started, and tells
            // when the app is really not there.
            self.launch(app.package()).await?;
        }
        self.expect(app.package()).await;
        self.fit_area().await;
        if self.cfg.use_am_start {
            let tag = match app {
                NavApp::Waze => "waze",
                NavApp::GoogleMaps => "gmaps",
            };
            self.note_opened(app.package());
            let out = match self.help(&["fire", tag, uri_text]).await {
                // The link may be there all the same.
                Err(ServiceError::Timeout(_)) => {
                    tracing::warn!("the intent helper did not finish");
                    return Ok(Fired::Opening);
                }
                out => out.map_err(plain)?,
            };
            if !out.success {
                tracing::warn!(
                    detail = %helper_detail(&out.stderr),
                    "the intent helper refused a destination"
                );
                return Err(ServiceError::backend(format!(
                    "{} did not accept the destination",
                    app.display_name()
                )));
            }
            self.note_waze(&out.stdout);
            self.note_open(app.package(), &out.stdout);
            if says(&out, "opened") {
                Ok(Fired::Opened)
            } else {
                tracing::info!(app = tag, "the app was not seen in front yet");
                Ok(Fired::Opening)
            }
        } else {
            let uri = transport_b_uri(app, uri_text)?;
            self.note_opened(app.package());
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
                Ok(Fired::Opened)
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

    async fn launch_behind(&self, package: &str) -> Result<(), ServiceError> {
        Waydroid::launch_behind(self, package).await
    }

    fn shown_status(&self) -> AndroidStatus {
        self.shown.borrow().clone()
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
        Waydroid::send_link(self, app, uri_text).await.map(|_| ())
    }

    async fn send_link(&self, app: NavApp, uri_text: &str) -> Result<Fired, ServiceError> {
        Waydroid::send_link(self, app, uri_text).await
    }

    async fn type_text(&self, text: &str) -> Result<(), ServiceError> {
        Waydroid::type_text(self, text).await
    }

    async fn set_zoom(&self, percent: u16) -> Result<(), ServiceError> {
        Waydroid::set_zoom(self, percent).await
    }

    async fn set_map_quality(&self, quality: MapQuality) {
        Waydroid::set_map_quality(self, quality).await;
    }

    fn map_scale(&self) -> Option<u16> {
        Waydroid::map_scale(self)
    }

    fn restart(&self) -> Result<(), ServiceError> {
        Waydroid::restart(self)
    }

    fn set_theme(&self, theme: ThemeMode) {
        Waydroid::set_theme(self, theme);
    }

    fn may_have_run(&self, app: NavApp) -> bool {
        Waydroid::may_have_run(self, app)
    }

    async fn keep_files(&self, anew: bool) -> Duration {
        Waydroid::keep_files(self, anew).await
    }

    async fn press(&self, key: AndroidKey) -> Result<(), ServiceError> {
        Waydroid::press(self, key).await
    }

    async fn music(&self) -> Result<AndroidMusic, ServiceError> {
        let out = self.help(&["music"]).await?;
        match out.stdout.trim() {
            "playing" if out.success => Ok(AndroidMusic::Playing),
            "paused" if out.success => Ok(AndroidMusic::Paused),
            "none" if out.success => Ok(AndroidMusic::Nothing),
            _ => Err(ServiceError::unavailable(helper_detail(&out.stderr))),
        }
    }

    async fn play_music(&self) -> Result<bool, ServiceError> {
        let out = self.help(&["music-play"]).await?;
        match out.stdout.trim() {
            "sent" if out.success => Ok(true),
            "absent" if out.success => Ok(false),
            _ => Err(ServiceError::unavailable(helper_detail(&out.stderr))),
        }
    }

    async fn pause_music(&self) -> Result<bool, ServiceError> {
        let out = self.help(&["music-pause"]).await?;
        match out.stdout.trim() {
            "paused" if out.success => Ok(true),
            "idle" if out.success => Ok(false),
            "unread" if out.success => {
                tracing::warn!("Android's list of players reads differently here");
                Ok(false)
            }
            "absent" if out.success => Err(ServiceError::not_supported(
                "Android gives the pause key to another app",
            )),
            _ => Err(ServiceError::unavailable(helper_detail(&out.stderr))),
        }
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

    async fn allow_turns(&self, on: bool) -> Result<bool, ServiceError> {
        Waydroid::allow_turns(self, on).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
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
            w.send_link(NavApp::Waze, "https://waze.com/ul?q=a'b").await,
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
    async fn a_destination_waits_for_an_android_that_starts() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = WaydroidConfig {
            enabled: true,
            // Its list of apps is still short.
            command: waydroid_that_still_boots(dir.path()),
            ready_timeout_s: 30,
            ..WaydroidConfig::default()
        };
        let mut w = Waydroid::new(cfg, ChildEnv::inherit());
        Arc::get_mut(&mut w).unwrap().fake_helper = Some(helper_that_needs_two_tries(dir.path()));
        let fired = w.send_link(NavApp::Waze, "waze://?ll=1.5,2.5").await;
        assert_eq!(fired.unwrap(), Fired::Opened);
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

    /// Android, its `waydroid` and its root helper, which write down each call.
    /// With `deaf` the process of the session stays when Android is down.
    /// The files `down` (no session) and `broken` (no answer about its state)
    /// change what they say; the size properties are files as well. With `foreign`
    /// somebody else has started the session. An `old` helper does not know the newer
    /// commands.
    pub(crate) struct Fakes {
        pub(super) dir: tempfile::TempDir,
        pub(crate) android: Arc<Waydroid>,
    }

    impl Fakes {
        pub(crate) fn new() -> Self {
            Self::in_env(false, |_| {})
        }

        pub(super) fn with_config(change: impl FnOnce(&mut WaydroidConfig)) -> Self {
            Self::in_env(false, change)
        }

        /// With a compositor whose socket is the file `wayland-test`.
        pub(super) fn with_screen() -> Self {
            Self::in_env(true, |_| {})
        }

        fn in_env(screen: bool, change: impl FnOnce(&mut WaydroidConfig)) -> Self {
            // Two of them may run at once, and Windows lets only one write to the file.
            #[cfg(windows)]
            let scripts = [
                (
                    "waydroid.cmd",
                    "@echo off\r\n\
                     :log\r\n\
                     2>nul (>>\"%~dp0calls\" echo %*) || goto log\r\n\
                     if \"%1 %2\"==\"session start\" del \"%~dp0down\" 2>nul\r\n\
                     if \"%1 %2\"==\"session stop\" >\"%~dp0down\" echo x\r\n\
                     if \"%1\"==\"status\" if exist \"%~dp0broken\" exit /b 1\r\n\
                     if \"%1\"==\"status\" if not exist \"%~dp0down\" echo Session: RUNNING\r\n\
                     if \"%1\"==\"status\" if not exist \"%~dp0down\" echo Container: RUNNING\r\n\
                     if \"%2\"==\"set\" >\"%~dp0%3\" echo %4\r\n\
                     if \"%2\"==\"get\" if exist \"%~dp0%3\" type \"%~dp0%3\"\r\n\
                     if \"%2\"==\"list\" echo packageName: com.waze\r\n\
                     if \"%2\"==\"list\" if exist \"%~dp0apps\" type \"%~dp0apps\"\r\n\
                     if not \"%1 %2\"==\"session start\" exit /b 0\r\n\
                     if exist \"%~dp0foreign\" exit /b 0\r\n\
                     for /l %%i in (1,1,20) do (if exist \"%~dp0calls\" \
                     if not exist \"%~dp0down\" ping -n 2 127.0.0.1 >nul) & \
                     (if exist \"%~dp0deaf\" ping -n 2 127.0.0.1 >nul)\r\n\
                     exit /b 0\r\n",
                ),
                (
                    "helper.cmd",
                    "@echo off\r\n\
                     :log\r\n\
                     2>nul (>>\"%~dp0calls\" echo %*) || goto log\r\n\
                     if exist \"%~dp0refuse\" exit /b 1\r\n\
                     if exist \"%~dp0old\" if \"%1\"==\"drawn\" goto old\r\n\
                     if exist \"%~dp0old\" if \"%2\"==\"wait\" goto old\r\n\
                     if \"%1\"==\"quiet-bar\" if exist \"%~dp0loud\" exit /b 1\r\n\
                     if \"%1\"==\"android-stop\" if exist \"%~dp0undead\" exit /b 1\r\n\
                     if \"%1\"==\"android-state\" if exist \"%~dp0state\" type \"%~dp0state\"\r\n\
                     if \"%1\"==\"area\" if exist \"%~dp0window\" type \"%~dp0window\"\r\n\
                     if \"%1\"==\"area\" if not exist \"%~dp0window\" echo session=1920x882\r\n\
                     if \"%1\"==\"density\" if exist \"%~dp0density\" type \"%~dp0density\"\r\n\
                     if \"%1\"==\"redraw\" if exist \"%~dp0redraws\" type \"%~dp0redraws\"\r\n\
                     if \"%1\"==\"heal-files\" if exist \"%~dp0blind\" exit /b 1\r\n\
                     if \"%1\"==\"look-files\" if exist \"%~dp0blind\" exit /b 1\r\n\
                     if \"%1\"==\"heal-files\" if exist \"%~dp0files\" type \"%~dp0files\"\r\n\
                     if \"%1\"==\"look-files\" if exist \"%~dp0files\" type \"%~dp0files\"\r\n\
                     if \"%1\"==\"keep-files\" if exist \"%~dp0blind\" goto old\r\n\
                     if \"%1\"==\"keep-files\" if exist \"%~dp0files\" type \"%~dp0files\"\r\n\
                     if \"%1\"==\"open\" echo opened\r\n\
                     if \"%1\"==\"open\" if exist \"%~dp0cold\" echo cold=1\r\n\
                     if \"%1\"==\"drawn\" if exist \"%~dp0picture\" type \"%~dp0picture\"\r\n\
                     if \"%1\"==\"drawn\" if not exist \"%~dp0picture\" echo drawn\r\n\
                     if \"%1\"==\"pace\" if exist \"%~dp0group\" echo set\r\n\
                     if \"%1\"==\"fire\" type \"%~dp0answer\"\r\n\
                     exit /b 0\r\n\
                     :old\r\n\
                     echo usage: 1>&2\r\n\
                     exit /b 1\r\n",
                ),
            ];
            #[cfg(not(windows))]
            let scripts = [
                (
                    "waydroid",
                    "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$@\" >>\"$d/calls\"\n\
                     case \"$1 $2\" in\n\
                     'session start') rm -f \"$d/down\"\n\
                     [ ! -e \"$d/foreign\" ] || exit 0\n\
                     for i in 1 2 3 4 5 6 7 8 9 10; do\n\
                     if [ -e \"$d/calls\" ] && [ ! -e \"$d/down\" ]; then sleep 1; \
                     elif [ -e \"$d/deaf\" ]; then sleep 1; fi\n\
                     done;;\n\
                     'session stop') : >\"$d/down\";;\n\
                     'prop set') echo \"$4\" >\"$d/$3\";;\n\
                     'prop get') if [ -e \"$d/$3\" ]; then cat \"$d/$3\"; fi;;\n\
                     'app list') echo 'packageName: com.waze'\n\
                     if [ -e \"$d/apps\" ]; then cat \"$d/apps\"; fi;;\n\
                     'status ') [ ! -e \"$d/broken\" ] || exit 1\n\
                     [ -e \"$d/down\" ] || printf 'Session: RUNNING\\nContainer: RUNNING\\n';;\n\
                     esac\nexit 0\n",
                ),
                (
                    "helper",
                    "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$@\" >>\"$d/calls\"\n\
                     [ ! -e \"$d/refuse\" ] || exit 1\n\
                     if [ -e \"$d/old\" ]; then case \"$1 $2\" in\n\
                     drawn*|*' wait') echo usage: >&2; exit 1;;\n\
                     esac; fi\n\
                     case $1 in\n\
                     quiet-bar) [ ! -e \"$d/loud\" ] || exit 1;;\n\
                     android-stop) [ ! -e \"$d/undead\" ] || exit 1;;\n\
                     android-state) if [ -e \"$d/state\" ]; then cat \"$d/state\"; fi;;\n\
                     area) if [ -e \"$d/window\" ]; then cat \"$d/window\"; \
                     else echo session=1920x882; fi;;\n\
                     density) if [ -e \"$d/density\" ]; then cat \"$d/density\"; fi;;\n\
                     redraw) if [ -e \"$d/redraws\" ]; then cat \"$d/redraws\"; fi;;\n\
                     heal-files|look-files) [ ! -e \"$d/blind\" ] || exit 1\n\
                     if [ -e \"$d/files\" ]; then cat \"$d/files\"; fi;;\n\
                     keep-files) [ ! -e \"$d/blind\" ] || { echo usage: >&2; exit 1; }\n\
                     if [ -e \"$d/files\" ]; then cat \"$d/files\"; fi;;\n\
                     open) echo opened; [ ! -e \"$d/cold\" ] || echo cold=1;;\n\
                     drawn) if [ -e \"$d/picture\" ]; then cat \"$d/picture\"; \
                     else echo drawn; fi;;\n\
                     pace) [ ! -e \"$d/group\" ] || echo set;;\n\
                     fire) cat \"$d/answer\";;\n\
                     esac\nexit 0\n",
                ),
            ];
            let dir = tempfile::tempdir().unwrap();
            let [command, helper] = scripts.map(|(n, s)| install_script(dir.path(), n, s));
            let mut cfg = WaydroidConfig {
                enabled: true,
                command,
                ready_timeout_s: 3,
                ..WaydroidConfig::default()
            };
            change(&mut cfg);
            let env = if screen {
                ChildEnv::session(&carlink_core::config::MediaConfig {
                    wayland_display: "wayland-test".into(),
                    xdg_runtime_dir: Some(dir.path().to_owned()),
                    ..Default::default()
                })
            } else {
                ChildEnv::inherit()
            };
            let mut android = Waydroid::new(cfg, env);
            Arc::get_mut(&mut android).unwrap().fake_helper = Some(helper);
            let fakes = Self { dir, android };
            fakes.answer("opened\npid=812\n");
            fakes
        }

        pub(super) fn flag(&self, name: &str) {
            std::fs::write(self.dir.path().join(name), "x").unwrap();
        }

        pub(super) fn unflag(&self, name: &str) {
            std::fs::remove_file(self.dir.path().join(name)).unwrap();
        }

        fn answer(&self, text: &str) {
            std::fs::write(self.dir.path().join("answer"), text).unwrap();
        }

        /// The calls so far that start like this.
        pub(super) fn calls(&self, start: &str) -> Vec<String> {
            let calls = std::fs::read_to_string(self.dir.path().join("calls"));
            let calls = calls.unwrap_or_default();
            let wanted = calls.lines().filter(|l| l.starts_with(start));
            wanted.map(|l| l.trim().to_owned()).collect()
        }
    }

    const LARGEST: Option<(u32, u32)> = Some((1920, 882));

    #[tokio::test]
    async fn another_part_of_the_screen_changes_the_picture_and_not_the_session() {
        let f = Fakes::new();
        assert!(f.android.set_screen((1334, 882), LARGEST));
        let place = f.android.window_place();
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(f.calls("area"), ["area 1186 882 100 80"]);
        assert_eq!(*place.borrow(), Some(AndroidPlace::Left));
        // Home and back: the car says the same again, and nothing happens.
        assert!(!f.android.set_screen((1334, 882), LARGEST));
        f.android.launch("com.spotify.music").await.unwrap();
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(f.calls("area").len(), 1);
        // The driver takes the large part.
        assert!(f.android.set_screen((1920, 882), LARGEST));
        f.android.ensure_ready().await.unwrap();
        // The density stays, or Waze would start anew.
        assert_eq!(
            f.calls("area"),
            ["area 1186 882 100 80", "area 1772 882 100 80"]
        );
        assert_eq!(*place.borrow(), Some(AndroidPlace::Usual));
        // The size is stored only when the session ends: an app is open.
        assert!(f.calls("session").is_empty() && f.calls("prop").is_empty());
        f.android.end_session().await;
        let all = f.calls("");
        let at = |start: &str| all.iter().position(|c| c.starts_with(start)).unwrap();
        assert_eq!(f.calls("prop set").len(), 2);
        assert!(at("prop set") < at("session stop"));
    }

    #[tokio::test]
    async fn android_starts_again_for_its_size_only_before_an_app_is_open() {
        let f = Fakes::new();
        f.flag("down");
        f.android.set_screen((1280, 720), None);
        f.android.ensure_ready().await.unwrap();
        // The first size was not known to Android either.
        assert_eq!(f.calls("session stop").len(), 1);
        f.android.set_screen((1334, 882), LARGEST);
        f.android.ensure_ready().await.unwrap();
        assert_eq!(f.calls("session stop").len(), 2);
        // A smaller one is no reason.
        f.android.set_screen((1280, 720), None);
        f.android.ensure_ready().await.unwrap();
        assert_eq!(f.calls("session stop").len(), 2);
        f.android.launch("com.waze").await.unwrap();
        f.android.set_screen((1920, 1080), None);
        f.android.ensure_ready().await.unwrap();
        assert_eq!(f.calls("session stop").len(), 2);
        // Its window is 882 px high, so the picture is not higher.
        assert_eq!(f.calls("area").last().unwrap(), "area 1772 882 100 80");
    }

    #[tokio::test]
    async fn the_size_of_the_last_drive_does_not_make_the_window_narrow() {
        let f = Fakes::new();
        let store = |name: &str, value: &str| {
            let path = f.dir.path().join(format!("persist.waydroid.{name}"));
            std::fs::write(path, value).unwrap();
        };
        store("width", "1920\n");
        store("height", "882\n");
        f.flag("down");
        // The Pi starts without the car, and the last one showed the small part.
        f.android.set_screen((1334, 882), None);
        f.android.ensure_ready().await.unwrap();
        // The car comes, and later the driver takes the large part.
        assert!(f.android.set_screen((1334, 882), LARGEST));
        f.android.ensure_ready().await.unwrap();
        f.android.launch("com.waze").await.unwrap();
        f.android.set_screen((1920, 882), LARGEST);
        f.android.ensure_ready().await.unwrap();
        // Its window said that it is right: nobody was asked what is stored.
        assert!(f.calls("prop").is_empty());
        assert!(f.calls("session stop").is_empty());
        assert_eq!(
            f.calls("area"),
            ["area 1186 882 100 80", "area 1772 882 100 80"]
        );
        // The owner changes the size himself, and the next start has its own scale.
        f.android.set_zoom(125).await.unwrap();
        assert_eq!(f.calls("area").last().unwrap(), "area 1772 882 125 70");
    }

    #[tokio::test]
    async fn a_window_that_was_right_leaves_nothing_to_store_at_the_end() {
        let f = Fakes::new();
        f.flag("down");
        f.android.set_screen((1920, 882), LARGEST);
        f.android.launch("com.waze").await.unwrap();
        // The car shows the small part, with an app open.
        f.android.set_screen((1334, 882), LARGEST);
        f.android.ensure_ready().await.unwrap();
        assert_eq!(f.android.lock().store_at_end, None);
        // An Android that is lost would let a question wait.
        f.android.end_session().await;
        assert!(f.calls("prop").is_empty());
        assert_eq!(f.calls("session stop").len(), 1);
    }

    #[tokio::test]
    async fn a_wider_window_stays_when_it_has_a_place() {
        let f = Fakes::new();
        let store = |value: &str| {
            for (name, value) in [("width", value), ("height", "882")] {
                let path = f.dir.path().join(format!("persist.waydroid.{name}"));
                std::fs::write(path, value).unwrap();
            }
        };
        store("1920");
        f.android.set_screen((1280, 720), LARGEST);
        // The car itself says so now, as on a bench with the small size.
        f.android.set_screen((1334, 882), None);
        assert_eq!(f.android.store_size((1334, 882)).await, Some(false));
        assert!(f.calls("prop set").is_empty());
        // For this one there is no place beside the side bar.
        assert_eq!(f.android.store_size((1600, 882)).await, Some(false));
        assert_eq!(
            f.calls("prop set"),
            ["prop set persist.waydroid.width 1600"]
        );
    }

    #[tokio::test]
    async fn a_window_that_is_too_small_keeps_the_picture_whole() {
        let f = Fakes::new();
        let window = |text: &str| std::fs::write(f.dir.path().join("window"), text).unwrap();
        window("session=1334x882\n");
        for (name, value) in [("width", "1334\n"), ("height", "882\n")] {
            let path = f.dir.path().join(format!("persist.waydroid.{name}"));
            std::fs::write(path, value).unwrap();
        }
        f.flag("down");
        f.android.set_screen((1334, 882), None);
        f.android.launch("com.waze").await.unwrap();
        let place = f.android.window_place();
        // An app is open: the session stays, and Android does not draw outside of it.
        f.android.set_screen((1920, 882), LARGEST);
        let stops = f.calls("session stop").len();
        f.android.ensure_ready().await.unwrap();
        assert_eq!(f.calls("area").last().unwrap(), "area 1186 882 100 80");
        assert_eq!(*place.borrow(), Some(AndroidPlace::Usual));
        assert_eq!(f.calls("session stop").len(), stops);
        // The next start has the whole width.
        let width = f.dir.path().join("persist.waydroid.width");
        let stored = || std::fs::read_to_string(&width).unwrap().trim().to_owned();
        assert_eq!(stored(), "1334");
        f.android.end_session().await;
        assert_eq!(stored(), "1920");
    }

    #[tokio::test]
    async fn a_session_that_is_too_small_starts_again_once_while_nothing_is_open() {
        let f = Fakes::new();
        let store = |name: &str, value: &str| {
            std::fs::write(f.dir.path().join(name), value).unwrap();
        };
        store("persist.waydroid.width", "1920\n");
        store("persist.waydroid.height", "882\n");
        store("window", "session=1334x882\n");
        f.flag("down");
        f.android.set_screen((1920, 882), LARGEST);
        f.android.ensure_ready().await.unwrap();
        f.android.ensure_ready().await.unwrap();
        assert_eq!(f.calls("session stop").len(), 1);
    }

    #[tokio::test]
    async fn a_session_that_ran_before_the_daemon_is_not_ended_for_its_size() {
        let f = Fakes::new();
        f.flag("foreign");
        f.flag("broken");
        f.android.set_screen((1334, 882), LARGEST);
        // Its state cannot be read at first, so the daemon tries to start one.
        assert!(f.android.ensure_ready().await.is_err());
        assert!(!f.calls("session start").is_empty());
        f.unflag("broken");
        f.android.ensure_ready().await.unwrap();
        assert!(f.calls("session stop").is_empty());
        assert_eq!(f.calls("area").len(), 1);
    }

    #[tokio::test]
    async fn a_state_that_cannot_be_read_ends_nothing() {
        let f = Fakes::new();
        f.android.launch("com.waze").await.unwrap();
        f.flag("broken");
        assert!(f.android.refresh().await);
        f.android.launch("com.waze").await.unwrap();
        // A daemon that has just started knows even less, and still leaves it.
        let fresh = Fakes::new();
        fresh.flag("broken");
        assert!(fresh.android.ensure_ready().await.is_err());
        for f in [&f, &fresh] {
            assert!(f.calls("session stop").is_empty());
        }
        // One that is really not there is seen.
        f.unflag("broken");
        f.flag("down");
        assert!(!f.android.refresh().await);
    }

    #[tokio::test]
    async fn a_destination_is_opened_or_on_its_way_or_refused() {
        let f = Fakes::new();
        let fire = || f.android.send_link(NavApp::Waze, "waze://?ll=1.5,2.5");
        assert_eq!(fire().await.unwrap(), Fired::Opened);
        assert_eq!(f.android.lock().waze_pid, Some(812));
        f.answer("opening\npid=\nended=2026-01-02 10:11:12 pid=812 reason=4 (CRASH)\n");
        assert_eq!(fire().await.unwrap(), Fired::Opening);
        assert_eq!(f.android.lock().waze_pid, None);
        f.flag("refuse");
        assert!(matches!(fire().await, Err(ServiceError::Backend(_))));
        assert_eq!(f.calls("fire").len(), 3);
    }

    #[tokio::test]
    async fn the_zoom_and_the_kept_apps_are_set_once() {
        let f = Fakes::new();
        f.android.set_screen((1334, 882), LARGEST);
        // Before Android runs it is only remembered.
        f.android.set_zoom(125).await.unwrap();
        f.android.keep_apps().await;
        assert!(f.calls("").is_empty());
        f.android.ensure_ready().await.unwrap();
        f.android.set_zoom(125).await.unwrap();
        assert_eq!(f.calls("area"), ["area 1186 882 125 80"]);
        f.android.set_zoom(100).await.unwrap();
        assert_eq!(f.calls("area").len(), 2);
        f.flag("refuse");
        assert!(f.android.set_zoom(150).await.is_err());
        f.android.keep_apps().await;
        f.unflag("refuse");
        f.android.keep_apps().await;
        f.android.keep_apps().await;
        assert_eq!(f.calls("keep").len(), 2);
    }

    #[tokio::test]
    async fn android_is_told_the_colours_once_for_each_start() {
        let f = Fakes::new();
        assert!(!f.android.needs_night(true), "it does not run");
        f.flag("down");
        f.android.ensure_ready().await.unwrap();
        assert!(f.android.needs_night(true));
        f.flag("refuse");
        assert!(!f.android.tell_night(true).await);
        assert!(f.android.needs_night(true));
        f.unflag("refuse");
        assert!(f.android.tell_night(true).await);
        assert!(!f.android.needs_night(true) && f.android.needs_night(false));
        assert!(f.android.tell_night(false).await);
        assert_eq!(f.calls("night"), ["night yes", "night yes", "night no"]);
        // A new Android knows nothing of it.
        f.android.end_session().await;
        f.android.ensure_ready().await.unwrap();
        assert!(f.android.needs_night(false));
    }

    #[test]
    fn android_has_the_colours_of_the_screen() {
        let android = Waydroid::new(WaydroidConfig::default(), ChildEnv::inherit());
        let mut night = android.night();
        android.set_theme(carlink_core::Config::default().shell.theme);
        assert_eq!(*night.borrow(), Some(true), "dark by default");
        android.set_theme(ThemeMode::Auto);
        assert_eq!(*night.borrow(), None, "the car has not said it yet");
        android.set_car_night(true);
        assert_eq!(*night.borrow_and_update(), Some(true));
        android.set_car_night(true);
        assert!(!night.has_changed().unwrap());
        android.set_car_night(false);
        assert_eq!(*night.borrow_and_update(), Some(false));
        android.set_theme(ThemeMode::Dark);
        assert_eq!(*night.borrow_and_update(), Some(true));
        // The owner's choice stands, whatever the car says.
        android.set_car_night(true);
        android.set_car_night(false);
        assert!(!night.has_changed().unwrap());
        android.set_theme(ThemeMode::Auto);
        assert_eq!(*night.borrow(), Some(false));
    }

    #[tokio::test]
    async fn an_app_may_have_run_unless_android_is_new() {
        let ran = |f: &Fakes| [NavApp::Waze, NavApp::GoogleMaps].map(|a| f.android.may_have_run(a));
        // It ran before the daemon did, with whatever is in it.
        let f = Fakes::new();
        f.android.ensure_ready().await.unwrap();
        assert_eq!(ran(&f), [true, true]);
        // Started because its state could not be read: it may run all the same.
        let f = Fakes::new();
        f.flag("broken");
        f.android.ensure_ready().await.unwrap_err();
        assert_eq!(ran(&f), [true, true]);
        let f = Fakes::new();
        f.flag("down");
        f.android.ensure_ready().await.unwrap();
        assert_eq!(ran(&f), [false, false]);
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(ran(&f), [true, false]);
        f.android.end_session().await;
        f.android.ensure_ready().await.unwrap();
        assert_eq!(ran(&f), [false, false]);
    }

    #[tokio::test]
    async fn a_size_that_was_not_taken_comes_before_the_next_app() {
        let f = Fakes::new();
        f.android.set_screen((1334, 882), LARGEST);
        f.android.ensure_ready().await.unwrap();
        let lose = || f.android.lock().applied = None;
        lose();
        f.android.launch("com.waze").await.unwrap();
        lose();
        let link = f.android.send_link(NavApp::Waze, "waze://?ll=1.5,2.5");
        link.await.unwrap();
        let calls = [f.calls("area"), f.calls("open"), f.calls("fire")];
        assert_eq!(calls.map(|c| c.len()), [3, 1, 1]);
    }

    #[test]
    fn the_size_of_the_window_is_read() {
        assert_eq!(parse_session("session=1920x882\n"), Some((1920, 882)));
        for bad in ["", "session=", "session=x", "1920x882"] {
            assert_eq!(parse_session(bad), None);
        }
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
