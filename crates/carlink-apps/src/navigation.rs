//! The [`Navigator`] service: delivers destinations to Waze and Google Maps,
//! searches places and fuel stops, and keeps recents and the active route.
//!
//! Delivery is `uri::nav_uri` (validated) followed by `AndroidHost::fire_intent`.
//! The arrival policy for destinations sent from a phone is applied here: a
//! destination that arrives while guidance runs waits for a tap on screen
//! (see [`NavigationService::park`]). A destination that cannot reach the
//! navigation app yet (container not ready) is parked too, as `Queued`.
//!
//! Stops, routes, reports and the state of the drive: in Waze through its
//! screens ([`crate::waze`]), in Google Maps by firing the route again with
//! its documented URLs. One such operation runs at a time. A new destination or
//! a cancel ends it at once; one that the caller drops or that takes too long
//! closes in Waze what it has opened. Without the link to our app in Android
//! ([`crate::app_link`]) only what goes by URL works.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use carlink_core::apps::AppId;
use carlink_core::config::{Config, VehicleConfig};
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::nav::{
    Destination, DestinationSource, FuelQuery, GeoPoint, Guidance, MapTurn, NavAction, NavApp,
    NavDelivery, NavOutcome, NavRequest, NavStatus, Place, PlaceQuery, PlaceSuggestion, ReportKind,
    RouteOption, RoutePreferences, RouteProgress,
};
use carlink_core::routine::{LearnedPlaces, Named};
use carlink_core::services::Navigator;
use carlink_core::shutdown::Shutdown;
use carlink_core::time::Stamp;
use carlink_core::vehicle::{VehicleBus, VehicleState};
use carlink_core::{ServiceError, ServiceResult, ToastLevel};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, watch};
use tokio::time::{sleep, timeout, timeout_at};
use uuid::Uuid;

use crate::geocode::{GeocoderChain, NominatimGeocoder, PlaceSearch};
use crate::nav_control::{NavControl, read_notification, read_screen, shows_gmaps_start};
use crate::store::RecentStore;
use crate::turns::{self, Sign, Signs};
use crate::uri;
use crate::waydroid::{AndroidHost, Fired};
use crate::waze::{REPORT_REST, Shows, StopOutcome, Waze, no_route_in};

mod confirm;
mod lost;

/// The names are those of `waze/labels.rs`.
const NORTH_UP_BY_HAND: &str = "In Waze's Map display, turn off Keep map north up";

/// Default result count for place and fuel searches.
const DEFAULT_LIMIT: usize = 5;

/// Hard cap for result counts.
const MAX_LIMIT: usize = 20;

/// Largest fuel search radius, km (the Google Places limit is 50 km).
const MAX_FUEL_RADIUS_KM: f32 = 50.0;

/// Smallest search radius of one along-route sample, km.
const ROUTE_MIN_RADIUS_KM: f64 = 10.0;

/// Neighbouring along-route samples overlap by a quarter of their diameter.
const ROUTE_STEP_FACTOR: f64 = 0.75;

/// Most place searches one along-route fuel query makes.
pub const ROUTE_MAX_SAMPLES: usize = 4;

/// Most destinations held for a tap at once.
pub const PENDING_CAP: usize = 16;

/// Held destinations expire after this long.
pub const PENDING_TTL: Duration = Duration::from_secs(10 * 60);

/// The car is "arrived" within this distance of the destination ...
pub const ARRIVAL_RADIUS_M: f64 = 150.0;

/// ... held for this long.
pub const ARRIVAL_HOLD: Duration = Duration::from_secs(60);

/// Time for one operation of an app: to bring it to the front (10 s), the
/// longest task (16 s) and closing its screens. One that is not done by then
/// still closes them. The assistant gives up after 40 s.
const OPERATION: Duration = Duration::from_secs(35);

/// From the driver's yes to the press that opens a report. Later the car would
/// be somewhere else, and nothing goes out.
const REPORT_START: Duration = Duration::from_secs(12);

/// A route is not offered again this close to its end: the car was parked there.
const THERE_M: f64 = 300.0;

/// How long an app may take to come to the front.
const FRONT: Duration = Duration::from_secs(7);

/// Time to find the place of a stop, before Waze is searched instead.
const LOCATE: Duration = Duration::from_secs(5);

/// How long ending the route in Waze may take, with bringing Waze to the front.
/// With [`REPORT_REST`] this stays below the 30 s that the assistant waits for a
/// cancel.
const OWN_STOP: Duration = Duration::from_secs(15);

/// How long stopping Google Maps may take.
const FORCE_STOP: Duration = Duration::from_secs(11);

/// A new destination is answered within this long, below the 30 s that the
/// assistant waits. An app that needs longer goes on opening.
const ANSWER: Duration = Duration::from_secs(28);

/// How long an app that was still opening is waited for before its questions
/// about a new drive are answered.
const SLOW_FRONT: Duration = Duration::from_secs(20);

/// How long a look may take whether a route is still there.
const CHECK: Duration = Duration::from_secs(2);

/// A Waze that has just opened is watched this long for a route that it goes on
/// with by itself.
const GOES_ON: Duration = Duration::from_secs(15);

/// It does not when it shows its map without a route in this many looks in a
/// row, a second apart.
const NO_ROUTE_LOOKS: u32 = 4;
/// So long a look waits for another one to end.
const OTHER_LOOK: Duration = Duration::from_secs(1);

/// The driver is told when opening Waze takes longer than this.
const OPENS_SOON: Duration = Duration::from_secs(4);

/// A route that is known only from the screen has no destination to arrive at.
/// It counts for this long after it was last seen.
pub const SEEN_FOR: Duration = Duration::from_secs(10 * 60);

/// A route that the driver started by hand is over when its app has shown no sign of
/// it for this long. A notification can be gone for a moment.
const GONE_FOR: Duration = Duration::from_secs(20);

/// A stop this near was reached. The position is looked at every 5 s, so this
/// is more than a car drives in that time.
const STOP_REACHED_M: f64 = 250.0;

/// What is known of the drive besides [`NavStatus`].
#[derive(Debug, Default)]
struct Trip {
    /// The stops ahead, in driving order. Google Maps only: Waze keeps its own.
    stops: Vec<Destination>,
    /// Roads that Google Maps avoids, until the daemon restarts.
    avoid: RoutePreferences,
    /// The last destination was reached or left.
    ended: bool,
    /// When a route without a known destination was last seen.
    seen_at: Option<Instant>,
    /// The same, for a route that is known from the live guidance.
    by_hand: Option<Instant>,
    /// The route of this app has ended here, and the app still shows it.
    over: Option<NavApp>,
    /// This app already showed a route when the last destination was sent, and shows
    /// it since then: what it shows need not be the way to that destination.
    earlier: Option<NavApp>,
    /// That destination, while the app goes on with the earlier route.
    waits: Option<Destination>,
}

/// A destination waiting for a tap on screen.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingArrival {
    /// The destination.
    pub destination: Destination,
    /// The app to start.
    pub app: NavApp,
    /// What to do.
    pub action: NavAction,
    /// The route of the last drive, offered again after the start.
    pub again: bool,
}

#[derive(Debug, Clone)]
struct Parked {
    arrival: PendingArrival,
    at: Instant,
}

/// Estimated range from fuel level, km: litres left over consumption.
pub fn estimate_range_km(fuel_pct: f32, tank_litres: f32, litres_per_100km: f32) -> Option<f32> {
    if !(fuel_pct.is_finite() && tank_litres > 0.0 && litres_per_100km > 0.0) {
        return None;
    }
    let litres = (fuel_pct.clamp(0.0, 100.0) / 100.0) * tank_litres;
    Some(litres / litres_per_100km * 100.0)
}

/// Fuel search radius from the range: a share of it, bounded.
pub fn fuel_radius_km(range_km: Option<f32>, fraction: f32, default_km: f32) -> f32 {
    match range_km {
        Some(r) if r.is_finite() && r > 0.0 => (r * fraction).clamp(1.0, MAX_FUEL_RADIUS_KM),
        _ => default_km.clamp(1.0, MAX_FUEL_RADIUS_KM),
    }
}

/// Search centres for an along-route query: points on the straight segment
/// from `origin` towards `dest`, the first one at the car, then every
/// `step_m`, for as far as `span_m` (never past the destination), at most
/// `max` of them. Latitude and longitude are interpolated linearly, which is
/// accurate enough for the few hundred kilometres a tank lasts.
pub fn route_samples(
    origin: GeoPoint,
    dest: GeoPoint,
    span_m: f64,
    step_m: f64,
    max: usize,
) -> Vec<GeoPoint> {
    let direct = origin.distance_m(&dest);
    let mut out = Vec::new();
    if max == 0 {
        return out;
    }
    out.push(origin);
    if !(direct.is_finite() && direct > 0.0 && step_m.is_finite() && step_m > 0.0) {
        return out;
    }
    let span = if span_m.is_finite() {
        span_m.clamp(0.0, direct)
    } else {
        direct
    };
    let mut along = step_m;
    while out.len() < max && along <= span {
        let t = along / direct;
        out.push(GeoPoint::new(
            origin.lat + (dest.lat - origin.lat) * t,
            origin.lon + (dest.lon - origin.lon) * t,
        ));
        along += step_m;
    }
    out
}

/// Identity of a place for merging the answers of overlapping searches: the
/// provider's id when there is one, else the name and the position rounded
/// to four decimals (about 11 m).
fn place_key(p: &Place) -> String {
    match p.place_id.as_deref() {
        Some(id) if !id.is_empty() => format!("id:{id}"),
        _ => format!(
            "at:{}|{:.4}|{:.4}",
            p.name.trim().to_lowercase(),
            p.location.lat,
            p.location.lon
        ),
    }
}

/// Tracks how long the car has been near the destination. Guidance is over
/// once the car has stayed within [`ARRIVAL_RADIUS_M`] for [`ARRIVAL_HOLD`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ArrivalTimer {
    near_since: Option<Instant>,
}

impl ArrivalTimer {
    /// Feeds one observation; `true` when the arrival has been held long enough.
    pub fn update(&mut self, near: bool, now: Instant) -> bool {
        if !near {
            self.near_since = None;
            return false;
        }
        let since = *self.near_since.get_or_insert(now);
        now.duration_since(since) >= ARRIVAL_HOLD
    }
}

/// The navigation service. Cheap to share through `Arc`.
pub struct NavigationService {
    cfg: Arc<Config>,
    vehicle: VehicleBus,
    events: EventBus,
    host: Arc<dyn AndroidHost>,
    geo: Arc<GeocoderChain>,
    last_resort: Option<Arc<NominatimGeocoder>>,
    recents: Mutex<RecentStore>,
    status: Arc<Mutex<NavStatus>>,
    pending: Mutex<HashMap<Uuid, Parked>>,
    arrival: Mutex<ArrivalTimer>,
    trip: Mutex<Trip>,
    control: Option<NavControl>,
    /// The next turn, when it is read all the time.
    turns: Option<watch::Receiver<Option<Guidance>>>,
    /// Which apps have a route, from the same source.
    signs: Option<watch::Receiver<Signs>>,
    /// Held while an app is operated.
    turn: Arc<AsyncMutex<()>>,
    /// Changes when a new destination or a cancel ends what is going on.
    overtaken: watch::Sender<u64>,
    /// See [`NavigationService::is_under_way`].
    under_way: AtomicUsize,
    /// Who knows the usual places.
    learned: OnceLock<Arc<dyn LearnedPlaces>>,
    /// See [`NavigationService::note_question`].
    question: watch::Sender<bool>,
}

/// A link that was handed to Android.
#[derive(Clone)]
struct Sent {
    fired: Fired,
    /// It is still on its way: tells when the app has it, or is dropped.
    late: Option<watch::Receiver<Option<Fired>>>,
}

impl Sent {
    /// Waits until the app has the link and is in front, or should be. `false` when
    /// the link was refused.
    async fn arrives(
        mut self,
        screen: Option<&Arc<dyn crate::app_screen::AppScreen>>,
        app: NavApp,
    ) -> bool {
        if let Some(late) = &mut self.late {
            match late.wait_for(Option::is_some).await {
                Ok(fired) => self.fired = fired.unwrap_or(self.fired),
                Err(_) => return false,
            }
        }
        let until = tokio::time::Instant::now() + SLOW_FRONT;
        while self.fired == Fired::Opening && tokio::time::Instant::now() < until {
            // Without a look into Android nobody can tell.
            let Some(screen) = screen else { break };
            if screen.look(app).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        true
    }
}

/// Lets the driver close its screens when an operation ends before it is done.
/// Only for the operation that has the turn.
struct Unfinished<'a>(Option<&'a NavControl>);

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if let Some(control) = self.0 {
            control.wind_down();
        }
    }
}

fn guiding(status: &Mutex<NavStatus>) -> Option<NavApp> {
    let s = lock(status);
    s.app.filter(|_| s.navigating)
}

impl std::fmt::Debug for NavigationService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NavigationService")
            .field("geo", &self.geo)
            .finish_non_exhaustive()
    }
}

impl NavigationService {
    /// Creates the service and loads the recents file.
    pub fn new(
        cfg: Arc<Config>,
        vehicle: VehicleBus,
        events: EventBus,
        host: Arc<dyn AndroidHost>,
        geo: Arc<GeocoderChain>,
        last_resort: Option<Arc<NominatimGeocoder>>,
    ) -> Self {
        let recents = RecentStore::load(&cfg.nav.recents_path, cfg.nav.recents_limit);
        Self {
            cfg,
            vehicle,
            events,
            host,
            geo,
            last_resort,
            recents: Mutex::new(recents),
            status: Arc::default(),
            pending: Mutex::new(HashMap::new()),
            arrival: Mutex::new(ArrivalTimer::default()),
            trip: Mutex::new(Trip::default()),
            control: None,
            turns: None,
            signs: None,
            turn: Arc::default(),
            overtaken: watch::Sender::new(0),
            under_way: AtomicUsize::new(0),
            learned: OnceLock::new(),
            question: watch::Sender::new(false),
        }
    }

    /// A destination is being sent, or the route of the last drive goes on. Its
    /// app comes to the front, so nothing else should.
    pub fn is_under_way(&self) -> bool {
        self.under_way.load(Ordering::SeqCst) > 0
    }

    /// Lets the service read and press the navigation apps.
    pub fn with_control(mut self, control: NavControl) -> Self {
        self.control = Some(control);
        self
    }

    /// The next turn as it is now goes before what a screen showed.
    pub fn with_turns(mut self, turns: watch::Receiver<Option<Guidance>>) -> Self {
        self.turns = Some(turns);
        self
    }

    /// A route that the driver starts by hand is known from these, see
    /// [`spawn_arrival_watch`].
    pub fn with_signs(mut self, signs: watch::Receiver<Signs>) -> Self {
        self.signs = Some(signs);
        self
    }

    /// Names that the driver says or types may be those of usual places.
    pub fn learns_from(&self, places: Arc<dyn LearnedPlaces>) {
        // There is one such service.
        let _ = self.learned.set(places);
    }

    /// The usual place that a said or typed name means, if there is one.
    fn usual_place(&self, dest: &Destination) -> ServiceResult<Option<Destination>> {
        let spoken = dest.source == DestinationSource::Assistant;
        if !spoken && dest.source != DestinationSource::Screen {
            // A phone gets the destination as an answer.
            return Ok(None);
        }
        let (None, None, Some(name)) = (dest.coords, &dest.passthrough, &dest.query) else {
            return Ok(None);
        };
        let Some(places) = self.learned.get() else {
            return Ok(None);
        };
        match places.named(name, spoken) {
            Named::Nothing => Ok(None),
            Named::Place(place) => Ok(Some(*place)),
            Named::OnlyGuessed(_) if !spoken => Ok(None),
            Named::OnlyGuessed(kind) => Err(ServiceError::not_found(format!(
                "{} is only a guess so far: the driver has to confirm it once, in Settings under Places",
                kind.name()
            ))),
        }
    }

    /// The street at a point, for a usual place without a name.
    pub async fn street_at(&self, at: GeoPoint) -> ServiceResult<String> {
        match &self.last_resort {
            Some(lookup) => lookup.street(at).await,
            None => Err(ServiceError::unavailable("no lookup")),
        }
    }

    /// The configuration this service was built with.
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// The car's position when it is fresh.
    pub fn car_position(&self) -> Option<GeoPoint> {
        let now = Stamp::now();
        self.vehicle
            .read(|s| s.fresh_position(now, self.cfg.vehicle.max_age_ms))
    }

    /// Fuel-stop search radius for the current vehicle state, km.
    pub fn fuel_radius(&self) -> f32 {
        let range = self
            .vehicle
            .read(|s| range_km(s, &self.cfg.vehicle, Stamp::now()));
        fuel_radius_km(
            range,
            self.cfg.nav.fuel_range_fraction,
            self.cfg.nav.fuel_search_radius_km,
        )
    }

    /// Holds a destination for a tap and tells the screen (arrival banner).
    /// At most [`PENDING_CAP`] are held; the oldest one goes first.
    pub fn park(&self, destination: Destination, app: NavApp, action: NavAction) -> Uuid {
        self.events
            .publish(CoreEvent::DestinationArrived(Arc::new(destination.clone())));
        self.hold(PendingArrival {
            destination,
            app,
            action,
            again: false,
        })
    }

    fn hold(&self, arrival: PendingArrival) -> Uuid {
        let id = arrival.destination.id;
        let now = Instant::now();
        let mut pending = lock(&self.pending);
        pending.retain(|_, p| now.duration_since(p.at) < PENDING_TTL);
        while pending.len() >= PENDING_CAP {
            let oldest = pending.iter().min_by_key(|(_, p)| p.at).map(|(k, _)| *k);
            match oldest {
                Some(k) => {
                    pending.remove(&k);
                }
                None => break,
            }
        }
        pending.insert(id, Parked { arrival, at: now });
        id
    }

    /// Asks on the screen whether the route of the last drive goes on. `false`
    /// when there is nothing to ask: a route runs, or the car is there.
    pub async fn offer_again(&self, destination: Destination, app: NavApp) -> bool {
        let there = match (self.car_position(), destination.coords) {
            (Some(car), Some(at)) => car.distance_m(&at) <= THERE_M,
            _ => false,
        };
        if there || destination.validate().is_err() || self.guides_already(app).await {
            return false;
        }
        let shown = Arc::new(destination.clone());
        self.hold(PendingArrival {
            destination,
            app,
            action: NavAction::Navigate,
            again: true,
        });
        self.events.publish(CoreEvent::ContinueRoute(shown));
        true
    }

    /// A route runs. Waze may go on with one by itself after a start.
    async fn guides_already(&self, app: NavApp) -> bool {
        if self.is_navigating() {
            return true;
        }
        let look = timeout(CHECK, self.sees_waze_guide());
        let guides = app == NavApp::Waze && look.await.unwrap_or(false);
        if guides {
            self.saw_waze_guide();
        }
        guides
    }

    /// The driver goes on with the route of the last drive. When Waze did that
    /// by itself it only comes to the front: a second link would start the
    /// route again, or ask about a second drive.
    pub async fn go_on(&self, destination: Destination, app: NavApp) -> ServiceResult<NavOutcome> {
        let _mark = UnderWay::new(&self.under_way);
        let before = *self.overtaken.borrow();
        let guides = app == NavApp::Waze && self.waze_goes_on().await;
        if *self.overtaken.borrow() != before {
            // Another destination, or a stop, came while Waze opened.
            self.remember(&destination)?;
            return Ok(Self::outcome(NavDelivery::Saved, destination, app, None));
        }
        if guides {
            self.saw_waze_guide();
            let stored = destination.clone();
            self.set_status(|s| {
                s.navigating = true;
                s.app = Some(app);
                s.destination = Some(stored);
            });
            self.events
                .publish(CoreEvent::Foreground(AppId::from_nav_app(app)));
            return Ok(Self::outcome(NavDelivery::Started, destination, app, None));
        }
        self.navigate(NavRequest {
            destination,
            app: Some(app),
            action: NavAction::Navigate,
            replace_active: true,
        })
        .await
    }

    /// Opens Waze and watches whether it goes on with its route by itself. A Waze
    /// that has just started shows neither the route nor its map for a while.
    async fn waze_goes_on(&self) -> bool {
        let Some(control) = &self.control else {
            return false;
        };
        let mut overtaken = self.overtaken.subscribe();
        let waze = NavApp::Waze;
        let watch = async {
            let there = control.is_ready() && matches!(control.in_front(waze).await, Ok(true));
            if !there {
                // While Android starts this can take more than a minute.
                let mut opens = std::pin::pin!(self.host.launch(waze.package()));
                let opened = match timeout(OPENS_SOON, &mut opens).await {
                    Ok(opened) => opened,
                    Err(_) => {
                        self.events.toast(ToastLevel::Info, "Waze is still opening");
                        opens.await
                    }
                };
                if opened.is_err() {
                    return false;
                }
                self.events
                    .publish(CoreEvent::Foreground(AppId::from_nav_app(waze)));
            }
            let looks = async {
                let mut without = 0;
                while without < NO_ROUTE_LOOKS {
                    if control.is_ready() {
                        let _turn = self.turn.lock().await;
                        match control.waze().shows().await {
                            Some(Shows::Drive) => return true,
                            Some(Shows::Map) => without += 1,
                            Some(Shows::Other) | None => without = 0,
                        }
                    }
                    sleep(Duration::from_secs(1)).await;
                }
                false
            };
            timeout(GOES_ON, looks).await.unwrap_or(false)
        };
        tokio::select! {
            biased;
            _ = overtaken.changed() => false,
            guides = watch => guides,
        }
    }

    /// Removes and returns a parked destination that has not expired.
    pub fn take_pending(&self, id: Uuid) -> Option<PendingArrival> {
        let now = Instant::now();
        lock(&self.pending)
            .remove(&id)
            .filter(|p| now.duration_since(p.at) < PENDING_TTL)
            .map(|p| p.arrival)
    }

    /// Offers every destination that is still waiting again: called when the
    /// navigation app becomes ready, so a destination that was queued while
    /// the container was down is shown once it can actually start (spec 09
    /// section 5.1). Returns how many were announced, oldest first.
    pub fn reannounce_pending(&self) -> usize {
        let now = Instant::now();
        let mut waiting: Vec<(Instant, Destination)> = lock(&self.pending)
            .values()
            .filter(|p| now.duration_since(p.at) < PENDING_TTL && !p.arrival.again)
            .map(|p| (p.at, p.arrival.destination.clone()))
            .collect();
        waiting.sort_by_key(|(at, _)| *at);
        let count = waiting.len();
        for (_, destination) in waiting {
            self.events
                .publish(CoreEvent::DestinationArrived(Arc::new(destination)));
        }
        count
    }

    /// Number of destinations held for a tap (after expiry).
    pub fn pending_count(&self) -> usize {
        let now = Instant::now();
        lock(&self.pending)
            .values()
            .filter(|p| now.duration_since(p.at) < PENDING_TTL)
            .count()
    }

    /// `true` while guidance is believed to run.
    pub fn is_navigating(&self) -> bool {
        lock(&self.status).navigating
    }

    /// Guidance is over when its app was closed through the launcher.
    pub fn note_app_closed(&self, app: NavApp) {
        let changed = {
            let mut s = lock(&self.status);
            if s.app == Some(app) && s.navigating {
                s.navigating = false;
                self.end_trip(Some(app));
                true
            } else {
                false
            }
        };
        if changed {
            self.publish_status();
        }
    }

    /// One step of the arrival check: clears `navigating` once the car has
    /// been near the destination for [`ARRIVAL_HOLD`]. Returns `true` when it did.
    pub fn check_arrival(&self, car: Option<GeoPoint>, now: Instant) -> bool {
        let (navigating, target, only_seen) = {
            let s = lock(&self.status);
            let target = s.destination.as_ref().and_then(|d| d.coords);
            (s.navigating, target, s.destination.is_none())
        };
        let stale = |at: Instant| now.saturating_duration_since(at) >= SEEN_FOR;
        if navigating && only_seen && lock(&self.trip).seen_at.is_none_or(stale) {
            lock(&self.status).navigating = false;
            self.publish_status();
            return false;
        }
        if let Some(car) = car {
            let ahead = |s: &Destination| {
                s.coords
                    .is_none_or(|at| car.distance_m(&at) > STOP_REACHED_M)
            };
            lock(&self.trip).stops.retain(ahead);
        }
        if !navigating {
            lock(&self.arrival).update(false, now);
            return false;
        }
        let near = match (car, target) {
            (Some(c), Some(t)) => c.distance_m(&t) <= ARRIVAL_RADIUS_M,
            _ => false,
        };
        let arrived = lock(&self.arrival).update(near, now);
        if arrived {
            let app = {
                let mut s = lock(&self.status);
                s.navigating = false;
                s.app
            };
            self.end_trip(app);
            self.publish_status();
        }
        arrived
    }

    /// Stores a destination in recents without starting anything.
    pub fn remember(&self, destination: &Destination) -> ServiceResult<()> {
        if destination.source == DestinationSource::Learned {
            // The recents go to the phone and to the assistant.
            return Ok(());
        }
        lock(&self.recents)
            .push(destination.clone())
            .map_err(|e| ServiceError::backend(e.to_string()))
    }

    /// Takes over what the live guidance shows: a route that the driver started by
    /// hand, and its end. A route that was started here keeps its destination and
    /// ends as before.
    fn follow_signs(&self, now: Instant) {
        let Some(signs) = self.signs.as_ref().map(|signs| *signs.borrow()) else {
            return;
        };
        {
            let mut s = lock(&self.status);
            let mut trip = lock(&self.trip);
            trip.over = trip.over.filter(|app| signs.of(*app) != Sign::None);
            trip.earlier = trip.earlier.filter(|app| signs.of(*app) != Sign::None);
            let known = s.app.filter(|_| s.navigating);
            if known.is_some() && s.destination.is_some() {
                return;
            }
            let leader = signs.leader(known);
            if let Some(app) = leader.filter(|app| trip.over != Some(*app)) {
                // A destination that waited for a tap in this app is under way now,
                // unless the app only goes on with the route it had before.
                let sent = s.destination.take().or(trip.waits.take());
                let sent = sent.filter(|_| s.app == Some(app) && !trip.ended);
                if trip.earlier == Some(app) {
                    trip.waits = sent;
                } else {
                    s.destination = sent;
                }
                let ours = s.destination.is_some();
                (trip.seen_at, trip.by_hand) = (Some(now), (!ours).then_some(now));
                if known == Some(app) && !ours {
                    return;
                }
                trip.stops.clear();
                (s.app, s.navigating) = (Some(app), true);
                let name = app.display_name();
                if ours {
                    tracing::info!(app = name, "the route to the destination was started");
                } else {
                    tracing::info!(app = name, "a route was started by hand");
                }
            } else {
                let gone = |at: Instant| now.saturating_duration_since(at) >= GONE_FOR;
                if known.is_none() || !trip.by_hand.is_some_and(gone) {
                    return;
                }
                trip.by_hand = None;
                s.navigating = false;
                // It still waits for the tap.
                s.destination = trip.waits.take();
                tracing::info!("the route that was started by hand is over");
            }
        }
        self.publish_status();
    }

    /// The turn as it is now, of the app with the route.
    fn live_turn(&self) -> Option<Guidance> {
        let route = self.guiding_app()?;
        let now = self.turns.as_ref()?.borrow().clone()?;
        // Another app may still guide as well.
        now.app.is_none_or(|app| app == route).then_some(now)
    }

    fn set_status(&self, f: impl FnOnce(&mut NavStatus)) -> NavStatus {
        let mut s = lock(&self.status);
        f(&mut s);
        let snapshot = s.clone();
        drop(s);
        self.events.publish(CoreEvent::Nav(snapshot.clone()));
        snapshot
    }

    fn publish_status(&self) {
        let snapshot = lock(&self.status).clone();
        self.events.publish(CoreEvent::Nav(snapshot));
    }

    fn outcome(
        status: NavDelivery,
        destination: Destination,
        app: NavApp,
        reason: Option<String>,
    ) -> NavOutcome {
        NavOutcome {
            status,
            destination,
            app,
            candidates: Vec::new(),
            reason,
        }
    }

    /// Finds coordinates for a text-only destination: the target app needs
    /// them for a real route, and a passthrough link of another app is
    /// better served by its coordinates than by the text.
    async fn locate_into(&self, dest: &mut Destination) {
        if let Some(query) = dest.query.clone()
            && let Some(place) = self.locate(&query).await
        {
            dest.coords = Some(place.location);
        }
    }

    /// The place a text means.
    async fn locate(&self, query: &str) -> Option<Place> {
        let session = Uuid::new_v4().to_string();
        let found = self.geo.locate(query, self.car_position(), &session).await;
        if let Ok(place) = found {
            return Some(place);
        }
        self.last_resort.as_ref()?.lookup(query).await.ok()
    }

    /// The distance the car can still drive, metres: the car's own range,
    /// else the estimate from the fuel level. `None` when neither is known.
    fn reach_m(&self) -> Option<f64> {
        self.vehicle
            .read(|s| range_km(s, &self.cfg.vehicle, Stamp::now()))
            .filter(|r| r.is_finite() && *r > 0.0)
            .map(|r| f64::from(r) * 1000.0)
    }

    /// Fuel stations between the car and `dest` that the car can reach,
    /// nearest first. The route geometry belongs to the navigation app, so
    /// the corridor is approximated by the straight segment: a few searches
    /// are made along it, starting at the car and going no further than the
    /// remaining range, and a station counts when the detour over it stays
    /// within `allowance_km`.
    async fn fuel_along_route(
        &self,
        origin: GeoPoint,
        dest: GeoPoint,
        allowance_km: f32,
    ) -> ServiceResult<Vec<Place>> {
        let direct = origin.distance_m(&dest);
        let reach = self.reach_m();
        let span = reach.map_or(direct, |r| r.min(direct));
        let allowance_m = f64::from(allowance_km) * 1000.0;
        let radius_m = allowance_m
            .max(ROUTE_MIN_RADIUS_KM * 1000.0)
            .min(f64::from(MAX_FUEL_RADIUS_KM) * 1000.0);
        let step_m = 2.0 * radius_m * ROUTE_STEP_FACTOR;

        let mut merged: Vec<Place> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut answered = false;
        let mut last_error = None;
        for centre in route_samples(origin, dest, span, step_m, ROUTE_MAX_SAMPLES) {
            let search = PlaceSearch {
                text: String::new(),
                near: centre,
                radius_m,
                limit: MAX_LIMIT,
                fuel: true,
            };
            match self.geo.places(&search).await {
                Ok(rows) => {
                    answered = true;
                    for place in rows {
                        if seen.insert(place_key(&place)) {
                            merged.push(place);
                        }
                    }
                }
                Err(e) => last_error = Some(e),
            }
        }
        if !answered {
            return Err(last_error
                .unwrap_or_else(|| ServiceError::unavailable("no place provider configured")));
        }
        for p in &mut merged {
            let from_car = origin.distance_m(&p.location);
            let detour = from_car + p.location.distance_m(&dest) - direct;
            p.detour_m = Some(detour.max(0.0));
            p.distance_m = Some(from_car);
        }
        merged.retain(|p| {
            p.detour_m.unwrap_or(f64::MAX) <= allowance_m
                && reach.is_none_or(|r| p.distance_m.unwrap_or(f64::MAX) <= r)
        });
        merged.sort_by(|a, b| {
            a.distance_m
                .unwrap_or(f64::MAX)
                .total_cmp(&b.distance_m.unwrap_or(f64::MAX))
        });
        Ok(merged)
    }

    fn places_near(&self, near: GeoPoint, radius_km: f32, limit: usize) -> PlaceSearch {
        PlaceSearch {
            text: String::new(),
            near,
            radius_m: f64::from(radius_km) * 1000.0,
            limit,
            fuel: true,
        }
    }

    // ---- operating the apps ----

    /// The app that guides now, as far as is known.
    fn guiding_app(&self) -> Option<NavApp> {
        guiding(&self.status)
    }

    /// The same for one who asks again and again, see
    /// [`crate::turns::Turns::follow_route`].
    pub fn route_app(&self) -> impl Fn() -> Option<NavApp> + Send + Sync + use<> {
        let status = self.status.clone();
        move || guiding(&status)
    }

    /// The app a request without a name means.
    fn app_in_use(&self) -> NavApp {
        self.guiding_app().unwrap_or(self.cfg.nav.default_app)
    }

    /// The link to the apps, when it is up.
    fn control(&self) -> ServiceResult<&NavControl> {
        let control = self.control.as_ref().ok_or_else(|| {
            ServiceError::not_supported("operating the navigation apps is turned off")
        })?;
        if !control.is_ready() {
            return Err(ServiceError::unavailable(
                "the helper app in Android is not linked, so this cannot be done in the \
                 navigation app; navigation itself works",
            ));
        }
        Ok(control)
    }

    /// Runs one operation, after the one before it. A new destination ends it.
    async fn operate<T>(
        &self,
        work: impl Future<Output = ServiceResult<T>> + Send,
    ) -> ServiceResult<T> {
        let mut overtaken = self.overtaken.subscribe();
        let in_turn = async {
            let _turn = self.turn.lock().await;
            // Dropped before the turn is given on.
            let mut unfinished = Unfinished(self.control.as_ref());
            if let Some(control) = &self.control {
                // An operation that was dropped may still close its screens.
                control.waze().idle().await?;
            }
            let result = work.await;
            unfinished.0 = None;
            result
        };
        tokio::select! {
            biased;
            _ = overtaken.changed() => {
                // The driver was told to leave already.
                Err(ServiceError::backend("a new destination or a stop came in between"))
            }
            done = timeout(OPERATION, in_turn) => done.unwrap_or_else(|_| {
                Err(ServiceError::timeout("the navigation app took too long"))
            }),
        }
    }

    /// Ends the operation that is going on and takes its turn. Only a report
    /// whose second screen is open is waited for, because that sends itself.
    /// The number is that of this call: a later one has overtaken it.
    async fn overtake(&self) -> (Option<OwnedMutexGuard<()>>, u64) {
        let mut mine = 0;
        self.overtaken.send_modify(|n| {
            *n += 1;
            mine = *n;
        });
        if let Some(control) = &self.control {
            control.leave();
        }
        let linked = self.control().is_ok();
        let wait = if linked { REPORT_REST } else { Duration::ZERO };
        let turn = timeout(wait, self.turn.clone().lock_owned()).await.ok();
        if let Some(control) = self.control.as_ref().filter(|_| turn.is_none()) {
            // A Back now would close what comes next.
            control.shut_out();
        }
        (turn, mine)
    }

    /// Sends a destination to its app and answers before `until`. The sending
    /// goes on when the caller stops waiting, and ends when another destination
    /// or a cancel overtakes it: the older link must not come last.
    async fn send(
        &self,
        app: NavApp,
        uri_text: String,
        to: Uuid,
        mine: u64,
        until: tokio::time::Instant,
    ) -> ServiceResult<Sent> {
        let mut overtaken = self.overtaken.subscribe();
        let host = self.host.clone();
        let mut sending = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = overtaken.wait_for(|n| *n != mine) => None,
                fired = host.send_link(app, &uri_text) => Some(fired),
            }
        });
        let name = app.display_name();
        match timeout_at(until, &mut sending).await {
            Ok(Ok(Some(fired))) => fired.map(|fired| Sent { fired, late: None }),
            Ok(Ok(None)) => Err(ServiceError::backend(
                "another destination or a stop came in between",
            )),
            Ok(Err(_)) => Err(ServiceError::backend(format!("opening {name} broke off"))),
            Err(_) if self.host.is_ready().await => {
                let (events, status) = (self.events.clone(), self.status.clone());
                let (arrived, late) = watch::channel(None);
                tokio::spawn(async move {
                    match sending.await {
                        Ok(Some(Ok(fired))) => {
                            arrived.send_replace(Some(fired));
                        }
                        Ok(Some(Err(e))) => {
                            tracing::warn!(kind = e.kind(), "a destination was refused late");
                            let text = format!("{name} did not take the destination");
                            events.toast(ToastLevel::Error, text);
                            let now = {
                                let mut s = lock(&status);
                                if s.destination.as_ref().is_none_or(|d| d.id != to) {
                                    return;
                                }
                                (s.navigating, s.destination) = (false, None);
                                s.clone()
                            };
                            events.publish(CoreEvent::Nav(now));
                        }
                        _ => {}
                    }
                });
                Ok(Sent {
                    fired: Fired::Opening,
                    late: Some(late),
                })
            }
            Err(_) => {
                // It is offered again when Android runs.
                sending.abort();
                Err(ServiceError::timeout("Android is still starting"))
            }
        }
    }

    /// Brings the app to the front, unless it is there.
    async fn bring_front(&self, control: &NavControl, app: NavApp) -> ServiceResult<()> {
        if control.in_front(app).await? {
            return Ok(());
        }
        let name = app.display_name();
        timeout(FRONT, self.host.launch(app.package()))
            .await
            .map_err(|_| ServiceError::unavailable(format!("{name} did not open in time")))??;
        self.events
            .publish(CoreEvent::Foreground(AppId::from_nav_app(app)));
        Ok(())
    }

    /// Waze was seen guiding. The route may have been started by hand, and
    /// then its destination is not known.
    pub(crate) fn saw_waze_guide(&self) {
        {
            let mut trip = lock(&self.trip);
            // The screen has it now, and tells its end as well.
            (trip.seen_at, trip.by_hand) = (Some(Instant::now()), None);
        }
        {
            let mut s = lock(&self.status);
            if s.navigating {
                return;
            }
            s.navigating = true;
            if s.app != Some(NavApp::Waze) || lock(&self.trip).ended {
                s.destination = None;
            }
            s.app = Some(NavApp::Waze);
        }
        self.publish_status();
    }

    /// Waze has no route. That ends only a route that was itself known from
    /// the screen: a trip bar hidden for a moment must not end another one.
    fn saw_waze_idle(&self) {
        {
            let mut s = lock(&self.status);
            if !s.navigating || s.app != Some(NavApp::Waze) || s.destination.is_some() {
                return;
            }
            s.navigating = false;
        }
        self.publish_status();
    }

    /// Keeps what an operation that needs a route has shown about it.
    fn note_route<T>(&self, result: &ServiceResult<T>) {
        match result {
            Ok(_) => self.saw_waze_guide(),
            Err(e) if no_route_in(e) => self.saw_waze_idle(),
            Err(_) => {}
        }
    }

    /// Looks whether a route that is known only from the screen is still there.
    /// Does nothing while Waze is operated or when it is not in front.
    async fn check_seen_route(&self) {
        let only_seen = {
            let s = lock(&self.status);
            s.navigating && s.app == Some(NavApp::Waze) && s.destination.is_none()
        };
        if !only_seen {
            return;
        }
        let (Ok(_turn), Ok(control)) = (self.turn.try_lock(), self.control()) else {
            return;
        };
        let mut unfinished = Unfinished(Some(control));
        let look = async {
            let waze = control.waze();
            waze.idle().await?;
            if control.in_front(NavApp::Waze).await? {
                self.note_route(&waze.progress().await);
            }
            ServiceResult::Ok(())
        };
        if timeout(CHECK, look).await.is_ok() {
            unfinished.0 = None;
        }
    }

    /// A route may run in Waze or Google Maps, also one that the driver started by
    /// hand there. `false` only when that is known: the app has not run since Android
    /// started, or it is in front with its plain map, several looks in a row. That
    /// also counts against a route of our own that the driver ended in the app.
    /// Without the link to Android nobody can look, and only our own routes count.
    pub async fn may_have_route(&self) -> bool {
        let known = || {
            let s = lock(&self.status);
            (s.navigating, s.app, s.destination.as_ref().map(|d| d.id))
        };
        let before = known();
        let (navigating, guide, _) = before;
        let Some(control) = &self.control else {
            return navigating || self.is_under_way();
        };
        for app in [NavApp::Waze, NavApp::GoogleMaps] {
            let guides = navigating && guide.is_none_or(|guide| guide == app);
            if (guides || self.host.may_have_run(app)) && !self.shows_plain_map(control, app).await
            {
                return true;
            }
        }
        // The looks took some seconds.
        self.is_under_way() || known() != before
    }

    /// The same for a card over the map of `front`. The app behind it shows nothing, and
    /// both run after most starts: it has a route only when one is known, or when its
    /// notification tells of one.
    pub async fn may_have_route_in(&self, front: NavApp) -> bool {
        let known = || {
            let s = lock(&self.status);
            (s.navigating, s.app, s.destination.as_ref().map(|d| d.id))
        };
        let before = known();
        let (navigating, guide, _) = before;
        let Some(control) = &self.control else {
            return navigating || self.is_under_way();
        };
        let other = match front {
            NavApp::Waze => NavApp::GoogleMaps,
            NavApp::GoogleMaps => NavApp::Waze,
        };
        let signs = self.signs.as_ref().map(|signs| *signs.borrow());
        if (navigating && guide == Some(other))
            || signs.is_some_and(|signs| signs.of(other) != Sign::None)
        {
            return true;
        }
        if self.host.may_have_run(other) {
            let lines = control.screen().guidance(other).await;
            if !lines.is_ok_and(|lines| read_notification(&lines).is_none()) {
                return true;
            }
        }
        if !self.shows_plain_map(control, front).await {
            return true;
        }
        // The looks took some seconds.
        self.is_under_way() || known() != before
    }

    /// A card with a question lies over the map, or has gone. What would hide the map for
    /// a moment waits until it has.
    pub fn note_question(&self, there: bool) {
        self.question
            .send_if_modified(|was| std::mem::replace(was, there) != there);
    }

    pub(crate) fn has_question(&self) -> bool {
        *self.question.borrow()
    }

    pub(crate) async fn question_gone(&self) {
        // It cannot fail: the sender is ours.
        let _ = self.question.subscribe().wait_for(|there| !there).await;
    }

    /// The app is in front and shows its map without a route, for some seconds: a
    /// trip bar can be hidden for a moment.
    async fn shows_plain_map(&self, control: &NavControl, app: NavApp) -> bool {
        for look in 0..NO_ROUTE_LOOKS {
            if look > 0 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            // Not while the app is operated. Another look is over in a moment.
            let Ok(_turn) = timeout(OTHER_LOOK, self.turn.lock()).await else {
                return false;
            };
            let plain = match app {
                NavApp::Waze => control.waze().shows().await == Some(Shows::Map),
                NavApp::GoogleMaps => {
                    let seen = control.screen().look(app).await;
                    seen.is_ok_and(|seen| shows_gmaps_start(&seen))
                }
            };
            if !plain {
                return false;
            }
        }
        let lines = control.screen().guidance(app).await;
        lines.is_ok_and(|lines| read_notification(&lines).is_none())
    }

    /// Waze for something that needs a route in it.
    /// The screens of the navigation apps can be read now.
    pub(crate) fn can_look(&self) -> bool {
        self.control().is_ok()
    }

    async fn waze_in_front(&self) -> ServiceResult<Waze> {
        let control = self.control()?;
        self.bring_front(control, NavApp::Waze).await?;
        Ok(control.waze())
    }

    /// The route in `app` is over. Its notification may stay for a while.
    fn end_trip(&self, app: Option<NavApp>) {
        let signs = self.signs.as_ref().map(|signs| *signs.borrow());
        let shows = |app: &NavApp| signs.is_some_and(|signs| signs.of(*app) != Sign::None);
        let mut trip = lock(&self.trip);
        trip.stops.clear();
        trip.ended = true;
        (trip.by_hand, trip.waits) = (None, None);
        trip.over = app.filter(shows);
    }

    /// Fires the route of Google Maps again with other stops or roads.
    async fn fire_gmaps_route(
        &self,
        stops: &[Destination],
        avoid: RoutePreferences,
    ) -> ServiceResult<()> {
        let mut dest = lock(&self.status).destination.clone().ok_or_else(|| {
            ServiceError::not_found(
                "the driver started this route by hand in Google Maps, so its destination is \
                     not known here; with the destination it can be started again",
            )
        })?;
        if dest.coords.is_none() {
            self.locate_into(&mut dest).await;
        }
        let route = uri::gmaps_route_uri(&dest, stops, avoid)
            .map_err(|e| ServiceError::invalid(e.to_string()))?;
        self.host.fire_intent(NavApp::GoogleMaps, &route).await?;
        self.events
            .publish(CoreEvent::Foreground(AppId::GoogleMaps));
        Ok(())
    }

    async fn add_gmaps_stop(&self, mut stop: Destination) -> ServiceResult<Destination> {
        if self.guiding_app() != Some(NavApp::GoogleMaps) {
            return Err(ServiceError::not_found("no route is active in Google Maps"));
        }
        if stop.coords.is_none() {
            let _ = timeout(LOCATE, self.locate_into(&mut stop)).await;
        }
        let end = lock(&self.status)
            .destination
            .as_ref()
            .and_then(|d| d.coords);
        let (mut stops, avoid) = {
            let trip = lock(&self.trip);
            (trip.stops.clone(), trip.avoid)
        };
        if stops.len() >= uri::MAX_STOPS {
            return Err(ServiceError::invalid("Google Maps takes no more stops"));
        }
        let at = place_in_route(self.car_position(), &stops, end, &stop);
        stops.insert(at, stop.clone());
        self.fire_gmaps_route(&stops, avoid).await?;
        lock(&self.trip).stops = stops;
        Ok(stop)
    }

    /// Adds a stop in Waze. A place given by its position is opened by a link.
    /// A text is made a name and an address first and searched in Waze; when
    /// that does not lead to one place, or to none, the position found for it
    /// decides.
    async fn add_waze_stop(&self, mut stop: Destination) -> ServiceResult<NavOutcome> {
        let waze = self.waze_in_front().await?;
        let added = |stop| Self::outcome(NavDelivery::Started, stop, NavApp::Waze, None);
        if stop.coords.is_some() {
            // On the page of a place "Go" would start a route if there is none.
            waze.progress().await.map_err(|e| match e {
                ServiceError::NotFound(_) => e,
                e => ServiceError::unavailable(e.message().to_owned()),
            })?;
            self.open_waze_stop(&waze, &stop).await?;
            return Ok(added(stop));
        }
        let query = stop.query.clone().ok_or_else(|| {
            ServiceError::invalid("a stop needs a name, an address or a position")
        })?;
        let place = timeout(LOCATE, self.locate(&query)).await.ok().flatten();
        let (name, address) = match &place {
            Some(p) => (p.name.clone(), p.address.clone()),
            None => (query, None),
        };
        let choices = match waze.add_stop(&name, address.as_deref()).await? {
            StopOutcome::Added => {
                stop.coords = place.map(|p| p.location);
                return Ok(added(stop));
            }
            StopOutcome::Choices(choices) => choices,
        };
        if let Some(place) = place {
            stop.coords = Some(place.location);
            // The driver hears which one it is.
            stop.label = match place.address {
                Some(address) if address != place.name => format!("{}, {address}", place.name),
                _ => place.name,
            };
            self.open_waze_stop(&waze, &stop).await?;
            return Ok(added(stop));
        }
        if choices.is_empty() {
            return Err(ServiceError::not_found(
                "Waze found no such place for a stop",
            ));
        }
        let mut outcome = Self::outcome(NavDelivery::NeedsChoice, stop, NavApp::Waze, None);
        outcome.candidates = choices.into_iter().map(unlocated).collect();
        Ok(outcome)
    }

    async fn open_waze_stop(&self, waze: &Waze, stop: &Destination) -> ServiceResult<()> {
        let mut at = stop.clone();
        // A share link of Waze may start a new drive.
        at.passthrough = None;
        let link = uri::nav_uri(NavApp::Waze, &at, NavAction::Preview)
            .map_err(|e| ServiceError::invalid(e.to_string()))?;
        let host = self.host.clone();
        let open = async move {
            let opened = host.fire_intent(NavApp::Waze, &link).await;
            opened.map_err(|_| ServiceError::unavailable("Waze did not open the place of the stop"))
        };
        waze.add_opened_stop(open).await
    }

    async fn waze_progress(&self, control: &NavControl) -> ServiceResult<RouteProgress> {
        if !control.in_front(NavApp::Waze).await? {
            let lines = control.screen().guidance(NavApp::Waze).await?;
            if let Some(drive) = read_notification(&lines) {
                return Ok(drive);
            }
            if self.guiding_app() != Some(NavApp::Waze) {
                return Err(ServiceError::not_found("no route is active"));
            }
            self.bring_front(control, NavApp::Waze).await?;
        }
        let progress = control.waze().progress().await;
        self.note_route(&progress);
        progress
    }

    async fn gmaps_progress(&self, control: &NavControl) -> ServiceResult<RouteProgress> {
        let app = NavApp::GoogleMaps;
        let lines = control.screen().guidance(app).await?;
        let mut drive = read_notification(&lines).unwrap_or_default();
        if drive.arrival.is_none() {
            // Android does not tell about silent updates: often there is
            // no notification to read, and the screen has the rest.
            self.bring_front(control, app).await?;
            for _ in 0..4 {
                match control.screen().look(app).await {
                    Ok(screen) => {
                        if let Some(shown) = read_screen(&screen) {
                            drive.arrival = shown.arrival;
                            drive.minutes_left = shown.minutes_left;
                            drive.distance_left = shown.distance_left;
                            break;
                        }
                    }
                    Err(ServiceError::NotFound(_)) => {}
                    Err(e) => return Err(e),
                }
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
        if drive == RouteProgress::default() {
            return Err(ServiceError::unavailable(
                "Google Maps does not show the drive now",
            ));
        }
        Ok(drive)
    }

    /// Presses Waze's own stop button. Waze comes to the front for it when it is
    /// `known` to guide.
    async fn stop_in_waze(&self, known: bool) -> ServiceResult<()> {
        let control = self.control()?;
        let stopping = async {
            if known {
                self.bring_front(control, NavApp::Waze).await?;
            } else if !control.in_front(NavApp::Waze).await? {
                return Err(ServiceError::unavailable("Waze is not in front"));
            }
            control.waze().stop_guidance().await
        };
        let stopped = timeout(OWN_STOP, stopping).await;
        let stopped = stopped.unwrap_or_else(|_| Err(ServiceError::timeout("Waze did not stop")));
        if stopped.is_err() {
            control.leave();
        }
        stopped
    }

    /// Ends the route in Waze, or says that it could not. Waze itself is never
    /// ended: that would take the driver's app off the screen.
    async fn cancel_waze(&self, app: Option<NavApp>) -> ServiceResult<()> {
        let Err(e) = self.stop_in_waze(app.is_some()).await else {
            return Ok(());
        };
        tracing::info!(kind = e.kind(), "the route was not ended in Waze");
        if no_route_in(&e) {
            if app.is_none() {
                return Err(e);
            }
            // What we took for a route is over.
            self.forget_route();
            return Err(ServiceError::not_found(
                "Waze shows no route that could be stopped; if it still guides, the driver has to \
                 stop it on the screen of Waze",
            ));
        }
        if app.is_none() && !self.sees_waze_guide().await {
            return Err(ServiceError::unavailable(
                "it is not known which app guides, so nothing was stopped",
            ));
        }
        if self.control().is_err() {
            // The driver can press it himself.
            let opened = timeout(FRONT, self.host.launch(NavApp::Waze.package())).await;
            if matches!(opened, Ok(Ok(()))) {
                self.events.publish(CoreEvent::Foreground(AppId::Waze));
            }
        }
        Err(ServiceError::unavailable(
            "the route could not be stopped in Waze; the driver has to stop it on the screen of Waze",
        ))
    }

    fn forget_route(&self) {
        let app = lock(&self.status).app;
        self.end_trip(app);
        self.set_status(|s| {
            s.navigating = false;
            s.destination = None;
        });
    }

    /// Waze is in front and shows a route.
    async fn sees_waze_guide(&self) -> bool {
        match self.control() {
            Ok(control) => control.waze().glance().await.is_some(),
            Err(_) => false,
        }
    }

    /// Tells the screen that an app is in front only once it is: until then the
    /// screen keeps what it shows, and nothing bare shows through. Going anywhere
    /// else meanwhile ends that.
    fn show_when_there(&self, sent: Sent, app: NavApp) {
        let screen = self.control.as_ref().map(|c| c.shared_screen());
        let mut overtaken = self.overtaken.subscribe();
        let mut moves = self.events.subscribe();
        let events = self.events.clone();
        tokio::spawn(async move {
            let moved = async {
                loop {
                    match moves.recv().await {
                        Ok(CoreEvent::Foreground(to)) if to != AppId::Assistant => return,
                        Err(RecvError::Closed) => return,
                        _ => {}
                    }
                }
            };
            let there = tokio::select! {
                _ = overtaken.changed() => false,
                () = moved => false,
                there = sent.arrives(screen.as_ref(), app) => there,
            };
            if there {
                events.publish(CoreEvent::Foreground(AppId::from_nav_app(app)));
            }
        });
    }

    /// After a link that replaces a route: Waze may ask whether it is a new
    /// drive. Runs beside the caller, who has his answer already.
    /// `before` is the drive that is replaced. A Waze that is still `opening` is
    /// waited for: the driver looks for its questions only for some seconds, and
    /// the drive before stays on the screen until the link is there.
    fn confirm_new_drive(
        &self,
        turn: Option<OwnedMutexGuard<()>>,
        before: Option<RouteProgress>,
        sent: Sent,
    ) {
        let Some(control) = self.control.as_ref() else {
            return;
        };
        let (waze, screen) = (control.waze(), control.shared_screen());
        let mut overtaken = self.overtaken.subscribe();
        let events = self.events.clone();
        tokio::spawn(async move {
            let _turn = turn;
            let confirm = async {
                if !sent.arrives(Some(&screen), NavApp::Waze).await {
                    return Err(ServiceError::unavailable("the destination did not arrive"));
                }
                waze.start_opened_drive(before).await
            };
            let started = tokio::select! {
                _ = overtaken.changed() => return,
                started = confirm => started,
            };
            if let Err(e) = started {
                tracing::info!(kind = e.kind(), "not seen whether Waze took the new route");
                events.toast(ToastLevel::Warning, "Waze may ask about the new route");
            }
        });
    }
}

/// Counts one of [`NavigationService::is_under_way`] while it lives.
struct UnderWay<'a>(&'a AtomicUsize);

impl<'a> UnderWay<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for UnderWay<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Where a new stop makes the way longest the least.
fn place_in_route(
    car: Option<GeoPoint>,
    stops: &[Destination],
    end: Option<GeoPoint>,
    new: &Destination,
) -> usize {
    let Some(new) = new.coords else {
        return stops.len();
    };
    let mut points = vec![car];
    points.extend(stops.iter().map(|s| s.coords));
    points.push(end);
    let detour = |i: usize| match (points[i], points[i + 1]) {
        (Some(a), Some(b)) => a.distance_m(&new) + new.distance_m(&b) - a.distance_m(&b),
        _ => f64::MAX,
    };
    // Without positions to compare it goes to the end.
    let best = (0..=stops.len()).rev();
    best.min_by(|a, b| detour(*a).total_cmp(&detour(*b)))
        .unwrap_or(stops.len())
}

/// A search result of Waze: it has words but no position, which (0, 0) says.
fn unlocated(name: String) -> Place {
    Place {
        name,
        address: None,
        location: GeoPoint::new(0.0, 0.0),
        distance_m: None,
        detour_m: None,
        category: None,
        place_id: None,
        open_now: None,
        rating: None,
        brand: None,
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn only_in_waze(what: &str) -> ServiceError {
    ServiceError::not_supported(format!("{what} works only in Waze, not in Google Maps"))
}

/// The car's own range when fresh, else an estimate from the fuel level.
fn range_km(state: &VehicleState, cfg: &VehicleConfig, now: Stamp) -> Option<f32> {
    if let Some(r) = state
        .range_km
        .as_ref()
        .filter(|r| r.is_fresh(now, cfg.max_age_ms))
    {
        return Some(r.value);
    }
    if !cfg.estimate_range {
        return None;
    }
    let fuel = state
        .fuel_level_pct
        .as_ref()
        .filter(|f| f.is_fresh(now, cfg.max_age_ms))?;
    estimate_range_km(
        fuel.value,
        cfg.tank_litres,
        cfg.default_consumption_l_per_100km,
    )
}

fn limit_of(limit: Option<u8>) -> usize {
    limit
        .map(usize::from)
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, MAX_LIMIT)
}

fn with_distance(mut places: Vec<Place>, from: GeoPoint) -> Vec<Place> {
    for p in &mut places {
        p.distance_m = Some(from.distance_m(&p.location));
    }
    places.sort_by(|a, b| {
        a.distance_m
            .unwrap_or(f64::MAX)
            .total_cmp(&b.distance_m.unwrap_or(f64::MAX))
    });
    places
}

/// Runs the arrival check every five seconds until shutdown, and follows the routes
/// that the driver starts by hand.
pub fn spawn_arrival_watch(nav: Arc<NavigationService>, vehicle: VehicleBus, mut stop: Shutdown) {
    let mut signs = nav.signs.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        loop {
            let news = async {
                let told = match &mut signs {
                    Some(signs) => signs.changed().await.is_ok(),
                    None => false,
                };
                if !told {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                _ = stop.wait() => break,
                () = news => nav.follow_signs(Instant::now()),
                _ = tick.tick() => {
                    nav.follow_signs(Instant::now());
                    let now = Stamp::now();
                    let car = vehicle.read(|s| s.fresh_position(now, nav.config().vehicle.max_age_ms));
                    if nav.check_arrival(car, Instant::now()) {
                        tracing::info!("arrived at the destination; guidance is over");
                    }
                }
            }
        }
    });
}

#[async_trait]
impl Navigator for NavigationService {
    async fn navigate(&self, request: NavRequest) -> ServiceResult<NavOutcome> {
        let _mark = UnderWay::new(&self.under_way);
        let until = tokio::time::Instant::now() + ANSWER;
        request
            .destination
            .validate()
            .map_err(|e| ServiceError::invalid(e.to_string()))?;
        let requested = request.app.unwrap_or(self.cfg.nav.default_app);
        let mut app = requested;
        let mut dest = request.destination.clone();

        if request.action == NavAction::Save {
            self.remember(&dest)?;
            return Ok(Self::outcome(NavDelivery::Saved, dest, app, None));
        }

        // Arrival policy: while guidance runs, a new route from anywhere but
        // the screen waits for a tap, unless the caller already confirmed.
        let from_screen = dest.source == DestinationSource::Screen;
        if let Some(place) = self.usual_place(&dest)? {
            dest = place;
        }
        let may_wait = !request.replace_active && !from_screen;
        if may_wait && request.action == NavAction::Navigate {
            self.check_seen_route().await;
        }
        if self.is_navigating() && may_wait && request.action == NavAction::Navigate {
            self.park(dest.clone(), app, request.action);
            return Ok(Self::outcome(NavDelivery::PendingConfirm, dest, app, None));
        }

        // A share link of the other app: its coordinates or text decide.
        let cross_app = dest
            .passthrough
            .as_ref()
            .is_some_and(|p| p.app != requested);
        if dest.coords.is_none() && (requested == NavApp::Waze || cross_app) {
            self.locate_into(&mut dest).await;
        }
        if dest.coords.is_none()
            && let Some(p) = dest.passthrough.as_ref().filter(|p| p.app != requested)
        {
            // Geocoding failed: the link opens in its own app instead.
            app = p.app;
        }

        let mut uri_text = uri::nav_uri(app, &dest, request.action)
            .map_err(|e| ServiceError::invalid(e.to_string()))?;
        let avoid = lock(&self.trip).avoid;
        let own_link = dest.passthrough.as_ref().is_some_and(|p| p.url == uri_text);
        let avoids = [avoid.avoid_tolls, avoid.avoid_highways, avoid.avoid_ferries];
        if app == NavApp::GoogleMaps
            && request.action == NavAction::Navigate
            && avoids.contains(&Some(true))
            && !own_link
        {
            uri_text = uri::gmaps_route_uri(&dest, &[], avoid).unwrap_or(uri_text);
        }
        if let Err(e) = self.remember(&dest) {
            tracing::warn!(error = %e, "could not store the destination in recents");
        }

        let starts_guidance = uri::starts_guidance(app, &uri_text);
        let signs = self.signs.as_ref().map(|signs| *signs.borrow());
        let earlier = signs.is_some_and(|signs| signs.of(app) != Sign::None);
        let (turn, mine) = self.overtake().await;
        let replaces = app == NavApp::Waze && self.guiding_app() == Some(NavApp::Waze);
        let before = match self.control() {
            Ok(control) if replaces => timeout(FRONT, control.waze().glance()).await,
            _ => Ok(None),
        };
        let link = confirm::Link {
            app,
            uri: uri_text.clone(),
            to: dest.id,
            mine,
        };
        let sent = match self.send(app, uri_text, dest.id, mine, until).await {
            Ok(sent) => sent,
            Err(e @ (ServiceError::Timeout(_) | ServiceError::Unavailable(_))) => {
                // The container is not up yet: keep the destination for the screen.
                let reason = e.message().to_string();
                self.park(dest.clone(), app, request.action);
                return Ok(Self::outcome(NavDelivery::Queued, dest, app, Some(reason)));
            }
            Err(e @ (ServiceError::Backend(_) | ServiceError::NotFound(_))) => {
                return Ok(Self::outcome(
                    NavDelivery::Failed,
                    dest,
                    app,
                    Some(e.message().to_string()),
                ));
            }
            Err(other) => return Err(other),
        };

        // Guidance only starts by itself for an explicit navigation URI. A
        // share link fired verbatim, a place card or a results list shows
        // something the passenger still has to tap (spec 09 section 3.2).
        let delivery = if request.action == NavAction::Navigate && !starts_guidance {
            NavDelivery::NeedsTap
        } else {
            NavDelivery::Started
        };
        let navigating = delivery == NavDelivery::Started && request.action == NavAction::Navigate;
        let stored = dest.clone();
        {
            let mut trip = lock(&self.trip);
            trip.stops.clear();
            trip.ended = false;
            (trip.by_hand, trip.waits) = (None, None);
            trip.earlier = earlier.then_some(app);
            if navigating {
                trip.over = None;
            }
        }
        let opening = sent.fired == Fired::Opening;
        let slow = opening.then(|| sent.clone());
        let watched = navigating.then(|| sent.clone());
        if replaces && navigating && self.control().is_ok() {
            self.confirm_new_drive(turn, before.ok().flatten(), sent);
        }
        self.set_status(|s| {
            s.ready = true;
            s.app = Some(app);
            s.navigating = navigating;
            s.destination = Some(stored);
        });
        if let Some(sent) = watched {
            self.confirm_guidance(link, sent);
        }
        if let Some(sent) = slow {
            self.show_when_there(sent, app);
        } else {
            let front = AppId::from_nav_app(app);
            self.events.publish(CoreEvent::Foreground(front));
        }
        let name = app.display_name();
        let opening = opening.then(|| format!("{name} is still opening"));
        if !matches!(
            dest.source,
            DestinationSource::Shortcut | DestinationSource::WebApp
        ) {
            // The router announces phone destinations itself.
            self.events.toast(
                ToastLevel::Info,
                match &opening {
                    Some(opening) => format!("{opening}: {}", dest.label),
                    None => format!("{name}: {}", dest.label),
                },
            );
        }
        Ok(Self::outcome(delivery, dest, app, opening))
    }

    async fn search_places(&self, query: PlaceQuery) -> ServiceResult<Vec<Place>> {
        let near = query
            .near
            .or_else(|| self.car_position())
            .ok_or_else(|| ServiceError::unavailable("no position fix yet"))?;
        let limit = limit_of(query.limit);
        let search = PlaceSearch {
            text: query.text.clone(),
            near,
            radius_m: f64::from(query.radius_km.unwrap_or(25.0)) * 1000.0,
            limit,
            fuel: false,
        };
        let places = self.geo.places(&search).await?;
        let mut sorted = with_distance(places, near);
        sorted.truncate(limit);
        Ok(sorted)
    }

    async fn suggest(
        &self,
        text: &str,
        session: &str,
        near: Option<GeoPoint>,
    ) -> ServiceResult<Vec<PlaceSuggestion>> {
        self.geo
            .suggest(text, near.or_else(|| self.car_position()), session)
            .await
    }

    async fn resolve_suggestion(
        &self,
        suggestion: &PlaceSuggestion,
        session: &str,
    ) -> ServiceResult<Place> {
        self.geo.resolve(suggestion, session).await
    }

    async fn find_fuel(&self, query: FuelQuery) -> ServiceResult<Vec<Place>> {
        let limit = limit_of(query.limit);
        let radius = query
            .radius_km
            .unwrap_or_else(|| self.fuel_radius())
            .clamp(1.0, MAX_FUEL_RADIUS_KM);
        let origin = query
            .near
            .or_else(|| self.car_position())
            .ok_or_else(|| ServiceError::unavailable("no position fix yet"))?;

        let mut places;
        if query.along_route {
            let dest = lock(&self.status)
                .destination
                .as_ref()
                .and_then(|d| d.coords)
                .ok_or_else(|| {
                    ServiceError::not_found("no active destination for a route search")
                })?;
            places = self.fuel_along_route(origin, dest, radius).await?;
        } else {
            let search = self.places_near(origin, radius, MAX_LIMIT);
            places = with_distance(self.geo.places(&search).await?, origin);
        }

        if let Some(brand) = query.brand.as_deref().map(str::to_lowercase) {
            places.retain(|p| {
                p.name.to_lowercase().contains(&brand)
                    || p.brand
                        .as_deref()
                        .is_some_and(|b| b.to_lowercase().contains(&brand))
            });
        }
        places.truncate(limit);
        Ok(places)
    }

    async fn cancel(&self) -> ServiceResult<()> {
        let _turn = self.overtake().await;
        let app = lock(&self.status).app;
        if app == Some(NavApp::GoogleMaps) {
            // It has no other way.
            timeout(
                FORCE_STOP,
                self.host.force_stop(NavApp::GoogleMaps.package()),
            )
            .await
            .map_err(|_| ServiceError::timeout("the navigation app did not stop in time"))??;
        } else {
            self.cancel_waze(app).await?;
        }
        self.forget_route();
        Ok(())
    }

    async fn add_stop(&self, stop: Destination) -> ServiceResult<NavOutcome> {
        stop.validate()
            .map_err(|e| ServiceError::invalid(e.to_string()))?;
        let stop = self.usual_place(&stop)?.unwrap_or(stop);
        match self.app_in_use() {
            NavApp::GoogleMaps => {
                let stop = self.operate(self.add_gmaps_stop(stop)).await?;
                Ok(Self::outcome(
                    NavDelivery::Started,
                    stop,
                    NavApp::GoogleMaps,
                    None,
                ))
            }
            NavApp::Waze => {
                self.control()?;
                let outcome = self.operate(self.add_waze_stop(stop)).await;
                self.note_route(&outcome);
                outcome
            }
        }
    }

    async fn remove_stops(&self) -> ServiceResult<()> {
        match self.app_in_use() {
            NavApp::GoogleMaps => {
                self.operate(async {
                    let avoid = {
                        let trip = lock(&self.trip);
                        if trip.stops.is_empty() {
                            return Err(ServiceError::not_found("no stop is known on this route"));
                        }
                        trip.avoid
                    };
                    self.fire_gmaps_route(&[], avoid).await?;
                    lock(&self.trip).stops.clear();
                    Ok(())
                })
                .await
            }
            NavApp::Waze => {
                self.control()?;
                let removed = self
                    .operate(async { self.waze_in_front().await?.remove_stops().await })
                    .await;
                self.note_route(&removed);
                removed
            }
        }
    }

    async fn route_options(&self) -> ServiceResult<Vec<RouteOption>> {
        if self.app_in_use() == NavApp::GoogleMaps {
            return Err(only_in_waze("listing routes"));
        }
        self.control()?;
        let routes = self
            .operate(async { self.waze_in_front().await?.route_options().await })
            .await;
        self.note_route(&routes);
        routes
    }

    async fn choose_route(&self, number: u8) -> ServiceResult<RouteOption> {
        if self.app_in_use() == NavApp::GoogleMaps {
            return Err(only_in_waze("choosing a route"));
        }
        self.control()?;
        let route = self
            .operate(async { self.waze_in_front().await?.choose_route(number).await })
            .await;
        self.note_route(&route);
        route
    }

    async fn set_route_preferences(&self, roads: RoutePreferences) -> ServiceResult<()> {
        if roads == RoutePreferences::default() {
            return Err(ServiceError::invalid("no kind of road was given"));
        }
        if self.app_in_use() == NavApp::Waze {
            self.control()?;
            return self
                .operate(async {
                    let waze = self.waze_in_front().await?;
                    waze.set_route_preferences(roads).await
                })
                .await;
        }
        self.operate(async {
            let (mut avoid, stops) = {
                let trip = lock(&self.trip);
                (trip.avoid, trip.stops.clone())
            };
            avoid.avoid_tolls = roads.avoid_tolls.or(avoid.avoid_tolls);
            avoid.avoid_highways = roads.avoid_highways.or(avoid.avoid_highways);
            avoid.avoid_ferries = roads.avoid_ferries.or(avoid.avoid_ferries);
            if self.guiding_app() == Some(NavApp::GoogleMaps) {
                self.fire_gmaps_route(&stops, avoid).await?;
            }
            lock(&self.trip).avoid = avoid;
            Ok(())
        })
        .await
    }

    async fn turn_map_with_car(&self) -> ServiceResult<MapTurn> {
        self.control()?;
        self.operate(async {
            let waze = self.waze_in_front().await?;
            if waze.recenter().await? {
                return Ok(MapTurn::BackToCar);
            }
            // The rest covers the map with the settings of Waze.
            let text = "Waze opens its settings for a moment";
            self.events.toast(ToastLevel::Warning, text);
            let turned = waze.north_up_off().await;
            // What went wrong is in the log. The driver needs the way by hand.
            turned.map_err(|_| ServiceError::backend(NORTH_UP_BY_HAND))?;
            Ok(MapTurn::NorthUpOff)
        })
        .await
    }

    async fn report(&self, kind: ReportKind) -> ServiceResult<()> {
        if self.guiding_app() == Some(NavApp::GoogleMaps) {
            return Err(only_in_waze("reporting"));
        }
        self.control()?;
        let latest = tokio::time::Instant::now() + REPORT_START;
        let mut overtaken = self.overtaken.subscribe();
        let ready = async {
            let turn = self.turn.clone().lock_owned().await;
            let control = self.control()?;
            let waze = control.waze();
            waze.idle().await?;
            self.bring_front(control, NavApp::Waze).await?;
            ServiceResult::Ok((turn, waze))
        };
        let (turn, waze) = tokio::select! {
            biased;
            _ = overtaken.changed() => {
                return Err(ServiceError::unavailable(
                    "a new destination or a stop came in between; nothing was reported",
                ));
            }
            ready = timeout_at(latest, ready) => ready.unwrap_or_else(|_| {
                Err(ServiceError::unavailable(
                    "Waze was not ready in time; nothing was reported",
                ))
            })?,
        };
        // The driver runs a report to its end, and nothing else may operate
        // Waze until then: the turn goes with it, not with the caller.
        let sending = tokio::spawn(async move {
            let _turn = turn;
            waze.report_by(kind, latest).await
        });
        sending
            .await
            .unwrap_or_else(|_| Err(ServiceError::backend("the report broke off; look at Waze")))
    }

    async fn next_turn(&self) -> ServiceResult<RouteProgress> {
        let units = self.cfg.general.units;
        let known = self
            .live_turn()
            .and_then(|now| turns::from_memory(&now, units));
        match known {
            Some(known) => Ok(known),
            None => self.progress().await,
        }
    }

    async fn progress(&self) -> ServiceResult<RouteProgress> {
        // With all of the drive in memory no app has to come to the front.
        let known = self
            .live_turn()
            .filter(|now| now.seconds_left.is_some() && now.metres_left.is_some())
            .and_then(|now| turns::from_memory(&now, self.cfg.general.units));
        if let Some(known) = known {
            return Ok(known);
        }
        let app = self.app_in_use();
        self.control()?;
        let read = self.operate(async {
            let control = self.control()?;
            match app {
                NavApp::Waze => self.waze_progress(control).await,
                NavApp::GoogleMaps if self.guiding_app().is_none() => {
                    Err(ServiceError::not_found("no route is active"))
                }
                NavApp::GoogleMaps => self.gmaps_progress(control).await,
            }
        });
        let read = read.await;
        // Without a known route it may be the turn of another app.
        match self.live_turn() {
            Some(turn) => turns::answer(read, &turn, self.cfg.general.units),
            None => read,
        }
    }

    async fn status(&self) -> ServiceResult<NavStatus> {
        self.check_seen_route().await;
        let mut s = lock(&self.status).clone();
        s.ready = self.host.is_ready().await;
        Ok(s)
    }

    async fn usual_now(&self) -> ServiceResult<Vec<String>> {
        let places = self
            .learned
            .get()
            .ok_or_else(|| ServiceError::not_supported("no places are learned here"))?;
        places
            .usual_now()
            .ok_or_else(|| ServiceError::denied("Suggest places is turned off in the settings"))
    }

    async fn recents(&self, limit: usize) -> ServiceResult<Vec<Destination>> {
        Ok(lock(&self.recents).list(limit.clamp(1, 200)))
    }
}

#[cfg(test)]
mod control_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::waydroid::AndroidKey;
    use carlink_core::nav::Passthrough;

    /// Records what the container was asked to do.
    #[derive(Debug, Default)]
    struct RecordingHost {
        ready: bool,
        fail_with: Mutex<Option<ServiceError>>,
        fired: Mutex<Vec<(NavApp, String)>>,
    }

    #[async_trait]
    impl AndroidHost for RecordingHost {
        async fn is_ready(&self) -> bool {
            self.ready
        }
        async fn launch(&self, _: &str) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn force_stop(&self, _: &str) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn fire_intent(&self, app: NavApp, uri_text: &str) -> Result<(), ServiceError> {
            if let Some(e) = self.fail_with.lock().unwrap().clone() {
                return Err(e);
            }
            self.fired.lock().unwrap().push((app, uri_text.to_string()));
            Ok(())
        }
        async fn type_text(&self, _: &str) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn press(&self, _: AndroidKey) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn set_location(&self, _: GeoPoint, _: f64) -> Result<String, ServiceError> {
            Ok("ok".into())
        }
        async fn companion_installed(&self) -> Result<bool, ServiceError> {
            Ok(false)
        }
        async fn start_companion(
            &self,
            _: std::net::Ipv4Addr,
            _: Option<&crate::app_link::LinkToken>,
        ) -> Result<crate::waydroid::CompanionStart, ServiceError> {
            Ok(crate::waydroid::CompanionStart::Started)
        }
    }

    fn service(dir: &std::path::Path, host: Arc<RecordingHost>) -> NavigationService {
        let mut cfg = Config::default();
        cfg.nav.recents_path = dir.join("recents.json");
        NavigationService::new(
            Arc::new(cfg),
            VehicleBus::new(5_000),
            EventBus::new(64),
            host,
            Arc::new(GeocoderChain::new(Vec::new(), 3)),
            None,
        )
    }

    struct OnePlace;

    impl LearnedPlaces for OnePlace {
        fn named(&self, name: &str, _: bool) -> Named {
            match name.to_lowercase().as_str() {
                "the lab" => {
                    let at = GeoPoint::new(0.5, -20.0);
                    let source = DestinationSource::Learned;
                    Named::Place(Box::new(Destination::from_coords("The Lab", at, source)))
                }
                "work" => Named::OnlyGuessed(carlink_core::routine::PlaceKind::Work),
                _ => Named::Nothing,
            }
        }
        fn usual_now(&self) -> Option<Vec<String>> {
            None
        }
    }

    #[tokio::test]
    async fn the_name_of_a_usual_place_goes_there_and_leaves_no_trace_in_the_recents() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost {
            ready: true,
            ..RecordingHost::default()
        });
        let nav = service(dir.path(), host.clone());
        nav.learns_from(Arc::new(OnePlace));
        let request = |name: &str, source| NavRequest {
            destination: Destination::from_query(name, source),
            app: Some(NavApp::Waze),
            action: NavAction::Navigate,
            replace_active: false,
        };
        let asked = nav
            .navigate(request("the lab", DestinationSource::Assistant))
            .await
            .unwrap();
        assert_eq!(asked.destination.label, "The Lab");
        assert_eq!(asked.destination.source, DestinationSource::Learned);
        let fired = host.fired.lock().unwrap().clone();
        assert!(fired[0].1.contains("0.500000"), "{fired:?}");
        assert!(nav.recents(10).await.unwrap().is_empty());

        // A guess is not driven to, and a phone does not learn that there is one.
        let guess = request("work", DestinationSource::Assistant);
        assert_eq!(nav.navigate(guess).await.unwrap_err().kind(), "not_found");
        let phone = request("the lab", DestinationSource::Shortcut);
        let passed = nav.usual_place(&phone.destination).unwrap();
        assert!(passed.is_none());
        assert_eq!(nav.usual_now().await.unwrap_err().kind(), "denied");
    }

    /// A place provider that answers every fuel search with stations placed
    /// relative to the search centre, and records the centres.
    #[derive(Debug, Default)]
    struct StationsPerCentre {
        centres: Mutex<Vec<GeoPoint>>,
    }

    fn station(name: &str, lat: f64, lon: f64, id: Option<&str>) -> Place {
        Place {
            name: name.into(),
            address: None,
            location: GeoPoint::new(lat, lon),
            distance_m: None,
            detour_m: None,
            category: Some("fuel".into()),
            place_id: id.map(str::to_string),
            open_now: None,
            rating: None,
            brand: None,
        }
    }

    #[async_trait]
    impl crate::geocode::Geocoder for StationsPerCentre {
        fn name(&self) -> &'static str {
            "stations"
        }
        async fn suggest(
            &self,
            _: &str,
            _: Option<GeoPoint>,
            _: &str,
        ) -> ServiceResult<Vec<PlaceSuggestion>> {
            Ok(Vec::new())
        }
        async fn resolve(&self, _: &PlaceSuggestion, _: &str) -> ServiceResult<Place> {
            Err(ServiceError::not_supported("n/a"))
        }
        async fn places(&self, q: &PlaceSearch) -> ServiceResult<Vec<Place>> {
            assert!(q.fuel);
            assert!(q.radius_m <= 50_000.0, "radius {} m", q.radius_m);
            let index = {
                let mut centres = self.centres.lock().unwrap();
                centres.push(q.near);
                centres.len() - 1
            };
            Ok(vec![
                // About 5.5 km and 22 km further along the road than the centre.
                station(
                    &format!("Near {index}"),
                    q.near.lat + 0.05,
                    q.near.lon,
                    None,
                ),
                station(&format!("Far {index}"), q.near.lat + 0.2, q.near.lon, None),
                // The same station in every answer, once with a provider id
                // and once identified by name and position.
                station("Shell", 30.1, -97.0, Some("shell-1")),
                station("Exxon", 30.15, -97.0, None),
                // Far off to the side: a detour nobody wants.
                station(
                    &format!("Aside {index}"),
                    q.near.lat,
                    q.near.lon + 1.0,
                    None,
                ),
            ])
        }
    }

    fn service_with_places(
        dir: &std::path::Path,
        provider: Arc<StationsPerCentre>,
    ) -> (NavigationService, VehicleBus) {
        let mut cfg = Config::default();
        cfg.nav.recents_path = dir.join("recents.json");
        let bus = VehicleBus::new(5_000);
        let providers: Vec<Arc<dyn crate::geocode::Geocoder>> = vec![provider];
        let nav = NavigationService::new(
            Arc::new(cfg),
            bus.clone(),
            EventBus::new(64),
            Arc::new(RecordingHost::default()),
            Arc::new(GeocoderChain::new(providers, 3)),
            None,
        );
        (nav, bus)
    }

    #[test]
    fn route_samples_start_at_the_car_and_stop_at_the_span() {
        let origin = GeoPoint::new(30.0, -97.0);
        let dest = GeoPoint::new(32.7, -97.0);
        let direct = origin.distance_m(&dest);
        // 60 km of range, a sample every 45 km: the car and one more.
        let two = route_samples(origin, dest, 60_000.0, 45_000.0, 4);
        assert_eq!(two.len(), 2);
        assert_eq!(two[0], origin);
        let d = origin.distance_m(&two[1]);
        assert!((d - 45_000.0).abs() < 500.0, "{d}");
        // The whole route: capped at four, evenly spaced, in driving order.
        let four = route_samples(origin, dest, direct, 45_000.0, 4);
        assert_eq!(four.len(), 4);
        assert!(four.windows(2).all(|w| w[0].lat < w[1].lat));
        assert!(origin.distance_m(&four[3]) < direct);
        // A span beyond the destination never leaves the segment.
        let short = route_samples(origin, GeoPoint::new(30.5, -97.0), 1.0e9, 45_000.0, 4);
        assert_eq!(short.len(), 2);
        // Degenerate inputs give the car position only.
        assert_eq!(
            route_samples(origin, origin, 1.0e5, 45_000.0, 4),
            vec![origin]
        );
        assert_eq!(route_samples(origin, dest, 1.0e5, 0.0, 4), vec![origin]);
        assert!(route_samples(origin, dest, 1.0e5, 45_000.0, 0).is_empty());
    }

    #[tokio::test]
    async fn fuel_along_a_long_route_stays_within_the_range_nearest_first() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(StationsPerCentre::default());
        let (nav, bus) = service_with_places(dir.path(), provider.clone());
        let origin = GeoPoint::new(30.0, -97.0);
        // About 300 km north.
        let dest = GeoPoint::new(32.7, -97.0);
        bus.apply(&carlink_core::vehicle::VehicleReading::now(
            carlink_core::vehicle::DataSource::Obd2,
            carlink_core::vehicle::VehicleSample::RangeKm(60.0),
        ));
        lock(&nav.status).destination = Some(Destination::from_coords(
            "Dallas",
            dest,
            DestinationSource::Screen,
        ));
        let found = nav
            .find_fuel(FuelQuery {
                along_route: true,
                near: Some(origin),
                radius_km: None,
                limit: Some(20),
                brand: None,
            })
            .await
            .unwrap();

        // The searches start at the car and go no further than the range.
        let centres = provider.centres.lock().unwrap().clone();
        assert_eq!(centres.len(), 2, "{centres:?}");
        assert_eq!(centres[0], origin);
        assert!(origin.distance_m(&centres[1]) <= 60_000.0);

        // Only reachable stations, nearest first, each one once.
        assert!(!found.is_empty());
        assert!(found.iter().all(|p| p.distance_m.unwrap() <= 60_000.0));
        assert!(
            found
                .windows(2)
                .all(|w| w[0].distance_m.unwrap() <= w[1].distance_m.unwrap())
        );
        let names: Vec<&str> = found.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names[0], "Near 0");
        assert_eq!(names.iter().filter(|n| **n == "Shell").count(), 1);
        assert_eq!(names.iter().filter(|n| **n == "Exxon").count(), 1);
        // A station only the second search knows, still within the range.
        assert!(names.contains(&"Near 1"), "{names:?}");
        // 67 km ahead: beyond the tank.
        assert!(!names.contains(&"Far 1"), "{names:?}");
        // Sideways detours are dropped.
        assert!(!names.iter().any(|n| n.starts_with("Aside")), "{names:?}");
        assert!(found.iter().all(|p| p.detour_m.is_some()));
    }

    #[tokio::test]
    async fn fuel_along_a_route_without_a_known_range_covers_the_way_ahead() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(StationsPerCentre::default());
        let (nav, _bus) = service_with_places(dir.path(), provider.clone());
        let origin = GeoPoint::new(30.0, -97.0);
        lock(&nav.status).destination = Some(Destination::from_coords(
            "Dallas",
            GeoPoint::new(32.7, -97.0),
            DestinationSource::Screen,
        ));
        let found = nav
            .find_fuel(FuelQuery {
                along_route: true,
                near: Some(origin),
                radius_km: None,
                limit: Some(3),
                brand: None,
            })
            .await
            .unwrap();
        assert_eq!(provider.centres.lock().unwrap().len(), ROUTE_MAX_SAMPLES);
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].name, "Near 0");
    }

    #[tokio::test]
    async fn google_place_link_fired_verbatim_needs_a_tap() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost {
            ready: true,
            ..Default::default()
        });
        let nav = service(dir.path(), host.clone());
        let link = "https://www.google.com/maps/place/Franklin+Barbecue/@30.2701,-97.7313,17z";
        let mut dest = coords_dest("Franklin Barbecue");
        dest.passthrough = Some(Passthrough {
            app: NavApp::GoogleMaps,
            url: link.into(),
        });
        let out = nav
            .navigate(NavRequest {
                destination: dest,
                app: Some(NavApp::GoogleMaps),
                action: NavAction::Navigate,
                replace_active: false,
            })
            .await
            .unwrap();
        // The link opens a place card: guidance has not started.
        assert_eq!(host.fired.lock().unwrap()[0].1, link);
        assert_eq!(out.status, NavDelivery::NeedsTap);
        assert!(!nav.is_navigating());
        // So the next phone destination is not held back as "replace route?".
        let next = nav
            .navigate(NavRequest {
                destination: coords_dest("Second"),
                app: Some(NavApp::GoogleMaps),
                action: NavAction::Navigate,
                replace_active: false,
            })
            .await
            .unwrap();
        assert_eq!(next.status, NavDelivery::Started);
        assert!(nav.is_navigating());
    }

    #[tokio::test]
    async fn preview_is_started_without_guidance() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost {
            ready: true,
            ..Default::default()
        });
        let nav = service(dir.path(), host);
        let out = nav
            .navigate(NavRequest {
                destination: coords_dest("Somewhere"),
                app: Some(NavApp::GoogleMaps),
                action: NavAction::Preview,
                replace_active: false,
            })
            .await
            .unwrap();
        assert_eq!(out.status, NavDelivery::Started);
        assert!(!nav.is_navigating());
    }

    #[tokio::test]
    async fn waiting_destinations_are_offered_again_when_the_app_is_ready() {
        let dir = tempfile::tempdir().unwrap();
        let nav = service(dir.path(), Arc::new(RecordingHost::default()));
        let mut rx = nav.events.subscribe();
        assert_eq!(nav.reannounce_pending(), 0);
        let first = coords_dest("First");
        let second = coords_dest("Second");
        let (a, b) = (first.id, second.id);
        nav.park(first, NavApp::Waze, NavAction::Navigate);
        nav.park(second, NavApp::Waze, NavAction::Navigate);
        // An expired entry is not offered.
        // (Skipped when the clock cannot go back that far on this host.)
        if let Some(long_ago) = Instant::now().checked_sub(PENDING_TTL + Duration::from_secs(1)) {
            let old = coords_dest("Old");
            let old_id = old.id;
            nav.park(old, NavApp::Waze, NavAction::Navigate);
            if let Some(p) = lock(&nav.pending).get_mut(&old_id) {
                p.at = long_ago;
            }
        }
        // Drop the announcements made by `park`.
        while rx.try_recv().is_ok() {}

        assert_eq!(nav.reannounce_pending(), 2);
        let mut offered = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let CoreEvent::DestinationArrived(d) = ev {
                offered.push(d.id);
            }
        }
        assert_eq!(offered.len(), 2);
        assert!(offered.contains(&a) && offered.contains(&b));
        // Still waiting for the tap.
        assert!(nav.take_pending(a).is_some());
    }

    fn coords_dest(label: &str) -> Destination {
        Destination::from_coords(
            label,
            GeoPoint::new(30.2672, -97.7431),
            DestinationSource::Shortcut,
        )
    }

    #[test]
    fn range_estimate_from_fuel() {
        // Half of 78.7 L at 12.4 L/100 km is about 317 km.
        let r = estimate_range_km(50.0, 78.7, 12.4).unwrap();
        assert!((r - 317.3).abs() < 0.5, "{r}");
        assert!(estimate_range_km(50.0, 0.0, 12.4).is_none());
        assert!(estimate_range_km(f32::NAN, 78.7, 12.4).is_none());
    }

    #[test]
    fn fuel_radius_is_bounded() {
        assert!((fuel_radius_km(Some(200.0), 0.5, 25.0) - 50.0).abs() < 1e-6);
        assert!((fuel_radius_km(Some(10.0), 0.5, 25.0) - 5.0).abs() < 1e-6);
        assert!((fuel_radius_km(None, 0.5, 25.0) - 25.0).abs() < 1e-6);
        assert!((fuel_radius_km(Some(0.0), 0.5, 25.0) - 25.0).abs() < 1e-6);
    }

    #[test]
    fn places_are_sorted_by_distance() {
        let origin = GeoPoint::new(30.0, -97.0);
        let near = Place {
            name: "near".into(),
            address: None,
            location: GeoPoint::new(30.01, -97.0),
            distance_m: None,
            detour_m: None,
            category: None,
            place_id: None,
            open_now: None,
            rating: None,
            brand: None,
        };
        let far = Place {
            name: "far".into(),
            location: GeoPoint::new(31.0, -97.0),
            ..near.clone()
        };
        let sorted = with_distance(vec![far, near], origin);
        assert_eq!(sorted[0].name, "near");
        assert!(sorted[0].distance_m.unwrap() < sorted[1].distance_m.unwrap());
    }

    #[test]
    fn limits_are_clamped() {
        assert_eq!(limit_of(None), 5);
        assert_eq!(limit_of(Some(0)), 1);
        assert_eq!(limit_of(Some(200)), 20);
    }

    #[test]
    fn range_prefers_the_car_value_when_fresh() {
        let mut state = VehicleState::default();
        let now = Stamp::now();
        state.range_km = Some(carlink_core::vehicle::Sourced::new(
            321.0,
            carlink_core::vehicle::DataSource::Obd2,
            now,
        ));
        let cfg = VehicleConfig::default();
        assert_eq!(range_km(&state, &cfg, now), Some(321.0));
        let empty = VehicleState::default();
        assert_eq!(range_km(&empty, &cfg, now), None);
    }

    #[test]
    fn arrival_needs_a_held_position_near_the_target() {
        let mut t = ArrivalTimer::default();
        let t0 = Instant::now();
        assert!(!t.update(true, t0));
        assert!(!t.update(true, t0 + Duration::from_secs(30)));
        assert!(t.update(true, t0 + ARRIVAL_HOLD));
        // Leaving the radius restarts the hold.
        let mut u = ArrivalTimer::default();
        assert!(!u.update(true, t0));
        assert!(!u.update(false, t0 + Duration::from_secs(10)));
        assert!(!u.update(true, t0 + Duration::from_secs(20)));
    }

    #[tokio::test]
    async fn fresh_destination_starts_with_the_expected_uri() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost {
            ready: true,
            ..Default::default()
        });
        let nav = service(dir.path(), host.clone());
        let out = nav
            .navigate(NavRequest {
                destination: coords_dest("Franklin"),
                app: Some(NavApp::Waze),
                action: NavAction::Navigate,
                replace_active: false,
            })
            .await
            .unwrap();
        assert_eq!(out.status, NavDelivery::Started);
        let fired = host.fired.lock().unwrap().clone();
        assert_eq!(
            fired,
            vec![(
                NavApp::Waze,
                "https://waze.com/ul?ll=30.267200%2C-97.743100&navigate=yes".to_string()
            )]
        );
        assert!(nav.is_navigating());
    }

    #[tokio::test]
    async fn the_route_of_the_last_drive_starts_only_after_a_tap() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(crate::testkit::RecordingHost::ready());
        let router = crate::testkit::router_for(dir.path(), host.clone());
        let mut rx = router.events_for_test().subscribe();
        let dest = coords_dest("Camp");
        assert!(router.offer_again(dest.clone(), NavApp::Waze).await);
        assert!(matches!(
            rx.try_recv(),
            Ok(CoreEvent::ContinueRoute(d)) if d.id == dest.id
        ));
        assert!(host.fired().is_empty(), "nothing starts without a tap");
        router.resolve_arrival(dest.id, true).await.unwrap();
        assert_eq!(host.fired().len(), 1);
        // One card, one answer.
        assert!(router.resolve_arrival(dest.id, true).await.is_err());
        // Guidance runs now: there is nothing to ask.
        assert!(!router.offer_again(dest, NavApp::Waze).await);
        assert_eq!(host.fired().len(), 1);
    }

    #[tokio::test]
    async fn an_offered_route_is_not_announced_as_an_arrival_and_can_be_declined() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost::default());
        let nav = service(dir.path(), host.clone());
        let dest = coords_dest("Camp");
        assert!(nav.offer_again(dest.clone(), NavApp::Waze).await);
        assert_eq!(nav.reannounce_pending(), 0);
        let taken = nav.take_pending(dest.id).unwrap();
        assert!(taken.again);
        assert!(host.fired.lock().unwrap().is_empty() && !nav.is_navigating());
    }

    #[tokio::test]
    async fn arrival_while_guidance_runs_waits_for_a_tap_then_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost {
            ready: true,
            ..Default::default()
        });
        let nav = service(dir.path(), host.clone());
        nav.navigate(NavRequest {
            destination: coords_dest("First"),
            app: Some(NavApp::GoogleMaps),
            action: NavAction::Navigate,
            replace_active: false,
        })
        .await
        .unwrap();
        let second = coords_dest("Second");
        let id = second.id;
        let out = nav
            .navigate(NavRequest {
                destination: second,
                app: Some(NavApp::GoogleMaps),
                action: NavAction::Navigate,
                replace_active: false,
            })
            .await
            .unwrap();
        assert_eq!(out.status, NavDelivery::PendingConfirm);
        assert_eq!(host.fired.lock().unwrap().len(), 1);
        let taken = nav.take_pending(id).expect("held for a tap");
        assert_eq!(taken.destination.label, "Second");
        assert!(nav.take_pending(id).is_none());
    }

    #[tokio::test]
    async fn unready_container_queues_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost {
            ready: false,
            fail_with: Mutex::new(Some(ServiceError::unavailable("Waydroid is booting"))),
            ..Default::default()
        });
        let nav = service(dir.path(), host);
        let dest = coords_dest("Later");
        let id = dest.id;
        let out = nav
            .navigate(NavRequest {
                destination: dest,
                app: Some(NavApp::Waze),
                action: NavAction::Navigate,
                replace_active: false,
            })
            .await
            .unwrap();
        assert_eq!(out.status, NavDelivery::Queued);
        assert_eq!(out.reason.as_deref(), Some("Waydroid is booting"));
        assert!(nav.take_pending(id).is_some());
        // Stored in recents as well, so the screen can offer it later.
        assert_eq!(nav.recents(10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn refused_link_geocode_failure_opens_in_the_link_app() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost {
            ready: true,
            ..Default::default()
        });
        let nav = service(dir.path(), host.clone());
        let mut dest = Destination::from_query("Taronga Zoo", DestinationSource::Shortcut);
        dest.passthrough = Some(Passthrough {
            app: NavApp::GoogleMaps,
            url: "https://maps.app.goo.gl/AbCdEf".into(),
        });
        let out = nav
            .navigate(NavRequest {
                destination: dest,
                app: Some(NavApp::Waze),
                action: NavAction::Navigate,
                replace_active: false,
            })
            .await
            .unwrap();
        assert_eq!(out.app, NavApp::GoogleMaps);
        let fired = host.fired.lock().unwrap().clone();
        assert_eq!(
            fired,
            vec![(
                NavApp::GoogleMaps,
                "https://maps.app.goo.gl/AbCdEf".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn waze_text_without_coordinates_needs_a_tap() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost {
            ready: true,
            ..Default::default()
        });
        let nav = service(dir.path(), host.clone());
        let dest = Destination::from_query("66 Acacia Avenue", DestinationSource::Screen);
        let out = nav
            .navigate(NavRequest {
                destination: dest,
                app: Some(NavApp::Waze),
                action: NavAction::Navigate,
                replace_active: false,
            })
            .await
            .unwrap();
        assert_eq!(out.status, NavDelivery::NeedsTap);
        assert_eq!(
            host.fired.lock().unwrap()[0].1,
            "https://waze.com/ul?q=66%20Acacia%20Avenue"
        );
    }

    #[test]
    fn pending_list_is_capped_and_oldest_goes_first() {
        let dir = tempfile::tempdir().unwrap();
        let nav = service(dir.path(), Arc::new(RecordingHost::default()));
        let mut first = None;
        for i in 0..(PENDING_CAP + 4) {
            let d = coords_dest(&format!("d{i}"));
            if i == 0 {
                first = Some(d.id);
            }
            nav.park(d, NavApp::Waze, NavAction::Navigate);
        }
        assert_eq!(nav.pending_count(), PENDING_CAP);
        assert!(nav.take_pending(first.unwrap()).is_none());
    }

    #[test]
    fn closing_the_app_ends_guidance() {
        let dir = tempfile::tempdir().unwrap();
        let nav = service(dir.path(), Arc::new(RecordingHost::default()));
        {
            let mut s = lock(&nav.status);
            s.app = Some(NavApp::Waze);
            s.navigating = true;
        }
        let route = nav.route_app();
        assert_eq!(route(), Some(NavApp::Waze));
        nav.note_app_closed(NavApp::GoogleMaps);
        assert!(nav.is_navigating());
        nav.note_app_closed(NavApp::Waze);
        assert!(!nav.is_navigating());
    }

    #[test]
    fn check_arrival_clears_guidance_after_the_hold() {
        let dir = tempfile::tempdir().unwrap();
        let nav = service(dir.path(), Arc::new(RecordingHost::default()));
        let target = GeoPoint::new(30.2672, -97.7431);
        {
            let mut s = lock(&nav.status);
            s.navigating = true;
            s.destination = Some(coords_dest("x"));
        }
        let near = Some(GeoPoint::new(30.2673, -97.7431));
        let t0 = Instant::now();
        assert!(!nav.check_arrival(near, t0));
        assert!(nav.check_arrival(near, t0 + ARRIVAL_HOLD));
        assert!(!nav.is_navigating());
        assert!(target.distance_m(&GeoPoint::new(30.2673, -97.7431)) < ARRIVAL_RADIUS_M);
    }
}
