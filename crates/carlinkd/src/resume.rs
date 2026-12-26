//! Goes on where the last drive stopped (`general.pick_up`).
//!
//! The car cuts the power without warning, so nothing can be saved at the end.
//! Instead a small file (`<data_dir>/last_drive.json`) follows what goes on:
//! the app in front, the music and the active route.
//! After the next start the app comes back, Waze is started
//! behind the screen, and one card asks about the route.
//!
//! The last song in the built-in Spotify player goes on after each start of the car
//! (`general.play_at_start`), also when it was paused. It waits for the internet, and
//! only another wish for music stops it. The Spotify app in Android is never started.
//!
//! What the driver does always comes first: after the first touch no app
//! opens, starts or covers anything any more. Only the tap that answers the card
//! does not count. Nothing here is waited for by the car's connection or its
//! first picture.
//!
//! The file says where the driver was going. Its content is never logged.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use carlink_apps::DestinationRouter;
use carlink_apps::focus::Wishes;
use carlink_apps::waydroid::{AndroidHost, AndroidMusic};
use carlink_core::apps::{AssistantPhase, PickUp};
use carlink_core::fsutil::{self, read_optional, write_atomic_private};
use carlink_core::time::unix_ms;
use carlink_core::{
    AppId, AppLauncher, CallStatus, CoreEvent, Destination, EventBus, MusicPlayer, NavApp,
    NowPlaying, ServiceError, Shutdown, Stamp, VehicleBus,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};
use tokio::time::{Instant, MissedTickBehavior, sleep, sleep_until};

use crate::hub::{Hub, Snapshot};
use crate::settings::Settings;

/// A file of another version is not read.
const VERSION: u32 = 1;

/// The Spotify app in Android.
const SPOTIFY: &str = "com.spotify.music";

/// How often the state is looked at. It is written far less often.
const LOOK: Duration = Duration::from_secs(1);

/// Shortest time between two writes.
const WRITE_GAP: Duration = Duration::from_secs(3);

/// How often the file is written when only the position in the song moved.
const POSITION_EVERY: Duration = Duration::from_secs(30);

/// How often it is written when a route goes on and nothing else changes: its
/// age counts from the last time.
const ROUTE_EVERY: Duration = Duration::from_secs(60);

/// Music counts as stopped after this long. When the car goes off, what we see
/// for a moment before the power is gone is not what the driver wanted.
const STOPPED_FOR: Duration = Duration::from_secs(3);

/// After a call or the assistant the music is left out for this long: it needs
/// a moment to go on.
const AFTER_TALK: Duration = Duration::from_secs(5);

/// Android is asked for its music no more often than this, and this often while
/// the sound goes on and our own player does not explain it. Each question costs
/// the Pi about a second of work.
const ASK_GAP: Duration = Duration::from_secs(10);
const ASK_EVERY: Duration = Duration::from_secs(60);

/// How long after the first picture our own screens come back.
const FRONT_AFTER: Duration = Duration::from_secs(2);

/// ... the last song goes on.
const MUSIC_AFTER: Duration = Duration::from_secs(5);

/// ... Android gets work. Its start takes much of the Pi.
const ANDROID_AFTER: Duration = Duration::from_secs(10);

/// ... the route is asked about.
const CARD_AFTER: Duration = Duration::from_secs(12);

/// ... an app still comes to the front by itself.
const FRONT_UNTIL: Duration = Duration::from_secs(120);

/// Pause before an app is tried again.
const SETTLE: Duration = Duration::from_secs(5);

/// Pause between two tries to start the last song, at first and later. The internet
/// can come long after the car.
const MUSIC_RETRY: Duration = Duration::from_secs(3);
const MUSIC_RETRY_LATER: Duration = Duration::from_secs(10);
const SOON: Duration = Duration::from_secs(90);

/// Spotify answered and did not play it this often: then it is left until the player
/// has another connection.
const REFUSALS: u32 = 3;

/// A connection that is still there this long after the song began was a good one. It
/// takes the player a while to notice a dead one.
const PROVEN: Duration = Duration::from_secs(180);

/// The car was off when it shows no picture for this long. The guard of the players
/// in `carlink-apps` goes on by itself after a shorter gap.
const CAR_AWAY: Duration = Duration::from_secs(120);

/// How long the right time is waited for: from the car's GPS or the network.
const CLOCK_UNTIL: Duration = Duration::from_secs(180);

/// A route older than this is not asked about, ms.
const ROUTE_AGE_MS: u64 = 2 * 3_600_000;

/// After "Continue" the route is kept until it runs, but no longer than this.
/// Android may still have to start.
const ROUTE_KEPT: Duration = Duration::from_secs(180);

/// How long a touch may be the answer to the card before it counts as another.
const ANSWERS: Duration = Duration::from_secs(2);

/// After this many starts in a row that broke off, the apps are left out once. One
/// alone was perhaps only the engine that was started.
const BREAKS: u32 = 2;

/// Two clocks that are right may differ by this much, ms.
const CLOCK_SLACK_MS: u64 = 60_000;

/// An app that came back is trusted after running well for this long. What is too
/// much for the Pi shows while an app starts; a short drive must not count as that.
const HEALTHY: Duration = Duration::from_secs(20);

/// systemd makes this file once the network has set the clock.
const CLOCK_IS_SET: &str = "/run/systemd/timesync/synchronized";

/// Where the music came from.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Player {
    /// The player in this process.
    Spotify,
    /// The Spotify app in Android.
    SpotifyApp,
    YouTube,
    /// The phone, over Bluetooth.
    Phone,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Music {
    player: Player,
    /// What played, as far as it is known. The app in Android does not say.
    #[serde(flatten)]
    item: Item,
    playing: bool,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Item {
    uri: Option<String>,
    context_uri: Option<String>,
    position_ms: u64,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Route {
    app: NavApp,
    destination: Destination,
    /// When it was last active; `None` while the time was not known.
    at_unix_ms: Option<u64>,
}

/// The file. It has no `Debug`, so that it cannot get into the log.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    version: u32,
    /// `None` while the time was not known.
    saved_unix_ms: Option<u64>,
    /// The start of the Pi it is from.
    boot: Option<String>,
    front: AppId,
    music: Option<Music>,
    /// The last song in the player of this process, whoever played after it.
    song: Option<Item>,
    route: Option<Route>,
    /// Apps that are being brought back. What is still here at the next start
    /// did not survive that.
    trying: Vec<AppId>,
    /// How many starts in a row broke off that way.
    breaks: u32,
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            version: VERSION,
            saved_unix_ms: None,
            boot: None,
            front: AppId::Home,
            music: None,
            song: None,
            route: None,
            trying: Vec::new(),
            breaks: 0,
        }
    }
}

impl Saved {
    /// What is in the file; nothing when it is damaged or from another version.
    fn read(bytes: &[u8]) -> Option<Self> {
        let mut saved: Self = serde_json::from_slice(bytes).ok()?;
        if saved.version != VERSION {
            return None;
        }
        saved.route = saved.route.filter(|r| r.destination.validate().is_ok());
        // An older version kept only the last player.
        if saved.song.is_none()
            && let Some(music) = &saved.music
            && music.item.uri.is_some()
        {
            saved.song = Some(music.item.clone());
        }
        Some(saved)
    }

    /// Without what moves by itself.
    fn still(&self) -> Self {
        let mut still = self.clone();
        still.saved_unix_ms = None;
        if let Some(music) = &mut still.music {
            music.item.position_ms = 0;
        }
        if let Some(song) = &mut still.song {
            song.position_ms = 0;
        }
        if let Some(route) = &mut still.route {
            route.at_unix_ms = None;
        }
        still
    }

    /// Whether this is worth a write, `since` the last one.
    fn is_due(&self, written: &Self, since: Duration) -> bool {
        if since < WRITE_GAP || self == written {
            return false;
        }
        let position = |s: &Self| s.song.as_ref().map(|song| song.position_ms);
        let at = |s: &Self| s.route.as_ref().and_then(|r| r.at_unix_ms);
        self.still() != written.still()
            || (since >= POSITION_EVERY && position(self) != position(written))
            || (since >= ROUTE_EVERY && at(self) != at(written))
    }
}

/// The file and what it holds. One lock for both, so that an older state never
/// replaces a newer one.
struct Store {
    path: PathBuf,
    inner: Mutex<Inner>,
}

struct Inner {
    now: Saved,
    written: Saved,
    at: Option<Instant>,
}

impl Store {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            inner: Mutex::new(Inner {
                now: Saved::default(),
                written: Saved::default(),
                at: None,
            }),
        }
    }

    async fn load(&self) -> Saved {
        let path = self.path.clone();
        let read = tokio::task::spawn_blocking(move || read_optional(&path)).await;
        let saved = match read {
            Ok(Ok(Some(bytes))) => Saved::read(&bytes).unwrap_or_else(|| {
                tracing::warn!("the state of the last drive is not usable; a normal start");
                Saved::default()
            }),
            Ok(Ok(None)) => Saved::default(),
            Ok(Err(_)) | Err(_) => {
                tracing::warn!("the state of the last drive is not readable; a normal start");
                Saved::default()
            }
        };
        let mut inner = self.inner.lock().await;
        inner.now = saved.clone();
        inner.written = saved.clone();
        saved
    }

    async fn write(&self, inner: &mut Inner) {
        inner.at = Some(Instant::now());
        // A failed write is tried again with the next change, not every second.
        inner.written = inner.now.clone();
        let (path, saved) = (self.path.clone(), inner.now.clone());
        let written = tokio::task::spawn_blocking(move || {
            let bytes = serde_json::to_vec(&saved).ok()?;
            write_atomic_private(&path, &bytes).ok()
        });
        if !matches!(written.await, Ok(Some(()))) {
            tracing::warn!("the state of this drive was not saved");
        }
    }

    /// Changes the state; it is written when it is worth it.
    async fn update(&self, change: impl FnOnce(&mut Saved)) {
        let mut inner = self.inner.lock().await;
        change(&mut inner.now);
        let since = inner.at.map_or(Duration::MAX, |at| at.elapsed());
        if inner.now.is_due(&inner.written, since) {
            self.write(&mut inner).await;
        }
    }

    /// Changes the state and has it on the card before this returns.
    async fn change(&self, change: impl FnOnce(&mut Saved)) {
        let mut inner = self.inner.lock().await;
        change(&mut inner.now);
        if inner.now != inner.written {
            self.write(&mut inner).await;
        }
    }

    /// Nothing is kept while this is turned off.
    async fn forget(&self) {
        let mut inner = self.inner.lock().await;
        inner.now = Saved::default();
        inner.written = Saved::default();
        inner.at = None;
        let path = self.path.clone();
        let _ = tokio::task::spawn_blocking(move || fsutil::remove(&path)).await;
    }
}

/// What the car tells.
pub trait Car: Send + Sync {
    /// It shows our picture.
    fn streams(&self) -> bool;
    /// How often the driver touched or pressed something since the start.
    fn uses(&self) -> u64;
    /// It plays its own sound.
    fn audio_is_cars(&self) -> bool;
}

impl Car for carlink_airplay::CarPlayHandle {
    fn streams(&self) -> bool {
        self.is_streaming()
    }
    fn uses(&self) -> u64 {
        self.uses()
    }
    fn audio_is_cars(&self) -> bool {
        self.audio_is_cars()
    }
}

/// Asks about a route on the screen.
#[async_trait]
pub trait Routes: Send + Sync {
    /// `false` when there was nothing to ask.
    async fn offer(&self, destination: Destination, app: NavApp) -> bool;
    /// A destination is on its way to its app.
    fn is_under_way(&self) -> bool;
}

#[async_trait]
impl Routes for DestinationRouter {
    async fn offer(&self, destination: Destination, app: NavApp) -> bool {
        self.offer_again(destination, app).await
    }
    fn is_under_way(&self) -> bool {
        self.is_under_way()
    }
}

/// The time, while it is known to be right.
pub trait Clock: Send + Sync {
    /// Ms since the Unix epoch.
    fn now(&self) -> Option<u64>;
}

/// The Pi has no battery for its clock. After a start it goes on from the time
/// of the last stop, which looks right and is not. Only the time of the car's
/// GPS and a clock that the network has set count.
pub struct CarClock {
    vehicle: VehicleBus,
    set: PathBuf,
    max_age_ms: u64,
    /// The last time that was right, and when that was.
    known: StdMutex<Option<(Instant, u64)>>,
}

impl CarClock {
    pub fn new(vehicle: VehicleBus, max_age_ms: u64) -> Self {
        Self {
            vehicle,
            set: PathBuf::from(CLOCK_IS_SET),
            max_age_ms,
            known: StdMutex::new(None),
        }
    }
}

impl Clock for CarClock {
    fn now(&self) -> Option<u64> {
        let stamp = Stamp::now();
        let gps = self.vehicle.read(|v| {
            let utc = v.utc_unix_ms.as_ref()?;
            let fresh = utc.is_fresh(stamp, self.max_age_ms);
            fresh.then(|| utc.value.saturating_add(utc.at.age_ms(stamp)))
        });
        let gps = gps.filter(|ms| carlink_vehicle::clock::is_plausible(*ms));
        let right = gps.or_else(|| self.set.exists().then(unix_ms));
        let mut known = lock(&self.known);
        if let Some(ms) = right {
            *known = Some((Instant::now(), ms));
        }
        known.map(|(at, ms)| ms.saturating_add(at.elapsed().as_millis() as u64))
    }
}

/// The Pi's present start; `None` where that is not known.
pub fn boot_id() -> Option<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(id.trim().to_owned()).filter(|id| !id.is_empty())
}

/// What this uses.
pub struct Deps {
    pub hub: Arc<Hub>,
    pub events: EventBus,
    pub settings: Arc<Settings>,
    pub launcher: Arc<dyn AppLauncher>,
    pub music: Arc<dyn MusicPlayer>,
    pub android: Arc<dyn AndroidHost>,
    pub routes: Arc<dyn Routes>,
    pub car: Arc<dyn Car>,
    pub clock: Arc<dyn Clock>,
    /// Something is heard on the way to the car's media sound.
    pub sounds: Arc<AtomicBool>,
    /// Changes when the driver chooses who plays.
    pub wishes: Wishes,
    pub boot: Option<String>,
}

/// Who has the screen.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hands {
    /// Nobody but us.
    Free,
    /// A finger came down while the card was there. It may answer the card.
    Unsure,
    /// The driver.
    Taken,
}

/// See the module documentation.
pub struct Resume {
    d: Deps,
    store: Store,
    /// Only the first run brings anything back.
    began: AtomicBool,
    /// The app is back, or will not come.
    hands_off: AtomicBool,
    /// The route was asked about, or will not be.
    asked: AtomicBool,
    /// Left out at this start. What was saved about them is kept for the next.
    skipped: StdMutex<Vec<AppId>>,
    /// Since when [`Hands::Unsure`].
    unsure: StdMutex<Option<Instant>>,
    android_music: watch::Sender<AndroidMusic>,
}

impl Resume {
    pub fn new(d: Deps) -> Arc<Self> {
        let path = d
            .settings
            .current()
            .general
            .data_dir
            .join("last_drive.json");
        Arc::new(Self {
            d,
            store: Store::new(path),
            began: AtomicBool::new(false),
            hands_off: AtomicBool::new(false),
            asked: AtomicBool::new(false),
            skipped: StdMutex::default(),
            unsure: StdMutex::default(),
            android_music: watch::Sender::new(AndroidMusic::Nothing),
        })
    }

    /// Brings the last drive back and follows this one, until shutdown.
    pub async fn run(self: Arc<Self>, mut stop: Shutdown) {
        let first = !self.began.swap(true, Ordering::SeqCst);
        let last = if first && self.keeps() {
            Some(self.store.load().await)
        } else {
            None
        };
        let music = self.play_at_each_start(last.clone());
        let back = async {
            if let Some(last) = last.filter(|_| self.is_on()) {
                self.bring_back(last).await;
            }
            self.hands_off.store(true, Ordering::SeqCst);
            self.asked.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = stop.wait() => {}
            _ = async { tokio::join!(back, music, self.follow(), self.ask_android()) } => {}
        }
        if self.keeps() {
            // A regular stop: nothing crashed.
            self.store.change(Saved::went_well).await;
        }
    }

    fn is_on(&self) -> bool {
        self.d.settings.current().general.pick_up
    }

    fn music_at_start(&self) -> bool {
        self.d.settings.current().general.play_at_start
    }

    /// Something of this drive is needed after the next start.
    fn keeps(&self) -> bool {
        self.is_on() || self.music_at_start()
    }

    fn has_android(&self) -> bool {
        self.d.settings.current().apps.waydroid.enabled
    }

    fn front(&self) -> AppId {
        self.d.hub.read(Snapshot::front)
    }

    fn hands(&self) -> Hands {
        let uses = self.d.car.uses();
        let (asks, answered) = self
            .d
            .hub
            .read(|s| (s.asks_to_continue(), s.continued.is_some()));
        if uses == 0 || (uses == 1 && answered) {
            return Hands::Free;
        }
        if uses == 1 && asks {
            let mut unsure = lock(&self.unsure);
            if unsure.get_or_insert_with(Instant::now).elapsed() < ANSWERS {
                return Hands::Unsure;
            }
        }
        Hands::Taken
    }

    /// The driver has the screen. Waits when that is about to turn out.
    async fn is_taken(&self) -> bool {
        while self.hands() == Hands::Unsure {
            sleep(Duration::from_millis(100)).await;
        }
        self.hands() == Hands::Taken
    }

    /// The route of the last drive goes on, or another destination is on its way.
    fn is_leaving(&self) -> bool {
        let nav = |s: &Snapshot| s.nav.navigating || s.continued == Some(true);
        self.d.routes.is_under_way() || self.d.hub.read(nav)
    }

    // ----- following this drive -----

    async fn follow(&self) {
        let mut tick = tokio::time::interval(LOOK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut ear = Ear::default();
        let mut was_on = true;
        loop {
            tick.tick().await;
            let (on, keeps) = (self.is_on(), self.keeps());
            if !keeps {
                if was_on {
                    self.store.forget().await;
                }
                was_on = false;
                continue;
            }
            was_on = true;
            let seen = self.d.hub.read(Seen::of);
            // With the car gone, what ends now ends because of that.
            if !self.d.car.streams() {
                ear.disturbed();
                continue;
            }
            let taken = self.hands() == Hands::Taken;
            let skipped = lock(&self.skipped).clone();
            // What was left out is offered at the next start.
            let hands_off = taken || (skipped.is_empty() && self.hands_off.load(Ordering::SeqCst));
            let asked = self.asked.load(Ordering::SeqCst);
            let sounds = self.d.sounds.load(Ordering::SeqCst);
            let android = *self.android_music.borrow();
            let clock = self.d.clock.now();
            let boot = self.d.boot.clone();
            self.store
                .update(|saved| {
                    ear.hear(&seen, sounds, android, saved);
                    if !on {
                        // Only the music is kept, not where the driver goes.
                        (saved.front, saved.route) = (AppId::Home, None);
                    } else if hands_off {
                        saved.see_front(&seen.front);
                    }
                    match seen.route.filter(|_| on) {
                        Some((app, destination)) => {
                            saved.route = Some(Route {
                                app,
                                destination,
                                at_unix_ms: clock,
                            });
                        }
                        None if asked => saved.route = None,
                        // The old one is still asked about. It keeps its age.
                        None => {}
                    }
                    saved.boot = boot;
                    saved.saved_unix_ms = clock;
                })
                .await;
        }
    }

    /// Finds out whether it is the Spotify app that is heard. Android is asked
    /// only when the sound starts, and now and then while it goes on. While our own
    /// player plays, it is asked again only when another app came to the front.
    async fn ask_android(&self) {
        let mut asked: Option<Instant> = None;
        let mut asked_in = AppId::Home;
        let mut heard = false;
        loop {
            sleep(LOOK).await;
            let sounds = self.d.sounds.load(Ordering::SeqCst);
            let started = sounds && !heard;
            if !sounds {
                heard = false;
                self.android_music.send_replace(AndroidMusic::Nothing);
                continue;
            }
            let every = if started { ASK_GAP } else { ASK_EVERY };
            let (other, own, front) = self.d.hub.read(|s| {
                (
                    s.phone.as_ref().is_some_and(|p| p.playing)
                        || s.video.open && s.video.is_heard(),
                    s.local.as_ref().is_some_and(|n| n.playing),
                    s.front(),
                )
            });
            if asked.is_some_and(|at| at.elapsed() < every)
                || (own && heard && front == asked_in)
                || other
                || !self.keeps()
                || !self.has_android()
                || !self.d.car.streams()
                || !self.d.android.is_ready().await
            {
                continue;
            }
            (heard, asked, asked_in) = (true, Some(Instant::now()), front);
            match self.d.android.music().await {
                Ok(music) => {
                    self.android_music.send_replace(music);
                }
                Err(e) => tracing::debug!(kind = e.kind(), "Android did not tell its music"),
            }
        }
    }

    // ----- bringing the last one back -----

    async fn bring_back(&self, last: Saved) {
        // The daemon started again and the Pi did not: Android still runs.
        let same_boot = last.boot.is_some() && last.boot == self.d.boot;
        let mut skip = Vec::new();
        if !last.trying.is_empty() {
            let breaks = last.breaks + 1;
            if breaks >= BREAKS {
                skip.clone_from(&last.trying);
                tracing::warn!(apps = ?skip, "left out this time: the last starts with them broke off");
            }
            // The card about the route starts nothing by itself. It always comes.
            lock(&self.skipped).clone_from(&skip);
            self.store
                .change(|s| {
                    s.trying.clear();
                    s.breaks = if skip.is_empty() { breaks } else { 0 };
                })
                .await;
        } else if last.breaks > 0 {
            // The last start did not break off: they are no longer in a row.
            self.store.change(|s| s.breaks = 0).await;
        }
        while !self.d.car.streams() {
            sleep(Duration::from_millis(250)).await;
        }
        let start = Instant::now();
        let hands = async {
            self.bring_apps(&last.front, &skip, same_boot, start).await;
            self.hands_off.store(true, Ordering::SeqCst);
            self.trust_when_healthy().await;
        };
        let route = async {
            let route = last.route.filter(|_| !same_boot);
            if let Some(route) = route {
                self.ask_about(route, start).await;
            }
            self.asked.store(true, Ordering::SeqCst);
        };
        tokio::join!(hands, route);
    }

    /// Brings the app of the last drive to the front. Behind our own screens Waze
    /// is started too. The Spotify app in Android is never started: the built-in
    /// player takes its place.
    ///
    /// All of Android has one window: what is opened last is what it shows. So
    /// nothing is started behind an app of Android.
    async fn bring_apps(&self, front: &AppId, skip: &[AppId], same_boot: bool, start: Instant) {
        let front = match front {
            front if skip.contains(front) => &AppId::Home,
            AppId::Android(package) if package == SPOTIFY => &AppId::Spotify,
            front => front,
        };
        sleep_until(start + FRONT_AFTER).await;
        if front.is_shell_screen() && *front != AppId::Home && self.still_home().await {
            self.open(front).await;
        }
        sleep_until(start + ANDROID_AFTER).await;
        let video = self.d.hub.read(Snapshot::gates).1;
        if *front == AppId::YouTube && video && self.still_home().await {
            self.mark(front).await;
            if !self.open(front).await {
                self.unmark(front).await;
            }
        }
        if !self.has_android() {
            return;
        }
        let Some(name) = package_of(front) else {
            let waze = AppId::Waze;
            // It would cover what the driver looks at.
            let covers =
                self.is_taken().await || self.is_leaving() || !self.front().is_shell_screen();
            if !same_boot && !skip.contains(&waze) && !covers {
                self.start_app(&waze, NavApp::Waze.package(), None).await;
            }
            return;
        };
        while start.elapsed() < FRONT_UNTIL && self.still_home().await && !self.is_leaving() {
            match self.start_app(front, name, Some(start)).await {
                Start::Runs => {
                    // Later the screen would change under the driver's eyes.
                    let soon = start.elapsed() < FRONT_UNTIL;
                    if soon && self.still_home().await && !self.is_leaving() {
                        self.open(front).await;
                    }
                    return;
                }
                Start::Refused => return,
                Start::Later => sleep(SETTLE).await,
            }
        }
    }

    /// The driver has not touched anything, and nothing else came to the front.
    async fn still_home(&self) -> bool {
        !self.is_taken().await && self.d.car.streams() && self.front() == AppId::Home
    }

    async fn open(&self, app: &AppId) -> bool {
        match self.d.launcher.launch(app.clone()).await {
            Ok(()) => true,
            Err(e) => {
                tracing::info!(
                    ?app,
                    kind = e.kind(),
                    "the app of the last drive did not open"
                );
                false
            }
        }
    }

    /// Nobody waits for the app of the last drive any more.
    async fn front_is_off(&self, start: Instant) {
        while start.elapsed() < FRONT_UNTIL && self.still_home().await && !self.is_leaving() {
            sleep(Duration::from_millis(250)).await;
        }
    }

    /// Starts an Android app. Our own screens stay above it, and do not speak of it.
    /// Only for the one that comes to the `front` when it is there the car screen has
    /// its opening picture, for as long as that is still so.
    async fn start_app(&self, app: &AppId, package: &str, front: Option<Instant>) -> Start {
        let shown = async {
            let start = front?;
            tokio::select! {
                started = self.d.android.launch(package) => Some(started),
                () = self.front_is_off(start) => None,
            }
        };
        let started = async {
            match shown.await {
                Some(started) => started,
                // Under an app of Android, or a route, it would come over that.
                None if front.is_some()
                    && (self.is_leaving() || !self.front().is_shell_screen()) =>
                {
                    Err(ServiceError::denied("something else is in front"))
                }
                None => self.d.android.launch_behind(package).await,
            }
        };
        // While Android itself starts, a start that breaks off says nothing about the
        // app: the engine was perhaps only turned off again.
        let mark = async {
            while !self.d.android.is_ready().await {
                sleep(Duration::from_millis(250)).await;
            }
            self.mark(app).await;
            std::future::pending::<()>().await;
        };
        let started = tokio::select! {
            biased;
            () = mark => return Start::Later,
            started = started => started,
        };
        if started.is_ok() {
            self.mark(app).await;
        }
        self.give_back_front(package).await;
        if let Err(e) = started {
            // It was only refused. That is no crash.
            tracing::info!(?app, kind = e.kind(), "not started for this drive");
            self.unmark(app).await;
            return match e {
                ServiceError::NotFound(_) | ServiceError::NotSupported(_) => Start::Refused,
                _ => Start::Later,
            };
        }
        tracing::info!(?app, "ready behind the screen");
        Start::Runs
    }

    /// The driver may have opened an app while `started` was on its way, and
    /// then `started` covers it now.
    async fn give_back_front(&self, started: &str) {
        let front = self.front();
        if front.is_shell_screen() {
            return;
        }
        if let Some(package) = package_of(&front).filter(|p| *p != started) {
            let _ = self.d.android.launch_behind(package).await;
        }
        if self.front() == front {
            self.d.events.publish(CoreEvent::Foreground(front));
        }
    }

    async fn mark(&self, app: &AppId) {
        self.store
            .change(|s| {
                if !s.trying.contains(app) {
                    s.trying.push(app.clone());
                }
            })
            .await;
    }

    async fn unmark(&self, app: &AppId) {
        self.store.change(|s| s.trying.retain(|a| a != app)).await;
    }

    /// What came back and runs well may come back next time as well.
    async fn trust_when_healthy(&self) {
        const STEP: Duration = Duration::from_secs(5);
        let mut well = Duration::ZERO;
        while well < HEALTHY {
            sleep(STEP).await;
            let android = !self.has_android() || self.d.android.is_ready().await;
            well = if android && self.d.car.streams() {
                well + STEP
            } else {
                Duration::ZERO
            };
        }
        self.store.change(Saved::went_well).await;
    }

    /// Our sound would not disturb anybody, and the car takes it.
    fn may_sound(&self) -> bool {
        let quiet = self.d.hub.read(|s| {
            !Seen::of(s).talks
                && s.phone.is_none()
                && !s.now.as_ref().is_some_and(|n| n.playing)
                && !s.video.is_heard()
        });
        quiet
            && !self.d.sounds.load(Ordering::SeqCst)
            && self.d.car.streams()
            && !self.d.car.audio_is_cars()
    }

    /// Plays the last song after each start of the car. The Pi may have started with
    /// it, or stayed on in between. `last` is what the first start goes on with.
    async fn play_at_each_start(&self, mut last: Option<Saved>) {
        let began = Instant::now();
        while !self.d.car.streams() {
            sleep(Duration::from_millis(250)).await;
        }
        let mut play = false;
        if let Some(last) = last.take() {
            // Only the daemon started again, in the middle of a drive: music that
            // the driver had stopped stays quiet, and so does a song that began
            // right before a crash. After a power cut the song is no suspect.
            let same_boot = last.boot.is_some() && last.boot == self.d.boot;
            let suspect = last.trying.contains(&AppId::Spotify);
            if suspect {
                self.unmark(&AppId::Spotify).await;
            }
            let played = last
                .music
                .is_some_and(|m| m.playing && m.player == Player::Spotify);
            play = !same_boot || (played && !suspect) || began.elapsed() >= CAR_AWAY;
        }
        loop {
            // The car may have gone while the song was still waited for.
            let mut there = if play {
                self.play_last_song().await
            } else {
                Instant::now()
            };
            // After a shorter gap the players go on by themselves with what played.
            loop {
                if self.d.car.streams() {
                    if there.elapsed() >= CAR_AWAY {
                        break;
                    }
                    there = Instant::now();
                }
                sleep(Duration::from_millis(250)).await;
            }
            play = true;
        }
    }

    /// Somebody else plays already, or the driver chose otherwise since `wishes`.
    fn music_is_decided(&self, wishes: u64) -> bool {
        self.d.wishes.count() != wishes
            || *self.android_music.borrow() == AndroidMusic::Playing
            || self.d.hub.read(|s| {
                s.phone.is_some()
                    || s.local.as_ref().is_some_and(|n| n.playing)
                    || (s.video.open && s.video.is_heard())
            })
    }

    /// Goes on with the last song in the player of this process, where it was. It
    /// waits for the internet as long as that takes, and ends when the driver does
    /// something else with music, or the car goes for longer than a moment. Returns
    /// when the car was there last.
    async fn play_last_song(&self) -> Instant {
        let start = Instant::now();
        let mut wishes = self.d.wishes.count();
        let mut streamed = start;
        let mut marked = false;
        let mut refused = 0;
        sleep(MUSIC_AFTER).await;
        while self.music_at_start() {
            if self.d.car.streams() {
                streamed = Instant::now();
            } else if streamed.elapsed() >= CAR_AWAY {
                break;
            }
            if !self.d.music.is_connected() {
                // The next connection may play what this one did not.
                refused = 0;
            }
            // It was asked for before, and came late.
            let late = marked && self.local_plays() && self.d.wishes.count() == wishes;
            if !late && self.music_is_decided(wishes) {
                tracing::info!("the last song is not started: other music was chosen");
                break;
            }
            let mut pause = if refused >= REFUSALS {
                LOOK
            } else if start.elapsed() < SOON {
                MUSIC_RETRY
            } else {
                MUSIC_RETRY_LATER
            };
            let mut plays = late;
            if !late && refused < REFUSALS && self.may_sound() {
                if !marked {
                    self.mark(&AppId::Spotify).await;
                    marked = true;
                }
                let tried = Instant::now();
                match self.d.music.pick_up(self.last_song().await).await {
                    Ok(()) => plays = true,
                    Err(e) => {
                        tracing::debug!(kind = e.kind(), "the last song does not start yet");
                        refused += u32::from(is_refusal(&e));
                        if refused == REFUSALS {
                            tracing::info!(
                                "Spotify answers and does not play the last song; it is left \
                                 until the player connects again"
                            );
                        }
                        // It may still start, and asking too soon could stop it again.
                        if tried.elapsed() >= Duration::from_secs(1) {
                            pause = MUSIC_RETRY_LATER;
                        }
                    }
                }
            }
            if !plays {
                sleep(pause).await;
                continue;
            }
            let after_s = start.elapsed().as_secs();
            tracing::info!(after_s, "the last song goes on");
            wishes = self.d.wishes.count();
            self.mark(&AppId::Spotify).await;
            let holds = self.song_holds(wishes).await;
            streamed = Instant::now();
            if holds {
                break;
            }
            tracing::info!("the player lost its connection; the last song waits for the next one");
        }
        if marked {
            self.unmark(&AppId::Spotify).await;
        }
        streamed
    }

    /// Watches the song that has just begun. `false` when the player loses its
    /// connection soon after and falls silent: it was dead already, and only what was
    /// loaded played. As long as that goes on, it is waited for.
    async fn song_holds(&self, wishes: u64) -> bool {
        let start = Instant::now();
        let mut healthy = false;
        while start.elapsed() < PROVEN || !self.d.music.is_connected() {
            sleep(LOOK).await;
            // What is too much shows soon after the first sound.
            if !healthy && start.elapsed() >= HEALTHY {
                healthy = true;
                self.unmark(&AppId::Spotify).await;
            }
            if !self.d.car.streams() || self.d.wishes.count() != wishes {
                return true;
            }
            if !self.d.music.is_connected() && !self.local_plays() {
                return false;
            }
        }
        true
    }

    fn local_plays(&self) -> bool {
        let plays = |s: &Snapshot| s.local.as_ref().is_some_and(|n| n.playing);
        self.d.hub.read(plays)
    }

    /// What [`MusicPlayer::pick_up`] has to play. Empty: what the player holds, or
    /// what the account played last.
    async fn last_song(&self) -> PickUp {
        let song = self.store.inner.lock().await.now.song.clone();
        let held = self
            .d
            .hub
            .read(|s| s.local.as_ref().and_then(|n| n.uri.clone()));
        match song {
            Some(song) if song.uri.is_some() && song.uri != held => PickUp {
                uri: song.uri,
                context_uri: song.context_uri,
                position_ms: song.position_ms,
            },
            _ => PickUp::default(),
        }
    }

    /// Shows the card about the route, once, when it is certain that the route
    /// is not old.
    async fn ask_about(&self, route: Route, start: Instant) {
        let Some(at) = route.at_unix_ms else {
            return;
        };
        sleep_until(start + CARD_AFTER).await;
        loop {
            let (navigating, talks) = self
                .d
                .hub
                .read(|s| (s.nav.navigating || s.arrival.is_some(), Seen::of(s).talks));
            if navigating || start.elapsed() >= CLOCK_UNTIL {
                return;
            }
            if let Some(now) = self.d.clock.now() {
                // A clock that went back tells nothing about the age.
                if now + CLOCK_SLACK_MS < at || now.saturating_sub(at) >= ROUTE_AGE_MS {
                    return;
                }
                if !talks && self.d.car.streams() {
                    break;
                }
            }
            sleep(LOOK).await;
        }
        if !self.d.routes.offer(route.destination, route.app).await {
            return;
        }
        let until = Instant::now() + Duration::from_secs(u64::from(crate::hub::CONTINUE_S));
        while Instant::now() < until {
            sleep(LOOK).await;
            if self.d.hub.read(|s| s.arrival.is_none()) {
                break;
            }
        }
        // Another power cut must not lose it before it runs.
        let until = Instant::now() + ROUTE_KEPT;
        let waits = |s: &Snapshot| s.continued == Some(true) && !s.nav.navigating;
        while Instant::now() < until && self.d.hub.read(waits) {
            sleep(LOOK).await;
        }
    }
}

/// Spotify answered, and will not play it. Everything else may be the internet.
fn is_refusal(e: &ServiceError) -> bool {
    matches!(e.kind(), "denied" | "invalid_argument" | "not_supported")
}

/// What came of starting an app.
enum Start {
    Runs,
    /// It is not there.
    Refused,
    /// Android was not ready for it.
    Later,
}

fn lock<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The package of an app in Android.
fn package_of(app: &AppId) -> Option<&str> {
    match app {
        AppId::Android(package) => Some(package),
        app => app.nav_app().map(NavApp::package),
    }
}

/// What one look at the state shows.
struct Seen {
    front: AppId,
    /// The song in the player here.
    here: Option<NowPlaying>,
    phone_plays: bool,
    video_plays: bool,
    /// A call or the assistant.
    talks: bool,
    route: Option<(NavApp, Destination)>,
}

impl Seen {
    fn of(s: &Snapshot) -> Self {
        let nav = &s.nav;
        let route = nav.destination.clone().filter(|_| nav.navigating);
        Self {
            front: s.front(),
            here: s.local.clone(),
            phone_plays: s.phone.as_ref().is_some_and(|p| p.playing),
            video_plays: s.video.open && s.video.is_heard(),
            talks: s.call.status != CallStatus::Idle || s.assistant.phase != AssistantPhase::Idle,
            route: route.map(|d| (nav.app.unwrap_or_default(), d)),
        }
    }
}

impl Saved {
    /// This start is over, and nothing broke off.
    fn went_well(&mut self) {
        self.trying.clear();
        self.breaks = 0;
    }

    fn see_front(&mut self, app: &AppId) {
        self.front = match app {
            // Cards and pages over what is really in front.
            AppId::Assistant | AppId::Browser | AppId::StarlinkAccount => return,
            // Nobody wants to begin a drive there.
            AppId::Search | AppId::Settings | AppId::Starlink => AppId::Home,
            app => app.clone(),
        };
    }
}

/// Follows who plays, and where in the song.
#[derive(Default)]
struct Ear {
    /// The state of the player here that was seen last, and when.
    here: Option<(NowPlaying, Instant)>,
    silent_since: Option<Instant>,
    disturbed_at: Option<Instant>,
}

impl Ear {
    /// What is heard now says nothing about the music.
    fn disturbed(&mut self) {
        self.disturbed_at = Some(Instant::now());
        self.silent_since = None;
    }

    fn hear(&mut self, seen: &Seen, sounds: bool, android: AndroidMusic, saved: &mut Saved) {
        let position_ms = self.position(seen.here.as_ref());
        if seen.talks {
            self.disturbed();
        }
        if self
            .disturbed_at
            .is_some_and(|at| at.elapsed() < AFTER_TALK)
        {
            return;
        }
        let here = seen.here.as_ref().filter(|n| n.playing);
        let player = if seen.phone_plays {
            Player::Phone
        } else if seen.video_plays {
            Player::YouTube
        } else if sounds && android == AndroidMusic::Playing {
            Player::SpotifyApp
        } else if sounds && here.is_some() {
            Player::Spotify
        } else {
            let since = *self.silent_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= STOPPED_FOR
                && let Some(music) = &mut saved.music
            {
                music.playing = false;
            }
            return;
        };
        self.silent_since = None;
        // The Web API may name the song that the app in Android plays.
        let spotify = matches!(player, Player::Spotify | Player::SpotifyApp);
        let item = here.filter(|_| spotify).map(|now| Item {
            uri: now.uri.clone(),
            context_uri: now.context_uri.clone(),
            position_ms,
        });
        if item.as_ref().is_some_and(|i| i.uri.is_some()) {
            saved.song.clone_from(&item);
        }
        saved.music = Some(Music {
            player,
            item: item.unwrap_or_default(),
            playing: true,
        });
    }

    /// The position in the song at this moment. The player tells it only when
    /// something changes.
    fn position(&mut self, now: Option<&NowPlaying>) -> u64 {
        let Some(now) = now else {
            self.here = None;
            return 0;
        };
        if self.here.as_ref().is_none_or(|(was, _)| was != now) {
            self.here = Some((now.clone(), Instant::now()));
        }
        let at = self.here.as_ref().map(|(_, at)| at.elapsed());
        let runs = at.filter(|_| now.playing).unwrap_or_default();
        let position = now.position_ms.unwrap_or(0) + runs.as_millis() as u64;
        position.min(now.duration_ms.unwrap_or(u64::MAX))
    }
}

#[cfg(test)]
mod tests;
