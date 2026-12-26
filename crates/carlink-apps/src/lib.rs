//! `carlink-apps`: navigation, music, video, app launching and the
//! phone-facing destination API (spec 06, spec 09).
//!
//! [`start`] wires the services together and returns [`Apps`]. Everything
//! Linux-only (Waydroid, the kiosk browser, the Wi-Fi address lookup) is
//! behind `cfg(target_os = "linux")` where it cannot compile elsewhere; the
//! platform-neutral logic is tested on every host.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::tailnet::Tailnet;
use carlink_core::ServiceError;
use carlink_core::ServiceResult;
use carlink_core::Shutdown;
use carlink_core::ShutdownHandle;
use carlink_core::ToastLevel;
use carlink_core::config::{Config, MockLocationMethod};
use carlink_core::event::{CoreEvent, EventBus, LinkPhase};
use carlink_core::nav::Guidance;
use carlink_core::patience::{Patience, Say};
use carlink_core::pictures::PictureMeter;
use carlink_core::services::{AppLauncher, MusicPlayer, Navigator, VideoPlayer};
use carlink_core::task::keep_running;
use carlink_core::vehicle::VehicleBus;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub mod accounts;
pub mod android_health;
pub mod android_size;
mod android_start;
mod android_watch;
pub mod app_link;
pub mod app_screen;
pub mod cdp;
#[cfg(feature = "librespot")]
mod connect;
#[cfg(feature = "librespot")]
mod discovery;
pub mod encode;
mod field;
pub mod focus;
pub mod geocode;
pub mod http;
pub mod launcher;
pub mod links;
pub mod location;
pub mod location_feed;
mod map_care;
pub mod nav_control;
pub mod navigation;
pub mod pairing;
pub mod process;
pub mod router;
pub mod routine;
pub mod seal;
pub mod setup;
pub mod sharpness;
mod sharpness_watch;
pub mod signin;
pub mod spotify;
#[cfg(feature = "librespot")]
mod spotify_catalog;
pub mod spotify_device;
pub mod spotify_local;
pub mod spotify_pages;
pub mod spotify_pictures;
pub mod starlink;
pub mod store;
pub mod tailnet;
#[cfg(test)]
mod testkit;
pub mod turns;
pub mod uri;
pub mod video_sound;
pub mod waydroid;
pub mod waze;
pub mod windows;
pub mod youtube;

pub use accounts::SpotifyAccounts;
pub use pairing::{PairError, PairingManager};
pub use router::{DestinationRouter, Submission};

use app_link::AppLink;
use focus::{FocusedMusic, FocusedVideo, Wishes};
use nav_control::NavControl;
use process::ChildEnv;
use setup::Setup;
use spotify::SpotifyPlayer;
use turns::Turns;
use waydroid::{AndroidHost, Waydroid};
use waze::WazeOptions;
use youtube::YouTubePlayer;

/// How often the phone API checks which address the Wi-Fi interface has.
pub const HTTP_POLL: Duration = Duration::from_secs(5);

/// Pause before the phone API binds again after its server stopped by itself.
pub const HTTP_RESTART_PAUSE: Duration = Duration::from_secs(1);

/// How often the container is asked whether it is ready.
const CONTAINER_HEARTBEAT: Duration = Duration::from_secs(10);

/// Heartbeats between two looks at the installed apps ...
const APPS_EVERY: u32 = 3;

/// ... and while a map is the app in front: each look starts a program and asks
/// Android, and nobody installs anything then.
const APPS_EVERY_MAP: u32 = 30;

/// The boot start of the container is no trouble until it fails for this long.
const BOOT_PATIENCE: Duration = Duration::from_secs(60);

/// First and longest pause before the boot start of the container is repeated.
const BOOT_RETRY: (Duration, Duration) = (Duration::from_secs(10), Duration::from_secs(300));

/// Day or night has to last this long before Android is told: under a bridge the
/// car changes its mind. It is also how often Android and the route are asked for.
const NIGHT_SETTLE: Duration = Duration::from_secs(5);

/// Longest pause after Android refused, or while its apps show a route.
const NIGHT_RETRY: Duration = Duration::from_secs(60);

/// Timeout of the Spotify client (Web API and token calls).
pub const SPOTIFY_TIMEOUT: Duration = Duration::from_secs(10);

/// Failures that stop the apps service from starting.
#[derive(Debug, thiserror::Error)]
pub enum AppsError {
    /// The HTTP client could not be built.
    #[error("HTTP client could not start: {0}")]
    Client(String),
}

/// What the apps service uses from the rest of the car.
#[derive(Debug, Clone)]
pub struct AppsDeps {
    /// Vehicle state, for range, fuel and position decisions.
    pub vehicle: VehicleBus,
    /// Event bus shared by all services.
    pub events: EventBus,
    /// How smoothly the picture on the car moves.
    pub pictures: Arc<PictureMeter>,
}

/// The running apps service.
pub struct Apps {
    /// Navigation: destinations, places, fuel and cancel.
    pub navigator: Arc<dyn Navigator>,
    /// The same, for whoever knows the usual places.
    pub maps: Arc<navigation::NavigationService>,
    /// Spotify, with the one-media-owner rule applied.
    pub music: Arc<dyn MusicPlayer>,
    /// YouTube, with the one-media-owner rule applied.
    pub video: Arc<dyn VideoPlayer>,
    /// App launcher and foreground tracking.
    pub launcher: Arc<dyn AppLauncher>,
    /// Phone pairing (open a code, list and revoke devices).
    pub pairing: PairingManager,
    /// Destination router used by the phone API and the shell.
    pub router: DestinationRouter,
    /// The two Spotify sign-ins for the Settings screen.
    pub spotify: SpotifyAccounts,
    /// The Android container.
    pub android: Arc<dyn AndroidHost>,
    /// The Spotify player in this process, when there is one.
    pub player: Option<Arc<dyn spotify_local::LocalPlayer>>,
    /// What the driver wants from the players. The daemon notes the phone there.
    pub wishes: Wishes,
    /// Whether the next Short comes by itself. The driver may change it on the page; the
    /// daemon keeps it.
    pub shorts_autoplay: watch::Receiver<bool>,
    /// The setup page; the daemon attaches what it knows of the car.
    pub setup: Setup,
    /// The next turn, sent again each second while there is one; `None` unless
    /// `nav.control.turns` is on. See [`turns::Turns::watch`].
    pub turns: Option<watch::Receiver<Option<Guidance>>>,
    /// Ends at shutdown when the browser with the Starlink account has written down its
    /// cookies and is gone.
    pub account_window: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for Apps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Apps").finish_non_exhaustive()
    }
}

/// IPv4 address and netmask of the named interface, when it exists and is up.
#[cfg(target_os = "linux")]
fn interface_ipv4(name: &str) -> Option<(Ipv4Addr, Ipv4Addr)> {
    let list = if_addrs::get_if_addrs().ok()?;
    list.into_iter().find_map(|i| match i.addr {
        if_addrs::IfAddr::V4(v4) if i.name == name && !v4.ip.is_loopback() => {
            Some((v4.ip, v4.netmask))
        }
        _ => None,
    })
}

#[cfg(not(target_os = "linux"))]
fn interface_ipv4(_name: &str) -> Option<(Ipv4Addr, Ipv4Addr)> {
    None
}

/// Netmask of an IPv4 address on this host, looked up by address.
#[cfg(target_os = "linux")]
fn netmask_of(ip: Ipv4Addr) -> Option<Ipv4Addr> {
    let list = if_addrs::get_if_addrs().ok()?;
    list.into_iter().find_map(|i| match i.addr {
        if_addrs::IfAddr::V4(v4) if v4.ip == ip => Some(v4.netmask),
        _ => None,
    })
}

#[cfg(not(target_os = "linux"))]
fn netmask_of(_ip: Ipv4Addr) -> Option<Ipv4Addr> {
    None
}

/// The address to bind: the explicit `bind_addr`, else the interface's IPv4.
/// Never `0.0.0.0`: an unspecified or non-IPv4 answer yields `None`.
pub fn bind_address(cfg: &Config) -> Option<IpAddr> {
    if let Some(text) = cfg.http.bind_addr.as_deref() {
        return text
            .parse::<IpAddr>()
            .ok()
            .filter(|ip| !ip.is_unspecified());
    }
    interface_ipv4(&cfg.http.interface).map(|(ip, _)| IpAddr::V4(ip))
}

/// Host header values the phone API accepts for this car.
pub fn allowed_hosts(cfg: &Config, bind: IpAddr) -> Vec<String> {
    vec![
        format!("{}.local", cfg.http.hostname),
        cfg.http.hostname.clone(),
        bind.to_string(),
    ]
}

/// Which peers the phone API accepts for a bind address: loopback binds
/// (bench) accept everything reaching them; a network address accepts only
/// its own subnet (spec 09 9.1).
pub fn peer_net(bind: IpAddr) -> http::PeerNet {
    match bind {
        IpAddr::V4(ip) if ip.is_loopback() => http::PeerNet::Any,
        IpAddr::V6(ip) if ip.is_loopback() => http::PeerNet::Any,
        IpAddr::V4(ip) => {
            let mask = netmask_of(ip).unwrap_or(Ipv4Addr::new(255, 255, 255, 0));
            http::PeerNet::Subnet(ip, mask)
        }
        IpAddr::V6(_) => http::PeerNet::Deny,
    }
}

/// Runs the phone API on a bound listener until shutdown or a server error.
type ServeFn = Arc<
    dyn Fn(
            tokio::net::TcpListener,
            http::ApiState,
            Shutdown,
        ) -> futures_util::future::BoxFuture<'static, std::io::Result<()>>
        + Send
        + Sync,
>;

/// The real server: [`http::serve`].
fn serve_api() -> ServeFn {
    Arc::new(|listener, state, stop| Box::pin(http::serve(listener, state, stop)))
}

/// The two networks the phone API listens on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Road {
    /// The Wi-Fi of the car. The QR code names this address.
    Wifi,
    /// Tailscale, for the owner away from the car.
    Tailnet,
}

impl Road {
    fn address(self, cfg: &Config) -> Option<IpAddr> {
        match self {
            Self::Wifi => bind_address(cfg),
            Self::Tailnet => interface_ipv4(&cfg.http.tailscale_interface)
                .map(|(ip, _)| ip)
                .filter(|ip| tailnet::is_tailnet_address(*ip))
                .map(IpAddr::V4),
        }
    }
}

/// Everything the phone API server needs, cloned into each bind.
#[derive(Clone)]
struct HttpContext {
    road: Road,
    cfg: Arc<Config>,
    pairing: PairingManager,
    router: DestinationRouter,
    nav: Arc<navigation::NavigationService>,
    host: Arc<dyn AndroidHost>,
    setup: Setup,
    serve: ServeFn,
}

/// One bound phone API server.
struct BoundApi {
    ip: IpAddr,
    /// Dropping it stops the server.
    _stop: ShutdownHandle,
    /// The serve task; finished when the server stopped by itself.
    task: JoinHandle<()>,
}

/// Resolves when the serve task of `current` ends; never without a server.
async fn server_ended(current: &mut Option<BoundApi>) {
    match current.as_mut() {
        Some(bound) => {
            let _ = (&mut bound.task).await;
        }
        None => std::future::pending().await,
    }
}

/// Starts the apps service. Returns once the services exist; background
/// tasks (the phone API, the media guard and the feeds) stop when `shutdown`
/// fires. Nothing here waits for the network or the container.
pub async fn start(
    cfg: Arc<Config>,
    deps: AppsDeps,
    shutdown: Shutdown,
) -> Result<Apps, AppsError> {
    let timeout = Duration::from_millis(cfg.nav.geocoder.timeout_ms);
    let client =
        geocode::build_client(timeout).map_err(|e| AppsError::Client(e.message().to_string()))?;
    let spotify_client = geocode::build_client(SPOTIFY_TIMEOUT)
        .map_err(|e| AppsError::Client(e.message().to_string()))?;

    // Chromium and Waydroid are Wayland clients of the car's compositor: its
    // socket comes from the configuration, never from the daemon's own
    // environment.
    let session_env = ChildEnv::session(&cfg.media);
    let waydroid = Waydroid::new(cfg.apps.waydroid.clone(), session_env.clone());
    // Android is not running yet: it is only remembered.
    let _ = waydroid.set_zoom(cfg.shell.app_size_pct).await;
    waydroid.set_screen((cfg.shell.dev_width, cfg.shell.dev_height), None);
    waydroid.set_theme(cfg.shell.theme);
    let scales = cfg.general.data_dir.join("map_sharpness.json");
    waydroid.remember_scales_in(scales, cfg.nav.default_app);
    waydroid.set_map_quality(cfg.shell.map_quality).await;
    let host: Arc<dyn AndroidHost> = waydroid.clone();
    let keys = cfg.clone();
    let load_key: geocode::LoadKey = Arc::new(move |p: &Path| keys.load_secret(p));
    let providers = geocode::providers_from_config(&client, &cfg.nav.geocoder, load_key);
    let geo = Arc::new(geocode::GeocoderChain::new(
        providers,
        cfg.nav.geocoder.min_chars,
    ));
    let last_resort = Arc::new(geocode::NominatimGeocoder::new(
        client.clone(),
        &cfg.nav.geocoder.nominatim_base,
        &cfg.nav.geocoder.language,
    ));

    let (link, turns) = link_to_android(&cfg, &deps.vehicle, &shutdown);
    let mut nav = navigation::NavigationService::new(
        cfg.clone(),
        deps.vehicle.clone(),
        deps.events.clone(),
        host.clone(),
        geo,
        Some(last_resort),
    );
    if let Some(link) = &link {
        nav = nav.with_control(NavControl::new(link.clone(), waze_options(&cfg)));
    }
    if let Some(turns) = &turns {
        turns.follow_route(nav.route_app());
        nav = nav.with_turns(turns.watch()).with_signs(turns.signs());
    }
    let nav = Arc::new(nav);
    let turns = turns.map(|turns| turns.watch());
    let router = DestinationRouter::new(
        cfg.clone(),
        nav.clone(),
        deps.events.clone(),
        host.clone(),
        client.clone(),
    );
    let pairing = PairingManager::load(cfg.http.clone());
    let youtube = Arc::new(YouTubePlayer::new(
        cfg.apps.youtube.clone(),
        session_env.clone(),
        deps.events.clone(),
    ));
    #[cfg(feature = "librespot")]
    let device_client = spotify_client.clone();
    let spotify = Arc::new(SpotifyPlayer::new(
        cfg.clone(),
        spotify_client,
        deps.events.clone(),
    ));
    let sign_in = Arc::new(signin::SignInWindow::new(
        cfg.apps.youtube.clone(),
        session_env.clone(),
        sign_in_hosts(&cfg),
        return_ports(&cfg),
    ));
    let account = Arc::new(starlink::AccountWindow::new(
        cfg.apps.starlink.clone(),
        cfg.apps.youtube.clone(),
        session_env.clone(),
        deps.events.clone(),
    ));
    let account = {
        let (window, stop, events) = (account.clone(), shutdown.clone(), deps.events.clone());
        // Subscribed here, so that the first run misses nothing.
        let mut first = Some(events.subscribe());
        let watched = keep_running("Starlink account", shutdown.clone(), move || {
            let news = first.take().unwrap_or_else(|| events.subscribe());
            window.clone().run(news, stop.clone())
        });
        (account, tokio::spawn(watched))
    };
    let (account, account_window) = account;
    let launcher = Arc::new(launcher::Launcher::new(
        cfg.clone(),
        host.clone(),
        youtube.clone(),
        sign_in.clone(),
        account,
        nav.clone(),
        deps.events.clone(),
    ));

    let windows = Arc::new(windows::Compositor::new(&cfg.media));
    {
        let launcher = launcher.clone();
        let windows = windows.clone();
        let (events, stop) = (deps.events.clone(), shutdown.clone());
        // Subscribed here, so that the first run misses nothing.
        let mut first = Some(events.subscribe());
        tokio::spawn(keep_running("foreground", shutdown.clone(), move || {
            launcher::follow_foreground(
                launcher.clone(),
                windows.clone(),
                first.take().unwrap_or_else(|| events.subscribe()),
                stop.clone(),
            )
        }));
    }

    spotify::spawn_poller(spotify.clone(), shutdown.clone());
    navigation::spawn_arrival_watch(nav.clone(), deps.vehicle.clone(), shutdown.clone());
    let wishes = Wishes::default();
    {
        let (video, events, stop) = (youtube.clone(), deps.events.clone(), shutdown.clone());
        tokio::spawn(keep_running("Shorts guard", shutdown.clone(), move || {
            shorts_guard(events.clone(), video.clone(), stop.clone())
        }));
    }
    {
        let video = youtube.clone() as Arc<dyn VideoPlayer>;
        let music = spotify.clone() as Arc<dyn MusicPlayer>;
        let (events, stop) = (deps.events.clone(), shutdown.clone());
        let wishes = wishes.clone();
        tokio::spawn(keep_running("media guard", shutdown.clone(), move || {
            media_guard(
                events.clone(),
                video.clone(),
                music.clone(),
                wishes.clone(),
                stop.clone(),
            )
        }));
    }

    {
        let sound = video_sound::VideoSound {
            cfg: cfg.apps.youtube.clone(),
            video: youtube.clone(),
            music: spotify.clone(),
            android: host.clone(),
            wishes: wishes.clone(),
            events: deps.events.clone(),
        };
        let stop = shutdown.clone();
        tokio::spawn(keep_running("video sound", shutdown.clone(), move || {
            sound.clone().run(stop.clone())
        }));
    }

    if cfg.apps.waydroid.enabled {
        let (android, events, stop) = (host.clone(), deps.events.clone(), shutdown.clone());
        let wishes = wishes.clone();
        tokio::spawn(keep_running(
            "Android media guard",
            shutdown.clone(),
            move || {
                android_guard(
                    events.clone(),
                    android.clone(),
                    wishes.clone(),
                    stop.clone(),
                )
            },
        ));
        let calm = sharpness_watch::spawn(&waydroid, &launcher, &deps, &shutdown);
        let ride = sharpness_watch::Ride::new(&waydroid, &launcher, &nav, calm);
        android_watch::spawn(&waydroid, &launcher, &nav, ride, &deps.events, &shutdown);
        map_care::spawn(&waydroid, &launcher, &nav, &deps.events, &shutdown);
        spawn_window_mover(&waydroid, windows, shutdown.clone());
        let right = TurnRight::new(host.clone(), turns.is_some());
        spawn_container_tasks(
            &cfg,
            &waydroid,
            &host,
            &nav,
            &deps,
            link,
            right,
            shutdown.clone(),
        );
    }
    #[cfg(feature = "librespot")]
    let mut device_stored = None;
    #[cfg_attr(not(feature = "librespot"), allow(unused_mut))]
    let mut player: Option<Arc<dyn spotify_local::LocalPlayer>> = None;
    #[cfg(feature = "librespot")]
    let device: accounts::Slot = if cfg.apps.spotify.enabled && cfg.apps.spotify.connect_device {
        let device = connect::ConnectDevice::spawn(
            cfg.clone(),
            session_env.clone(),
            deps.events.clone(),
            device_client,
            shutdown.clone(),
        );
        device_stored = Some(device.stored());
        let playing = spotify_local::LocalPlayer::playing(device.as_ref());
        let video = youtube.clone() as Arc<dyn VideoPlayer>;
        let noted = wishes.clone();
        let stop = shutdown.clone();
        tokio::spawn(keep_running("one player", shutdown.clone(), move || {
            focus::yield_to_local(playing.clone(), video.clone(), noted.clone(), stop.clone())
        }));
        spotify.attach_local(device.clone());
        player = Some(device.clone());
        Ok(Arc::new(device))
    } else {
        Err(DEVICE_OFF)
    };
    #[cfg(not(feature = "librespot"))]
    let device: accounts::Slot = Err(
        if cfg.apps.spotify.enabled && cfg.apps.spotify.connect_device {
            "The Spotify player is not part of this build"
        } else {
            DEVICE_OFF
        },
    );
    #[cfg(not(feature = "librespot"))]
    if cfg.apps.spotify.enabled && cfg.apps.spotify.connect_device {
        tracing::warn!(
            device = %cfg.apps.spotify.device_name,
            "apps.spotify.connect_device is set but this build lacks the cargo feature \
             `librespot`: there is no Connect device on the Pi, so Spotify only plays when \
             another Connect device with this name is online"
        );
    }
    if spotify.configured() {
        // One reminder at start when Spotify is set up but nobody signed in.
        let player = spotify.clone();
        let events = deps.events.clone();
        tokio::spawn(async move {
            if !player.signed_in().await {
                tracing::warn!("Spotify has no saved sign-in");
                events.toast(ToastLevel::Warning, spotify::NOT_SIGNED_IN_TOAST);
            }
        });
    }

    let web_api: accounts::Slot = if !cfg.apps.spotify.enabled {
        Err("Spotify is turned off")
    } else {
        // Without a client ID it says so itself; the owner can add one.
        Ok(Arc::new(spotify.clone()))
    };
    let accounts = SpotifyAccounts::new(
        web_api,
        device,
        launcher.clone(),
        sign_in.watch(),
        deps.events.clone(),
    )
    .await;
    tokio::spawn(watch_refusal(
        spotify.refused(),
        accounts.clone(),
        shutdown.clone(),
    ));

    #[cfg(feature = "librespot")]
    if let Some(stored) = device_stored {
        let (accounts, stop) = (accounts.clone(), shutdown.clone());
        tokio::spawn(keep_running(
            "Spotify player",
            shutdown.clone(),
            move || watch_device(stored.clone(), accounts.clone(), stop.clone()),
        ));
    }

    let setup = Setup::new(
        cfg.clone(),
        client,
        pairing.clone(),
        spotify.clone(),
        accounts.clone(),
    );
    if cfg.http.enabled {
        let ctx = HttpContext {
            road: Road::Wifi,
            cfg: cfg.clone(),
            pairing: pairing.clone(),
            router: router.clone(),
            nav: nav.clone(),
            host: host.clone(),
            setup: setup.clone(),
            serve: serve_api(),
        };
        if !cfg.http.tailscale_interface.is_empty() {
            let far = HttpContext {
                road: Road::Tailnet,
                ..ctx.clone()
            };
            let (bound_tx, stop) = (watch::channel(None).0, shutdown.clone());
            let name = "phone API over Tailscale";
            tokio::spawn(keep_running(name, shutdown.clone(), move || {
                http_supervisor(far.clone(), stop.clone(), bound_tx.clone())
            }));
        }
        let (bound_tx, _bound_rx) = watch::channel(None);
        let stop = shutdown.clone();
        tokio::spawn(keep_running("phone API", shutdown.clone(), move || {
            http_supervisor(ctx.clone(), stop.clone(), bound_tx.clone())
        }));
    }

    let music: Arc<dyn MusicPlayer> = Arc::new(FocusedMusic::new(
        spotify.clone(),
        youtube.clone(),
        wishes.clone(),
    ));
    let video: Arc<dyn VideoPlayer> = Arc::new(FocusedVideo::new(
        youtube.clone(),
        spotify.clone(),
        wishes.clone(),
    ));
    Ok(Apps {
        navigator: nav.clone(),
        maps: nav,
        music,
        video,
        launcher,
        pairing,
        router,
        spotify: accounts,
        android: host,
        player,
        wishes,
        shorts_autoplay: youtube.shorts_autoplay(),
        setup,
        turns,
        account_window,
    })
}

/// The link that reads and presses the navigation apps. The app gets its token
/// when it is started for the position, so without that there is no link, and
/// without a link there are no turns.
fn link_to_android(
    cfg: &Config,
    vehicle: &VehicleBus,
    shutdown: &Shutdown,
) -> (Option<Arc<AppLink>>, Option<Arc<Turns>>) {
    let android = &cfg.apps.waydroid;
    if !cfg.nav.control.enabled || !android.enabled {
        return (None, None);
    }
    if !android.mock_location || android.mock_location_method == MockLocationMethod::Shell {
        tracing::info!("voice control of the navigation apps needs the Android location helper");
        return (None, None);
    }
    let control = &cfg.nav.control;
    let turns = control.turns.then(|| {
        let dir = &cfg.general.data_dir;
        Turns::spawn(
            dir,
            Some(&control.waze_labels),
            control.diagnostic,
            vehicle.clone(),
            shutdown.clone(),
        )
    });
    let link = AppLink::spawn(
        location_feed::bridge_address,
        app_link::LINK_PORT,
        turns.clone(),
        shutdown.clone(),
    );
    (Some(link), turns)
}

fn waze_options(cfg: &Config) -> WazeOptions {
    let control = &cfg.nav.control;
    let diagnostic = || cfg.general.data_dir.join("waze-screen.txt");
    WazeOptions {
        labels: Some(control.waze_labels.clone()),
        diagnostic: control.diagnostic.then(diagnostic),
    }
}

/// Why the Connect device cannot be signed in when it is not configured.
const DEVICE_OFF: &str = "The Spotify player on this Pi is turned off";

/// Hosts a sign-in page may be on: Spotify's, and the configured one.
fn sign_in_hosts(cfg: &Config) -> Vec<String> {
    let configured = url::Url::parse(&cfg.apps.spotify.accounts_base)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string));
    let mut hosts = vec![signin::SPOTIFY_ACCOUNTS_HOST.to_string()];
    hosts.extend(configured.filter(|h| h != signin::SPOTIFY_ACCOUNTS_HOST));
    hosts
}

/// The loopback ports a sign-in returns to.
fn return_ports(cfg: &Config) -> Vec<u16> {
    let web_api = url::Url::parse(&cfg.apps.spotify.redirect_uri)
        .ok()
        .and_then(|u| u.port());
    web_api
        .into_iter()
        .chain([spotify_device::DEVICE_LOGIN_PORT])
        .collect()
}

/// Follows the sign-in of the player: a tap in the Spotify app on a phone, or
/// a refusal by Spotify.
#[cfg(feature = "librespot")]
async fn watch_device(
    mut stored: watch::Receiver<bool>,
    accounts: SpotifyAccounts,
    mut stop: Shutdown,
) {
    loop {
        tokio::select! {
            _ = stop.wait() => return,
            changed = stored.changed() => {
                if changed.is_err() {
                    return;
                }
                let signed_in = *stored.borrow_and_update();
                accounts.device_changed(signed_in).await;
            }
        }
    }
}

/// Shows the account as signed out when Spotify refuses the stored sign-in.
async fn watch_refusal(
    mut refused: watch::Receiver<bool>,
    accounts: SpotifyAccounts,
    mut stop: Shutdown,
) {
    loop {
        tokio::select! {
            _ = stop.wait() => return,
            changed = refused.changed() => {
                if changed.is_err() {
                    return;
                }
                if *refused.borrow_and_update() {
                    accounts.web_api_lost();
                }
            }
        }
    }
}

/// `true` when the container just became ready (it was not at the last check).
const fn became_ready(was_ready: bool, ready: bool) -> bool {
    ready && !was_ready
}

/// Without the link to our app in Android the accessibility service of that app
/// is switched off, once for each start of Android: it may be on from before.
struct Unlink {
    /// `None` with a link.
    host: Option<Arc<dyn AndroidHost>>,
    done: bool,
}

impl Unlink {
    const fn new(host: Option<Arc<dyn AndroidHost>>) -> Self {
        Self { host, done: false }
    }

    /// Tried again at the next heartbeat while Android still starts.
    async fn beat(&mut self, ready: bool) {
        if !ready {
            self.done = false;
        }
        let Some(host) = self.host.as_ref().filter(|_| ready && !self.done) else {
            return;
        };
        self.done = match host.companion_installed().await {
            Ok(false) => true,
            Ok(true) => host.unlink_companion().await.is_ok(),
            Err(_) => false,
        };
    }
}

/// Gives our app in Android the right to read notifications, or takes it away,
/// once for each start of Android: the switch may have changed since the last.
struct TurnRight {
    host: Arc<dyn AndroidHost>,
    on: bool,
    /// How many more heartbeats may try it.
    tries: u32,
}

impl TurnRight {
    /// An Android that refuses is not asked for ever.
    const TRIES: u32 = 5;

    const fn new(host: Arc<dyn AndroidHost>, on: bool) -> Self {
        Self {
            host,
            on,
            tries: Self::TRIES,
        }
    }

    async fn beat(&mut self, ready: bool) {
        if !ready {
            self.tries = Self::TRIES;
        }
        if !ready || self.tries == 0 {
            return;
        }
        let allowed = match self.host.companion_installed().await {
            Ok(true) => self.host.allow_turns(self.on).await,
            Ok(false) => Ok(false),
            // Android still starts: that is not a refusal.
            Err(_) => return,
        };
        match allowed {
            Ok(done) => {
                self.tries = 0;
                if self.on && !done {
                    tracing::warn!("the next turn needs version 4 of the Android helper app");
                }
            }
            Err(e) => {
                self.tries -= 1;
                if self.tries == 0 {
                    tracing::warn!(
                        on = self.on,
                        detail = e.message(),
                        "the right to read turns"
                    );
                }
            }
        }
    }
}

/// Starts the container at boot. The session bus and the compositor may come
/// later than the daemon, so a failed start is tried again until one works.
async fn until_started<F>(start: impl Fn() -> F, mut stop: Shutdown)
where
    F: Future<Output = Result<(), carlink_core::ServiceError>>,
{
    let mut pause = BOOT_RETRY.0;
    let mut patience = Patience::new(BOOT_PATIENCE);
    loop {
        tokio::select! {
            _ = stop.wait() => return,
            started = start() => match started {
                Ok(()) => {
                    tracing::info!("Waydroid started at boot");
                    return;
                }
                Err(e) => match patience.failed(false) {
                    Say::Info => {
                        tracing::info!(kind = e.kind(), "Waydroid has not started yet; trying again");
                    }
                    Say::Warn => {
                        tracing::warn!(kind = e.kind(), "Waydroid does not start; trying again");
                    }
                    Say::Quiet => {
                        tracing::debug!(kind = e.kind(), "Waydroid still does not start");
                    }
                },
            }
        }
        tokio::select! {
            _ = stop.wait() => return,
            _ = tokio::time::sleep(pause) => pause = (pause * 2).min(BOOT_RETRY.1),
        }
    }
}

/// Moves Android's window after each change of its size.
fn spawn_window_mover(
    waydroid: &Arc<Waydroid>,
    windows: Arc<windows::Compositor>,
    mut stop: Shutdown,
) {
    let mut wanted = waydroid.window_place();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = stop.wait() => return,
                changed = wanted.changed() => if changed.is_err() { return },
            }
            let place = *wanted.borrow_and_update();
            if let Some(place) = place {
                windows.place_android(place).await;
            }
        }
    });
}

/// Gives Android the size of the car's screen, at once when it runs. The sizes
/// are taken in beside the work, which can take a minute: none may be missed.
fn follow_display(android: Arc<Waydroid>, events: EventBus, stop: Shutdown) {
    let (new_size, mut wanted) = watch::channel(());
    let mut events = events.subscribe();
    let (sizes, mut ends) = (android.clone(), stop.clone());
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = ends.wait() => return,
                event = events.recv() => match event {
                    Ok(CoreEvent::Display(d)) => {
                        if sizes.set_screen((d.width_px, d.height_px), d.largest) {
                            new_size.send_replace(());
                        }
                    }
                    Ok(CoreEvent::NightMode(night)) => sizes.set_car_night(night),
                    Err(RecvError::Closed) => return,
                    _ => {}
                }
            }
        }
    });
    let mut stop = stop;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = stop.wait() => return,
                changed = wanted.changed() => if changed.is_err() { return },
            }
            if (android.start_at_boot() || android.is_ready().await)
                && let Err(e) = android.ensure_ready().await
            {
                tracing::warn!(error = %e, "Android has no new size yet");
            }
        }
    });
}

/// Tells Android day or night when it has lasted [`NIGHT_SETTLE`], and once after
/// each start of Android. Never while a route runs: apps may build their screen
/// anew for it, and nobody has seen yet that Waze keeps its route then.
///
/// `needs` costs nothing. `on_route` looks into the apps, so it comes second. Until
/// the colours of the car screen are known nothing is told.
async fn follow_night<R, T>(
    mut wanted: watch::Receiver<Option<bool>>,
    needs: impl Fn(bool) -> bool,
    on_route: impl Fn() -> R,
    tell: impl Fn(bool) -> T,
    mut stop: Shutdown,
) where
    R: Future<Output = bool>,
    T: Future<Output = bool>,
{
    let mut pause = NIGHT_SETTLE;
    loop {
        tokio::select! {
            () = stop.wait() => return,
            changed = wanted.changed() => {
                if changed.is_err() {
                    return;
                }
                pause = NIGHT_SETTLE;
                continue;
            }
            () = tokio::time::sleep(pause) => {}
        }
        let night = *wanted.borrow();
        let Some(night) = night.filter(|night| needs(*night)) else {
            pause = NIGHT_SETTLE;
            continue;
        };
        let free = !on_route().await;
        // The look takes a moment: a route or another change may have come.
        let still = needs(night) && !wanted.has_changed().unwrap_or(true);
        if !(free && still && tell(night).await) {
            pause = (pause * 2).min(NIGHT_RETRY);
        }
    }
}

/// Background work for the container: readiness heartbeat, the boot start, day
/// and night, and the mock GPS feed.
#[allow(clippy::too_many_arguments)]
fn spawn_container_tasks(
    cfg: &Arc<Config>,
    waydroid: &Arc<Waydroid>,
    host: &Arc<dyn AndroidHost>,
    nav: &Arc<navigation::NavigationService>,
    deps: &AppsDeps,
    link: Option<Arc<AppLink>>,
    right: TurnRight,
    shutdown: Shutdown,
) {
    waydroid.keep_tiles_in(cfg.general.data_dir.join("android_apps.json"));
    let beat = waydroid.clone();
    let waiting = nav.clone();
    let heart_stop = shutdown.clone();
    let unlink = link.is_none().then(|| host.clone());
    tokio::spawn(keep_running(
        "container heartbeat",
        shutdown.clone(),
        move || {
            let (beat, waiting) = (beat.clone(), waiting.clone());
            let mut heart_stop = heart_stop.clone();
            let mut unlink = Unlink::new(unlink.clone());
            let mut right = TurnRight::new(right.host.clone(), right.on);
            async move {
                let mut tick = tokio::time::interval(CONTAINER_HEARTBEAT);
                let mut was_ready = false;
                let mut beats = 0_u32;
                loop {
                    tokio::select! {
                        _ = heart_stop.wait() => break,
                        _ = tick.tick() => {
                            let ready = beat.refresh().await;
                            if became_ready(was_ready, ready) {
                                // Destinations that arrived while the container was
                                // down are offered now that they can start (spec 09 5.1).
                                let offered = waiting.reannounce_pending();
                                if offered > 0 {
                                    tracing::info!(offered, "navigation is ready; waiting destinations offered again");
                                }
                            }
                            unlink.beat(ready).await;
                            right.beat(ready).await;
                            beat.keep_apps().await;
                            beat.quiet_apps().await;
                            was_ready = ready;
                            beats = beats.wrapping_add(1);
                            let map = beat.last_map().is_some();
                            let every = if map { APPS_EVERY_MAP } else { APPS_EVERY };
                            if ready && beats.is_multiple_of(every) {
                                beat.look_for_apps().await;
                            }
                        }
                    }
                }
            }
        },
    ));
    follow_display(waydroid.clone(), deps.events.clone(), shutdown.clone());
    let (asked, told) = (waydroid.clone(), waydroid.clone());
    let (nav, sending) = (nav.clone(), nav.clone());
    tokio::spawn(follow_night(
        waydroid.night(),
        move |night| asked.needs_night(night) && !sending.is_under_way(),
        move || {
            let nav = nav.clone();
            async move { nav.may_have_route().await }
        },
        move |night| {
            let android = told.clone();
            async move { android.tell_night(night).await }
        },
        shutdown.clone(),
    ));
    let streams = android_start::spawn(waydroid, &deps.events, &shutdown);
    if waydroid.start_at_boot() {
        let boot = waydroid.clone();
        let mut boot_stop = shutdown.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = boot_stop.wait() => return,
                () = android_start::moment(streams) => {}
            }
            until_started(|| boot.ensure_ready(), boot_stop).await;
        });
    }
    if waydroid.mock_location() {
        let options = location::Options::from_config(cfg);
        let heading = Some(cfg.general.data_dir.join("heading"));
        let vehicle = deps.vehicle.clone();
        location::spawn(host.clone(), vehicle, options, link, heading, shutdown);
    }
}

/// Keeps the phone API bound to the Wi-Fi address (spec 09 section 9.1): binds
/// when the address appears, re-binds when it changes, drops the listener when
/// the address goes, binds again when the server stopped by itself, and
/// retries bind errors every [`HTTP_POLL`]. The bound address is published on
/// `bound` for the tests, and the pairing manager puts it into the setup link.
async fn http_supervisor(
    ctx: HttpContext,
    mut stop: Shutdown,
    bound: watch::Sender<Option<SocketAddr>>,
) {
    let mut current: Option<BoundApi> = None;
    let announce = |address| {
        if ctx.road == Road::Wifi {
            ctx.pairing.set_address(address);
        }
        bound.send_replace(address);
    };
    loop {
        // A server that ended on its own leaves no listener behind: forget
        // it, so this pass binds again even though the address is unchanged.
        if current.as_ref().is_some_and(|c| c.task.is_finished()) {
            tracing::warn!("the phone API server stopped; binding again");
            current = None;
            announce(None);
        }
        let want = ctx.road.address(&ctx.cfg);
        match (current.as_ref().map(|c| c.ip), want) {
            (Some(now), Some(next)) if now == next => {}
            (Some(_), None) => {
                tracing::warn!(road = ?ctx.road, "the address is gone; the phone API is off there");
                current = None;
                announce(None);
            }
            (_, Some(next)) => {
                // Stop the old listener before taking the new address.
                current = None;
                announce(None);
                match bind_and_serve(&ctx, next).await {
                    Ok((addr, api)) => {
                        announce(Some(addr));
                        current = Some(api);
                    }
                    Err(e) => tracing::warn!(error = %e, "phone API could not bind; retrying"),
                }
            }
            (None, None) => {}
        }
        tokio::select! {
            _ = stop.wait() => break,
            _ = tokio::time::sleep(HTTP_POLL) => {}
            _ = server_ended(&mut current) => {
                // Handled at the top of the next pass, after a short pause so
                // a server that keeps failing does not spin.
                tokio::select! {
                    _ = stop.wait() => break,
                    _ = tokio::time::sleep(HTTP_RESTART_PAUSE) => {}
                }
            }
        }
    }
    // Dropping `current` triggers its shutdown handle.
    drop(current);
}

/// Binds `ip` on the configured port and serves the API on it.
async fn bind_and_serve(
    ctx: &HttpContext,
    ip: IpAddr,
) -> Result<(SocketAddr, BoundApi), std::io::Error> {
    let addr = SocketAddr::new(ip, ctx.cfg.http.port);
    let (hosts, peers, tailnet) = match ctx.road {
        Road::Wifi => (allowed_hosts(&ctx.cfg, ip), peer_net(ip), None),
        Road::Tailnet => {
            let mut tailnet = Tailnet::new(&ctx.cfg.http.tailscale_users);
            if !tailnet.learn_name().await {
                return Err(std::io::Error::other("tailscale did not answer"));
            }
            // Only what nobody on another Wi-Fi can answer for.
            let mut hosts = vec![ip.to_string()];
            hosts.extend(tailnet.name().map(str::to_owned));
            (hosts, http::PeerNet::Tailnet, Some(tailnet))
        }
    };
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    let state = http::ApiState::new(
        ctx.cfg.clone(),
        ctx.pairing.clone(),
        ctx.router.clone(),
        ctx.nav.clone(),
        ctx.host.clone(),
        ctx.setup.clone(),
        hosts,
        peers,
        tailnet,
    );
    let (handle, stop) = ShutdownHandle::new();
    let serving = (ctx.serve)(listener, state, stop);
    let task = tokio::spawn(async move {
        if let Err(e) = serving.await {
            tracing::error!(error = %e, "phone API stopped");
        }
    });
    tracing::info!(%bound, road = ?ctx.road, "phone API listening");
    Ok((
        bound,
        BoundApi {
            ip,
            _stop: handle,
            task,
        },
    ))
}

/// How long one try to pause a player may take.
const PAUSE_BUDGET: Duration = Duration::from_secs(2);

/// Pause between the end of an interruption and the music.
const RESUME_DELAY: Duration = Duration::from_secs(1);

/// How long the players may take to go on after an interruption.
const RESUME_BUDGET: Duration = Duration::from_secs(10);

/// When the link to the car is back within this time, the music goes on. A cable that
/// was touched or a restart of the car's screen takes less. Later the driver has got
/// used to the silence, or it is another drive.
const LINK_BACK: Duration = Duration::from_secs(120);

/// One try to silence a player. `true` when it is known to be silent. `ours`
/// is set as soon as a playing player is asked to pause: the request may reach
/// it although the answer does not come in time.
async fn silence(
    playing: impl Future<Output = ServiceResult<bool>>,
    pause: impl Future<Output = ServiceResult<()>>,
    ours: &mut bool,
) -> bool {
    let attempt = async {
        match playing.await {
            Ok(true) => {
                *ours = true;
                // A player that refuses gives the same answer again.
                matches!(
                    pause.await,
                    Ok(()) | Err(ServiceError::Denied(_) | ServiceError::NotSupported(_))
                )
            }
            Ok(false) => true,
            // Trying again helps a busy player only.
            Err(e) => !e.is_retryable(),
        }
    };
    tokio::time::timeout(PAUSE_BUDGET, attempt)
        .await
        .unwrap_or(false)
}

/// Who has the sound of the car in place of our media.
#[derive(Debug, Default, Clone, Copy)]
struct Holders {
    interrupted: bool,
    in_call: bool,
    car: bool,
    /// The link to the car dropped: nobody hears us.
    away: bool,
    /// The car showed our picture at the last news of the link.
    linked: bool,
}

impl Holders {
    /// Takes an event. `None` when it says nothing about the sound, else whether
    /// the media has to be silent now.
    fn take(&mut self, event: &CoreEvent) -> Option<bool> {
        let (holder, on, repeats) = match event {
            CoreEvent::MediaInterrupted(on) => (&mut self.interrupted, *on, true),
            CoreEvent::Call(call) => (&mut self.in_call, call.status.is_in_call(), false),
            CoreEvent::CarSound(on) => (&mut self.car, *on, false),
            CoreEvent::Link(link) => {
                let linked = link.phase == LinkPhase::Streaming;
                // Before the first picture of a link nothing has dropped.
                let had = std::mem::replace(&mut self.linked, linked);
                let away = !linked && (had || self.away);
                (&mut self.away, away, false)
            }
            _ => return None,
        };
        let was = std::mem::replace(holder, on);
        (repeats || was != on).then_some(on)
    }

    fn any(self) -> bool {
        self.interrupted || self.in_call || self.car || self.away
    }

    /// The link did not come back soon. What was paused for it stays so.
    fn give_up_link(&mut self) {
        self.away = false;
    }
}

/// Tells the player while a call, the assistant or the car has the sound: no Short
/// comes by itself then, also when the driver started one meanwhile.
async fn shorts_guard(events: EventBus, video: Arc<YouTubePlayer>, mut stop: Shutdown) {
    let mut rx = events.subscribe();
    let mut holders = Holders::default();
    loop {
        let event = tokio::select! {
            _ = stop.wait() => return,
            event = rx.recv() => event,
        };
        match event {
            Ok(event) => {
                if holders.take(&event).is_some() {
                    video.hold(holders.any());
                }
            }
            Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => return,
        }
    }
}

/// The same as [`media_guard`] for the Spotify app in Android, which plays without
/// telling anybody. In a task of its own: a call into the container can take
/// seconds, and the other players must not wait for it.
///
/// After a dropped link it stays paused: the built-in player is the one that goes on
/// by itself.
async fn android_guard(
    events: EventBus,
    android: Arc<dyn AndroidHost>,
    wishes: Wishes,
    mut stop: Shutdown,
) {
    const RETRIES: [Duration; 3] = [
        Duration::from_millis(500),
        Duration::from_millis(1_500),
        Duration::from_secs(4),
    ];
    let mut rx = events.subscribe();
    let mut holders = Holders::default();
    let mut ours = false;
    let mut asked = 0;
    let mut next = None;
    let mut tries = 0;
    loop {
        let due = async {
            match next {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = stop.wait() => return,
            () = due => {}
            event = rx.recv() => {
                let now = tokio::time::Instant::now();
                match event {
                    Ok(event) => {
                        if !holders.any() && !ours {
                            asked = wishes.count();
                        }
                        let was_away = holders.away;
                        let taken = holders.take(&event);
                        if was_away && !holders.away {
                            ours = false;
                        }
                        match taken {
                            Some(true) => (next, tries) = (Some(now), 0),
                            Some(false) if !holders.any() => {
                                (next, tries) = (ours.then(|| now + RESUME_DELAY), 0);
                            }
                            _ => {}
                        }
                    }
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                }
                continue;
            }
        }
        next = None;
        let pause = holders.any();
        if !pause && wishes.count() != asked {
            tracing::info!("Android's music stays paused: the driver chose something else");
            ours = false;
            continue;
        }
        let ready = android.is_ready().await;
        let done = match pause {
            _ if !ready => Err(ServiceError::unavailable("Android does not answer")),
            true => android.pause_music().await.map(|paused| {
                ours |= paused;
                true
            }),
            false => android.play_music().await,
        };
        let again = match &done {
            Ok(done) => !done,
            Err(e) => e.is_retryable(),
        };
        if again && let Some(wait) = RETRIES.get(tries) {
            tries += 1;
            next = Some(tokio::time::Instant::now() + *wait);
            continue;
        }
        match done {
            Ok(true) => {}
            Ok(false) => tracing::info!("Android gives the play key to another app or to none"),
            Err(e) => tracing::info!(kind = e.kind(), pause, "Android's music did not follow"),
        }
        ours &= pause;
    }
}

/// Pauses playing media while the assistant, a phone call or the car's own sound
/// holds the audio, and resumes what it paused one second after all are over
/// (spec 06 section 5). A player that does not answer, or is just starting something, is asked
/// again until it is silent; after that the user may start it again. A new
/// interruption cancels a pending resume, and so does what the driver asks a
/// player for meanwhile. A dropped link to the car counts like an interruption for
/// [`LINK_BACK`]; after that the players stay paused. Calls are followed directly:
/// [`CoreEvent::MediaInterrupted`] speaks for the car's audio stream and the
/// assistant, which may both be done while a call goes on.
async fn media_guard(
    events: EventBus,
    video: Arc<dyn VideoPlayer>,
    music: Arc<dyn MusicPlayer>,
    wishes: Wishes,
    mut stop: Shutdown,
) {
    // Doubled up to the second value: a call can be long, and Spotify limits
    // how often it may be asked.
    const PAUSE_RETRY: (Duration, Duration) =
        (Duration::from_millis(1_500), Duration::from_secs(6));
    let far = tokio::time::Instant::now() + Duration::from_secs(60 * 60 * 24 * 365);
    let video_plays = || async { video.status().await.map(|s| s.playing) };
    let music_plays = || async {
        // In a task of its own, so that a timeout here does not cut off a token
        // renewal: the new refresh token would be lost, and the sign-in with it.
        let music = music.clone();
        let asked = tokio::spawn(async move { focus::music_plays(music.as_ref()).await });
        asked
            .await
            .map_err(|e| ServiceError::backend(e.to_string()))?
    };
    let mut rx = events.subscribe();
    let mut paused_video = false;
    let mut paused_music = false;
    let mut video_silent = true;
    let mut music_silent = true;
    let mut pause_at: Option<tokio::time::Instant> = None;
    let mut pause_retry = PAUSE_RETRY.0;
    let mut resume_at: Option<tokio::time::Instant> = None;
    let mut holders = Holders::default();
    let mut asked = 0;
    let mut link_until = far;
    loop {
        tokio::select! {
            _ = stop.wait() => break,
            _ = tokio::time::sleep_until(link_until), if holders.away => {
                holders.give_up_link();
                if paused_video || paused_music {
                    tracing::info!("the link did not come back soon: the music stays paused");
                }
                (paused_video, paused_music) = (false, false);
                (pause_at, resume_at) = (None, None);
                continue;
            }
            _ = tokio::time::sleep_until(pause_at.unwrap_or(far)), if pause_at.is_some() => {}
            _ = tokio::time::sleep_until(resume_at.unwrap_or(far)), if resume_at.is_some() => {
                resume_at = None;
                let same = wishes.count() == asked;
                let go_video = std::mem::take(&mut paused_video) && same;
                let go_music = std::mem::take(&mut paused_music) && same;
                let resume_video = async {
                    if go_video && !matches!(video_plays().await, Ok(true)) {
                        let _ = video.resume().await;
                    }
                };
                let resume_music = async {
                    if go_music && !matches!(music_plays().await, Ok(true)) {
                        let _ = music.resume().await;
                    }
                };
                let both = async { tokio::join!(resume_video, resume_music) };
                let _ = tokio::time::timeout(RESUME_BUDGET, both).await;
                continue;
            }
            ev = rx.recv() => {
                if !holders.any() && !paused_video && !paused_music {
                    asked = wishes.count();
                }
                let was_away = holders.away;
                let pause = match ev {
                    Ok(event) => match holders.take(&event) {
                        Some(on) => on,
                        None => continue,
                    },
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                };
                if holders.away && !was_away {
                    link_until = tokio::time::Instant::now() + LINK_BACK;
                }
                if !pause {
                    if !holders.any() {
                        pause_at = None;
                        if paused_video || paused_music {
                            resume_at = Some(tokio::time::Instant::now() + RESUME_DELAY);
                        }
                    }
                    continue;
                }
                resume_at = None;
                video_silent = false;
                music_silent = false;
                pause_retry = PAUSE_RETRY.0;
            }
        }
        // Reached at the start of an interruption and at every retry in it.
        let try_video = async {
            video_silent || silence(video_plays(), video.pause(), &mut paused_video).await
        };
        let try_music = async {
            music_silent || silence(music_plays(), music.pause(), &mut paused_music).await
        };
        let (video_done, music_done) = tokio::join!(try_video, try_music);
        (video_silent, music_silent) = (video_done, music_done);
        pause_at = (!video_done || !music_done).then(|| tokio::time::Instant::now() + pause_retry);
        pause_retry = (pause_retry * 2).min(PAUSE_RETRY.1);
    }
}

/// Installs the rustls crypto provider used by tests that build HTTP clients.
/// Pure-Rust provider so no C toolchain is needed on the build host.
#[cfg(test)]
pub(crate) fn install_test_crypto() {
    let _ = rustls::crypto::CryptoProvider::install_default(rustls_rustcrypto::provider());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_never_picks_unspecified() {
        let mut cfg = Config::default();
        cfg.http.bind_addr = Some("0.0.0.0".into());
        assert_eq!(bind_address(&cfg), None);
        cfg.http.bind_addr = Some("192.168.50.10".into());
        assert_eq!(bind_address(&cfg), Some("192.168.50.10".parse().unwrap()));
        cfg.http.bind_addr = Some("not-an-ip".into());
        assert_eq!(bind_address(&cfg), None);
    }

    #[test]
    fn host_list_has_mdns_and_bare_names() {
        let mut cfg = Config::default();
        cfg.http.hostname = "car".into();
        let hosts = allowed_hosts(&cfg, "192.168.50.10".parse().unwrap());
        assert!(hosts.contains(&"car.local".to_string()));
        assert!(hosts.contains(&"car".to_string()));
        assert!(hosts.contains(&"192.168.50.10".to_string()));
        assert!(!hosts.iter().any(|h| h == "0.0.0.0"));
    }

    #[test]
    fn a_sign_in_may_start_and_return_only_where_configured() {
        let mut cfg = Config::default();
        assert_eq!(sign_in_hosts(&cfg), ["accounts.spotify.com"]);
        cfg.apps.spotify.accounts_base = "https://accounts.example.com".into();
        cfg.apps.spotify.redirect_uri = "http://127.0.0.1:4321/cb".into();
        assert_eq!(
            sign_in_hosts(&cfg),
            ["accounts.spotify.com", "accounts.example.com"]
        );
        assert_eq!(return_ports(&cfg), [4321, 5588]);
    }

    #[tokio::test]
    async fn started_service_reports_what_spotify_is_missing() {
        use carlink_core::apps::{SignInState, SpotifyAccount};
        install_test_crypto();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = testkit::config_in(dir.path());
        cfg.http.enabled = false;
        cfg.apps.waydroid.enabled = false;
        cfg.apps.spotify.connect_device = false;
        cfg.apps.spotify.client_id = String::new();
        let events = EventBus::new(16);
        let mut rx = events.subscribe();
        let deps = AppsDeps {
            vehicle: VehicleBus::new(5_000),
            events,
            pictures: Arc::default(),
        };
        let (_handle, stop) = ShutdownHandle::new();
        let apps = start(Arc::new(cfg), deps, stop).await.unwrap();
        let status = apps.spotify.status();
        assert_eq!(status.web_api, SignInState::Unavailable);
        assert!(status.detail.as_deref().unwrap().contains("client ID"));
        assert!(matches!(rx.try_recv(), Ok(CoreEvent::Spotify(s)) if s == status));
        assert!(apps.spotify.sign_in(SpotifyAccount::WebApi).await.is_err());
    }

    #[tokio::test]
    async fn the_link_needs_the_switch_and_the_location_helper() {
        let (_handle, stop) = ShutdownHandle::new();
        let mut cfg = Config::default();
        cfg.apps.waydroid.enabled = true;
        cfg.apps.waydroid.mock_location = true;
        cfg.apps.waydroid.mock_location_method = MockLocationMethod::Auto;
        let vehicle = VehicleBus::new(5_000);
        let parts = |cfg: &Config| {
            let (link, turns) = link_to_android(cfg, &vehicle, &stop);
            (link.is_some(), turns.is_some())
        };
        // Turns are read only when that is asked for.
        assert_eq!(parts(&cfg), (true, false));
        cfg.nav.control.turns = true;
        assert_eq!(parts(&cfg), (true, true));
        cfg.apps.waydroid.mock_location_method = MockLocationMethod::Shell;
        assert_eq!(parts(&cfg), (false, false));
        cfg.apps.waydroid.mock_location_method = MockLocationMethod::Auto;
        cfg.nav.control.enabled = false;
        assert_eq!(parts(&cfg), (false, false));

        assert_eq!(waze_options(&cfg).diagnostic, None);
        cfg.nav.control.diagnostic = true;
        let file = cfg.general.data_dir.join("waze-screen.txt");
        assert_eq!(waze_options(&cfg).diagnostic, Some(file));
    }

    #[tokio::test]
    async fn the_screen_service_is_switched_off_once_for_each_start() {
        let app = Arc::new(testkit::RecordingHost::with_companion());
        app.fail_app_list(1);
        let mut unlink = Unlink::new(Some(app.clone()));
        for (ready, times) in [
            (false, 0),
            (true, 0),
            (true, 1),
            (true, 1),
            (false, 1),
            (true, 2),
        ] {
            unlink.beat(ready).await;
            assert_eq!(app.unlinked(), times);
        }
        let none = Arc::new(testkit::RecordingHost::ready());
        Unlink::new(Some(none.clone())).beat(true).await;
        assert_eq!(none.unlinked(), 0);
        Unlink::new(None).beat(true).await;
    }

    #[tokio::test]
    async fn the_right_to_read_turns_follows_the_switch() {
        for on in [true, false] {
            let app = Arc::new(testkit::RecordingHost::with_companion());
            app.fail_app_list(1);
            let mut right = TurnRight::new(app.clone(), on);
            for (ready, times) in [(false, 0), (true, 0), (true, 1), (true, 1), (false, 1)] {
                right.beat(ready).await;
                assert_eq!(app.turn_rights(), vec![on; times]);
            }
            // At the next start of Android, and not without end.
            app.turn_failures
                .store(100, std::sync::atomic::Ordering::SeqCst);
            for _ in 0..10 {
                right.beat(true).await;
            }
            assert_eq!(app.turn_rights().len(), 1 + TurnRight::TRIES as usize);
        }
        let none = Arc::new(testkit::RecordingHost::ready());
        TurnRight::new(none.clone(), true).beat(true).await;
        assert!(none.turn_rights().is_empty());
    }

    #[test]
    fn loopback_bind_skips_the_subnet_check() {
        assert_eq!(peer_net("127.0.0.1".parse().unwrap()), http::PeerNet::Any);
    }

    /// A Spotify API that accepts connections and never answers.
    async fn silent_api() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        format!("http://{addr}")
    }

    /// The media guard with a video that plays and a Spotify that is silent.
    async fn guarded(
        dir: &Path,
        first_pause_fails: bool,
    ) -> (testkit::FakeBrowser, EventBus, ShutdownHandle) {
        install_test_crypto();
        use std::sync::atomic::{AtomicBool, Ordering};
        let playing = AtomicBool::new(true);
        let crash = AtomicBool::new(first_pause_fails);
        let browser = testkit::FakeBrowser::start(Box::new(move |method, params| {
            let script = params["expression"].as_str().unwrap_or_default();
            if script.contains("v.pause()") {
                if crash.swap(false, Ordering::SeqCst) {
                    return serde_json::json!({"error": {"message": "Target crashed"}});
                }
                playing.store(false, Ordering::SeqCst);
            }
            let value = if method != "Runtime.evaluate" {
                return serde_json::json!({});
            } else if script.contains("position_s") {
                serde_json::json!({"open": true, "playing": playing.load(Ordering::SeqCst)})
            } else {
                // Neither a blank page nor one without the codec guard.
                serde_json::json!(false)
            };
            serde_json::json!({"result": {"value": value}})
        }))
        .await;
        let mut cfg = testkit::config_in(dir);
        cfg.apps.youtube.devtools_port = browser.port();
        cfg.apps.spotify.enabled = true;
        cfg.apps.spotify.client_id = "cid".into();
        cfg.apps.spotify.accounts_base = silent_api().await;
        cfg.general.secrets_dir = dir.to_path_buf();
        cfg.general.enforce_secret_permissions = false;
        cfg.apps.spotify.refresh_token_file = "rt".into();
        std::fs::write(dir.join("rt"), "RT").unwrap();
        let events = EventBus::new(16);
        let video = Arc::new(YouTubePlayer::new(
            cfg.apps.youtube.clone(),
            ChildEnv::inherit(),
            events.clone(),
        ));
        video.open().await.unwrap();
        let client = geocode::build_client(Duration::from_secs(30)).unwrap();
        let music = Arc::new(SpotifyPlayer::new(Arc::new(cfg), client, events.clone()));
        let (handle, stop) = ShutdownHandle::new();
        tokio::spawn(media_guard(
            events.clone(),
            video,
            music,
            Wishes::default(),
            stop,
        ));
        tokio::task::yield_now().await;
        (browser, events, handle)
    }

    fn ran(what: &'static str) -> impl Fn(&str, &serde_json::Value) -> bool {
        move |_, p| p["expression"].as_str().is_some_and(|e| e.contains(what))
    }

    #[tokio::test]
    async fn a_pause_that_failed_is_repeated() {
        let dir = tempfile::tempdir().unwrap();
        let (browser, events, _handle) = guarded(dir.path(), true).await;
        events.publish(CoreEvent::MediaInterrupted(true));
        let pause = ran("v.pause()");
        for _ in 0..80 {
            if browser.calls().iter().filter(|(m, p)| pause(m, p)).count() > 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            browser.calls().iter().filter(|(m, p)| pause(m, p)).count(),
            2
        );
        events.publish(CoreEvent::MediaInterrupted(false));
        browser.wait_for(ran("v.play()")).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_without_an_answer_in_time_still_counts_as_ours() {
        let mut ours = false;
        let never = std::future::pending::<ServiceResult<()>>();
        assert!(!silence(async { Ok(true) }, never, &mut ours).await);
        assert!(ours);
        // One that refuses to pause is not asked again.
        let refused = async { Err(ServiceError::denied("Premium needed")) };
        assert!(silence(async { Ok(true) }, refused, &mut ours).await);
        // A player that was silent already is not started afterwards.
        let mut ours = false;
        assert!(silence(async { Ok(false) }, async { Ok(()) }, &mut ours).await);
        assert!(!ours);
    }

    #[tokio::test]
    async fn a_paused_video_goes_on_even_when_spotify_does_not_answer() {
        let dir = tempfile::tempdir().unwrap();
        let (browser, events, _handle) = guarded(dir.path(), false).await;
        events.publish(CoreEvent::MediaInterrupted(true));
        browser.wait_for(ran("v.pause()")).await;
        events.publish(CoreEvent::MediaInterrupted(false));
        browser.wait_for(ran("v.play()")).await;
    }

    #[tokio::test]
    async fn media_is_paused_while_the_car_plays_its_radio() {
        let dir = tempfile::tempdir().unwrap();
        let (browser, events, _handle) = guarded(dir.path(), false).await;
        events.publish(CoreEvent::CarSound(true));
        browser.wait_for(ran("v.pause()")).await;
        // A turn of the assistant ends; the radio goes on.
        events.publish(CoreEvent::MediaInterrupted(true));
        events.publish(CoreEvent::MediaInterrupted(false));
        tokio::time::sleep(Duration::from_millis(5_500)).await;
        let plays = ran("v.play()");
        assert!(!browser.calls().iter().any(|(m, p)| plays(m, p)));
        events.publish(CoreEvent::CarSound(false));
        browser.wait_for(ran("v.play()")).await;
    }

    /// A player in memory that counts how often it was started.
    #[derive(Default)]
    pub(crate) struct Tape {
        pub(crate) plays: std::sync::atomic::AtomicBool,
        pub(crate) starts: std::sync::atomic::AtomicU32,
        /// It begins in a moment, unless it is paused.
        pub(crate) starting: std::sync::atomic::AtomicBool,
        /// How many calls of `pause` fail.
        pub(crate) fail_pauses: std::sync::atomic::AtomicU32,
    }

    #[async_trait::async_trait]
    impl MusicPlayer for Tape {
        async fn search(
            &self,
            _: &str,
            _: &[carlink_core::apps::MusicKind],
            _: usize,
        ) -> ServiceResult<Vec<carlink_core::apps::MusicItem>> {
            unreachable!()
        }
        async fn play(
            &self,
            _: carlink_core::apps::MusicTarget,
        ) -> ServiceResult<carlink_core::apps::MusicItem> {
            unreachable!()
        }
        async fn pause(&self) -> ServiceResult<()> {
            use std::sync::atomic::Ordering::SeqCst;
            if self.fail_pauses.load(SeqCst) > 0 {
                self.fail_pauses.fetch_sub(1, SeqCst);
                return Err(ServiceError::timeout("no answer"));
            }
            self.plays.store(false, std::sync::atomic::Ordering::SeqCst);
            self.starting.store(false, SeqCst);
            Ok(())
        }
        fn is_starting(&self) -> bool {
            self.starting.load(std::sync::atomic::Ordering::SeqCst)
        }
        async fn resume(&self) -> ServiceResult<()> {
            self.plays.store(true, std::sync::atomic::Ordering::SeqCst);
            self.starts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        async fn next(&self) -> ServiceResult<()> {
            unreachable!()
        }
        async fn previous(&self) -> ServiceResult<()> {
            unreachable!()
        }
        async fn seek(&self, _: carlink_core::apps::SeekTo) -> ServiceResult<()> {
            unreachable!()
        }
        async fn queue(
            &self,
            _: carlink_core::apps::MusicTarget,
        ) -> ServiceResult<carlink_core::apps::MusicItem> {
            unreachable!()
        }
        async fn set_volume(&self, _: u8) -> ServiceResult<()> {
            unreachable!()
        }
        async fn now_playing(&self) -> ServiceResult<Option<carlink_core::NowPlaying>> {
            let now = serde_json::json!({
                "source": "spotify", "title": "x",
                "playing": self.plays.load(std::sync::atomic::Ordering::SeqCst),
            });
            Ok(serde_json::from_value(now).unwrap())
        }
        async fn set_liked(&self, _: bool) -> ServiceResult<()> {
            unreachable!()
        }
    }

    fn link(phase: LinkPhase) -> CoreEvent {
        CoreEvent::Link(carlink_core::event::LinkStatus {
            phase,
            ..Default::default()
        })
    }

    struct Guarded {
        tape: Arc<Tape>,
        events: EventBus,
        wishes: Wishes,
        _stop: ShutdownHandle,
    }

    impl Guarded {
        /// The guard of a player that plays while the car shows our picture.
        async fn new() -> Self {
            let tape = Arc::new(Tape::default());
            tape.plays.store(true, std::sync::atomic::Ordering::SeqCst);
            let events = EventBus::new(16);
            let wishes = Wishes::default();
            let (_stop, stop) = ShutdownHandle::new();
            let video = YouTubePlayer::new(
                Config::default().apps.youtube,
                ChildEnv::inherit(),
                events.clone(),
            );
            tokio::spawn(media_guard(
                events.clone(),
                Arc::new(video),
                tape.clone(),
                wishes.clone(),
                stop,
            ));
            tokio::task::yield_now().await;
            let guarded = Self {
                tape,
                events,
                wishes,
                _stop,
            };
            // The first link: nothing dropped before it.
            assert!(guarded.step(link(LinkPhase::Connecting), 5).await);
            assert!(guarded.step(link(LinkPhase::Streaming), 5).await);
            guarded
        }

        /// Whether it plays `after_s` seconds after `event`.
        async fn step(&self, event: CoreEvent, after_s: u64) -> bool {
            self.events.publish(event);
            tokio::time::sleep(Duration::from_secs(after_s)).await;
            self.tape.plays.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn music_waits_for_a_link_that_drops_and_comes_back_soon() {
        let g = Guarded::new().await;
        assert!(!g.step(link(LinkPhase::Backoff), 20).await);
        // The way back has many steps, and none of them is a link.
        assert!(!g.step(link(LinkPhase::Connecting), 20).await);
        assert!(!g.step(link(LinkPhase::Negotiated), 20).await);
        assert!(g.step(link(LinkPhase::Streaming), 3).await);
        assert_eq!(g.tape.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn music_stays_paused_when_the_link_was_gone_for_long() {
        let g = Guarded::new().await;
        assert!(!g.step(link(LinkPhase::Idle), 125).await);
        assert!(!g.step(link(LinkPhase::NetworkUp), 5).await);
        assert!(!g.step(link(LinkPhase::Streaming), 60).await);
        // Nor does a later interruption bring it back.
        assert!(!g.step(CoreEvent::MediaInterrupted(true), 5).await);
        assert!(!g.step(CoreEvent::MediaInterrupted(false), 60).await);
        // The next drop is like the first.
        g.tape
            .plays
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!g.step(link(LinkPhase::Backoff), 5).await);
        assert!(g.step(link(LinkPhase::Streaming), 3).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_link_that_comes_back_starts_nothing_the_driver_had_paused() {
        let g = Guarded::new().await;
        g.tape
            .plays
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!g.step(link(LinkPhase::Backoff), 5).await);
        assert!(!g.step(link(LinkPhase::Streaming), 60).await);
        // He asked for silence, or something else, while the link was gone.
        g.tape
            .plays
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!g.step(link(LinkPhase::Backoff), 5).await);
        g.wishes.note();
        assert!(!g.step(link(LinkPhase::Streaming), 60).await);
    }

    #[tokio::test(start_paused = true)]
    async fn music_that_is_about_to_start_waits_for_the_end_of_the_call() {
        use carlink_core::{CallState, CallStatus};
        use std::sync::atomic::Ordering::SeqCst;
        let g = Guarded::new().await;
        g.tape.plays.store(false, SeqCst);
        g.tape.starting.store(true, SeqCst);
        let call = |status| {
            CoreEvent::Call(CallState {
                status,
                ..CallState::default()
            })
        };
        assert!(!g.step(call(CallStatus::Active), 5).await);
        assert!(!g.tape.starting.load(SeqCst), "it was called off");
        assert!(g.step(call(CallStatus::Idle), 5).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_link_that_comes_back_waits_for_a_call_and_the_car() {
        use carlink_core::{CallState, CallStatus};
        let g = Guarded::new().await;
        let call = |status| {
            CoreEvent::Call(CallState {
                status,
                ..CallState::default()
            })
        };
        assert!(!g.step(link(LinkPhase::Backoff), 5).await);
        assert!(!g.step(call(CallStatus::Active), 5).await);
        assert!(!g.step(CoreEvent::CarSound(true), 0).await);
        assert!(!g.step(link(LinkPhase::Streaming), 30).await);
        assert!(!g.step(call(CallStatus::Idle), 30).await);
        assert!(g.step(CoreEvent::CarSound(false), 3).await);
    }

    #[tokio::test(start_paused = true)]
    async fn the_music_of_android_stays_paused_after_a_dropped_link() {
        use std::sync::atomic::Ordering::SeqCst;
        let android = Arc::new(testkit::RecordingHost::ready());
        let events = EventBus::new(16);
        let (_handle, stop) = ShutdownHandle::new();
        tokio::spawn(android_guard(
            events.clone(),
            android.clone(),
            Wishes::default(),
            stop,
        ));
        tokio::task::yield_now().await;
        android.music_plays.store(true, SeqCst);
        let step = async |phase| {
            events.publish(link(phase));
            tokio::time::sleep(Duration::from_secs(10)).await;
            android.music_plays.load(SeqCst)
        };
        assert!(step(LinkPhase::Streaming).await);
        assert!(!step(LinkPhase::Backoff).await);
        assert!(!step(LinkPhase::Streaming).await);
    }

    #[tokio::test(start_paused = true)]
    async fn the_music_of_android_is_paused_and_goes_on() {
        use std::sync::atomic::Ordering::SeqCst;
        let android = Arc::new(testkit::RecordingHost::ready());
        let events = EventBus::new(16);
        let (_handle, stop) = ShutdownHandle::new();
        let wishes = Wishes::default();
        tokio::spawn(android_guard(
            events.clone(),
            android.clone(),
            wishes.clone(),
            stop,
        ));
        tokio::task::yield_now().await;
        let step = async |event, after_ms| {
            events.publish(event);
            tokio::time::sleep(Duration::from_millis(after_ms)).await;
            android.music_plays.load(SeqCst)
        };
        // Music that did not play is not started.
        assert!(!step(CoreEvent::MediaInterrupted(true), 100).await);
        assert!(!step(CoreEvent::MediaInterrupted(false), 5_000).await);
        // Android is busy for a moment. The radio follows the assistant.
        android.music_plays.store(true, SeqCst);
        android.pause_failures.store(2, SeqCst);
        assert!(step(CoreEvent::MediaInterrupted(true), 100).await);
        assert!(!step(CoreEvent::CarSound(true), 3_000).await);
        assert!(!step(CoreEvent::MediaInterrupted(false), 5_000).await);
        // Going on fails at first, or Android gives the key to nobody yet.
        android.play_failures.store(2, SeqCst);
        assert!(!step(CoreEvent::CarSound(false), 500).await);
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(android.music_plays.load(SeqCst));
        // After the turn the driver has other music, or none.
        assert!(!step(CoreEvent::MediaInterrupted(true), 1_000).await);
        assert!(!step(CoreEvent::MediaInterrupted(false), 500).await);
        wishes.note();
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(!android.music_plays.load(SeqCst));
        // That counts for this one turn only.
        android.music_plays.store(true, SeqCst);
        assert!(!step(CoreEvent::MediaInterrupted(true), 1_000).await);
        assert!(step(CoreEvent::MediaInterrupted(false), 2_000).await);
    }

    #[tokio::test]
    async fn only_what_worked_or_a_pause_counts_as_a_wish() {
        let wishes = Wishes::default();
        let failed = async { Err::<(), _>(ServiceError::not_found("no such song")) };
        assert!(wishes.unless_failed(failed).await.is_err());
        assert_eq!(wishes.count(), 0);
        let slow = wishes.clone();
        let done = wishes.unless_failed(async move {
            assert_eq!(slow.count(), 1, "from the start");
            Ok(())
        });
        done.await.unwrap();
        assert_eq!(wishes.count(), 1);
    }

    #[tokio::test]
    async fn media_stays_paused_until_the_call_is_over() {
        use carlink_core::{CallState, CallStatus};
        let dir = tempfile::tempdir().unwrap();
        let (browser, events, _handle) = guarded(dir.path(), false).await;
        let call = |status| {
            CoreEvent::Call(CallState {
                status,
                ..CallState::default()
            })
        };
        // The call alone pauses, wherever its sound goes.
        events.publish(call(CallStatus::Incoming));
        browser.wait_for(ran("v.pause()")).await;
        // The ringtone, or an assistant turn, ends while the call goes on.
        events.publish(CoreEvent::MediaInterrupted(true));
        events.publish(call(CallStatus::Active));
        events.publish(CoreEvent::MediaInterrupted(false));
        // Two pauses of 2 s at most, then the resume delay.
        tokio::time::sleep(Duration::from_millis(5_500)).await;
        let plays = ran("v.play()");
        assert!(
            !browser.calls().iter().any(|(m, p)| plays(m, p)),
            "played during the call"
        );
        events.publish(call(CallStatus::Idle));
        browser.wait_for(ran("v.play()")).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_boot_start_is_repeated_until_it_works() {
        let tries = std::cell::Cell::new(0);
        let (_handle, stop) = ShutdownHandle::new();
        let start = || {
            tries.set(tries.get() + 1);
            let works = tries.get() == 3;
            async move {
                works
                    .then_some(())
                    .ok_or_else(|| carlink_core::ServiceError::unavailable("no session bus"))
            }
        };
        until_started(start, stop).await;
        assert_eq!(tries.get(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn android_gets_the_size_and_the_largest_size_of_the_screen() {
        let android = Waydroid::new(Config::default().apps.waydroid, ChildEnv::inherit());
        let events = EventBus::new(16);
        let (_handle, stop) = ShutdownHandle::new();
        follow_display(android.clone(), events.clone(), stop);
        let mut display = carlink_core::media::DisplayInfo::new(1334, 882, 30);
        display.largest = Some((1920, 882));
        events.publish(CoreEvent::Display(display));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!android.set_screen((1334, 882), Some((1920, 882))));
        assert!(android.set_screen((1334, 882), None));
    }

    /// What `follow_night` told Android, which runs, while `route` is off.
    struct Nights {
        wanted: watch::Sender<Option<bool>>,
        route: Arc<std::sync::atomic::AtomicBool>,
        refuses: Arc<std::sync::atomic::AtomicBool>,
        told: Arc<std::sync::Mutex<Vec<bool>>>,
        _stop: ShutdownHandle,
    }

    impl Nights {
        fn new() -> Self {
            use std::sync::atomic::{AtomicBool, Ordering};
            let wanted = watch::Sender::new(Some(true));
            let (_stop, stop) = ShutdownHandle::new();
            let route = Arc::new(AtomicBool::new(false));
            let refuses = Arc::new(AtomicBool::new(false));
            let told = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (had, gets) = (told.clone(), told.clone());
            let (on_route, no) = (route.clone(), refuses.clone());
            tokio::spawn(follow_night(
                wanted.subscribe(),
                move |night| had.lock().unwrap().last() != Some(&night),
                move || std::future::ready(on_route.load(Ordering::SeqCst)),
                move |night| {
                    let taken = !no.load(Ordering::SeqCst);
                    if taken {
                        gets.lock().unwrap().push(night);
                    }
                    std::future::ready(taken)
                },
                stop,
            ));
            Self {
                wanted,
                route,
                refuses,
                told,
                _stop,
            }
        }

        async fn after(&self, ms: u64) -> Vec<bool> {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            self.told.lock().unwrap().clone()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_flicker_between_day_and_night_is_one_command() {
        let n = Nights::new();
        assert_eq!(n.after(5_100).await, [true], "once at the start");
        for night in [false, true, false, true, false] {
            n.wanted.send_replace(Some(night));
            assert_eq!(n.after(2_000).await, [true]);
        }
        assert_eq!(n.after(2_900).await, [true]);
        assert_eq!(n.after(200).await, [true, false]);
        // A shadow that is over again says nothing at all.
        n.wanted.send_replace(Some(true));
        n.after(1_000).await;
        n.wanted.send_replace(Some(false));
        assert_eq!(n.after(120_000).await, [true, false]);
    }

    #[tokio::test(start_paused = true)]
    async fn day_and_night_wait_for_the_end_of_the_route() {
        use std::sync::atomic::Ordering;
        let n = Nights::new();
        assert_eq!(n.after(5_100).await, [true]);
        n.route.store(true, Ordering::SeqCst);
        n.wanted.send_replace(Some(false));
        assert_eq!(n.after(3_600_000).await, [true]);
        n.route.store(false, Ordering::SeqCst);
        assert_eq!(n.after(60_100).await, [true, false]);
        // A refusal is tried again.
        n.refuses.store(true, Ordering::SeqCst);
        n.wanted.send_replace(Some(true));
        assert_eq!(n.after(20_000).await, [true, false]);
        n.refuses.store(false, Ordering::SeqCst);
        assert_eq!(n.after(60_100).await, [true, false, true]);
    }

    #[tokio::test(start_paused = true)]
    async fn android_is_told_nothing_before_the_car_has_spoken() {
        let n = Nights::new();
        n.wanted.send_replace(None);
        assert!(n.after(600_000).await.is_empty());
        n.wanted.send_replace(Some(false));
        assert_eq!(n.after(5_100).await, [false]);
    }

    #[test]
    fn readiness_edge_is_detected_once() {
        assert!(became_ready(false, true));
        assert!(!became_ready(true, true));
        assert!(!became_ready(false, false));
        assert!(!became_ready(true, false));
    }

    #[tokio::test]
    async fn phone_api_binds_again_when_its_server_stops_with_an_error() {
        install_test_crypto();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = testkit::config_in(dir.path());
        cfg.http.bind_addr = Some("127.0.0.1".into());
        cfg.http.port = 0;
        cfg.http.tokens_path = dir.path().join("phones.json");
        let cfg = Arc::new(cfg);
        let host: Arc<dyn AndroidHost> = Arc::new(testkit::RecordingHost::ready());
        let events = EventBus::new(16);
        let nav = Arc::new(navigation::NavigationService::new(
            cfg.clone(),
            VehicleBus::new(5_000),
            events.clone(),
            host.clone(),
            Arc::new(geocode::GeocoderChain::new(Vec::new(), 3)),
            None,
        ));
        let client = geocode::build_client(Duration::from_secs(1)).unwrap();
        // The first server fails at once; later ones serve normally.
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = starts.clone();
        let serve: ServeFn = Arc::new(move |listener, state, stop| {
            if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Box::pin(async { Err(std::io::Error::other("accept loop died")) })
            } else {
                Box::pin(http::serve(listener, state, stop))
            }
        });
        let pairing = PairingManager::load(cfg.http.clone());
        let ctx = HttpContext {
            road: Road::Wifi,
            cfg: cfg.clone(),
            setup: setup::tests::setup(cfg.clone(), pairing.clone(), None).await,
            pairing: pairing.clone(),
            router: DestinationRouter::new(cfg.clone(), nav.clone(), events, host.clone(), client),
            nav,
            host,
            serve,
        };
        let (bound_tx, mut bound_rx) = watch::channel(None);
        let (handle, stop) = ShutdownHandle::new();
        let task = tokio::spawn(http_supervisor(ctx, stop, bound_tx));
        // The address did not change, yet a second server must come up, well
        // before the regular address poll would have looked again.
        let rebound = tokio::time::timeout(HTTP_POLL - Duration::from_secs(1), async {
            loop {
                if starts.load(std::sync::atomic::Ordering::SeqCst) >= 2
                    && let Some(a) = *bound_rx.borrow_and_update()
                {
                    return a;
                }
                bound_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("the API binds again after its server stopped");
        assert!(rebound.ip().is_loopback());
        // The second server answers.
        let reply = tokio::net::TcpStream::connect(rebound).await;
        assert!(reply.is_ok());
        handle.trigger();
        let _ = task.await;
    }

    #[tokio::test]
    async fn phone_api_binds_on_loopback_and_follows_a_port_zero_request() {
        install_test_crypto();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = testkit::config_in(dir.path());
        cfg.http.bind_addr = Some("127.0.0.1".into());
        cfg.http.port = 0;
        cfg.http.tokens_path = dir.path().join("phones.json");
        let cfg = Arc::new(cfg);
        let host: Arc<dyn AndroidHost> = Arc::new(testkit::RecordingHost::ready());
        let events = EventBus::new(16);
        let vehicle = VehicleBus::new(5_000);
        let nav = Arc::new(navigation::NavigationService::new(
            cfg.clone(),
            vehicle.clone(),
            events.clone(),
            host.clone(),
            Arc::new(geocode::GeocoderChain::new(Vec::new(), 3)),
            None,
        ));
        let client = geocode::build_client(Duration::from_secs(1)).unwrap();
        let pairing = PairingManager::load(cfg.http.clone());
        let ctx = HttpContext {
            road: Road::Wifi,
            cfg: cfg.clone(),
            setup: setup::tests::setup(cfg.clone(), pairing.clone(), None).await,
            pairing: pairing.clone(),
            router: DestinationRouter::new(cfg.clone(), nav.clone(), events, host.clone(), client),
            nav,
            host,
            serve: serve_api(),
        };
        let (bound_tx, mut bound_rx) = watch::channel(None);
        let (handle, stop) = ShutdownHandle::new();
        let task = tokio::spawn(http_supervisor(ctx, stop, bound_tx));
        let addr = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(a) = *bound_rx.borrow_and_update() {
                    return a;
                }
                bound_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("the API binds");
        assert!(addr.ip().is_loopback());
        assert_ne!(addr.port(), 0);
        // The QR code names the address that was really bound.
        pairing.start_pairing().await.unwrap();
        let link = pairing.watch().borrow().setup_link.clone().unwrap();
        assert!(link.starts_with(&format!("http://{addr}/#")));
        handle.trigger();
        let _ = task.await;
    }
}
