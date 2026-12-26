//! Tasks that keep the car screen's state true.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use carlink_apps::starlink::dish;
use carlink_apps::waydroid::AndroidHost;
use carlink_core::apps::AssistantPhase;
use carlink_core::ipc::{PairingState, SettingsSnapshot};
use carlink_core::nav::Guidance;
use carlink_core::wifi::WifiState;
use carlink_core::{
    AppId, AppLauncher, Config, CoreEvent, DishContact, DisplayInfo, EventBus, MotionState,
    Navigator, PhoneLists, ServiceResult, ShellEvent, Shutdown, SignInState, SpotifyStatus, Stamp,
    StarlinkStatus, Telephony, ToastLevel, VehicleBus, VideoPlayer,
};
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, watch};
use tokio::time::MissedTickBehavior;

use crate::hub::{Hub, Snapshot};
use crate::resume::Clock;
use crate::settings::{SHORTS_AUTOPLAY, Settings};
use crate::setup;
use crate::wifi::Wifi;

/// The page in front is asked this often, so that the keyboard opens soon
/// after a tap on its text field.
const PAGE_IN_FRONT: Duration = Duration::from_millis(500);

/// A player behind another app only feeds the car's now-playing line.
const PAGE_BEHIND: Duration = Duration::from_secs(3);

/// While its page is shown, the dish is asked again after this pause.
const DISH_EVERY: Duration = Duration::from_secs(2);

/// How often it is looked whether that page is shown.
const DISH_PAGE: Duration = Duration::from_millis(250);

/// So many questions in a row may stay without an answer before the page says so: a
/// Wi-Fi in a car loses one now and then.
const DISH_MISSES: u32 = 2;

/// How often the supply voltage is looked at. The kernel shows an alarm for about
/// two seconds.
const POWER_EVERY: Duration = Duration::from_secs(1);

/// How often it is looked whether the clock is set.
const CLOCK_EVERY: Duration = Duration::from_secs(1);

/// Said once after each start.
const LOW_POWER: &str = "Too little power. Use a stronger 5 V supply";

/// What the tasks read.
pub struct Sources {
    pub hub: Arc<Hub>,
    pub events: EventBus,
    pub settings: Arc<Settings>,
    /// Asks for a new settings summary.
    pub refresh: Arc<Notify>,
    pub launcher: Arc<dyn AppLauncher>,
    pub android: Arc<dyn AndroidHost>,
    pub navigator: Arc<dyn Navigator>,
    pub video: Arc<dyn VideoPlayer>,
    pub telephony: Arc<dyn Telephony>,
    pub vehicle: VehicleBus,
    pub carplay: carlink_airplay::CarPlayHandle,
    pub clock: Arc<dyn Clock>,
    pub wifi: Wifi,
}

/// Feeds the hub from the bus. `rx` must have been subscribed before anything
/// published.
pub async fn events(src: Arc<Sources>, mut rx: Receiver<CoreEvent>, mut shutdown: Shutdown) {
    list_apps(&src).await;
    let mut navigating = false;
    loop {
        let event = tokio::select! {
            () = shutdown.wait() => return,
            event = rx.recv() => event,
        };
        let event = match event {
            Ok(event) => event,
            Err(RecvError::Lagged(lost)) => {
                tracing::warn!(lost, "events lost; reading the state again");
                src.hub.lagged();
                resync(&src).await;
                continue;
            }
            Err(RecvError::Closed) => return,
        };
        let opened = matches!(event, CoreEvent::Foreground(_));
        match &event {
            // The session may have cost something.
            CoreEvent::Assistant(state) if state.phase == AssistantPhase::Idle => {
                src.refresh.notify_one();
            }
            CoreEvent::Spotify(_) => src.refresh.notify_one(),
            CoreEvent::Nav(status) if status.navigating != navigating => {
                navigating = status.navigating;
                let carplay = src.carplay.clone();
                tokio::spawn(async move {
                    if let Err(e) = carplay.set_turn_by_turn_active(navigating).await {
                        tracing::debug!(error = %e, "the car was not told about guidance");
                    }
                });
            }
            _ => {}
        }
        src.hub.on_core(event);
        if opened {
            let src = src.clone();
            tokio::spawn(async move { list_apps(&src).await });
        }
    }
}

async fn list_apps(src: &Sources) {
    if let Ok(apps) = src.launcher.list().await {
        src.hub.show(ShellEvent::Apps { apps });
    }
}

/// Reads every state that has a getter.
async fn resync(src: &Sources) {
    if let Ok(app) = src.launcher.foreground().await {
        src.hub.show(ShellEvent::Foreground { app });
    }
    if let Ok(status) = src.navigator.status().await {
        src.hub.show(ShellEvent::Nav(status));
    }
    let call = src.telephony.watch_calls().borrow().clone();
    src.hub.show(ShellEvent::Call(call));
    let lists = src.telephony.phone_lists();
    src.hub
        .show(ShellEvent::PhoneLists(PhoneLists::clone(&lists)));
    // Without it an opening picture could stay for an app that nobody opens any more.
    src.hub
        .show(ShellEvent::Android(src.android.shown_status()));
}

/// Without a car the screen has its standby size, the one of the last car. The shell is
/// told too: it may have run since a session with another size, and the compositor output
/// (`carlink_media::run_video`) and Android have this one.
pub fn standby(hub: &Hub, cfg: &Config) -> DisplayInfo {
    let display = DisplayInfo::new(cfg.shell.dev_width, cfg.shell.dev_height, 30);
    hub.show(ShellEvent::Display { display });
    display
}

/// Hands the car's display to the touch layer.
pub async fn display(
    mut rx: Receiver<CoreEvent>,
    display: watch::Sender<Option<DisplayInfo>>,
    cfg: Arc<Config>,
    mut shutdown: Shutdown,
) {
    loop {
        tokio::select! {
            () = shutdown.wait() => return,
            event = rx.recv() => match event {
                Ok(CoreEvent::Display(d)) => {
                    display.send_replace(Some(d));
                    if let Err(e) = cfg.remember_screen(d.width_px, d.height_px) {
                        tracing::info!(error = %e, "the size of the screen was not kept");
                    }
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
            }
        }
    }
}

/// Vehicle state at most once per second, motion changes and gates at once.
pub async fn vehicle(src: Arc<Sources>, mut shutdown: Shutdown) {
    let mut rx = src.vehicle.subscribe();
    // Data gets old without any event, so the motion is looked at every second.
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last: Option<MotionState> = None;
    loop {
        let due = tokio::select! {
            () = shutdown.wait() => return,
            _ = tick.tick() => true,
            changed = rx.changed() => {
                if changed.is_err() {
                    return;
                }
                false
            }
        };
        let cfg = src.settings.current();
        let motion = cfg.motion(&rx.borrow_and_update(), Stamp::now());
        if !due && last == Some(motion) {
            continue;
        }
        last = Some(motion);
        let video_allowed = cfg.safety.video_allowed(motion);
        src.hub.show(ShellEvent::Gates {
            keyboard_allowed: cfg.safety.keyboard_allowed(motion),
            video_allowed,
        });
        let state = Box::new(rx.borrow().clone());
        src.hub.show(ShellEvent::Vehicle { state, motion });
        if !video_allowed && src.hub.read(|s| s.video.playing) {
            // The shell covers the picture; the sound must stop with it.
            let video = src.video.clone();
            tokio::spawn(async move { video.pause().await });
        }
    }
}

/// Asks the player for its status while it is open.
pub async fn video(src: Arc<Sources>, mut shutdown: Shutdown) {
    loop {
        let (front, open) = src
            .hub
            .read(|s| (s.front() == AppId::YouTube, s.video.open));
        let pause = if front { PAGE_IN_FRONT } else { PAGE_BEHIND };
        tokio::select! {
            () = shutdown.wait() => return,
            () = tokio::time::sleep(pause) => {}
        }
        if !front && !open {
            continue;
        }
        let status = tokio::time::timeout(Duration::from_secs(5), src.video.status()).await;
        if let Ok(Ok(status)) = status
            && src.hub.read(|s| s.video != status)
        {
            src.events.publish(CoreEvent::Video(status));
        }
    }
}

/// Asks the Starlink dish at `addr` while its page is shown, and never else. The numbers
/// are forgotten with the page, so that it never opens with old ones.
pub async fn starlink(hub: Arc<Hub>, addr: String, mut shutdown: Shutdown) {
    let shown = |hub: &Hub| hub.has_screen() && hub.read(|s| s.front() == AppId::Starlink);
    let mut misses = 0;
    loop {
        let pause = if shown(&hub) {
            let status = tokio::select! {
                () = shutdown.wait() => return,
                status = dish::read(&addr) => status,
            };
            let lost = status.contact != DishContact::Reached;
            misses = if lost { misses + 1 } else { 0 };
            let known = hub.read(|s| s.starlink.contact) == DishContact::Reached;
            if shown(&hub) && !(lost && known && misses <= DISH_MISSES) {
                hub.show(ShellEvent::Starlink(status));
            }
            DISH_EVERY
        } else {
            hub.show(ShellEvent::Starlink(StarlinkStatus::default()));
            DISH_PAGE
        };
        // Leaving the page is noticed at once, for the one who comes back soon.
        let next = tokio::time::Instant::now() + pause;
        loop {
            tokio::select! {
                () = shutdown.wait() => return,
                () = tokio::time::sleep(DISH_PAGE.min(pause)) => {}
            }
            if !shown(&hub) || tokio::time::Instant::now() >= next {
                break;
            }
        }
    }
}

/// Keeps what the driver chose on the page of YouTube.
pub async fn shorts_autoplay(
    settings: Arc<Settings>,
    refresh: Arc<Notify>,
    mut chosen: watch::Receiver<bool>,
    mut shutdown: Shutdown,
) {
    loop {
        tokio::select! {
            () = shutdown.wait() => return,
            changed = chosen.changed() => if changed.is_err() { return },
        }
        let on = *chosen.borrow_and_update();
        if settings.current().apps.youtube.shorts_autoplay != on {
            // One that could not be saved holds until the next start; the log has it.
            let _ = settings.set(SHORTS_AUTOPLAY, on.into()).await;
            refresh.notify_one();
        }
    }
}

/// Follows the text field of the web page in front, while there is one.
pub async fn sign_in(src: Arc<Sources>, mut shutdown: Shutdown) {
    loop {
        tokio::select! {
            () = shutdown.wait() => return,
            () = tokio::time::sleep(PAGE_IN_FRONT) => {}
        }
        let look = src.hub.sign_in_look();
        let field = if src.hub.read(|s| s.front().is_web_page()) {
            let asked =
                tokio::time::timeout(Duration::from_secs(5), src.launcher.sign_in_field()).await;
            // A page that does not answer (it is loading) has no field.
            asked.ok().and_then(Result::ok).flatten()
        } else {
            None
        };
        src.hub.sign_in_field(look, field);
    }
}

/// Joins the two halves of the pairing screen.
pub async fn pairing(
    hub: Arc<Hub>,
    mut http: watch::Receiver<PairingState>,
    mut bluetooth: watch::Receiver<PairingState>,
    mut shutdown: Shutdown,
) {
    let (mut http_open, mut bluetooth_open) = (true, true);
    loop {
        let joined = join_pairing(&http.borrow_and_update(), &bluetooth.borrow_and_update());
        hub.show(ShellEvent::Pairing(joined));
        tokio::select! {
            () = shutdown.wait() => return,
            changed = http.changed(), if http_open => http_open = changed.is_ok(),
            changed = bluetooth.changed(), if bluetooth_open => bluetooth_open = changed.is_ok(),
            else => return,
        }
    }
}

/// Shows the next turn. When its source ends there is none.
pub async fn turns(
    hub: Arc<Hub>,
    mut turns: watch::Receiver<Option<Guidance>>,
    mut shutdown: Shutdown,
) {
    loop {
        let guidance = turns.borrow_and_update().clone();
        hub.show(ShellEvent::Turns { guidance });
        tokio::select! {
            () = shutdown.wait() => return,
            changed = turns.changed() => if changed.is_err() {
                hub.show(ShellEvent::Turns { guidance: None });
                return;
            },
        }
    }
}

fn join_pairing(http: &PairingState, bluetooth: &PairingState) -> PairingState {
    PairingState {
        http_code: http.http_code.clone(),
        http_code_expires_s: http.http_code_expires_s,
        http_url: http.http_url.clone(),
        setup_link: http.setup_link.clone(),
        http_devices: http.http_devices.clone(),
        ..bluetooth.clone()
    }
}

/// Keeps the settings summary current.
pub async fn settings(src: Arc<Sources>, mut shutdown: Shutdown) {
    let mut wifi = src.wifi.watch();
    // Only the Pi may have no battery for its clock.
    let unsure = || cfg!(target_os = "linux") && src.clock.now().is_none();
    let set = async {
        while unsure() {
            tokio::time::sleep(CLOCK_EVERY).await;
        }
    };
    tokio::pin!(set);
    let mut clock_unsure = unsure();
    loop {
        // Everything but the network is there at once: the first screen must
        // not wait for it.
        let net = wifi.borrow_and_update().clone();
        src.hub.show(ShellEvent::Settings(SettingsSnapshot {
            clock_unsure,
            ..summary(&src, &net).await
        }));
        tokio::select! {
            () = shutdown.wait() => return,
            () = src.refresh.notified() => {}
            // Its sender is in `src`, so it does not end.
            _ = wifi.changed() => {}
            () = &mut set, if clock_unsure => clock_unsure = false,
        }
    }
}

/// Writes down when the supply voltage gets too low and when it is good again,
/// with the clock and the temperature of the Pi: that explains a picture that
/// stutters. The driver is told once.
pub async fn power(hub: Arc<Hub>, events: EventBus, sys: PathBuf, mut shutdown: Shutdown) {
    let (mut was_low, mut told) = (false, false);
    let mut tick = tokio::time::interval(POWER_EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.wait() => return,
            _ = tick.tick() => {}
        }
        let sys = sys.clone();
        let look = tokio::task::spawn_blocking(move || {
            let (temperature_c, low) = setup::health(&sys.join("class"));
            (temperature_c, low, clock_mhz(&sys))
        });
        let Ok((temperature_c, low, clock_mhz)) = look.await else {
            continue;
        };
        if low != was_low {
            was_low = low;
            if low {
                tracing::warn!(?clock_mhz, ?temperature_c, "the supply voltage is too low");
            } else {
                tracing::info!(
                    ?clock_mhz,
                    ?temperature_c,
                    "the supply voltage is good again"
                );
            }
        }
        // Nobody sees a message without a screen.
        if low && !told && hub.has_screen() {
            told = true;
            events.toast(ToastLevel::Warning, LOW_POWER);
        }
    }
}

fn clock_mhz(sys: &Path) -> Option<u32> {
    let file = sys.join("devices/system/cpu/cpu0/cpufreq/scaling_cur_freq");
    let khz: u32 = std::fs::read_to_string(file).ok()?.trim().parse().ok()?;
    Some(khz / 1_000)
}

async fn summary(src: &Sources, net: &WifiState) -> SettingsSnapshot {
    let cfg = src.settings.current();
    let files = cfg.clone();
    let (openai_key, assistant_spend) = tokio::task::spawn_blocking(move || {
        (
            carlink_assistant::key_status(&files),
            carlink_assistant::spend(&files),
        )
    })
    .await
    .unwrap_or_default();
    SettingsSnapshot {
        default_nav_app: cfg.nav.default_app,
        allow_video_in_motion: cfg.safety.allow_video_in_motion,
        allow_keyboard_in_motion: cfg.safety.allow_keyboard_in_motion,
        bluetooth: cfg.phone.enabled && cfg.phone.bluetooth,
        phone_auto_connect: cfg.phone.auto_connect,
        phone_audio: cfg.phone.play_audio,
        phone_to_spotify: cfg.phone.to_spotify,
        imperial_units: cfg.general.units == carlink_core::config::Units::Imperial,
        assistant_enabled: cfg.assistant.enabled,
        openai_key,
        assistant_spend,
        spotify_account: Some(src.hub.read(|s| spotify_text(&s.spotify)).to_owned()),
        wifi_ssid: net.joined.clone(),
        online: net.online,
        clock_unsure: false,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pick_up: cfg.general.pick_up,
        play_at_start: cfg.general.play_at_start,
        shorts_autoplay: cfg.apps.youtube.shorts_autoplay,
        suggest_places: cfg.nav.suggest_places,
        look_up_streets: cfg.nav.look_up_streets,
        look: cfg.shell.look(),
        map_scale_pct: src.android.map_scale(),
    }
}

const fn spotify_text(status: &SpotifyStatus) -> &'static str {
    match status.web_api {
        SignInState::Unavailable => "Not set up",
        SignInState::SignedOut => "Signed out",
        SignInState::InProgress => "Signing in",
        SignInState::SignedIn => "Signed in",
    }
}

/// `Denied` while the keyboard or the video gate is closed.
pub fn gate(hub: &Hub, pick: fn((bool, bool)) -> bool, what: &str) -> ServiceResult<()> {
    if pick(hub.read(Snapshot::gates)) {
        Ok(())
    } else {
        Err(carlink_core::ServiceError::denied(format!(
            "{what} is off while driving"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_that_outlived_the_daemon_hears_the_standby_size() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.general.data_dir = dir.path().into();
        cfg.remember_screen(1334, 882).unwrap();
        cfg.use_last_screen();
        let hub = Hub::new(20);
        let display = standby(&hub, &cfg);
        assert_eq!((display.width_px, display.height_px), (1334, 882));
        assert_eq!(display.other_area, None, "no car, no other size");
        let told =
            |e: &ShellEvent| matches!(e, ShellEvent::Display { display: d } if *d == display);
        assert!(hub.attach().0.iter().any(told));
    }

    #[tokio::test]
    async fn the_dish_is_only_asked_while_its_page_is_shown() {
        // It counts who asks, and hangs up.
        let dish = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = dish.local_addr().unwrap().to_string();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        tokio::spawn(async move {
            while dish.accept().await.is_ok() {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let asked = || asked.load(std::sync::atomic::Ordering::SeqCst);
        let hub = Hub::new(20);
        let (stop, shutdown) = carlink_core::ShutdownHandle::new();
        let task = tokio::spawn(starlink(hub.clone(), addr, shutdown));
        let front = |app| hub.show(ShellEvent::Foreground { app });
        let contact = |hub: &Hub| hub.read(|s| s.starlink.contact);
        let some = async || tokio::time::sleep(Duration::from_millis(700)).await;
        front(AppId::Starlink);
        some().await;
        assert_eq!(asked(), 0, "nobody looks");
        let (_, _screen) = hub.attach();
        some().await;
        assert_eq!(asked(), 1);
        assert_eq!(contact(&hub), DishContact::Unreadable);
        front(AppId::Waze);
        some().await;
        assert_eq!(contact(&hub), DishContact::Asking, "nothing old is shown");
        tokio::time::sleep(DISH_EVERY).await;
        assert_eq!(asked(), 1);
        stop.trigger();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn autoplay_chosen_on_the_page_is_there_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.general.data_dir = dir.path().into();
        let settings = Arc::new(Settings::new(Arc::new(cfg.clone()), Default::default()));
        let (page, chosen) = watch::channel(false);
        let (_stop, shutdown) = carlink_core::ShutdownHandle::new();
        let refresh = Arc::new(Notify::new());
        let task = shorts_autoplay(settings.clone(), refresh.clone(), chosen, shutdown);
        tokio::spawn(task);
        page.send_replace(true);
        // The settings page hears of it once it is saved.
        let told = tokio::time::timeout(Duration::from_secs(5), refresh.notified());
        told.await.unwrap();
        assert!(settings.current().apps.youtube.shorts_autoplay);
        crate::settings::overlay(&mut cfg);
        assert!(cfg.apps.youtube.shorts_autoplay);
    }

    #[tokio::test]
    async fn too_little_power_is_told_once() {
        let sys = tempfile::tempdir().unwrap();
        let sensor = sys.path().join("class/hwmon/hwmon0");
        std::fs::create_dir_all(&sensor).unwrap();
        std::fs::write(sensor.join("name"), "rpi_volt\n").unwrap();
        let alarm = |on: bool| {
            // Replaced in one step, so that nobody reads an empty file.
            let new = sensor.join("new");
            std::fs::write(&new, if on { "1\n" } else { "0\n" }).unwrap();
            std::fs::rename(new, sensor.join("in0_lcrit_alarm")).unwrap();
        };
        let cpu = sys.path().join("devices/system/cpu/cpu0/cpufreq");
        std::fs::create_dir_all(&cpu).unwrap();
        std::fs::write(cpu.join("scaling_cur_freq"), "1500000\n").unwrap();
        assert_eq!(clock_mhz(sys.path()), Some(1_500));

        let hub = Hub::new(20);
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let (stop, shutdown) = carlink_core::ShutdownHandle::new();
        alarm(true);
        let task = tokio::spawn(power(hub.clone(), events, sys.path().into(), shutdown));
        // The screen comes while the alarm stays on.
        tokio::time::sleep(POWER_EVERY * 3 / 2).await;
        assert!(rx.try_recv().is_err());
        let _screen = hub.attach();
        let told = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await;
        let warning = ToastLevel::Warning;
        assert!(matches!(told, Ok(Ok(CoreEvent::Toast { level, .. })) if level == warning));
        for on in [false, true] {
            alarm(on);
            tokio::time::sleep(POWER_EVERY * 5 / 2).await;
        }
        assert!(rx.try_recv().is_err(), "once is enough");
        stop.trigger();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_turn_is_shown_once_for_each_change_and_ends_with_its_source() {
        let hub = Hub::new(20);
        let shown = |metres| {
            Some(Guidance {
                metres_to_turn: Some(metres),
                ..Guidance::default()
            })
        };
        let of = |event: &ShellEvent| match event {
            ShellEvent::Turns { guidance } => Some(guidance.clone()),
            _ => None,
        };
        let (source, seen) = watch::channel(shown(300));
        let (_stop, shutdown) = carlink_core::ShutdownHandle::new();
        let (_, mut screen) = hub.attach();
        let task = tokio::spawn(turns(hub.clone(), seen, shutdown));
        let mut next = async || of(&screen.recv().await.unwrap()).unwrap();
        assert_eq!(next().await, shown(300));
        // The watch repeats itself each second; the screen gets only news.
        source.send_replace(shown(300));
        tokio::task::yield_now().await;
        source.send_replace(shown(280));
        assert_eq!(next().await, shown(280));
        // A new shell gets it, and a new one after the end gets the end.
        assert_eq!(hub.attach().0.iter().find_map(of), Some(shown(280)));
        drop(source);
        assert_eq!(next().await, None);
        task.await.unwrap();
        assert_eq!(hub.attach().0.iter().find_map(of), Some(None));
    }

    #[test]
    fn pairing_takes_each_half_from_its_owner() {
        let http = PairingState {
            http_code: Some("123456".into()),
            setup_link: Some("http://192.0.2.1/#x".into()),
            bluetooth_discoverable: true,
            ..PairingState::default()
        };
        let bluetooth = PairingState {
            http_code: Some("wrong".into()),
            bluetooth_passkey: Some("42".into()),
            ..PairingState::default()
        };
        let joined = join_pairing(&http, &bluetooth);
        assert_eq!(joined.http_code.as_deref(), Some("123456"));
        assert!(joined.setup_link.is_some());
        assert_eq!(joined.bluetooth_passkey.as_deref(), Some("42"));
        assert!(!joined.bluetooth_discoverable);
    }
}
