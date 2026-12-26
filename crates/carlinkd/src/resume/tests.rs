#![allow(clippy::unwrap_used)]

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, AtomicUsize};

use carlink_apps::app_link::LinkToken;
use carlink_apps::waydroid::{AndroidKey, CompanionStart};
use carlink_core::apps::{MediaSource, MusicItem, MusicKind, MusicTarget, SeekTo};
use carlink_core::{
    AppInfo, CallState, Config, DestinationSource, GeoPoint, NavStatus, ServiceResult,
    ShutdownHandle,
};

use super::*;

/// What happened, in order.
type Log = Arc<StdMutex<Vec<String>>>;

struct FakeAndroid {
    log: Log,
    ready: AtomicBool,
    /// Launching takes this long, ms.
    slow_ms: AtomicU64,
    /// Every launch fails.
    broken: AtomicBool,
    music: StdMutex<AndroidMusic>,
    asked: AtomicUsize,
    /// How many launches fail because Android still starts.
    starts: AtomicUsize,
}

impl std::fmt::Debug for FakeAndroid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeAndroid")
    }
}

impl FakeAndroid {
    /// `how` tells whether the car screen speaks of it.
    async fn start(&self, how: &str, package: &str) -> ServiceResult<()> {
        self.log.lock().unwrap().push(format!("{how} {package}"));
        sleep(Duration::from_millis(self.slow_ms.load(Ordering::SeqCst))).await;
        if self.broken.load(Ordering::SeqCst) {
            return Err(ServiceError::not_found("not installed"));
        }
        let left = self.starts.load(Ordering::SeqCst);
        if left > 0 {
            self.starts.store(left - 1, Ordering::SeqCst);
            return Err(ServiceError::timeout("Android did not start"));
        }
        self.ready.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[async_trait]
impl AndroidHost for FakeAndroid {
    async fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }
    async fn launch(&self, package: &str) -> ServiceResult<()> {
        self.start("start", package).await
    }
    async fn launch_behind(&self, package: &str) -> ServiceResult<()> {
        self.start("behind", package).await
    }
    async fn force_stop(&self, _: &str) -> ServiceResult<()> {
        Ok(())
    }
    async fn fire_intent(&self, _: NavApp, _: &str) -> ServiceResult<()> {
        self.log.lock().unwrap().push("link".into());
        Ok(())
    }
    async fn type_text(&self, _: &str) -> ServiceResult<()> {
        Ok(())
    }
    async fn press(&self, _: AndroidKey) -> ServiceResult<()> {
        Ok(())
    }
    async fn music(&self) -> ServiceResult<AndroidMusic> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Ok(*self.music.lock().unwrap())
    }
    async fn play_music(&self) -> ServiceResult<bool> {
        self.log.lock().unwrap().push("play key".into());
        Ok(true)
    }
    async fn set_location(&self, _: GeoPoint, _: f64) -> ServiceResult<String> {
        Ok(String::new())
    }
    async fn companion_installed(&self) -> ServiceResult<bool> {
        Ok(false)
    }
    async fn start_companion(
        &self,
        _: Ipv4Addr,
        _: Option<&LinkToken>,
    ) -> ServiceResult<CompanionStart> {
        Ok(CompanionStart::Started)
    }
}

struct FakeLauncher(Log, EventBus);

#[async_trait]
impl AppLauncher for FakeLauncher {
    async fn launch(&self, app: AppId) -> ServiceResult<()> {
        self.0.lock().unwrap().push(format!("front {app:?}"));
        self.1.publish(CoreEvent::Foreground(app));
        Ok(())
    }
    async fn close(&self, _: AppId) -> ServiceResult<()> {
        Ok(())
    }
    async fn go_home(&self) -> ServiceResult<()> {
        Ok(())
    }
    async fn foreground(&self) -> ServiceResult<AppId> {
        Ok(AppId::Home)
    }
    async fn list(&self) -> ServiceResult<Vec<AppInfo>> {
        Ok(Vec::new())
    }
}

struct FakeMusic {
    log: Log,
    /// How often it is not connected yet.
    offline: AtomicUsize,
    /// It is connected, and Spotify plays nothing.
    refuses: AtomicBool,
    /// It has not noticed yet that its connection is dead: nothing answers.
    dead: AtomicBool,
    /// It noticed.
    lost: AtomicBool,
    asked: AtomicUsize,
}

#[async_trait]
impl MusicPlayer for FakeMusic {
    async fn search(&self, _: &str, _: &[MusicKind], _: usize) -> ServiceResult<Vec<MusicItem>> {
        Ok(Vec::new())
    }
    async fn play(&self, _: MusicTarget) -> ServiceResult<MusicItem> {
        Err(ServiceError::unavailable("unused"))
    }
    async fn pause(&self) -> ServiceResult<()> {
        Ok(())
    }
    async fn resume(&self) -> ServiceResult<()> {
        Ok(())
    }
    fn is_connected(&self) -> bool {
        !self.lost.load(Ordering::SeqCst)
    }
    async fn pick_up(&self, music: PickUp) -> ServiceResult<()> {
        if self.lost.load(Ordering::SeqCst) {
            return Err(ServiceError::unavailable("not connected"));
        }
        let left = self.offline.load(Ordering::SeqCst);
        if left > 0 {
            self.offline.store(left - 1, Ordering::SeqCst);
            return Err(ServiceError::unavailable("not connected"));
        }
        self.asked.fetch_add(1, Ordering::SeqCst);
        if self.refuses.load(Ordering::SeqCst) {
            sleep(Duration::from_secs(9)).await;
            return Err(ServiceError::denied("Spotify does not play that"));
        }
        if self.dead.load(Ordering::SeqCst) {
            sleep(Duration::from_secs(16)).await;
            return Err(ServiceError::timeout("Spotify does not answer"));
        }
        let Some(uri) = music.uri else {
            // What the player holds, or the last song of the account.
            return Ok(());
        };
        let line = format!("song {uri} at {}", music.position_ms);
        self.log.lock().unwrap().push(line);
        Ok(())
    }
    async fn next(&self) -> ServiceResult<()> {
        Ok(())
    }
    async fn previous(&self) -> ServiceResult<()> {
        Ok(())
    }
    async fn seek(&self, _: SeekTo) -> ServiceResult<()> {
        Ok(())
    }
    async fn queue(&self, _: MusicTarget) -> ServiceResult<MusicItem> {
        Err(ServiceError::unavailable("unused"))
    }
    async fn set_volume(&self, _: u8) -> ServiceResult<()> {
        Ok(())
    }
    async fn now_playing(&self) -> ServiceResult<Option<NowPlaying>> {
        Ok(None)
    }
    async fn set_liked(&self, _: bool) -> ServiceResult<()> {
        Ok(())
    }
}

#[derive(Default)]
struct FakeCar {
    streams: AtomicBool,
    uses: AtomicU64,
    radio: AtomicBool,
}

impl Car for FakeCar {
    fn streams(&self) -> bool {
        self.streams.load(Ordering::SeqCst)
    }
    fn uses(&self) -> u64 {
        self.uses.load(Ordering::SeqCst)
    }
    fn audio_is_cars(&self) -> bool {
        self.radio.load(Ordering::SeqCst)
    }
}

/// Runs with the paused clock of the test, once it is set.
#[derive(Default)]
struct FakeClock(StdMutex<Option<(Instant, u64)>>);

impl FakeClock {
    fn set(&self, unix_ms: u64) {
        *self.0.lock().unwrap() = Some((Instant::now(), unix_ms));
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Option<u64> {
        let (at, ms) = (*self.0.lock().unwrap())?;
        Some(ms + at.elapsed().as_millis() as u64)
    }
}

struct FakeRoutes(Log, EventBus, Arc<AtomicBool>);

#[async_trait]
impl Routes for FakeRoutes {
    async fn offer(&self, destination: Destination, _: NavApp) -> bool {
        self.0.lock().unwrap().push("card".into());
        self.1
            .publish(CoreEvent::ContinueRoute(Arc::new(destination)));
        true
    }
    fn is_under_way(&self) -> bool {
        self.2.load(Ordering::SeqCst)
    }
}

/// Now, for the tests.
const NOON: u64 = 1_800_000_000_000;

struct Bench {
    dir: tempfile::TempDir,
    log: Log,
    hub: Arc<Hub>,
    events: EventBus,
    settings: Arc<Settings>,
    android: Arc<FakeAndroid>,
    music: Arc<FakeMusic>,
    car: Arc<FakeCar>,
    clock: Arc<FakeClock>,
    sounds: Arc<AtomicBool>,
    wishes: Wishes,
    /// A destination is being sent.
    under_way: Arc<AtomicBool>,
    boot: String,
}

impl Bench {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        cfg.apps.waydroid.enabled = true;
        let log = Log::default();
        let bench = Self {
            hub: Hub::new(20),
            events: EventBus::default(),
            settings: Arc::new(Settings::new(Arc::new(cfg), Default::default())),
            android: Arc::new(FakeAndroid {
                log: log.clone(),
                ready: AtomicBool::new(false),
                slow_ms: AtomicU64::new(3_000),
                broken: AtomicBool::new(false),
                music: StdMutex::default(),
                asked: AtomicUsize::new(0),
                starts: AtomicUsize::new(0),
            }),
            music: Arc::new(FakeMusic {
                log: log.clone(),
                offline: AtomicUsize::new(0),
                refuses: AtomicBool::new(false),
                dead: AtomicBool::new(false),
                lost: AtomicBool::new(false),
                asked: AtomicUsize::new(0),
            }),
            car: Arc::default(),
            clock: Arc::default(),
            sounds: Arc::default(),
            wishes: Wishes::default(),
            under_way: Arc::default(),
            boot: "new".into(),
            log,
            dir,
        };
        bench.clock.set(NOON);
        bench
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("last_drive.json")
    }

    fn save(&self, saved: &Saved) {
        std::fs::write(self.path(), serde_json::to_vec(saved).unwrap()).unwrap();
    }

    fn saved(&self) -> Saved {
        Saved::read(&std::fs::read(self.path()).unwrap()).unwrap()
    }

    /// Starts it, with the hub fed from the bus as in the daemon.
    fn start(&self) -> (ShutdownHandle, tokio::task::JoinHandle<()>) {
        let (stop, shutdown) = ShutdownHandle::new();
        let (hub, mut rx) = (self.hub.clone(), self.events.subscribe());
        tokio::spawn(async move {
            while let Ok(event) = rx.recv().await {
                hub.on_core(event);
            }
        });
        let resume = Resume::new(Deps {
            hub: self.hub.clone(),
            events: self.events.clone(),
            settings: self.settings.clone(),
            launcher: Arc::new(FakeLauncher(self.log.clone(), self.events.clone())),
            music: self.music.clone(),
            android: self.android.clone(),
            routes: Arc::new(FakeRoutes(
                self.log.clone(),
                self.events.clone(),
                self.under_way.clone(),
            )),
            car: self.car.clone(),
            clock: self.clock.clone(),
            sounds: self.sounds.clone(),
            wishes: self.wishes.clone(),
            boot: Some(self.boot.clone()),
        });
        (stop, tokio::spawn(resume.run(shutdown)))
    }

    fn streams(&self, on: bool) {
        self.car.streams.store(on, Ordering::SeqCst);
    }

    /// A finger comes down somewhere.
    fn touch(&self) {
        self.car.uses.fetch_add(1, Ordering::SeqCst);
    }

    /// The driver answers the card, as the shell and the daemon pass it on.
    fn answer(&self, accept: bool) {
        self.touch();
        self.hub.arrival_done(accept);
    }

    async fn set(&self, key: &str, on: bool) {
        let value = serde_json::json!(on);
        self.settings.set(key, value).await.unwrap();
    }

    fn songs(&self) -> Vec<String> {
        let mut log = self.log();
        log.retain(|l| l.starts_with("song"));
        log
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn said(&self, what: &str) -> bool {
        self.log().iter().any(|l| l.contains(what))
    }
}

/// Lets time pass. The writes run on other threads, which the paused clock does
/// not know, so it goes in steps with a moment of real time in each.
async fn pass(seconds: u64) {
    for _ in 0..seconds * 2 {
        sleep(Duration::from_millis(500)).await;
        for _ in 0..3 {
            tokio::task::spawn_blocking(|| {}).await.unwrap();
        }
    }
}

fn camp() -> Destination {
    Destination::from_coords("Camp", GeoPoint::new(1.0, 2.0), DestinationSource::Shortcut)
}

fn song(player: Player) -> Option<Music> {
    Some(Music {
        player,
        item: Item {
            uri: Some("spotify:track:one".into()),
            context_uri: None,
            position_ms: 61_000,
        },
        playing: true,
    })
}

fn route(at_unix_ms: Option<u64>) -> Option<Route> {
    Some(Route {
        app: NavApp::Waze,
        destination: camp(),
        at_unix_ms,
    })
}

fn last(front: AppId) -> Saved {
    Saved {
        boot: Some("old".into()),
        front,
        ..Saved::default()
    }
}

fn playing(uri: &str, position_ms: u64, on: bool) -> NowPlaying {
    let json = serde_json::json!({
        "source": MediaSource::Spotify, "title": "x", "uri": uri,
        "position_ms": position_ms, "playing": on,
    });
    serde_json::from_value(json).unwrap()
}

#[test]
fn a_damaged_or_foreign_file_is_a_normal_start() {
    let saved = Saved {
        music: song(Player::Spotify),
        song: song(Player::Spotify).map(|m| m.item),
        route: route(Some(NOON)),
        ..last(AppId::Waze)
    };
    let whole = serde_json::to_vec(&saved).unwrap();
    assert!(Saved::read(&whole).unwrap() == saved);
    for end in 0..whole.len() {
        assert!(Saved::read(&whole[..end]).is_none(), "cut at {end}");
    }
    assert!(Saved::read(br#"{"version":2,"front":{"app":"waze"}}"#).is_none());
    assert!(Saved::read(&[0; 64]).is_none());
}

#[test]
fn small_moves_are_written_seldom_and_changes_soon() {
    let s = Duration::from_secs;
    let old = Saved {
        music: song(Player::Spotify),
        song: song(Player::Spotify).map(|m| m.item),
        route: route(Some(NOON)),
        ..last(AppId::Waze)
    };
    let mut new = old.clone();
    new.saved_unix_ms = Some(NOON);
    assert!(!new.is_due(&old, s(3_600)), "the time alone is no change");
    new.song.as_mut().unwrap().position_ms += 1_000;
    assert!(!new.is_due(&old, s(29)) && new.is_due(&old, s(30)));
    let mut new = old.clone();
    new.route.as_mut().unwrap().at_unix_ms = Some(NOON + 1);
    assert!(!new.is_due(&old, s(59)) && new.is_due(&old, s(60)));
    new.front = AppId::Home;
    assert!(!new.is_due(&old, s(2)) && new.is_due(&old, s(3)));
}

#[test]
fn pages_and_cards_are_not_where_a_drive_begins() {
    let mut saved = last(AppId::Waze);
    for app in [AppId::Assistant, AppId::Browser, AppId::StarlinkAccount] {
        saved.see_front(&app);
        assert_eq!(saved.front, AppId::Waze);
    }
    saved.see_front(&AppId::NowPlaying);
    assert_eq!(saved.front, AppId::NowPlaying);
    saved.see_front(&AppId::Settings);
    assert_eq!(saved.front, AppId::Home);
}

/// Files from before the side bar had fixed places also list its apps.
#[tokio::test(start_paused = true)]
async fn an_older_file_with_the_apps_of_the_side_bar_still_counts() {
    let b = Bench::new();
    let old = Saved {
        music: song(Player::Spotify),
        route: route(Some(NOON)),
        ..last(AppId::Waze)
    };
    let mut file = serde_json::to_value(&old).unwrap();
    file.as_object_mut().unwrap().remove("song");
    let old = Saved {
        song: song(Player::Spotify).map(|m| m.item),
        ..old
    };
    file["recent"] = serde_json::json!([AppId::Waze, AppId::Spotify]);
    let bytes = serde_json::to_vec(&file).unwrap();
    assert!(Saved::read(&bytes).unwrap() == old);
    std::fs::write(b.path(), bytes).unwrap();
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(40).await;
    assert!(b.log().contains(&"front Waze".to_owned()));
    let kept = std::fs::read(b.path()).unwrap();
    let kept: serde_json::Value = serde_json::from_slice(&kept).unwrap();
    assert!(kept.get("recent").is_none(), "the next write drops them");
}

#[tokio::test(start_paused = true)]
async fn an_app_of_android_comes_back_and_nothing_covers_it() {
    let b = Bench::new();
    b.save(&last(AppId::Waze));
    let (_stop, _task) = b.start();
    pass(60).await;
    assert!(b.log().is_empty(), "nothing before the car shows a picture");
    b.streams(true);
    pass(9).await;
    assert!(
        b.log().is_empty(),
        "the first seconds belong to the picture"
    );
    pass(8).await;
    assert_eq!(b.log(), ["start com.waze", "front Waze"]);
    // Trusted only after a while.
    assert!(b.saved().trying.contains(&AppId::Waze));
    pass(30).await;
    assert!(b.saved().trying.is_empty());
    assert_eq!(b.saved().front, AppId::Waze);
}

#[tokio::test(start_paused = true)]
async fn behind_our_own_screens_only_waze_is_started() {
    let b = Bench::new();
    b.save(&last(AppId::Spotify));
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(5).await;
    assert_eq!(b.log(), ["front Spotify"]);
    pass(30).await;
    // The built-in player is used: the Spotify app in Android stays off.
    assert_eq!(b.log()[1..], ["behind com.waze"]);
}

#[tokio::test(start_paused = true)]
async fn the_screen_speaks_of_the_last_app_only_while_it_will_come() {
    for (other, then) in [
        (None, Some("behind com.waze")),
        (Some(AppId::YouTube), None),
    ] {
        let b = Bench::new();
        b.save(&last(AppId::Waze));
        b.android.slow_ms.store(20_000, Ordering::SeqCst);
        let (_stop, _task) = b.start();
        b.streams(true);
        pass(15).await;
        assert_eq!(b.log(), ["start com.waze"]);
        // It says that Waze opens by itself. After a touch that is no longer true.
        b.touch();
        if let Some(app) = other {
            b.events.publish(CoreEvent::Foreground(app));
        }
        pass(3).await;
        let rest: Vec<String> = then.into_iter().map(str::to_owned).collect();
        assert_eq!(b.log()[1..], rest);
        pass(60).await;
        assert!(!b.said("front"));
    }
}

#[tokio::test(start_paused = true)]
async fn after_a_touch_nothing_opens_and_the_music_still_comes() {
    let b = Bench::new();
    b.save(&Saved {
        music: song(Player::Spotify),
        ..last(AppId::Waze)
    });
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(1).await;
    b.touch();
    pass(120).await;
    // The first tap is often the way to the map.
    assert_eq!(b.log(), ["song spotify:track:one at 61000"]);
    // And this drive is followed from then on.
    assert_eq!(b.saved().front, AppId::Home);
}

#[tokio::test(start_paused = true)]
async fn an_app_the_driver_opened_meanwhile_gets_the_screen_back() {
    let b = Bench::new();
    b.save(&last(AppId::Home));
    b.android.slow_ms.store(20_000, Ordering::SeqCst);
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(15).await;
    assert_eq!(b.log(), ["behind com.waze"]);
    b.touch();
    let maps = AppId::GoogleMaps;
    b.events.publish(CoreEvent::Foreground(maps.clone()));
    pass(120).await;
    assert_eq!(
        b.log(),
        ["behind com.waze", "behind com.google.android.apps.maps"]
    );
    assert_eq!(b.hub.read(Snapshot::front), maps);
}

#[tokio::test(start_paused = true)]
async fn one_start_that_broke_off_loses_nothing() {
    let b = Bench::new();
    b.save(&Saved {
        trying: vec![AppId::Waze],
        route: route(Some(NOON)),
        ..last(AppId::Waze)
    });
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(20).await;
    assert_eq!(b.log(), ["start com.waze", "card", "front Waze"]);
    assert_eq!(b.saved().breaks, 1);
    pass(70).await;
    assert_eq!(b.saved().breaks, 0, "this one went well");
}

#[tokio::test(start_paused = true)]
async fn a_short_drive_that_ends_while_android_starts_is_no_crash() {
    let b = Bench::new();
    b.save(&last(AppId::Waze));
    b.android.ready.store(false, Ordering::SeqCst);
    b.android.broken.store(true, Ordering::SeqCst);
    let (_stop, _task) = b.start();
    b.streams(true);
    for _ in 0..30 {
        pass(1).await;
        assert!(!b.saved().trying.contains(&AppId::Waze));
    }
}

#[tokio::test(start_paused = true)]
async fn breaks_with_a_good_start_in_between_are_not_in_a_row() {
    let b = Bench::new();
    b.save(&Saved {
        breaks: 1,
        ..last(AppId::Home)
    });
    let (_stop, _task) = b.start();
    pass(1).await;
    assert_eq!(b.saved().breaks, 0);
}

#[tokio::test(start_paused = true)]
async fn after_two_the_apps_are_left_out_once_and_their_state_is_kept() {
    let mut b = Bench::new();
    b.save(&Saved {
        trying: vec![AppId::Waze, AppId::Android(SPOTIFY.into())],
        breaks: 1,
        route: route(Some(NOON)),
        music: song(Player::SpotifyApp),
        ..last(AppId::Waze)
    });
    let (stop, task) = b.start();
    b.streams(true);
    pass(150).await;
    // The card starts nothing by itself. A power cut says nothing about the song.
    assert_eq!(b.log(), ["song spotify:track:one at 61000", "card"]);
    let kept = b.saved();
    assert!(kept.trying.is_empty() && kept.breaks == 0);
    assert!(kept.front == AppId::Waze);
    stop.trigger();
    task.await.unwrap();
    // The next start tries again.
    b.boot = "newer".into();
    let (_stop, _task) = b.start();
    pass(60).await;
    assert!(b.said("front Waze") && !b.said("com.spotify"));
}

#[tokio::test(start_paused = true)]
async fn an_app_that_is_only_refused_is_no_crash() {
    let b = Bench::new();
    b.save(&last(AppId::Waze));
    b.android.broken.store(true, Ordering::SeqCst);
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(60).await;
    assert!(!b.said("front"));
    assert!(b.saved().trying.is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_song_waits_for_the_internet_as_long_as_it_takes() {
    let b = Bench::new();
    b.save(&Saved {
        music: song(Player::Spotify),
        ..last(AppId::Home)
    });
    b.music.offline.store(usize::MAX, Ordering::SeqCst);
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(25 * 60).await;
    assert!(b.songs().is_empty());
    b.music.offline.store(0, Ordering::SeqCst);
    pass(11).await;
    assert_eq!(b.songs(), ["song spotify:track:one at 61000"]);
    pass(300).await;
    assert_eq!(b.songs().len(), 1, "once for each start");
}

#[tokio::test(start_paused = true)]
async fn another_wish_for_music_ends_the_wait() {
    for how in ["pause or play", "phone", "video"] {
        let b = Bench::new();
        b.save(&Saved {
            music: song(Player::Spotify),
            ..last(AppId::Home)
        });
        b.music.offline.store(usize::MAX, Ordering::SeqCst);
        let (_stop, _task) = b.start();
        b.streams(true);
        pass(60).await;
        let phone = || Some(playing("", 0, true));
        let video = |playing| {
            b.events
                .publish(CoreEvent::Video(carlink_core::VideoStatus {
                    open: true,
                    playing,
                    ..Default::default()
                }));
        };
        match how {
            "phone" => b.hub.phone(phone()),
            "video" => video(true),
            _ => b.wishes.note(),
        }
        pass(20).await;
        b.hub.phone(None);
        video(false);
        b.music.offline.store(0, Ordering::SeqCst);
        pass(120).await;
        assert!(b.songs().is_empty(), "{how}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_muted_preview_does_not_keep_the_last_song_away() {
    let b = Bench::new();
    b.save(&Saved {
        music: song(Player::Spotify),
        ..last(AppId::Home)
    });
    let (_stop, _task) = b.start();
    b.events
        .publish(CoreEvent::Video(carlink_core::VideoStatus {
            open: true,
            playing: true,
            muted: true,
            ..Default::default()
        }));
    b.streams(true);
    pass(120).await;
    assert_eq!(b.songs().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn each_start_of_the_car_plays_even_when_the_pi_stayed_on() {
    let b = Bench::new();
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(1).await;
    b.wishes.note();
    let now = |on| {
        let now = playing("spotify:track:two", 10_000, on);
        b.events.publish(CoreEvent::NowPlaying(Some(now.into())));
        b.sounds.store(on, Ordering::SeqCst);
    };
    now(true);
    pass(20).await;
    now(false);
    pass(20).await;
    assert!(b.songs().is_empty());
    // The link drops for a moment: that is no start.
    b.streams(false);
    pass(60).await;
    b.streams(true);
    pass(60).await;
    assert!(b.songs().is_empty());
    // The truck was off, and Spotify lost its connection with it.
    b.streams(false);
    b.events.publish(CoreEvent::NowPlaying(None));
    pass(600).await;
    b.streams(true);
    pass(4).await;
    assert!(b.songs().is_empty(), "the first seconds are the picture's");
    pass(4).await;
    let songs = b.songs();
    assert_eq!(songs.len(), 1);
    assert!(songs[0].starts_with("song spotify:track:two at "));
}

#[tokio::test(start_paused = true)]
async fn what_the_player_still_holds_goes_on_without_loading_it_again() {
    let b = Bench::new();
    b.save(&Saved {
        music: song(Player::Spotify),
        ..last(AppId::Home)
    });
    let (_stop, _task) = b.start();
    let held = playing("spotify:track:one", 70_000, false);
    b.events.publish(CoreEvent::NowPlaying(Some(held.into())));
    b.streams(true);
    pass(10).await;
    assert!(b.songs().is_empty());
    assert_eq!(b.music.asked.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn without_a_song_of_ours_the_last_one_of_the_account_plays() {
    let b = Bench::new();
    b.save(&last(AppId::Home));
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(30).await;
    assert_eq!(b.music.asked.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_restart_of_the_daemon_alone_goes_on_only_with_what_played() {
    let paused = song(Player::Spotify).map(|m| Music {
        playing: false,
        ..m
    });
    for (music, trying, heard) in [
        (song(Player::Spotify), Vec::new(), true),
        (paused, Vec::new(), false),
        // It broke off right after the song began.
        (song(Player::Spotify), vec![AppId::Spotify], false),
    ] {
        let mut b = Bench::new();
        b.boot = "old".into();
        b.save(&Saved {
            music,
            trying,
            ..last(AppId::Home)
        });
        let (_stop, _task) = b.start();
        b.streams(true);
        pass(60).await;
        assert_eq!(b.said("song"), heard);
        assert!(b.saved().trying.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_song_that_spotify_does_not_start_is_left() {
    let b = Bench::new();
    b.save(&Saved {
        music: song(Player::Spotify),
        ..last(AppId::Home)
    });
    b.music.refuses.store(true, Ordering::SeqCst);
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(600).await;
    assert_eq!(b.music.asked.load(Ordering::SeqCst), REFUSALS as usize);
    // The next connection gets its own chance.
    b.music.lost.store(true, Ordering::SeqCst);
    pass(5).await;
    b.music.refuses.store(false, Ordering::SeqCst);
    b.music.lost.store(false, Ordering::SeqCst);
    pass(15).await;
    assert_eq!(b.songs().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_connection_that_died_unnoticed_does_not_use_up_the_tries() {
    let b = Bench::new();
    b.save(&Saved {
        music: song(Player::Spotify),
        ..last(AppId::Home)
    });
    b.music.dead.store(true, Ordering::SeqCst);
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(5 * 60).await;
    assert!(b.songs().is_empty());
    assert!(b.music.asked.load(Ordering::SeqCst) > REFUSALS as usize);
    b.music.dead.store(false, Ordering::SeqCst);
    pass(30).await;
    assert_eq!(b.songs().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_song_that_ran_dry_starts_again_with_the_next_connection() {
    let b = Bench::new();
    b.save(&Saved {
        music: song(Player::Spotify),
        ..last(AppId::Home)
    });
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(10).await;
    assert_eq!(b.songs().len(), 1);
    // What was loaded played on a dead connection, and now the player knows.
    pass(60).await;
    b.music.lost.store(true, Ordering::SeqCst);
    pass(240).await;
    assert_eq!(b.songs().len(), 1);
    b.music.lost.store(false, Ordering::SeqCst);
    pass(15).await;
    assert_eq!(b.songs().len(), 2);
    // One that held is left alone, also when the connection goes later.
    pass(200).await;
    b.music.lost.store(true, Ordering::SeqCst);
    pass(20).await;
    b.music.lost.store(false, Ordering::SeqCst);
    pass(60).await;
    assert_eq!(b.songs().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn songs_that_are_loaded_play_on_without_a_connection() {
    let b = Bench::new();
    b.save(&Saved {
        music: song(Player::Spotify),
        ..last(AppId::Home)
    });
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(10).await;
    assert_eq!(b.songs().len(), 1);
    let sounds = |on| {
        let now = playing("spotify:track:one", 70_000, on);
        b.events.publish(CoreEvent::NowPlaying(Some(now.into())));
    };
    sounds(true);
    b.music.lost.store(true, Ordering::SeqCst);
    pass(400).await;
    // It plays on: nothing to start, and no suspect after the next power cut.
    assert!(b.saved().trying.is_empty());
    // Only when it falls silent does it wait for the next connection.
    sounds(false);
    pass(20).await;
    let before = b.music.asked.load(Ordering::SeqCst);
    b.music.lost.store(false, Ordering::SeqCst);
    pass(15).await;
    assert_eq!(b.music.asked.load(Ordering::SeqCst), before + 1);
}

#[tokio::test(start_paused = true)]
async fn the_truck_may_go_while_the_song_is_still_waited_for() {
    let b = Bench::new();
    b.save(&Saved {
        music: song(Player::Spotify),
        ..last(AppId::Home)
    });
    b.music.lost.store(true, Ordering::SeqCst);
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(60).await;
    b.streams(false);
    pass(140).await;
    b.streams(true);
    b.music.lost.store(false, Ordering::SeqCst);
    pass(15).await;
    assert_eq!(b.songs().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_two_switches_do_not_need_each_other() {
    let saved = || Saved {
        music: song(Player::Spotify),
        route: route(Some(NOON)),
        ..last(AppId::Waze)
    };
    // No music, but the rest.
    let b = Bench::new();
    b.save(&saved());
    b.set("general.play_at_start", false).await;
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(60).await;
    assert!(b.said("front Waze") && b.said("card") && !b.said("song"));
    // Only the music. Where the drive went is not kept.
    let b = Bench::new();
    b.save(&saved());
    b.set("general.pick_up", false).await;
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(60).await;
    assert_eq!(b.log(), ["song spotify:track:one at 61000"]);
    let kept = b.saved();
    assert!(kept.route.is_none() && kept.front == AppId::Home && kept.song.is_some());
}

#[tokio::test(start_paused = true)]
async fn the_last_song_goes_on_whatever_was_heard_at_the_end() {
    let mut paused = song(Player::Spotify);
    paused.as_mut().unwrap().playing = false;
    let other = |player| {
        Some(Music {
            player,
            item: Item::default(),
            playing: true,
        })
    };
    for music in [
        paused,
        other(Player::SpotifyApp),
        other(Player::Phone),
        other(Player::YouTube),
    ] {
        let b = Bench::new();
        b.save(&Saved {
            music,
            song: song(Player::Spotify).map(|m| m.item),
            ..last(AppId::Home)
        });
        let (_stop, _task) = b.start();
        b.streams(true);
        pass(100).await;
        assert_eq!(b.songs(), ["song spotify:track:one at 61000"]);
        // Never the Spotify app of Android.
        assert!(!b.said("play key") && !b.said("com.spotify"));
    }
}

#[tokio::test(start_paused = true)]
async fn the_spotify_app_in_front_becomes_the_page_of_the_built_in_player() {
    let b = Bench::new();
    b.save(&last(AppId::Android(SPOTIFY.into())));
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(40).await;
    assert!(b.said("front Spotify") && !b.said("com.spotify"));
}

#[tokio::test(start_paused = true)]
async fn no_sound_during_a_call_or_over_the_radio() {
    let b = Bench::new();
    b.save(&Saved {
        music: song(Player::Spotify),
        ..last(AppId::Home)
    });
    let (_stop, _task) = b.start();
    b.car.radio.store(true, Ordering::SeqCst);
    b.streams(true);
    pass(20).await;
    assert!(!b.said("song"));
    let call = |status| {
        b.events.publish(CoreEvent::Call(CallState {
            status,
            ..CallState::default()
        }))
    };
    call(CallStatus::Active);
    b.car.radio.store(false, Ordering::SeqCst);
    pass(20).await;
    assert!(!b.said("song"));
    call(CallStatus::Idle);
    pass(5).await;
    assert!(b.said("song"));
}

#[tokio::test(start_paused = true)]
async fn the_song_waits_until_the_radio_makes_room() {
    let b = Bench::new();
    b.save(&Saved {
        music: song(Player::Spotify),
        ..last(AppId::Home)
    });
    let (_stop, _task) = b.start();
    b.car.radio.store(true, Ordering::SeqCst);
    b.streams(true);
    pass(200).await;
    assert!(!b.said("song"));
    b.car.radio.store(false, Ordering::SeqCst);
    pass(11).await;
    assert!(b.said("song"));
}

#[tokio::test(start_paused = true)]
async fn a_slow_android_still_gets_its_app() {
    let b = Bench::new();
    b.save(&last(AppId::Waze));
    b.android.slow_ms.store(40_000, Ordering::SeqCst);
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(110).await;
    assert!(b.said("front Waze"), "{:?}", b.log());
}

#[tokio::test(start_paused = true)]
async fn a_launch_that_android_was_not_ready_for_is_tried_again() {
    let b = Bench::new();
    b.save(&last(AppId::Waze));
    b.android.starts.store(1, Ordering::SeqCst);
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(40).await;
    assert_eq!(b.log(), ["start com.waze", "start com.waze", "front Waze"]);
}

#[tokio::test(start_paused = true)]
async fn after_two_minutes_the_screen_no_longer_changes_by_itself() {
    let b = Bench::new();
    b.save(&last(AppId::Waze));
    b.android.slow_ms.store(115_000, Ordering::SeqCst);
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(200).await;
    assert_eq!(b.log(), ["start com.waze", "behind com.waze"]);
}

#[tokio::test(start_paused = true)]
async fn answering_the_card_does_not_stop_the_music() {
    for accept in [true, false] {
        let b = Bench::new();
        b.save(&Saved {
            music: song(Player::Spotify),
            route: route(Some(NOON)),
            ..last(AppId::Home)
        });
        b.music.offline.store(5, Ordering::SeqCst);
        let (_stop, _task) = b.start();
        b.streams(true);
        pass(14).await;
        assert!(b.said("card") && !b.said("song"));
        b.answer(accept);
        b.under_way.store(accept, Ordering::SeqCst);
        pass(60).await;
        assert!(b.said("song"), "{accept} {:?}", b.log());
    }
}

#[tokio::test(start_paused = true)]
async fn another_touch_while_the_card_is_there_is_the_driver() {
    let b = Bench::new();
    b.save(&Saved {
        route: route(Some(NOON)),
        ..last(AppId::Waze)
    });
    b.android.starts.store(1, Ordering::SeqCst);
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(14).await;
    b.touch();
    pass(60).await;
    assert!(b.said("card") && !b.said("front"));
}

#[tokio::test(start_paused = true)]
async fn nothing_is_started_over_a_route_from_the_phone() {
    // It is being sent, or its app is in front already.
    for sent in [false, true] {
        let b = Bench::new();
        b.save(&last(AppId::Home));
        let (_stop, _task) = b.start();
        b.streams(true);
        pass(14).await;
        assert_eq!(b.log(), ["behind com.waze"]);
        if sent {
            b.events.publish(CoreEvent::Foreground(AppId::Waze));
        } else {
            b.under_way.store(true, Ordering::SeqCst);
        }
        pass(60).await;
        assert!(!b.said("spotify"), "{:?}", b.log());
    }
}

#[tokio::test(start_paused = true)]
async fn the_route_is_kept_until_it_runs_again() {
    for accept in [true, false] {
        let b = Bench::new();
        b.save(&Saved {
            route: route(Some(NOON)),
            ..last(AppId::Home)
        });
        let (_stop, _task) = b.start();
        b.streams(true);
        pass(14).await;
        b.answer(accept);
        pass(60).await;
        assert_eq!(b.saved().route.is_some(), accept);
        // It never came to run.
        pass(180).await;
        assert!(b.saved().route.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn a_fresh_route_is_asked_about_once() {
    let b = Bench::new();
    b.save(&Saved {
        route: route(Some(NOON - 600_000)),
        ..last(AppId::Home)
    });
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(20).await;
    assert!(b.said("card"));
    // Without an answer yet, another power cut must not lose it.
    let kept = b.saved().route.unwrap();
    assert_eq!(kept.at_unix_ms, Some(NOON - 600_000));
    pass(120).await;
    assert_eq!(b.log().iter().filter(|l| *l == "card").count(), 1);
    assert!(!b.said("link"), "no route without a tap");
    assert!(b.saved().route.is_none());
}

#[tokio::test(start_paused = true)]
async fn an_old_route_or_an_unknown_age_is_not_asked_about() {
    for at in [
        None,
        Some(NOON - ROUTE_AGE_MS),
        // The clock is behind the file.
        Some(NOON + 10 * 60_000),
    ] {
        let b = Bench::new();
        b.save(&Saved {
            route: route(at),
            ..last(AppId::Home)
        });
        let (_stop, _task) = b.start();
        b.streams(true);
        pass(30).await;
        assert!(!b.said("card"), "{at:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_card_waits_for_the_right_time_but_not_for_ever() {
    for (wait, shown) in [(100, true), (200, false)] {
        let b = Bench::new();
        b.save(&Saved {
            route: route(Some(NOON - 600_000)),
            ..last(AppId::Home)
        });
        *b.clock.0.lock().unwrap() = None;
        let (_stop, _task) = b.start();
        b.streams(true);
        pass(wait).await;
        assert!(!b.said("card"));
        b.clock.set(NOON);
        pass(10).await;
        assert_eq!(b.said("card"), shown, "after {wait} s");
    }
}

#[tokio::test(start_paused = true)]
async fn a_route_that_runs_already_is_not_asked_about() {
    let b = Bench::new();
    b.save(&Saved {
        route: route(Some(NOON)),
        ..last(AppId::Home)
    });
    let (_stop, _task) = b.start();
    b.events.publish(CoreEvent::Nav(NavStatus {
        navigating: true,
        ..NavStatus::default()
    }));
    b.streams(true);
    pass(30).await;
    assert!(!b.said("card"));
}

#[tokio::test(start_paused = true)]
async fn a_restart_of_the_daemon_alone_asks_and_starts_nothing() {
    let mut b = Bench::new();
    b.boot = "old".into();
    b.save(&Saved {
        route: route(Some(NOON)),
        ..last(AppId::Waze)
    });
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(40).await;
    assert_eq!(b.log(), ["start com.waze", "front Waze"]);
}

#[tokio::test(start_paused = true)]
async fn a_drive_is_followed() {
    let b = Bench::new();
    let (stop, task) = b.start();
    b.streams(true);
    pass(40).await;
    b.events.publish(CoreEvent::Foreground(AppId::Waze));
    b.events.publish(CoreEvent::Nav(NavStatus {
        navigating: true,
        app: Some(NavApp::Waze),
        destination: Some(camp()),
        ..NavStatus::default()
    }));
    let now = playing("spotify:track:two", 10_000, true);
    b.events.publish(CoreEvent::NowPlaying(Some(now.into())));
    b.sounds.store(true, Ordering::SeqCst);
    pass(65).await;
    let saved = b.saved();
    assert_eq!(saved.front, AppId::Waze);
    assert_eq!(saved.route.unwrap().destination.label, "Camp");
    let music = saved.music.unwrap();
    assert!(music.playing && music.player == Player::Spotify);
    assert!(music.item.position_ms >= 30_000, "it follows the song");

    // The power goes: first the car, then the sound, then everything.
    b.streams(false);
    b.sounds.store(false, Ordering::SeqCst);
    b.events.publish(CoreEvent::NowPlaying(None));
    b.events.publish(CoreEvent::Nav(NavStatus::default()));
    pass(20).await;
    let saved = b.saved();
    assert!(saved.music.unwrap().playing && saved.route.is_some());

    // The car is back and the driver has arrived and paused.
    b.streams(true);
    pass(20).await;
    let saved = b.saved();
    assert!(!saved.music.unwrap().playing && saved.route.is_none());
    stop.trigger();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_talk_does_not_count_as_a_pause() {
    let b = Bench::new();
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(40).await;
    let song = |on| {
        let now = playing("spotify:track:two", 10_000, on);
        b.events.publish(CoreEvent::NowPlaying(Some(now.into())));
        b.sounds.store(on, Ordering::SeqCst);
    };
    song(true);
    pass(10).await;
    let call = |status| {
        b.events.publish(CoreEvent::Call(CallState {
            status,
            ..CallState::default()
        }))
    };
    call(CallStatus::Active);
    song(false);
    pass(30).await;
    assert!(b.saved().music.unwrap().playing);
    call(CallStatus::Idle);
    pass(3).await;
    song(true);
    pass(10).await;
    assert!(b.saved().music.unwrap().playing);
    song(false);
    pass(10).await;
    assert!(!b.saved().music.unwrap().playing, "that was the driver");
}

#[tokio::test(start_paused = true)]
async fn android_is_asked_who_plays_only_while_something_is_heard() {
    let b = Bench::new();
    b.android.ready.store(true, Ordering::SeqCst);
    *b.android.music.lock().unwrap() = AndroidMusic::Playing;
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(120).await;
    assert_eq!(b.android.asked.load(Ordering::SeqCst), 0);
    b.sounds.store(true, Ordering::SeqCst);
    pass(150).await;
    assert_eq!(b.android.asked.load(Ordering::SeqCst), 3);
    let music = b.saved().music.unwrap();
    assert!(music.playing && music.player == Player::SpotifyApp);
    assert!(
        music.item.uri.is_none(),
        "the app does not say what it plays"
    );
}

#[tokio::test(start_paused = true)]
async fn android_is_not_asked_again_while_our_own_player_plays() {
    let b = Bench::new();
    b.android.ready.store(true, Ordering::SeqCst);
    let (_stop, _task) = b.start();
    b.streams(true);
    pass(20).await;
    let now = playing("spotify:track:two", 10_000, true);
    b.events.publish(CoreEvent::NowPlaying(Some(now.into())));
    b.sounds.store(true, Ordering::SeqCst);
    pass(300).await;
    assert_eq!(b.android.asked.load(Ordering::SeqCst), 1);
    let app = AppId::Android(SPOTIFY.into());
    b.events.publish(CoreEvent::Foreground(app));
    pass(100).await;
    assert_eq!(b.android.asked.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn turned_off_nothing_is_kept_and_nothing_comes_back() {
    let b = Bench::new();
    b.save(&Saved {
        music: song(Player::Spotify),
        route: route(Some(NOON)),
        ..last(AppId::Waze)
    });
    b.set("general.pick_up", false).await;
    b.set("general.play_at_start", false).await;
    // The power was cut in a write.
    let cut_off = b.dir.path().join("last_drive.json.tmp");
    std::fs::write(&cut_off, b"{").unwrap();
    let (stop, task) = b.start();
    b.streams(true);
    pass(60).await;
    assert!(b.log().is_empty());
    assert!(!b.path().exists(), "the destination is gone too");
    assert!(!cut_off.exists());
    stop.trigger();
    task.await.unwrap();
    assert!(!b.path().exists());
}

#[tokio::test(start_paused = true)]
async fn a_regular_stop_is_no_crash() {
    let b = Bench::new();
    b.save(&last(AppId::Waze));
    let (stop, task) = b.start();
    b.streams(true);
    pass(30).await;
    assert!(!b.saved().trying.is_empty());
    stop.trigger();
    task.await.unwrap();
    assert!(b.saved().trying.is_empty());
    assert_eq!(b.saved().front, AppId::Waze);
}

#[tokio::test(start_paused = true)]
async fn only_a_clock_that_was_set_is_right() {
    let dir = tempfile::tempdir().unwrap();
    let vehicle = VehicleBus::new(5_000);
    let mut clock = CarClock::new(vehicle, 5_000);
    clock.set = dir.path().join("synchronized");
    assert_eq!(clock.now(), None);
    std::fs::write(&clock.set, b"").unwrap();
    let now = clock.now().unwrap();
    assert!(now.abs_diff(unix_ms()) < 5_000);
    // Known once, it stays known.
    std::fs::remove_file(&clock.set).unwrap();
    sleep(Duration::from_secs(60)).await;
    assert!(clock.now().unwrap() >= now + 60_000);
}
