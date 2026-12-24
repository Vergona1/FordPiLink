//! The [`Navigator`] service: delivers destinations to Waze and Google Maps,
//! searches places and fuel stops, and keeps recents and the active route.
//!
//! Delivery is `uri::nav_uri` (validated) followed by `AndroidHost::fire_intent`.
//! The arrival policy for destinations sent from a phone is applied here: a
//! destination that arrives while guidance runs waits for a tap on screen
//! (see [`NavigationService::park`]). A destination that cannot reach the
//! navigation app yet (container not ready) is parked too, as `Queued`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use carlink_core::apps::AppId;
use carlink_core::config::{Config, VehicleConfig};
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::nav::{
    Destination, DestinationSource, FuelQuery, GeoPoint, NavAction, NavApp, NavDelivery,
    NavOutcome, NavRequest, NavStatus, Place, PlaceQuery, PlaceSuggestion,
};
use carlink_core::services::Navigator;
use carlink_core::shutdown::Shutdown;
use carlink_core::time::Stamp;
use carlink_core::vehicle::{VehicleBus, VehicleState};
use carlink_core::{ServiceError, ServiceResult, ToastLevel};
use uuid::Uuid;

use crate::geocode::{GeocoderChain, NominatimGeocoder, PlaceSearch};
use crate::store::RecentStore;
use crate::uri;
use crate::waydroid::AndroidHost;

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

/// A destination waiting for a tap on screen.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingArrival {
    /// The destination.
    pub destination: Destination,
    /// The app to start.
    pub app: NavApp,
    /// What to do.
    pub action: NavAction,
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
    status: Mutex<NavStatus>,
    pending: Mutex<HashMap<Uuid, Parked>>,
    arrival: Mutex<ArrivalTimer>,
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
            status: Mutex::new(NavStatus::default()),
            pending: Mutex::new(HashMap::new()),
            arrival: Mutex::new(ArrivalTimer::default()),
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
        let id = destination.id;
        self.events
            .publish(CoreEvent::DestinationArrived(Arc::new(destination.clone())));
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
        pending.insert(
            id,
            Parked {
                arrival: PendingArrival {
                    destination,
                    app,
                    action,
                },
                at: now,
            },
        );
        id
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
            .filter(|p| now.duration_since(p.at) < PENDING_TTL)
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
        let (navigating, target) = {
            let s = lock(&self.status);
            (s.navigating, s.destination.as_ref().and_then(|d| d.coords))
        };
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
            lock(&self.status).navigating = false;
            self.publish_status();
        }
        arrived
    }

    /// Stores a destination in recents without starting anything.
    pub fn remember(&self, destination: &Destination) -> ServiceResult<()> {
        lock(&self.recents)
            .push(destination.clone())
            .map_err(|e| ServiceError::backend(e.to_string()))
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
        let Some(query) = dest.query.clone() else {
            return;
        };
        let session = Uuid::new_v4().to_string();
        if let Ok(place) = self.geo.locate(&query, self.car_position(), &session).await {
            dest.coords = Some(place.location);
            return;
        }
        if let Some(last) = self.last_resort.as_ref()
            && let Ok(place) = last.lookup(&query).await
        {
            dest.coords = Some(place.location);
        }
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
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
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

/// Runs the arrival check every five seconds until shutdown.
pub fn spawn_arrival_watch(nav: Arc<NavigationService>, vehicle: VehicleBus, mut stop: Shutdown) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        loop {
            tokio::select! {
                _ = stop.wait() => break,
                _ = tick.tick() => {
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
        if self.is_navigating()
            && !request.replace_active
            && request.action == NavAction::Navigate
            && !from_screen
        {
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

        let uri_text = uri::nav_uri(app, &dest, request.action)
            .map_err(|e| ServiceError::invalid(e.to_string()))?;
        if let Err(e) = self.remember(&dest) {
            tracing::warn!(error = %e, "could not store the destination in recents");
        }

        match self.host.fire_intent(app, &uri_text).await {
            Ok(()) => {}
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
        }

        // Guidance only starts by itself for an explicit navigation URI. A
        // share link fired verbatim, a place card or a results list shows
        // something the passenger still has to tap (spec 09 section 3.2).
        let delivery =
            if request.action == NavAction::Navigate && !uri::starts_guidance(app, &uri_text) {
                NavDelivery::NeedsTap
            } else {
                NavDelivery::Started
            };
        let navigating = delivery == NavDelivery::Started && request.action == NavAction::Navigate;
        let stored = dest.clone();
        self.set_status(|s| {
            s.ready = true;
            s.app = Some(app);
            s.navigating = navigating;
            s.destination = Some(stored);
        });
        self.events
            .publish(CoreEvent::Foreground(AppId::from_nav_app(app)));
        if !matches!(
            dest.source,
            DestinationSource::Shortcut | DestinationSource::WebApp
        ) {
            // The router announces phone destinations itself.
            self.events.toast(
                ToastLevel::Info,
                format!("{}: {}", app.display_name(), dest.label),
            );
        }
        Ok(Self::outcome(delivery, dest, app, None))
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
        let app = lock(&self.status).app;
        if let Some(app) = app {
            self.host.force_stop(app.package()).await?;
        }
        self.set_status(|s| {
            s.navigating = false;
            s.destination = None;
        });
        Ok(())
    }

    async fn status(&self) -> ServiceResult<NavStatus> {
        let mut s = lock(&self.status).clone();
        s.ready = self.host.is_ready().await;
        Ok(s)
    }

    async fn recents(&self, limit: usize) -> ServiceResult<Vec<Destination>> {
        Ok(lock(&self.recents).list(limit.clamp(1, 200)))
    }
}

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
        async fn start_companion(&self, _: std::net::Ipv4Addr) -> Result<(), ServiceError> {
            Ok(())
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
