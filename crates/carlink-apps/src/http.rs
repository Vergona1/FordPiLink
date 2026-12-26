//! The phone-facing HTTP API and the served web page (spec 09 section 5).
//!
//! Bound to the Wi-Fi address only (never `0.0.0.0`), with a `Host` check
//! against DNS rebinding, a peer check against the car's subnet, bearer tokens
//! from pairing, rate limits per device and per IP, and a 4 KiB body cap. No
//! CORS headers are sent.
//!
//! Rate limits: a request is counted against its device's bucket only when its
//! token is valid. Everything else (including invalid tokens) shares the
//! per-IP bucket, so rotating made-up tokens does not buy a fresh allowance.
//! The page and its assets have their own per-IP bucket. Suggestions, looking at
//! the setup view and changing something there have their own per device.
//!
//! Everything the setup view changes arrives in a sealed message (see
//! [`crate::seal`]), which only a browser paired by QR code can make.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::Json;
use axum::Router;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use carlink_core::config::Config;
use carlink_core::nav::{
    Destination, DestinationSource, NavAction, NavApp, NavDelivery, NavOutcome,
};
use carlink_core::services::Navigator;
use carlink_core::{ServiceError, Shutdown};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::navigation::NavigationService;
use crate::pairing::{PairError, PairingManager, SealError};
use crate::router::{DestinationRouter, Submission};
use crate::seal::Envelope;
use crate::setup::{Action, Setup};
use crate::tailnet::{Tailnet, is_tailnet_address};
use crate::waydroid::AndroidHost;

const INDEX_HTML: &str = include_str!("../assets/web/index.html");
const APP_JS: &str = include_str!("../assets/web/app.js");
const SEAL_JS: &str = include_str!("../assets/web/seal.js");
const SETUP_JS: &str = include_str!("../assets/web/setup.js");
const STYLE_CSS: &str = include_str!("../assets/web/style.css");
const MANIFEST: &str = include_str!("../assets/web/manifest.webmanifest");
const ICON_SVG: &str = include_str!("../assets/web/icon.svg");
const ICON_180: &[u8] = include_bytes!("../assets/web/icon-180.png");

/// Most buckets kept at once; past this, stale windows are evicted and new
/// keys are refused when the table is still full.
pub const MAX_BUCKETS: usize = 4096;

/// Requests per minute per client for the page and its assets.
pub const STATIC_PER_MINUTE: u32 = 60;

/// Suggestions per minute and device. The page asks after every pause in the
/// typing, which must not use up what sending the destination needs.
pub const SUGGESTIONS_PER_MINUTE: u32 = 120;

/// Looks at the setup view per minute and device.
pub const SETUP_READS_PER_MINUTE: u32 = 60;

/// Changes on the setup view per minute and device.
pub const SETUP_WRITES_PER_MINUTE: u32 = 12;

/// Pictures of the car screen, and touches on it, per minute and device.
pub const SCREEN_PER_MINUTE: u32 = 150;

/// What the page may load: nothing from anywhere else, and no inline script.
const CONTENT_POLICY: &str = "default-src 'none'; img-src 'self' blob:; connect-src 'self'; \
     style-src 'self'; script-src 'self'; manifest-src 'self'; frame-ancestors 'none'; \
     base-uri 'none'; form-action 'none'";

/// Fixed-window request counter per key.
#[derive(Debug, Default)]
pub struct Limiter {
    buckets: HashMap<String, (u64, u32)>,
}

impl Limiter {
    /// `true` when the key has room in `minute` (a counter of whole minutes).
    pub fn allow(&mut self, key: &str, per_minute: u32, minute: u64) -> bool {
        if !self.buckets.contains_key(key) && self.buckets.len() >= MAX_BUCKETS {
            // Drop the windows of earlier minutes; they cannot count anymore.
            self.buckets.retain(|_, (m, _)| *m == minute);
            if self.buckets.len() >= MAX_BUCKETS {
                return false;
            }
        }
        let entry = self.buckets.entry(key.to_string()).or_insert((minute, 0));
        if entry.0 != minute {
            *entry = (minute, 0);
        }
        if entry.1 >= per_minute {
            return false;
        }
        entry.1 += 1;
        true
    }

    /// Number of buckets currently held.
    pub fn len(&self) -> usize {
        self.buckets.len()
    }

    /// `true` when no bucket is held.
    pub fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }
}

/// `true` when `peer` is inside `network/mask` (IPv4 only).
pub fn in_subnet(network: Ipv4Addr, mask: Ipv4Addr, peer: Ipv4Addr) -> bool {
    let m = u32::from(mask);
    (u32::from(network) & m) == (u32::from(peer) & m)
}

/// The peers the API accepts: everything when bound to loopback (bench),
/// otherwise only the car's own subnet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerNet {
    /// No subnet check (loopback bind).
    Any,
    /// IPv4 network and netmask of the bound interface.
    Subnet(Ipv4Addr, Ipv4Addr),
    /// Devices in the owner's Tailscale network.
    Tailnet,
    /// No peer is accepted: a non-loopback IPv6 bind has no subnet check
    /// implemented, so it is refused rather than left open.
    Deny,
}

impl PeerNet {
    /// `true` when `peer` may talk to the API.
    pub fn allows(self, peer: IpAddr) -> bool {
        match self {
            Self::Any => true,
            Self::Subnet(net, mask) => match peer {
                IpAddr::V4(p) => in_subnet(net, mask, p),
                IpAddr::V6(_) => false,
            },
            Self::Tailnet => matches!(peer, IpAddr::V4(p) if is_tailnet_address(p)),
            Self::Deny => false,
        }
    }
}

struct Inner {
    cfg: Arc<Config>,
    pairing: PairingManager,
    router: DestinationRouter,
    nav: Arc<NavigationService>,
    host: Arc<dyn AndroidHost>,
    setup: Setup,
    limiter: Mutex<Limiter>,
    hosts: Vec<String>,
    peers: PeerNet,
    /// Set on the Tailscale address only.
    tailnet: Option<Tailnet>,
    started: Instant,
}

/// Shared state of the API handlers.
#[derive(Clone)]
pub struct ApiState {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for ApiState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiState")
            .field("hosts", &self.inner.hosts)
            .field("peers", &self.inner.peers)
            .finish_non_exhaustive()
    }
}

impl ApiState {
    /// Builds the state. `hosts` are the `Host` header values accepted and
    /// `peers` the client addresses accepted. `tailnet` lets the owner's own
    /// devices pair; give it only for a listener on the Tailscale address.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: Arc<Config>,
        pairing: PairingManager,
        router: DestinationRouter,
        nav: Arc<NavigationService>,
        host: Arc<dyn AndroidHost>,
        setup: Setup,
        hosts: Vec<String>,
        peers: PeerNet,
        tailnet: Option<Tailnet>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                cfg,
                pairing,
                router,
                nav,
                host,
                setup,
                limiter: Mutex::new(Limiter::default()),
                hosts,
                peers,
                tailnet,
                started: Instant::now(),
            }),
        }
    }
}

/// The route table.
pub fn router(state: ApiState) -> Router {
    let limit = state.inner.cfg.http.max_body_bytes;
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/seal.js", get(seal_js))
        .route("/setup.js", get(setup_js))
        .route("/style.css", get(style_css))
        .route("/manifest.webmanifest", get(manifest))
        .route("/icon.svg", get(icon))
        .route("/icon-180.png", get(icon_180))
        .route("/healthz", get(healthz))
        .route("/api/v1/pair", get(pair_ways).post(pair))
        .route("/api/v1/destination", post(destination))
        .route("/api/v1/suggest", get(suggest))
        .route("/api/v1/destinations", get(destinations))
        .route("/api/v1/status", get(status))
        .route("/api/v1/setup", get(setup_state))
        .route("/api/v1/setup/screen", get(setup_screen))
        .route("/api/v1/setup/{action}", post(setup_action))
        .layer(DefaultBodyLimit::max(limit))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

/// Serves until `shutdown` fires.
pub async fn serve(
    listener: tokio::net::TcpListener,
    state: ApiState,
    shutdown: Shutdown,
) -> std::io::Result<()> {
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    let mut stop = shutdown;
    axum::serve(listener, app)
        .with_graceful_shutdown(async move { stop.wait().await })
        .await
}

/// `true` when the `Host` header names this car (alias, bare name or bind address).
pub fn host_allowed(headers: &HeaderMap, hosts: &[String]) -> bool {
    host_name(headers).is_some_and(|name| hosts.iter().any(|h| h.eq_ignore_ascii_case(&name)))
}

/// Where the page is, for a browser that used the short name of the Pi on the
/// Tailscale address. Somebody on the same Wi-Fi as that browser can answer for
/// a short name, so nothing but this redirect is given out under it.
fn full_address(state: &ApiState, request: &Request) -> Option<String> {
    let full = state.inner.tailnet.as_ref()?.name()?;
    let short = full.split('.').next()?;
    let asked = host_name(request.headers())?;
    let ours = asked == short || asked.eq_ignore_ascii_case(&state.inner.cfg.http.hostname);
    (ours && request.method() == Method::GET && request.uri().path() == "/")
        .then(|| format!("http://{full}:{}/", state.inner.cfg.http.port))
}

/// The `Host` header without the port.
fn host_name(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::HOST)?.to_str().ok()?;
    let name = raw.rsplit_once(':').map_or(raw, |(h, _)| h);
    Some(name.to_ascii_lowercase())
}

/// `true` when the request comes from this car's own page, or from something
/// that is not a browser. A page of another site cannot hide its `Origin`.
fn origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    match (origin.to_str().ok(), host) {
        (Some(origin), Some(host)) => origin
            .strip_prefix("http://")
            .is_some_and(|name| name.eq_ignore_ascii_case(host)),
        _ => false,
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

/// Paths served as the page and its assets (their own rate bucket).
fn is_static_path(path: &str) -> bool {
    matches!(
        path,
        "/" | "/app.js"
            | "/seal.js"
            | "/setup.js"
            | "/style.css"
            | "/manifest.webmanifest"
            | "/icon.svg"
            | "/icon-180.png"
            | "/healthz"
    )
}

/// Checks a request and gives every answer the same safe headers.
async fn guard(
    State(state): State<ApiState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = checked(state, peer, request, next).await;
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, CONTENT_POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "no-referrer"),
        // The page belongs to the version that serves it.
        (header::CACHE_CONTROL, "no-store"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

async fn checked(state: ApiState, peer: SocketAddr, request: Request, next: Next) -> Response {
    if !host_allowed(request.headers(), &state.inner.hosts) {
        if let Some(there) = full_address(&state, &request) {
            return Redirect::temporary(&there).into_response();
        }
        return json_error(StatusCode::MISDIRECTED_REQUEST, "unknown host");
    }
    if !state.inner.peers.allows(peer.ip()) {
        return json_error(StatusCode::FORBIDDEN, "not on the car network");
    }
    let is_static = is_static_path(request.uri().path());
    if !is_static && !origin_allowed(request.headers()) {
        return json_error(StatusCode::FORBIDDEN, "not the page of this car");
    }
    let minute = state.inner.started.elapsed().as_secs() / 60;
    let (key, per_minute) = if is_static {
        (format!("static:{}", peer.ip()), STATIC_PER_MINUTE)
    } else if let Some(device) =
        bearer(request.headers()).and_then(|token| state.inner.pairing.authenticate(token))
    {
        let path = request.uri().path();
        if path == "/api/v1/suggest" {
            (format!("type:{device}"), SUGGESTIONS_PER_MINUTE)
        } else if !path.starts_with("/api/v1/setup") {
            (format!("dev:{device}"), state.inner.cfg.http.rate_per_token)
        } else if path == "/api/v1/setup/screen" {
            (format!("screen:{device}"), SCREEN_PER_MINUTE)
        } else if path.starts_with("/api/v1/setup/screen-") {
            (format!("finger:{device}"), SCREEN_PER_MINUTE)
        } else if request.method() == Method::GET {
            (format!("see:{device}"), SETUP_READS_PER_MINUTE)
        } else {
            (format!("set:{device}"), SETUP_WRITES_PER_MINUTE)
        }
    } else {
        (
            format!("ip:{}", peer.ip()),
            state.inner.cfg.http.rate_per_ip,
        )
    };
    let allowed = state
        .inner
        .limiter
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .allow(&key, per_minute, minute);
    if !allowed {
        return json_error(StatusCode::TOO_MANY_REQUESTS, "too many requests");
    }
    next.run(request).await
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn service_error(e: ServiceError) -> Response {
    let status = match e {
        ServiceError::InvalidArgument(_) => StatusCode::BAD_REQUEST,
        ServiceError::NotFound(_) => StatusCode::NOT_FOUND,
        ServiceError::Denied(_) => StatusCode::FORBIDDEN,
        ServiceError::Unavailable(_) | ServiceError::Timeout(_) | ServiceError::NotSupported(_) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        ServiceError::Backend(_) => StatusCode::BAD_GATEWAY,
    };
    json_error(status, e.message())
}

fn authenticate(state: &ApiState, headers: &HeaderMap) -> Result<String, Response> {
    let token =
        bearer(headers).ok_or_else(|| json_error(StatusCode::UNAUTHORIZED, "missing token"))?;
    state
        .inner
        .pairing
        .authenticate(token)
        .ok_or_else(|| json_error(StatusCode::UNAUTHORIZED, "unknown token"))
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

const SCRIPT: &str = "application/javascript; charset=utf-8";

async fn app_js() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, SCRIPT)], APP_JS)
}

async fn seal_js() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, SCRIPT)], SEAL_JS)
}

async fn setup_js() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, SCRIPT)], SETUP_JS)
}

async fn style_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLE_CSS,
    )
}

async fn manifest() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/manifest+json")],
        MANIFEST,
    )
}

async fn icon() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "image/svg+xml")], ICON_SVG)
}

async fn icon_180() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "image/png")], ICON_180)
}

async fn healthz() -> Json<Value> {
    Json(json!({"ok": true}))
}

/// Whether this browser may pair without a code.
async fn pair_ways(
    State(state): State<ApiState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Json<Value> {
    Json(json!({"owner": is_owners(&state, peer).await}))
}

async fn is_owners(state: &ApiState, peer: SocketAddr) -> bool {
    match &state.inner.tailnet {
        // The Pi itself only comes here for somebody else, through a proxy.
        Some(_) if state.inner.hosts.contains(&peer.ip().to_string()) => false,
        Some(tailnet) => tailnet.is_owners(peer).await,
        None => false,
    }
}

/// Pairs a device of the owner. The secret goes out in the clear: only the
/// Tailscale listener gets here, and Tailscale encrypts.
async fn pair_owner(
    state: &ApiState,
    peer: SocketAddr,
    name: &str,
    headers: &HeaderMap,
) -> Response {
    if !is_owners(state, peer).await {
        return json_error(
            StatusCode::FORBIDDEN,
            "Tailscale does not know this device as yours. Use the QR code on the car screen.",
        );
    }
    let (token, device_id, secret) = state.inner.pairing.admit(name, bearer(headers));
    Json(json!({"token": token, "device_id": device_id, "secret": secret})).into_response()
}

/// The six digits, the proof made from the secret in the QR code, or `owner`
/// for a device of the owner on Tailscale.
#[derive(Deserialize)]
struct PairBody {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    proof: Option<String>,
    #[serde(default)]
    owner: bool,
    #[serde(default)]
    device: Option<String>,
}

async fn pair(
    State(state): State<ApiState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<PairBody>,
) -> Response {
    let name: String = body
        .device
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    if body.owner {
        return pair_owner(&state, peer, &name, &headers).await;
    }
    let pairing = &state.inner.pairing;
    let paired = match (&body.proof, &body.code) {
        (Some(proof), _) => pairing.redeem_link(proof, &name, bearer(&headers)),
        (None, Some(code)) if code.len() == 6 && code.chars().all(|c| c.is_ascii_digit()) => {
            pairing.redeem(code, &name)
        }
        _ => return json_error(StatusCode::BAD_REQUEST, "the code is six digits"),
    };
    match paired {
        Ok((token, device_id)) => {
            Json(json!({"token": token, "device_id": device_id})).into_response()
        }
        Err(PairError::Closed) if body.proof.is_some() => json_error(
            StatusCode::FORBIDDEN,
            "That QR code is used up or too old. Open a new one on the car screen.",
        ),
        Err(PairError::Closed) => {
            json_error(StatusCode::FORBIDDEN, "pairing is not open on the car")
        }
        Err(PairError::Locked(s)) => json_error(
            StatusCode::TOO_MANY_REQUESTS,
            &format!("pairing locked for {s} s"),
        ),
        Err(PairError::Wrong(n)) => json_error(
            StatusCode::UNAUTHORIZED,
            &format!("wrong code; {n} tries left"),
        ),
    }
}

#[derive(Debug, Deserialize)]
struct DestinationBody {
    input: String,
    #[serde(default)]
    lat: Option<f64>,
    #[serde(default)]
    lon: Option<f64>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    app: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    sent_at: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

fn outcome_json(out: &NavOutcome) -> Value {
    json!({
        "id": out.destination.id,
        "status": out.status,
        "label": out.destination.label,
        "lat": out.destination.coords.map(|c| c.lat),
        "lon": out.destination.coords.map(|c| c.lon),
        "app": out.app,
        "reason": out.reason,
        "candidates": out.candidates,
    })
}

/// HTTP status for a delivery outcome. A destination queued because the
/// container is not up is answered 503 (spec 09 5.1), with the outcome in the
/// body; it is still stored and offered on the car screen.
fn delivery_status(status: NavDelivery) -> StatusCode {
    match status {
        NavDelivery::Queued => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::OK,
    }
}

async fn destination(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<DestinationBody>,
) -> Response {
    let device_id = match authenticate(&state, &headers) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let app = match body.app.as_deref() {
        None | Some("default") => state.inner.setup.default_nav_app(),
        Some(name) => match NavApp::parse_loose(name) {
            Some(app) => Some(app),
            None => return json_error(StatusCode::BAD_REQUEST, "unknown app"),
        },
    };
    let action = match body.action.as_deref().unwrap_or("navigate") {
        "navigate" => NavAction::Navigate,
        "preview" => NavAction::Preview,
        "save" => NavAction::Save,
        _ => return json_error(StatusCode::BAD_REQUEST, "unknown action"),
    };
    let source = match body.source.as_deref() {
        Some("web") => DestinationSource::WebApp,
        _ => DestinationSource::Shortcut,
    };
    // A timestamp that does not parse is refused: it could hide a stale send.
    let sent_at_unix_ms = match body.sent_at.as_deref() {
        None => None,
        Some(text) => match parse_rfc3339_ms(text) {
            Some(ms) => Some(ms),
            None => return json_error(StatusCode::BAD_REQUEST, "sent_at is not an ISO 8601 time"),
        },
    };
    let submission = Submission {
        input: body.input,
        lat: body.lat,
        lon: body.lon,
        label: body.label,
        app,
        action,
        sent_at_unix_ms,
        sender: state.inner.pairing.device_name(&device_id),
        source,
    };
    match state.inner.router.submit(submission).await {
        Ok(out) => (delivery_status(out.status), Json(outcome_json(&out))).into_response(),
        Err(e) => service_error(e),
    }
}

#[derive(Debug, Deserialize)]
struct SuggestQuery {
    q: String,
    #[serde(default)]
    session: Option<String>,
}

async fn suggest(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<SuggestQuery>,
) -> Response {
    if let Err(resp) = authenticate(&state, &headers) {
        return resp;
    }
    if query.q.chars().count() > state.inner.cfg.http.max_input_chars {
        return json_error(StatusCode::BAD_REQUEST, "query is too long");
    }
    let session = query
        .session
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    match state.inner.nav.suggest(&query.q, &session, None).await {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => service_error(e),
    }
}

#[derive(Debug, Deserialize)]
struct RecentsQuery {
    #[serde(default)]
    limit: Option<usize>,
}

/// Home and work from `[nav]` as favourites, then the recents.
fn favourites(nav: &NavigationService) -> Vec<Destination> {
    let cfg = nav.config();
    [
        ("Home", cfg.nav.home.as_deref()),
        ("Work", cfg.nav.work.as_deref()),
    ]
    .into_iter()
    .filter_map(|(label, text)| {
        let text = text?.trim();
        if text.is_empty() {
            return None;
        }
        let mut d = Destination::from_query(text, DestinationSource::Favourite);
        d.label = label.to_string();
        Some(d)
    })
    .collect()
}

async fn destinations(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<RecentsQuery>,
) -> Response {
    if let Err(resp) = authenticate(&state, &headers) {
        return resp;
    }
    let limit = query.limit.unwrap_or(20).clamp(1, 200);
    match state.inner.nav.recents(limit).await {
        Ok(list) => {
            let mut rows = favourites(&state.inner.nav);
            rows.extend(list);
            rows.truncate(limit);
            Json(rows).into_response()
        }
        Err(e) => service_error(e),
    }
}

async fn status(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if let Err(resp) = authenticate(&state, &headers) {
        return resp;
    }
    let nav = match state.inner.nav.status().await {
        Ok(s) => s,
        Err(e) => return service_error(e),
    };
    let position = state
        .inner
        .nav
        .car_position()
        .map(|p| json!({"lat": p.lat, "lon": p.lon}));
    let waydroid = state.inner.host.is_ready().await;
    Json(json!({
        "waydroid": waydroid,
        "nav_app": nav.app,
        "navigating": nav.navigating,
        // Where he usually goes is nothing for this page.
        "destination": nav
            .destination
            .filter(|d| d.source != DestinationSource::Learned)
            .map(|d| d.label),
        "position": position,
    }))
    .into_response()
}

async fn setup_state(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    match authenticate(&state, &headers) {
        Ok(device_id) => Json(state.inner.setup.state(&device_id).await).into_response(),
        Err(resp) => resp,
    }
}

async fn setup_screen(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    let device_id = match authenticate(&state, &headers) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match state.inner.setup.screen(&device_id).await {
        Ok(picture) => ([(header::CONTENT_TYPE, "image/png")], picture).into_response(),
        Err(e) => service_error(e),
    }
}

async fn setup_action(
    State(state): State<ApiState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(message): Json<Envelope>,
) -> Response {
    let device_id = match authenticate(&state, &headers) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let Some(action) = Action::from_name(&name) else {
        return json_error(StatusCode::NOT_FOUND, "no such action");
    };
    let pairing = state.inner.pairing.clone();
    // Uses up the counter on disk, so off the async runtime.
    let opened =
        tokio::task::spawn_blocking(move || pairing.open_sealed(&device_id, &name, &message))
            .await
            .unwrap_or(Err(SealError::Storage));
    let text = match opened {
        Ok(text) => text,
        Err(SealError::NoKey) => {
            return json_error(
                StatusCode::FORBIDDEN,
                "Scan the QR code on the car screen to change things here.",
            );
        }
        Err(SealError::Refused) => {
            return json_error(
                StatusCode::FORBIDDEN,
                "The car could not read that. Scan the QR code on the car screen again.",
            );
        }
        Err(SealError::Stale(last)) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": "Please try again.", "counter": last})),
            )
                .into_response();
        }
        Err(SealError::Storage) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The Pi could not save that",
            );
        }
    };
    match state.inner.setup.run(action, &text).await {
        Ok(value) => Json(value).into_response(),
        Err(e) => service_error(e),
    }
}

/// Parses an ISO 8601 / RFC 3339 date-time to Unix milliseconds.
///
/// Accepts `YYYY-MM-DDTHH:MM[:SS[.fff]]` followed by `Z`, or an offset
/// `+HH:MM`, `+HHMM` or `+HH` (the Shortcuts app sends local time with an
/// offset). Years outside 1970..=9999 and all arithmetic overflow give `None`.
pub fn parse_rfc3339_ms(text: &str) -> Option<u64> {
    let t = text.trim();
    let (date, rest) = t.split_once('T')?;
    let mut d = date.split('-');
    let y: i64 = d.next()?.parse().ok()?;
    let m: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1970..=9999).contains(&y) {
        return None;
    }
    let zone_at = rest.find(['Z', 'z', '+', '-'])?;
    let (clock, zone) = rest.split_at(zone_at);
    let offset_s = parse_offset(zone)?;
    let (hms, frac) = match clock.split_once('.') {
        Some((h, f)) => (h, f),
        None => (clock, "0"),
    };
    let mut c = hms.split(':');
    let h: i64 = c.next()?.parse().ok()?;
    let mi: i64 = c.next()?.parse().ok()?;
    let s: i64 = match c.next() {
        Some(text) => text.parse().ok()?,
        None => 0,
    };
    if c.next().is_some() {
        return None;
    }
    if frac.is_empty() || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let digits: String = frac.chars().take(3).collect();
    let mut millis: i64 = digits.parse().ok()?;
    for _ in digits.len()..3 {
        millis *= 10;
    }
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    let days = days_from_civil(y, m, day);
    let local = days
        .checked_mul(86_400)?
        .checked_add(h * 3_600 + mi * 60 + s)?;
    let utc = local.checked_sub(offset_s)?;
    let ms = utc.checked_mul(1_000)?.checked_add(millis)?;
    u64::try_from(ms).ok()
}

/// Seconds east of UTC for a zone designator: `Z`, `+HH:MM`, `+HHMM`, `+HH`.
fn parse_offset(zone: &str) -> Option<i64> {
    if zone.eq_ignore_ascii_case("z") {
        return Some(0);
    }
    let sign = match zone.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let digits: String = zone[1..].chars().filter(|c| *c != ':').collect();
    if !(digits.len() == 2 || digits.len() == 4) || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let hh: i64 = digits[..2].parse().ok()?;
    let mm: i64 = if digits.len() == 4 {
        digits[2..].parse().ok()?
    } else {
        0
    };
    if hh > 23 || mm > 59 {
        return None;
    }
    Some(sign * (hh * 3_600 + mm * 60))
}

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant's algorithm).
/// Callers keep `y` in 1970..=9999, so the arithmetic cannot overflow.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(host: &str) -> HeaderMap {
        let mut m = HeaderMap::new();
        m.insert(header::HOST, host.parse().unwrap());
        m
    }

    #[test]
    fn host_header_must_name_the_car() {
        let hosts = vec![
            "car.local".to_string(),
            "car".to_string(),
            "192.168.1.50".to_string(),
        ];
        assert!(host_allowed(&mk("car.local:8787"), &hosts));
        assert!(host_allowed(&mk("192.168.1.50:8787"), &hosts));
        assert!(host_allowed(&mk("CAR.local"), &hosts));
        assert!(!host_allowed(&mk("evil.example:8787"), &hosts));
        assert!(!host_allowed(&HeaderMap::new(), &hosts));
    }

    #[test]
    fn only_the_own_page_may_call_the_api() {
        let mut m = mk("192.168.1.50:8787");
        assert!(origin_allowed(&m), "the Shortcuts app sends no origin");
        for (origin, ok) in [
            ("http://192.168.1.50:8787", true),
            ("http://192.168.1.50", false),
            ("https://192.168.1.50:8787", false),
            ("http://evil.example", false),
            ("null", false),
        ] {
            m.insert(header::ORIGIN, origin.parse().unwrap());
            assert_eq!(origin_allowed(&m), ok, "{origin}");
        }
    }

    #[test]
    fn bearer_parsing() {
        let mut m = HeaderMap::new();
        m.insert(header::AUTHORIZATION, "Bearer abc".parse().unwrap());
        assert_eq!(bearer(&m), Some("abc"));
        let mut bad = HeaderMap::new();
        bad.insert(header::AUTHORIZATION, "Basic abc".parse().unwrap());
        assert_eq!(bearer(&bad), None);
    }

    #[test]
    fn limiter_windows() {
        let mut l = Limiter::default();
        assert!(l.allow("k", 2, 0));
        assert!(l.allow("k", 2, 0));
        assert!(!l.allow("k", 2, 0));
        // A new minute resets the window.
        assert!(l.allow("k", 2, 1));
        assert!(l.allow("other", 1, 0));
    }

    #[test]
    fn limiter_table_is_bounded_and_evicts_old_windows() {
        let mut l = Limiter::default();
        for i in 0..MAX_BUCKETS {
            assert!(l.allow(&format!("old{i}"), 10, 0));
        }
        assert_eq!(l.len(), MAX_BUCKETS);
        // Same minute and table full: a new key is refused.
        assert!(!l.allow("fresh", 10, 0));
        // A later minute evicts the old windows and the new key fits.
        assert!(l.allow("fresh", 10, 1));
        assert!(l.len() <= 2);
    }

    #[test]
    fn subnet_membership() {
        let net = Ipv4Addr::new(192, 168, 50, 0);
        let mask = Ipv4Addr::new(255, 255, 255, 0);
        assert!(in_subnet(net, mask, Ipv4Addr::new(192, 168, 50, 77)));
        assert!(!in_subnet(net, mask, Ipv4Addr::new(192, 168, 51, 77)));
        assert!(!PeerNet::Subnet(net, mask).allows("10.0.0.5".parse().unwrap()));
        assert!(!PeerNet::Subnet(net, mask).allows("fe80::1".parse().unwrap()));
        assert!(PeerNet::Any.allows("10.0.0.5".parse().unwrap()));
        assert!(PeerNet::Tailnet.allows("100.77.1.2".parse().unwrap()));
        assert!(!PeerNet::Tailnet.allows("192.168.1.2".parse().unwrap()));
        assert!(!PeerNet::Tailnet.allows("fd7a::1".parse().unwrap()));
    }

    #[test]
    fn rfc3339_to_unix_ms() {
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:01Z"), Some(1000));
        assert_eq!(
            parse_rfc3339_ms("2000-03-01T00:00:00Z"),
            Some(951_868_800_000)
        );
        assert_eq!(
            parse_rfc3339_ms("2000-03-01T00:00:00.250Z"),
            Some(951_868_800_250)
        );
        assert_eq!(
            parse_rfc3339_ms("2000-03-01T00:00:00+00:00"),
            Some(951_868_800_000)
        );
        assert_eq!(parse_rfc3339_ms("yesterday"), None);
        assert_eq!(parse_rfc3339_ms("2000-13-01T00:00:00Z"), None);
    }

    #[test]
    fn local_time_with_an_offset_is_converted() {
        // The Shortcuts app sends local time with an offset.
        let local = parse_rfc3339_ms("2026-12-23T11:02:11-06:00");
        let utc = parse_rfc3339_ms("2026-12-23T17:02:11Z");
        assert!(local.is_some());
        assert_eq!(local, utc);
        assert_eq!(
            parse_rfc3339_ms("2026-12-23T18:02:11+0100"),
            parse_rfc3339_ms("2026-12-23T17:02:11Z")
        );
        assert_eq!(
            parse_rfc3339_ms("2026-12-23T17:02:11+01"),
            parse_rfc3339_ms("2026-12-23T16:02:11Z")
        );
        assert!(parse_rfc3339_ms("2026-12-23T11:02:11-25:00").is_none());
        assert!(parse_rfc3339_ms("2026-12-23T11:02:11-06:0x").is_none());
    }

    #[test]
    fn huge_or_out_of_range_years_are_refused_without_overflow() {
        assert_eq!(
            parse_rfc3339_ms("9223372036854775807-01-01T00:00:00Z"),
            None
        );
        assert_eq!(parse_rfc3339_ms("1969-12-31T23:59:59Z"), None);
        assert_eq!(parse_rfc3339_ms("10000-01-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-12-23T11:02:11.Z"), None);
    }
}

#[cfg(test)]
mod serve_tests {
    use super::*;
    use crate::testkit::{self, RecordingHost};
    use carlink_core::ShutdownHandle;
    use carlink_core::event::EventBus;
    use carlink_core::vehicle::VehicleBus;
    use std::time::Duration;

    /// A running phone API on loopback with one paired phone.
    struct Car {
        base: String,
        token: String,
        pairing: PairingManager,
        setup: Setup,
        cfg: Arc<Config>,
        _handle: ShutdownHandle,
        _dir: tempfile::TempDir,
    }

    async fn start(rate_per_ip: u32) -> Car {
        start_on(rate_per_ip, None).await
    }

    async fn start_on(rate_per_ip: u32, tailnet: Option<Tailnet>) -> Car {
        crate::install_test_crypto();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = testkit::config_in(dir.path());
        cfg.http.rate_per_ip = rate_per_ip;
        cfg.http.tokens_path = dir.path().join("phones.json");
        cfg.general.secrets_dir = dir.path().join("secrets");
        cfg.general.data_dir = dir.path().join("data");
        cfg.general.enforce_secret_permissions = false;
        let cfg = Arc::new(cfg);
        let host: Arc<dyn AndroidHost> = Arc::new(RecordingHost::ready());
        let events = EventBus::new(64);
        let geo = Arc::new(crate::geocode::GeocoderChain::new(Vec::new(), 3));
        let nav = Arc::new(NavigationService::new(
            cfg.clone(),
            VehicleBus::new(5_000),
            events.clone(),
            host.clone(),
            geo,
            None,
        ));
        let client = crate::geocode::build_client(Duration::from_secs(2)).unwrap();
        let router = DestinationRouter::new(cfg.clone(), nav.clone(), events, host.clone(), client);
        let pairing = PairingManager::load(cfg.http.clone());
        let (code, _) = pairing.start_pairing().await.unwrap();
        let (token, _) = pairing.redeem(&code, "test phone").unwrap();
        let setup = crate::setup::tests::setup(cfg.clone(), pairing.clone(), None).await;
        let state = ApiState::new(
            cfg.clone(),
            pairing.clone(),
            router,
            nav,
            host,
            setup.clone(),
            vec!["127.0.0.1".to_string()],
            PeerNet::Any,
            tailnet,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        pairing.set_address(Some(addr));
        let (handle, stop) = ShutdownHandle::new();
        tokio::spawn(async move {
            let _ = serve(listener, state, stop).await;
        });
        Car {
            base: format!("http://{addr}"),
            token,
            pairing,
            setup,
            cfg,
            _handle: handle,
            _dir: dir,
        }
    }

    #[tokio::test]
    async fn pairing_without_a_code_is_for_the_owners_tailscale_devices_only() {
        let c = reqwest::Client::new();
        let users = ["a@example.org".to_string()];
        // Neither the Wi-Fi listener nor a stranger at the other one.
        for tailnet in [None, Some(Tailnet::new(&users))] {
            let car = start_on(100, tailnet).await;
            let before = car.pairing.devices().await.len();
            let url = format!("{}/api/v1/pair", car.base);
            let ways: Value = c.get(&url).send().await.unwrap().json().await.unwrap();
            assert_eq!(ways["owner"], false);
            let body = json!({"owner": true, "device": "x"});
            let refused = c.post(&url).json(&body).send().await.unwrap();
            assert_eq!(refused.status(), 403);
            assert_eq!(car.pairing.devices().await.len(), before);
        }
    }

    #[tokio::test]
    async fn a_short_name_on_tailscale_only_leads_to_the_full_one() {
        let c = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        for far in [true, false] {
            let tailnet = far.then(|| Tailnet::named("pi.tail1234.ts.net"));
            let car = start_on(100, tailnet).await;
            let ask = |path: &str, host: &str| {
                c.get(format!("{}{path}", car.base))
                    .header(reqwest::header::HOST, host)
                    .send()
            };
            for host in ["pi:8787", &car.cfg.http.hostname] {
                let page = ask("/", host).await.unwrap();
                if far {
                    assert_eq!(page.status(), 307);
                    let to = &page.headers()[reqwest::header::LOCATION];
                    let port = car.cfg.http.port;
                    assert_eq!(to, &format!("http://pi.tail1234.ts.net:{port}/"));
                } else {
                    assert_eq!(page.status(), 421);
                }
                assert_eq!(ask("/api/v1/pair", host).await.unwrap().status(), 421);
            }
            assert_eq!(ask("/", "evil.example").await.unwrap().status(), 421);
        }
    }

    #[tokio::test]
    async fn wrong_host_missing_token_and_big_bodies_are_refused() {
        let car = start(100).await;
        let c = reqwest::Client::new();
        let status_url = format!("{}/api/v1/status", car.base);

        let anon = c.get(&status_url).send().await.unwrap();
        assert_eq!(anon.status(), 401);

        let wrong_host = c
            .get(&status_url)
            .header(reqwest::header::HOST, "evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_host.status(), 421);

        let big = c
            .post(format!("{}/api/v1/destination", car.base))
            .bearer_auth(&car.token)
            .header("content-type", "application/json")
            .body(format!("{{\"input\":\"{}\"}}", "x".repeat(5000)))
            .send()
            .await
            .unwrap();
        assert_eq!(big.status(), 413);

        let ok = c
            .post(format!("{}/api/v1/destination", car.base))
            .bearer_auth(&car.token)
            .json(&json!({
                "input": "",
                "lat": 30.27,
                "lon": -97.74,
                "label": "Test",
                "app": "waze",
                "action": "navigate"
            }))
            .send()
            .await
            .unwrap();
        let code = ok.status();
        let text = ok.text().await.unwrap();
        assert_eq!(code, 200, "{text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        for key in [
            "id",
            "status",
            "label",
            "lat",
            "lon",
            "app",
            "reason",
            "candidates",
        ] {
            assert!(body.get(key).is_some(), "missing {key}");
        }

        let suggest = c
            .get(format!("{}/api/v1/suggest?q=cafe", car.base))
            .bearer_auth(&car.token)
            .send()
            .await
            .unwrap();
        // No place providers are configured in this test: suggestions are
        // unavailable, which the API reports as 503 with a message.
        assert_eq!(suggest.status(), 503);
        let refused: Value = suggest.json().await.unwrap();
        assert!(refused.get("error").is_some());

        let health = c.get(format!("{}/healthz", car.base)).send().await.unwrap();
        assert_eq!(health.status(), 200);

        let status_ok = c
            .get(&status_url)
            .bearer_auth(&car.token)
            .send()
            .await
            .unwrap();
        assert_eq!(status_ok.status(), 200);
    }

    #[tokio::test]
    async fn typing_does_not_use_up_the_allowance_for_sending() {
        let car = start(100).await;
        let c = reqwest::Client::new();
        for _ in 0..car.cfg.http.rate_per_token + 5 {
            let suggest = c
                .get(format!("{}/api/v1/suggest?q=cafe", car.base))
                .bearer_auth(&car.token);
            // No place search in this test.
            assert_eq!(suggest.send().await.unwrap().status(), 503);
        }
        let status = c
            .get(format!("{}/api/v1/status", car.base))
            .bearer_auth(&car.token);
        assert_eq!(status.send().await.unwrap().status(), 200);
    }

    #[tokio::test]
    async fn a_destination_opens_in_the_app_chosen_in_settings() {
        let car = start(100).await;
        let host = Arc::new(crate::setup::tests::FakeHost::default());
        car.setup.attach(host.clone());
        let c = reqwest::Client::new();
        for app in [NavApp::GoogleMaps, NavApp::Waze] {
            *host.nav_app.lock().unwrap() = Some(app);
            let sent = c
                .post(format!("{}/api/v1/destination", car.base))
                .bearer_auth(&car.token)
                .json(&json!({
                    "input": "x",
                    "lat": 30.27,
                    "lon": -97.74,
                    "app": "default",
                    "action": "save"
                }));
            let out: Value = sent.send().await.unwrap().json().await.unwrap();
            assert_eq!(out["app"], json!(app));
        }
    }

    /// A browser that scanned the QR code.
    struct Browser {
        http: reqwest::Client,
        base: String,
        token: String,
        id: String,
        key: crate::seal::DeviceKey,
    }

    impl Car {
        async fn scan(&self) -> Browser {
            self.pairing.start_pairing().await.unwrap();
            let link = self.pairing.watch().borrow().setup_link.clone().unwrap();
            let (page, secret) = link.split_once('#').unwrap();
            assert_eq!(page, format!("{}/", self.base));
            let http = reqwest::Client::new();
            let reply: Value = http
                .post(format!("{}/api/v1/pair", self.base))
                .json(&json!({"proof": crate::seal::pairing_proof(secret), "device": "b"}))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            Browser {
                http,
                base: self.base.clone(),
                token: reply["token"].as_str().unwrap().into(),
                id: reply["device_id"].as_str().unwrap().into(),
                key: crate::seal::device_key(secret),
            }
        }
    }

    impl Browser {
        async fn send(
            &self,
            action: &str,
            purpose: &str,
            counter: u64,
            text: Value,
        ) -> (u16, Value) {
            let nonce = crate::encode::random_bytes();
            let text = text.to_string();
            let sealed = crate::seal::seal(
                &self.key,
                purpose,
                &self.id,
                counter,
                nonce,
                text.as_bytes(),
            );
            let reply = self
                .http
                .post(format!("{}/api/v1/setup/{action}", self.base))
                .bearer_auth(&self.token)
                .json(&sealed)
                .send()
                .await
                .unwrap();
            (reply.status().as_u16(), reply.json().await.unwrap())
        }
    }

    #[tokio::test]
    async fn a_scanned_browser_can_change_keys_and_a_message_counts_once() {
        let car = start(100).await;
        let browser = car.scan().await;
        let key = crate::setup::tests::FAKE_KEY;
        let text = json!({"name": "openai", "value": key});
        let (status, body) = browser.send("key", "key", 5, text.clone()).await;
        assert_eq!((status, &body["ok"]), (200, &json!(true)));
        assert_eq!(car.cfg.load_openai_key().unwrap().expose(), key);
        // The same counter again, and a message for something else.
        let (status, body) = browser.send("key", "key", 5, text.clone()).await;
        assert_eq!((status, &body["counter"]), (409, &json!(5)));
        assert_eq!(browser.send("key", "forget", 6, text).await.0, 403);
        assert_eq!(
            browser.send("nothing", "nothing", 7, json!({})).await.0,
            404
        );

        let state: Value = browser
            .http
            .get(format!("{}/api/v1/setup", car.base))
            .bearer_auth(&browser.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(state["can_change"], true);
        assert_eq!(state["browsers"].as_array().unwrap().len(), 2);
        assert!(!state.to_string().contains(key));

        // It can sign itself out.
        let me = json!({"device_id": browser.id});
        assert_eq!(browser.send("forget", "forget", 8, me).await.0, 200);
        assert_eq!(
            browser.send("key-test", "key-test", 9, json!({})).await.0,
            401
        );
    }

    #[tokio::test]
    async fn only_a_scanned_browser_sees_and_uses_the_car_screen() {
        let car = start(100).await;
        let host = Arc::new(crate::setup::tests::FakeHost::default());
        car.setup.attach(host.clone());
        let mut browser = car.scan().await;
        let look = |token: String| {
            let request = browser
                .http
                .get(format!("{}/api/v1/setup/screen", car.base));
            async move { request.bearer_auth(token).send().await.unwrap() }
        };
        let picture = look(browser.token.clone()).await;
        assert_eq!(picture.status(), 200);
        assert_eq!(picture.headers()["content-type"], "image/png");
        assert_eq!(look(car.token.clone()).await.status(), 403);
        assert_eq!(look("nobody".into()).await.status(), 401);

        let tap = json!({"from": [0.5, 0.25], "to": [0.5, 0.25]});
        let text = json!({"text": "p$ '1"});
        let key = json!({"key": "enter"});
        for (n, (action, value)) in [
            ("screen-touch", tap.clone()),
            ("screen-text", text),
            ("screen-key", key),
        ]
        .into_iter()
        .enumerate()
        {
            let sent = browser.send(action, action, 5 + n as u64, value).await;
            assert_eq!(sent.0, 200, "{action}: {}", sent.1);
        }
        assert_eq!(
            *host.on_screen.lock().unwrap(),
            ["touch (0.5, 0.25) (0.5, 0.25)", "type p$ '1", "press Enter"]
        );
        let beside = json!({"from": [0.5, 1.5], "to": [0.5, 0.25]});
        let sent = browser
            .send("screen-touch", "screen-touch", 9, beside)
            .await;
        assert_eq!(sent.0, 400);
        browser.token = car.token.clone();
        let sent = browser.send("screen-touch", "screen-touch", 10, tap).await;
        assert_eq!(sent.0, 403);
        assert_eq!(host.on_screen.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_browser_with_six_digits_only_looks() {
        let car = start(100).await;
        let mut browser = car.scan().await;
        // The token of the phone that typed the code.
        browser.token = car.token.clone();
        let (status, body) = browser.send("pair-phone", "pair-phone", 5, json!({})).await;
        assert_eq!(status, 403);
        assert!(body["error"].as_str().unwrap().contains("QR code"));
        let state = browser
            .http
            .get(format!("{}/api/v1/setup", car.base))
            .bearer_auth(&car.token)
            .send()
            .await
            .unwrap();
        assert_eq!(state.status(), 200);
        assert_eq!(state.json::<Value>().await.unwrap()["can_change"], false);
        let nobody = reqwest::get(format!("{}/api/v1/setup", car.base)).await;
        assert_eq!(nobody.unwrap().status(), 401);
    }

    #[tokio::test]
    async fn other_sites_are_refused_and_every_answer_has_safe_headers() {
        let car = start(100).await;
        let c = reqwest::Client::new();
        let foreign = c
            .get(format!("{}/api/v1/setup", car.base))
            .bearer_auth(&car.token)
            .header("origin", "http://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(foreign.status(), 403);
        for path in [
            "/",
            "/app.js",
            "/seal.js",
            "/setup.js",
            "/style.css",
            "/api/v1/setup",
        ] {
            let r = c.get(format!("{}{path}", car.base)).send().await.unwrap();
            let policy = r.headers()["content-security-policy"].to_str().unwrap();
            assert!(policy.starts_with("default-src 'none'"), "{path}");
            assert!(!policy.contains("unsafe"));
            assert_eq!(r.headers()["cache-control"], "no-store");
            assert_eq!(r.headers()["x-content-type-options"], "nosniff");
        }
    }

    #[tokio::test]
    async fn changes_have_their_own_small_budget() {
        let car = start(100).await;
        let browser = car.scan().await;
        let forget = json!({"device_id": "nobody"});
        for n in 0..SETUP_WRITES_PER_MINUTE {
            let (status, _) = browser
                .send("forget", "forget", u64::from(n) + 1, forget.clone())
                .await;
            assert_eq!(status, 404);
        }
        assert_eq!(browser.send("forget", "forget", 99, forget).await.0, 429);
    }

    #[test]
    fn the_page_loads_nothing_from_elsewhere_and_writes_no_markup() {
        for text in [INDEX_HTML, APP_JS, SETUP_JS, SEAL_JS, STYLE_CSS] {
            assert!(!text.contains("innerHTML") && !text.contains("eval("));
            assert!(!text.contains("//cdn") && !text.contains("@import"));
        }
        assert!(!INDEX_HTML.contains("style=") && !INDEX_HTML.contains("onclick"));
        // Every element the scripts look up is on the page.
        for script in [APP_JS, SETUP_JS] {
            for part in script.split("$(\"").skip(1) {
                let id = part.split('"').next().unwrap();
                assert!(INDEX_HTML.contains(&format!("id=\"{id}\"")), "{id}");
            }
        }
    }

    #[tokio::test]
    async fn unauthenticated_callers_share_a_small_ip_budget() {
        let car = start(10).await;
        let c = reqwest::Client::new();
        let status_url = format!("{}/api/v1/status", car.base);
        for _ in 0..10 {
            let r = c.get(&status_url).send().await.unwrap();
            assert_eq!(r.status(), 401);
        }
        let limited = c.get(&status_url).send().await.unwrap();
        assert_eq!(limited.status(), 429);
    }
}
