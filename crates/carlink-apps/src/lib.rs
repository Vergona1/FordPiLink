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

use carlink_core::Shutdown;
use carlink_core::ShutdownHandle;
use carlink_core::ToastLevel;
use carlink_core::config::Config;
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::services::{AppLauncher, MusicPlayer, Navigator, VideoPlayer};
use carlink_core::vehicle::VehicleBus;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub mod accounts;
pub mod cdp;
#[cfg(feature = "librespot")]
mod connect;
pub mod encode;
mod field;
pub mod focus;
pub mod geocode;
pub mod http;
pub mod launcher;
pub mod links;
pub mod location;
pub mod location_feed;
pub mod navigation;
pub mod pairing;
pub mod process;
pub mod router;
pub mod signin;
pub mod spotify;
pub mod spotify_device;
pub mod store;
#[cfg(test)]
mod testkit;
pub mod uri;
pub mod waydroid;
pub mod windows;
pub mod youtube;

pub use accounts::SpotifyAccounts;
pub use pairing::{PairError, PairingManager};
pub use router::{DestinationRouter, Submission};

use focus::{FocusedMusic, FocusedVideo};
use process::ChildEnv;
use spotify::SpotifyPlayer;
use waydroid::{AndroidHost, Waydroid};
use youtube::YouTubePlayer;

/// How often the phone API checks which address the Wi-Fi interface has.
pub const HTTP_POLL: Duration = Duration::from_secs(5);

/// Pause before the phone API binds again after its server stopped by itself.
pub const HTTP_RESTART_PAUSE: Duration = Duration::from_secs(1);

/// How often the container is asked whether it is ready.
const CONTAINER_HEARTBEAT: Duration = Duration::from_secs(10);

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
}

/// The running apps service.
pub struct Apps {
    /// Navigation: destinations, places, fuel and cancel.
    pub navigator: Arc<dyn Navigator>,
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

/// Everything the phone API server needs, cloned into each bind.
#[derive(Clone)]
struct HttpContext {
    cfg: Arc<Config>,
    pairing: PairingManager,
    router: DestinationRouter,
    nav: Arc<navigation::NavigationService>,
    host: Arc<dyn AndroidHost>,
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
    let host: Arc<dyn AndroidHost> = waydroid.clone();
    let providers =
        geocode::providers_from_config(&client, &cfg.nav.geocoder, |p: &Path| cfg.load_secret(p));
    let geo = Arc::new(geocode::GeocoderChain::new(
        providers,
        cfg.nav.geocoder.min_chars,
    ));
    let last_resort = Arc::new(geocode::NominatimGeocoder::new(
        client.clone(),
        &cfg.nav.geocoder.nominatim_base,
        &cfg.nav.geocoder.language,
    ));

    let nav = Arc::new(navigation::NavigationService::new(
        cfg.clone(),
        deps.vehicle.clone(),
        deps.events.clone(),
        host.clone(),
        geo,
        Some(last_resort),
    ));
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
    let launcher = Arc::new(launcher::Launcher::new(
        cfg.clone(),
        host.clone(),
        youtube.clone(),
        sign_in.clone(),
        nav.clone(),
        deps.events.clone(),
    ));

    tokio::spawn(launcher::follow_foreground(
        launcher.clone(),
        Arc::new(windows::Compositor::new(&cfg.media)),
        deps.events.subscribe(),
        shutdown.clone(),
    ));

    if cfg.http.enabled {
        let ctx = HttpContext {
            cfg: cfg.clone(),
            pairing: pairing.clone(),
            router: router.clone(),
            nav: nav.clone(),
            host: host.clone(),
            serve: serve_api(),
        };
        let (bound_tx, _bound_rx) = watch::channel(None);
        tokio::spawn(http_supervisor(ctx, shutdown.clone(), bound_tx));
    }

    spotify::spawn_poller(spotify.clone(), shutdown.clone());
    navigation::spawn_arrival_watch(nav.clone(), deps.vehicle.clone(), shutdown.clone());
    tokio::spawn(media_guard(
        deps.events.clone(),
        youtube.clone() as Arc<dyn VideoPlayer>,
        spotify.clone() as Arc<dyn MusicPlayer>,
        shutdown.clone(),
    ));

    if cfg.apps.waydroid.enabled {
        spawn_container_tasks(&cfg, &waydroid, &host, &nav, &deps, shutdown.clone());
    }
    #[cfg(feature = "librespot")]
    let device: accounts::Slot = if cfg.apps.spotify.enabled && cfg.apps.spotify.connect_device {
        Ok(Arc::new(connect::ConnectDevice::spawn(
            cfg.clone(),
            session_env.clone(),
            deps.events.clone(),
            device_client,
            shutdown.clone(),
        )))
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
    } else if !spotify.configured() {
        Err("apps.spotify.client_id is not set")
    } else {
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

    let music: Arc<dyn MusicPlayer> = Arc::new(FocusedMusic::new(spotify.clone(), youtube.clone()));
    let video: Arc<dyn VideoPlayer> = Arc::new(FocusedVideo::new(youtube.clone(), spotify.clone()));
    Ok(Apps {
        navigator: nav,
        music,
        video,
        launcher,
        pairing,
        router,
        spotify: accounts,
    })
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

/// Background work for the container: readiness heartbeat, the boot start and
/// the mock GPS feed.
fn spawn_container_tasks(
    cfg: &Arc<Config>,
    waydroid: &Arc<Waydroid>,
    host: &Arc<dyn AndroidHost>,
    nav: &Arc<navigation::NavigationService>,
    deps: &AppsDeps,
    shutdown: Shutdown,
) {
    let beat = waydroid.clone();
    let waiting = nav.clone();
    let mut heart_stop = shutdown.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(CONTAINER_HEARTBEAT);
        let mut was_ready = false;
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
                    was_ready = ready;
                }
            }
        }
    });
    if waydroid.start_at_boot() {
        let boot = waydroid.clone();
        tokio::spawn(async move {
            match boot.ensure_ready().await {
                Ok(()) => tracing::info!("Waydroid started at boot"),
                Err(e) => tracing::warn!(kind = e.kind(), "Waydroid did not start at boot"),
            }
        });
    }
    if waydroid.mock_location() {
        location::spawn(
            host.clone(),
            deps.vehicle.clone(),
            cfg.vehicle.max_age_ms,
            cfg.apps.waydroid.mock_location_method,
            shutdown,
        );
    }
}

/// Keeps the phone API bound to the Wi-Fi address (spec 09 section 9.1): binds
/// when the address appears, re-binds when it changes, drops the listener when
/// the address goes, binds again when the server stopped by itself, and
/// retries bind errors every [`HTTP_POLL`]. The bound address is published on
/// `bound` for the status line and the tests.
async fn http_supervisor(
    ctx: HttpContext,
    mut stop: Shutdown,
    bound: watch::Sender<Option<SocketAddr>>,
) {
    let mut current: Option<BoundApi> = None;
    loop {
        // A server that ended on its own leaves no listener behind: forget
        // it, so this pass binds again even though the address is unchanged.
        if current.as_ref().is_some_and(|c| c.task.is_finished()) {
            tracing::warn!("the phone API server stopped; binding again");
            current = None;
            bound.send_replace(None);
        }
        let want = bind_address(&ctx.cfg);
        match (current.as_ref().map(|c| c.ip), want) {
            (Some(now), Some(next)) if now == next => {}
            (Some(_), None) => {
                tracing::warn!("the Wi-Fi address is gone; the phone API is off");
                current = None;
                bound.send_replace(None);
            }
            (_, Some(next)) => {
                // Stop the old listener before taking the new address.
                current = None;
                bound.send_replace(None);
                match bind_and_serve(&ctx, next).await {
                    Ok((addr, api)) => {
                        bound.send_replace(Some(addr));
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
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    let state = http::ApiState::new(
        ctx.cfg.clone(),
        ctx.pairing.clone(),
        ctx.router.clone(),
        ctx.nav.clone(),
        ctx.host.clone(),
        allowed_hosts(&ctx.cfg, ip),
        peer_net(ip),
    );
    let (handle, stop) = ShutdownHandle::new();
    let serving = (ctx.serve)(listener, state, stop);
    let task = tokio::spawn(async move {
        if let Err(e) = serving.await {
            tracing::error!(error = %e, "phone API stopped");
        }
    });
    tracing::info!(%bound, "phone API listening");
    Ok((
        bound,
        BoundApi {
            ip,
            _stop: handle,
            task,
        },
    ))
}

/// The answer of `pause`, or `false` when it takes longer than `budget`. Each
/// player has its own budget: a slow Spotify reply must not make the guard
/// forget that it paused the video, which would then never go on.
async fn within(budget: Duration, pause: impl Future<Output = bool>) -> bool {
    tokio::time::timeout(budget, pause).await.unwrap_or(false)
}

/// Pauses playing media while the assistant or a phone call holds the audio,
/// and resumes what it paused one second after the interruption ends
/// (spec 06 section 5). A new interruption cancels a pending resume.
async fn media_guard(
    events: EventBus,
    video: Arc<dyn VideoPlayer>,
    music: Arc<dyn MusicPlayer>,
    mut stop: Shutdown,
) {
    const PAUSE_BUDGET: Duration = Duration::from_secs(2);
    const RESUME_DELAY: Duration = Duration::from_secs(1);
    let far = tokio::time::Instant::now() + Duration::from_secs(60 * 60 * 24 * 365);
    let mut rx = events.subscribe();
    let mut paused_video = false;
    let mut paused_music = false;
    let mut resume_at: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            _ = stop.wait() => break,
            _ = tokio::time::sleep_until(resume_at.unwrap_or(far)), if resume_at.is_some() => {
                resume_at = None;
                if std::mem::take(&mut paused_video) {
                    let _ = video.resume().await;
                }
                if std::mem::take(&mut paused_music) {
                    let _ = music.resume().await;
                }
            }
            ev = rx.recv() => match ev {
                Ok(CoreEvent::MediaInterrupted(true)) => {
                    resume_at = None;
                    let pause_video = async {
                        match video.status().await {
                            Ok(s) if s.playing => video.pause().await.is_ok(),
                            _ => false,
                        }
                    };
                    let pause_music = async {
                        match music.now_playing().await {
                            Ok(Some(np)) if np.playing => music.pause().await.is_ok(),
                            _ => false,
                        }
                    };
                    let (v, m) = tokio::join!(
                        within(PAUSE_BUDGET, pause_video),
                        within(PAUSE_BUDGET, pause_music)
                    );
                    paused_video |= v;
                    paused_music |= m;
                }
                Ok(CoreEvent::MediaInterrupted(false)) => {
                    if paused_video || paused_music {
                        resume_at = Some(tokio::time::Instant::now() + RESUME_DELAY);
                    }
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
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
        };
        let (_handle, stop) = ShutdownHandle::new();
        let apps = start(Arc::new(cfg), deps, stop).await.unwrap();
        let status = apps.spotify.status();
        assert_eq!(status.web_api, SignInState::Unavailable);
        assert!(status.detail.as_deref().unwrap().contains("client_id"));
        assert!(matches!(rx.try_recv(), Ok(CoreEvent::Spotify(s)) if s == status));
        assert!(apps.spotify.sign_in(SpotifyAccount::WebApi).await.is_err());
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

    #[tokio::test]
    async fn a_paused_video_goes_on_even_when_spotify_does_not_answer() {
        install_test_crypto();
        let dir = tempfile::tempdir().unwrap();
        let browser = testkit::FakeBrowser::start(Box::new(|method, params| {
            let script = params["expression"].as_str().unwrap_or_default();
            let value = if method != "Runtime.evaluate" {
                return serde_json::json!({});
            } else if script.contains("position_s") {
                serde_json::json!({"open": true, "playing": true})
            } else {
                // Neither a blank page nor one without the codec guard.
                serde_json::json!(false)
            };
            serde_json::json!({"result": {"value": value}})
        }))
        .await;
        let mut cfg = testkit::config_in(dir.path());
        cfg.apps.youtube.devtools_port = browser.port();
        cfg.apps.spotify.enabled = true;
        cfg.apps.spotify.client_id = "cid".into();
        cfg.apps.spotify.accounts_base = silent_api().await;
        cfg.general.secrets_dir = dir.path().to_path_buf();
        cfg.general.enforce_secret_permissions = false;
        cfg.apps.spotify.refresh_token_file = "rt".into();
        std::fs::write(dir.path().join("rt"), "RT").unwrap();
        let events = EventBus::new(16);
        let video = Arc::new(YouTubePlayer::new(
            cfg.apps.youtube.clone(),
            ChildEnv::inherit(),
            events.clone(),
        ));
        video.open().await.unwrap();
        let client = geocode::build_client(Duration::from_secs(30)).unwrap();
        let music = Arc::new(SpotifyPlayer::new(Arc::new(cfg), client, events.clone()));
        let (_handle, stop) = ShutdownHandle::new();
        tokio::spawn(media_guard(events.clone(), video, music, stop));
        tokio::task::yield_now().await;
        let ran = |what: &'static str| {
            move |_: &str, p: &serde_json::Value| {
                p["expression"].as_str().is_some_and(|e| e.contains(what))
            }
        };
        events.publish(CoreEvent::MediaInterrupted(true));
        browser.wait_for(ran("v.pause()")).await;
        events.publish(CoreEvent::MediaInterrupted(false));
        browser.wait_for(ran("v.play()")).await;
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
        let ctx = HttpContext {
            cfg: cfg.clone(),
            pairing: PairingManager::load(cfg.http.clone()),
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
        let ctx = HttpContext {
            cfg: cfg.clone(),
            pairing: PairingManager::load(cfg.http.clone()),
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
        handle.trigger();
        let _ = task.await;
    }
}
