//! Place search, autocomplete and fuel stops (spec 09 section 4.4).
//!
//! Three providers sit behind [`Geocoder`]: Google Places (New), Mapbox Search
//! Box and Photon (OpenStreetMap, keyless, one request per second). The
//! [`GeocoderChain`] tries them in the configured order and caches the answers
//! of recent autocomplete prefixes. Response parsing is pure and unit tested.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::ServiceError;
use carlink_core::ServiceResult;
use carlink_core::config::{GeocoderConfig, GeocoderProvider};
use carlink_core::nav::{GeoPoint, Place, PlaceSuggestion};
use carlink_core::secret::{Secret, SecretError};
use serde_json::{Value, json};
// The runtime's clock, so the rate gate follows paused time in tests.
use tokio::time::Instant;

use crate::uri::enc;

/// Largest search radius the Google Places API accepts, metres.
pub const MAX_RADIUS_M: f64 = 50_000.0;

/// Entries kept by the autocomplete cache.
pub const CACHE_ENTRIES: usize = 200;

/// A search for places around a point.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaceSearch {
    /// Free text; ignored for fuel searches.
    pub text: String,
    /// Centre of the search.
    pub near: GeoPoint,
    /// Radius in metres.
    pub radius_m: f64,
    /// Maximum results.
    pub limit: usize,
    /// Fuel stations instead of free text.
    pub fuel: bool,
}

/// Reads a key file.
pub type LoadKey = Arc<dyn Fn(&Path) -> Result<Secret, SecretError> + Send + Sync>;

/// A key that is read from its file for every request, so a key stored or
/// removed on the setup page counts at once.
#[derive(Clone)]
pub struct KeyFile {
    path: PathBuf,
    load: LoadKey,
}

impl std::fmt::Debug for KeyFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyFile")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl KeyFile {
    /// A key in `path`, read with `load`.
    pub fn new(path: &Path, load: LoadKey) -> Self {
        Self {
            path: path.to_path_buf(),
            load,
        }
    }

    fn read(&self) -> ServiceResult<Secret> {
        (self.load)(&self.path).map_err(|_| ServiceError::unavailable("no key is stored for this"))
    }

    fn usable(&self) -> bool {
        self.read().is_ok()
    }
}

/// One autocomplete or place provider.
#[async_trait]
pub trait Geocoder: Send + Sync {
    /// Short name for logs.
    fn name(&self) -> &'static str;
    /// `false` while the provider lacks its key; it is then passed over.
    fn ready(&self) -> bool {
        true
    }
    /// Autocomplete rows for a prefix, biased to `bias`.
    async fn suggest(
        &self,
        text: &str,
        bias: Option<GeoPoint>,
        session: &str,
    ) -> ServiceResult<Vec<PlaceSuggestion>>;
    /// Autocomplete for one lookup that must not be dropped (navigation
    /// geocoding). Providers with a rate gate wait for it; the default is
    /// [`Geocoder::suggest`].
    async fn suggest_once(
        &self,
        text: &str,
        bias: Option<GeoPoint>,
        session: &str,
    ) -> ServiceResult<Vec<PlaceSuggestion>> {
        self.suggest(text, bias, session).await
    }
    /// Coordinates of a row chosen from [`Geocoder::suggest`].
    async fn resolve(&self, suggestion: &PlaceSuggestion, session: &str) -> ServiceResult<Place>;
    /// Places around a point (text search or fuel stations).
    async fn places(&self, query: &PlaceSearch) -> ServiceResult<Vec<Place>>;
}

/// Builds the shared HTTP client: rustls (no built-in crypto provider; the
/// binary installs one), no cookies, a generic user agent, a timeout.
pub fn build_client(timeout: Duration) -> ServiceResult<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        .user_agent("carlink/0.1")
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| ServiceError::backend(format!("HTTP client: {}", e.without_url())))
}

fn map_http(e: reqwest::Error) -> ServiceError {
    if e.is_timeout() {
        ServiceError::timeout("place service did not answer")
    } else {
        ServiceError::Unavailable(format!("place service unreachable: {}", e.without_url()))
    }
}

async fn send_json(request: reqwest::RequestBuilder) -> ServiceResult<Value> {
    let response = request.send().await.map_err(map_http)?;
    let status = response.status();
    if status.as_u16() == 429 {
        return Err(ServiceError::Unavailable("place service rate limit".into()));
    }
    if !status.is_success() {
        return Err(ServiceError::backend(format!(
            "place service answered {}",
            status.as_u16()
        )));
    }
    response
        .json::<Value>()
        .await
        .map_err(|e| ServiceError::backend(format!("place service reply: {}", e.without_url())))
}

/// Where a provider gets its JSON from. The service uses the HTTP client;
/// tests count and time the requests instead of sending them.
#[async_trait]
trait JsonGet: Send + Sync + std::fmt::Debug {
    /// `GET url`, parsed as JSON.
    async fn get_json(&self, url: String) -> ServiceResult<Value>;
}

#[async_trait]
impl JsonGet for reqwest::Client {
    async fn get_json(&self, url: String) -> ServiceResult<Value> {
        send_json(self.get(url)).await
    }
}

/// Minimum-interval gate: at most one request per `min` (Photon policy).
#[derive(Debug)]
pub struct RateGate {
    min: Duration,
    last: Mutex<Option<Instant>>,
}

impl RateGate {
    /// Creates a gate.
    pub const fn new(min: Duration) -> Self {
        Self {
            min,
            last: Mutex::new(None),
        }
    }

    /// `true` and records the request when the interval has passed.
    pub fn try_pass(&self) -> bool {
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        match *last {
            Some(t) if now.duration_since(t) < self.min => false,
            _ => {
                *last = Some(now);
                true
            }
        }
    }

    /// Waits for the interval to pass, at most `max_wait`. Returns `false`
    /// (without recording a request) when the wait would be longer.
    pub async fn wait_turn(&self, max_wait: Duration) -> bool {
        loop {
            let wait = {
                let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
                let now = Instant::now();
                match *last {
                    Some(t) if now.duration_since(t) < self.min => {
                        Some(self.min - now.duration_since(t))
                    }
                    _ => {
                        *last = Some(now);
                        None
                    }
                }
            };
            match wait {
                None => return true,
                Some(d) if d > max_wait => return false,
                Some(d) => tokio::time::sleep(d).await,
            }
        }
    }
}

fn distance(from: Option<GeoPoint>, to: Option<GeoPoint>) -> Option<f64> {
    Some(from?.distance_m(&to?))
}

fn str_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for p in path {
        cur = cur.get(*p)?;
    }
    cur.as_str().filter(|s| !s.trim().is_empty())
}

fn point_of(v: &Value) -> Option<GeoPoint> {
    let lat = v.get("latitude")?.as_f64()?;
    let lon = v.get("longitude")?.as_f64()?;
    let p = GeoPoint::new(lat, lon);
    p.is_valid().then_some(p)
}

/// Google Places autocomplete reply.
pub fn parse_google_suggest(v: &Value) -> Vec<PlaceSuggestion> {
    v.get("suggestions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|s| s.get("placePrediction"))
        .filter_map(|p| {
            let title = str_at(p, &["structuredFormat", "mainText", "text"])
                .or_else(|| str_at(p, &["text", "text"]))?;
            Some(PlaceSuggestion {
                title: title.to_string(),
                subtitle: str_at(p, &["structuredFormat", "secondaryText", "text"])
                    .map(str::to_string),
                location: None,
                place_id: str_at(p, &["placeId"]).map(|id| format!("google:{id}")),
                distance_m: None,
            })
        })
        .collect()
}

/// Google Places details reply.
pub fn parse_google_place(v: &Value) -> Option<Place> {
    Some(Place {
        name: str_at(v, &["displayName", "text"])?.to_string(),
        address: str_at(v, &["formattedAddress"]).map(str::to_string),
        location: point_of(v.get("location")?)?,
        distance_m: None,
        detour_m: None,
        category: v
            .get("types")
            .and_then(Value::as_array)
            .and_then(|t| t.first())
            .and_then(Value::as_str)
            .map(str::to_string),
        place_id: str_at(v, &["id"]).map(str::to_string),
        open_now: None,
        rating: v.get("rating").and_then(Value::as_f64).map(|r| r as f32),
        brand: None,
    })
}

/// Google Places text or nearby search reply.
pub fn parse_google_places(v: &Value) -> Vec<Place> {
    v.get("places")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(parse_google_place)
        .collect()
}

/// Mapbox Search Box suggest reply.
pub fn parse_mapbox_suggest(v: &Value) -> Vec<PlaceSuggestion> {
    v.get("suggestions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|s| {
            Some(PlaceSuggestion {
                title: str_at(s, &["name"])?.to_string(),
                subtitle: str_at(s, &["place_formatted"]).map(str::to_string),
                location: None,
                place_id: str_at(s, &["mapbox_id"]).map(|id| format!("mapbox:{id}")),
                distance_m: None,
            })
        })
        .collect()
}

/// Mapbox Search Box retrieve reply (GeoJSON feature collection).
pub fn parse_mapbox_retrieve(v: &Value) -> Option<Place> {
    let f = v.get("features")?.as_array()?.first()?;
    let c = f.get("geometry")?.get("coordinates")?.as_array()?;
    let location = GeoPoint::new(c.get(1)?.as_f64()?, c.first()?.as_f64()?);
    if !location.is_valid() {
        return None;
    }
    let props = f.get("properties")?;
    Some(Place {
        name: str_at(props, &["name"])?.to_string(),
        address: str_at(props, &["full_address"]).map(str::to_string),
        location,
        distance_m: None,
        detour_m: None,
        category: None,
        place_id: None,
        open_now: None,
        rating: None,
        brand: None,
    })
}

/// Photon (GeoJSON) reply: `geometry.coordinates` is `[lon, lat]`.
pub fn parse_photon(v: &Value) -> Vec<Place> {
    v.get("features")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|f| {
            let c = f.get("geometry")?.get("coordinates")?.as_array()?;
            let location = GeoPoint::new(c.get(1)?.as_f64()?, c.first()?.as_f64()?);
            if !location.is_valid() {
                return None;
            }
            let p = f.get("properties")?;
            let name = str_at(p, &["name"])
                .or_else(|| str_at(p, &["street"]))?
                .to_string();
            let street = match (str_at(p, &["street"]), str_at(p, &["housenumber"])) {
                (Some(s), Some(n)) => Some(format!("{n} {s}")),
                (Some(s), None) => Some(s.to_string()),
                _ => None,
            };
            let locality = [
                str_at(p, &["city"]),
                str_at(p, &["state"]),
                str_at(p, &["country"]),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(", ");
            let address = [street.unwrap_or_default(), locality]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            Some(Place {
                name,
                address: (!address.is_empty()).then_some(address),
                location,
                distance_m: None,
                detour_m: None,
                category: str_at(p, &["osm_value"]).map(str::to_string),
                place_id: None,
                open_now: None,
                rating: None,
                brand: str_at(p, &["brand"]).map(str::to_string),
            })
        })
        .collect()
}

fn photon_suggestions(places: Vec<Place>) -> Vec<PlaceSuggestion> {
    places
        .into_iter()
        .map(|p| PlaceSuggestion {
            title: p.name,
            subtitle: p.address,
            location: Some(p.location),
            place_id: None,
            distance_m: None,
        })
        .collect()
}

fn with_distance(mut rows: Vec<PlaceSuggestion>, from: Option<GeoPoint>) -> Vec<PlaceSuggestion> {
    for r in &mut rows {
        r.distance_m = distance(from, r.location);
    }
    rows
}

/// Google Places (New).
#[derive(Debug)]
pub struct GoogleGeocoder {
    client: reqwest::Client,
    base: String,
    key: KeyFile,
    language: String,
}

impl GoogleGeocoder {
    /// Creates the provider.
    pub fn new(client: reqwest::Client, cfg: &GeocoderConfig, key: KeyFile) -> Self {
        Self {
            client,
            base: cfg.google_base.trim_end_matches('/').to_string(),
            key,
            language: cfg.language.clone(),
        }
    }

    fn circle(center: GeoPoint, radius_m: f64) -> Value {
        json!({"circle": {"center": {"latitude": center.lat, "longitude": center.lon},
                          "radius": radius_m.clamp(1.0, MAX_RADIUS_M)}})
    }
}

const GOOGLE_FIELDS: &str = "places.id,places.displayName,places.formattedAddress,places.location,places.rating,places.types";

#[async_trait]
impl Geocoder for GoogleGeocoder {
    fn name(&self) -> &'static str {
        "google"
    }

    fn ready(&self) -> bool {
        self.key.usable()
    }

    async fn suggest(
        &self,
        text: &str,
        bias: Option<GeoPoint>,
        session: &str,
    ) -> ServiceResult<Vec<PlaceSuggestion>> {
        let mut body =
            json!({"input": text, "languageCode": self.language, "sessionToken": session});
        if let Some(b) = bias {
            body["locationBias"] = Self::circle(b, 50_000.0);
        }
        let v = send_json(
            self.client
                .post(format!("{}/places:autocomplete", self.base))
                .header("X-Goog-Api-Key", self.key.read()?.expose())
                .json(&body),
        )
        .await?;
        Ok(with_distance(parse_google_suggest(&v), bias))
    }

    async fn resolve(&self, suggestion: &PlaceSuggestion, session: &str) -> ServiceResult<Place> {
        let id = suggestion
            .place_id
            .as_deref()
            .and_then(|p| p.strip_prefix("google:"))
            .ok_or_else(|| ServiceError::not_supported("not a Google suggestion"))?;
        let v = send_json(
            self.client
                .get(format!(
                    "{}/places/{}?sessionToken={}",
                    self.base,
                    enc(id),
                    enc(session)
                ))
                .header("X-Goog-Api-Key", self.key.read()?.expose())
                .header(
                    "X-Goog-FieldMask",
                    "id,location,displayName,formattedAddress",
                ),
        )
        .await?;
        parse_google_place(&v).ok_or_else(|| ServiceError::not_found("place has no location"))
    }

    async fn places(&self, q: &PlaceSearch) -> ServiceResult<Vec<Place>> {
        let limit = q.limit.clamp(1, 20);
        let (url, body) = if q.fuel {
            (
                format!("{}/places:searchNearby", self.base),
                json!({"includedTypes": ["gas_station"], "maxResultCount": limit,
                       "languageCode": self.language,
                       "locationRestriction": Self::circle(q.near, q.radius_m)}),
            )
        } else {
            (
                format!("{}/places:searchText", self.base),
                json!({"textQuery": q.text, "maxResultCount": limit, "languageCode": self.language,
                       "locationBias": Self::circle(q.near, q.radius_m)}),
            )
        };
        let v = send_json(
            self.client
                .post(url)
                .header("X-Goog-Api-Key", self.key.read()?.expose())
                .header("X-Goog-FieldMask", GOOGLE_FIELDS)
                .json(&body),
        )
        .await?;
        Ok(parse_google_places(&v))
    }
}

/// Mapbox Search Box API.
#[derive(Debug)]
pub struct MapboxGeocoder {
    client: reqwest::Client,
    base: String,
    token: KeyFile,
    language: String,
}

impl MapboxGeocoder {
    /// Creates the provider.
    pub fn new(client: reqwest::Client, cfg: &GeocoderConfig, token: KeyFile) -> Self {
        Self {
            client,
            base: cfg.mapbox_base.trim_end_matches('/').to_string(),
            token,
            language: cfg.language.clone(),
        }
    }
}

#[async_trait]
impl Geocoder for MapboxGeocoder {
    fn name(&self) -> &'static str {
        "mapbox"
    }

    fn ready(&self) -> bool {
        self.token.usable()
    }

    async fn suggest(
        &self,
        text: &str,
        bias: Option<GeoPoint>,
        session: &str,
    ) -> ServiceResult<Vec<PlaceSuggestion>> {
        let mut url = format!(
            "{}/search/searchbox/v1/suggest?q={}&language={}&limit=6&session_token={}&access_token={}",
            self.base,
            enc(text),
            enc(&self.language),
            enc(session),
            enc(self.token.read()?.expose())
        );
        if let Some(b) = bias {
            url.push_str(&format!("&proximity={:.6},{:.6}", b.lon, b.lat));
        }
        let v = send_json(self.client.get(url)).await?;
        Ok(parse_mapbox_suggest(&v))
    }

    async fn resolve(&self, suggestion: &PlaceSuggestion, session: &str) -> ServiceResult<Place> {
        let id = suggestion
            .place_id
            .as_deref()
            .and_then(|p| p.strip_prefix("mapbox:"))
            .ok_or_else(|| ServiceError::not_supported("not a Mapbox suggestion"))?;
        let url = format!(
            "{}/search/searchbox/v1/retrieve/{}?session_token={}&access_token={}",
            self.base,
            enc(id),
            enc(session),
            enc(self.token.read()?.expose())
        );
        let v = send_json(self.client.get(url)).await?;
        parse_mapbox_retrieve(&v).ok_or_else(|| ServiceError::not_found("place has no location"))
    }

    async fn places(&self, _query: &PlaceSearch) -> ServiceResult<Vec<Place>> {
        Err(ServiceError::not_supported(
            "Mapbox place search is not used",
        ))
    }
}

/// Photon (OpenStreetMap), keyless, one request per second.
#[derive(Debug)]
pub struct PhotonGeocoder {
    http: Arc<dyn JsonGet>,
    base: String,
    language: String,
    gate: RateGate,
    max: u8,
}

impl PhotonGeocoder {
    /// Creates the provider.
    pub fn new(client: reqwest::Client, cfg: &GeocoderConfig) -> Self {
        Self::with_transport(Arc::new(client), cfg)
    }

    fn with_transport(http: Arc<dyn JsonGet>, cfg: &GeocoderConfig) -> Self {
        Self {
            http,
            base: cfg.photon_base.trim_end_matches('/').to_string(),
            language: cfg.language.clone(),
            gate: RateGate::new(Duration::from_secs(1)),
            max: cfg.max_results,
        }
    }

    /// Waits up to [`ONE_OFF_WAIT`] for the one-request-per-second gate.
    /// Autocomplete callers drop the pending future on the next keystroke; a
    /// dropped waiter has recorded no request, so only the query for the text
    /// the user stopped on is sent.
    async fn pass_waiting(&self) -> ServiceResult<()> {
        if self.gate.wait_turn(ONE_OFF_WAIT).await {
            Ok(())
        } else {
            Err(ServiceError::unavailable(
                "geocoder busy, one request per second",
            ))
        }
    }

    async fn suggest_now(
        &self,
        text: &str,
        bias: Option<GeoPoint>,
    ) -> ServiceResult<Vec<PlaceSuggestion>> {
        let mut url = format!(
            "{}/api/?q={}&limit={}&lang={}",
            self.base,
            enc(text),
            self.max.clamp(1, 10),
            enc(&self.language)
        );
        if let Some(b) = bias {
            url.push_str(&format!("&lat={:.6}&lon={:.6}", b.lat, b.lon));
        }
        let v = self.http.get_json(url).await?;
        Ok(with_distance(photon_suggestions(parse_photon(&v)), bias))
    }
}

/// How long a lookup waits for the one-request-per-second gate.
pub const ONE_OFF_WAIT: Duration = Duration::from_millis(1_200);

#[async_trait]
impl Geocoder for PhotonGeocoder {
    fn name(&self) -> &'static str {
        "photon"
    }

    async fn suggest(
        &self,
        text: &str,
        bias: Option<GeoPoint>,
        _session: &str,
    ) -> ServiceResult<Vec<PlaceSuggestion>> {
        self.pass_waiting().await?;
        self.suggest_now(text, bias).await
    }

    async fn resolve(&self, suggestion: &PlaceSuggestion, _session: &str) -> ServiceResult<Place> {
        let location = suggestion
            .location
            .ok_or_else(|| ServiceError::not_found("suggestion has no location"))?;
        Ok(Place {
            name: suggestion.title.clone(),
            address: suggestion.subtitle.clone(),
            location,
            distance_m: suggestion.distance_m,
            detour_m: None,
            category: None,
            place_id: None,
            open_now: None,
            rating: None,
            brand: None,
        })
    }

    async fn places(&self, q: &PlaceSearch) -> ServiceResult<Vec<Place>> {
        self.pass_waiting().await?;
        let limit = q.limit.clamp(1, 20);
        let text = if q.fuel { "fuel" } else { q.text.as_str() };
        let mut url = format!(
            "{}/api/?q={}&limit={}&lang={}&lat={:.6}&lon={:.6}",
            self.base,
            enc(text),
            limit,
            enc(&self.language),
            q.near.lat,
            q.near.lon
        );
        if q.fuel {
            url.push_str("&osm_tag=amenity:fuel");
        }
        let v = self.http.get_json(url).await?;
        let mut out: Vec<Place> = parse_photon(&v)
            .into_iter()
            .map(|mut p| {
                p.distance_m = Some(q.near.distance_m(&p.location));
                p
            })
            .filter(|p| p.distance_m.unwrap_or(0.0) <= q.radius_m)
            .collect();
        out.sort_by(|a, b| {
            a.distance_m
                .unwrap_or(f64::MAX)
                .total_cmp(&b.distance_m.unwrap_or(f64::MAX))
        });
        Ok(out)
    }
}

/// Nominatim (OpenStreetMap), used only as the last resort for turning a text
/// destination into coordinates when no configured provider could. It is
/// never used for autocomplete, and it is limited to one request per second.
#[derive(Debug)]
pub struct NominatimGeocoder {
    client: reqwest::Client,
    base: String,
    language: String,
    gate: RateGate,
}

impl NominatimGeocoder {
    /// Creates the last-resort lookup against `base` (for example
    /// `https://nominatim.openstreetmap.org`).
    pub fn new(client: reqwest::Client, base: &str, language: &str) -> Self {
        Self {
            client,
            base: base.trim_end_matches('/').to_string(),
            language: language.to_string(),
            gate: RateGate::new(Duration::from_secs(1)),
        }
    }

    /// The best match for `text`, or an error when there is none.
    pub async fn lookup(&self, text: &str) -> ServiceResult<Place> {
        if !self.gate.wait_turn(ONE_OFF_WAIT).await {
            return Err(ServiceError::unavailable(
                "geocoder busy, one request per second",
            ));
        }
        let url = format!(
            "{}/search?q={}&format=jsonv2&limit=1&accept-language={}",
            self.base,
            enc(text),
            enc(&self.language)
        );
        let v = send_json(self.client.get(url)).await?;
        parse_nominatim(&v).ok_or_else(|| ServiceError::not_found("no place matched"))
    }

    /// The street at a point, which is told to about ten metres.
    pub async fn street(&self, at: GeoPoint) -> ServiceResult<String> {
        if !self.gate.wait_turn(ONE_OFF_WAIT).await {
            return Err(ServiceError::unavailable(
                "geocoder busy, one request per second",
            ));
        }
        let url = format!(
            "{}/reverse?lat={:.4}&lon={:.4}&format=jsonv2&zoom=17&accept-language={}",
            self.base,
            at.lat,
            at.lon,
            enc(&self.language)
        );
        let v = send_json(self.client.get(url)).await?;
        parse_street(&v).ok_or_else(|| ServiceError::not_found("no street there"))
    }
}

/// Nominatim `jsonv2` reverse reply: the street, or else the part of the town.
fn parse_street(v: &Value) -> Option<String> {
    ["road", "neighbourhood", "suburb", "village", "town"]
        .iter()
        .find_map(|key| str_at(v, &["address", key]))
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
}

/// Nominatim `jsonv2` search reply: the first match, with string coordinates.
pub fn parse_nominatim(v: &Value) -> Option<Place> {
    let first = v.as_array()?.first()?;
    let lat: f64 = first.get("lat")?.as_str()?.parse().ok()?;
    let lon: f64 = first.get("lon")?.as_str()?.parse().ok()?;
    let location = GeoPoint::new(lat, lon);
    if !location.is_valid() {
        return None;
    }
    let address = str_at(first, &["display_name"]).map(str::to_string);
    let name = str_at(first, &["name"])
        .map(str::to_string)
        .or_else(|| {
            address
                .as_deref()
                .and_then(|a| a.split(',').next())
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())?;
    Some(Place {
        name,
        address,
        location,
        distance_m: None,
        detour_m: None,
        category: str_at(first, &["type"]).map(str::to_string),
        place_id: None,
        open_now: None,
        rating: None,
        brand: None,
    })
}

/// A recent autocomplete answer.
#[derive(Debug)]
struct CacheEntry {
    key: String,
    rows: Vec<PlaceSuggestion>,
}

/// Providers in order, plus the autocomplete cache. Cheap to share.
pub struct GeocoderChain {
    providers: Vec<Arc<dyn Geocoder>>,
    min_chars: usize,
    cache: Mutex<VecDeque<CacheEntry>>,
}

impl std::fmt::Debug for GeocoderChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeocoderChain")
            .field(
                "providers",
                &self.providers.iter().map(|p| p.name()).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl GeocoderChain {
    /// Creates a chain. Providers without their key are passed over until
    /// they have one.
    pub fn new(providers: Vec<Arc<dyn Geocoder>>, min_chars: usize) -> Self {
        Self {
            providers,
            min_chars,
            cache: Mutex::new(VecDeque::new()),
        }
    }

    /// `true` when no provider can be used now.
    pub fn is_empty(&self) -> bool {
        self.ready().next().is_none()
    }

    fn ready(&self) -> impl Iterator<Item = &Arc<dyn Geocoder>> {
        self.providers.iter().filter(|p| p.ready())
    }

    fn bias_key(bias: Option<GeoPoint>) -> String {
        bias.map(|b| format!("{:.3},{:.3}", b.lat, b.lon))
            .unwrap_or_default()
    }

    fn cache_key(text: &str, bias: Option<GeoPoint>) -> String {
        format!("{}|{}", text.trim().to_lowercase(), Self::bias_key(bias))
    }

    /// The cached answer for the longest shorter prefix of `text` with the
    /// same bias: what the user saw a keystroke ago.
    fn cached_prefix(&self, text: &str, bias: Option<GeoPoint>) -> Option<Vec<PlaceSuggestion>> {
        let wanted = text.trim().to_lowercase();
        let bias = Self::bias_key(bias);
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        cache
            .iter()
            .filter_map(|e| {
                let (prefix, b) = e.key.rsplit_once('|')?;
                (b == bias && prefix.len() < wanted.len() && wanted.starts_with(prefix))
                    .then_some((prefix.len(), &e.rows))
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, rows)| rows.clone())
    }

    /// Autocomplete rows, cached per prefix and bias.
    pub async fn suggest(
        &self,
        text: &str,
        bias: Option<GeoPoint>,
        session: &str,
    ) -> ServiceResult<Vec<PlaceSuggestion>> {
        if text.trim().chars().count() < self.min_chars {
            return Ok(Vec::new());
        }
        let key = Self::cache_key(text, bias);
        if let Some(rows) = self.cached(&key) {
            return Ok(rows);
        }
        let mut answered = false;
        let mut last_error = None;
        for p in self.ready() {
            match p.suggest(text, bias, session).await {
                Ok(rows) if !rows.is_empty() => {
                    self.remember(key, rows.clone());
                    return Ok(rows);
                }
                Ok(_) => answered = true,
                Err(e) => {
                    tracing::debug!(provider = p.name(), kind = e.kind(), "suggest failed");
                    last_error = Some(e);
                }
            }
        }
        match (answered, last_error) {
            (true, _) => Ok(Vec::new()),
            // A busy or unreachable provider: the rows of the prefix typed a
            // moment ago are better than an error under the search box.
            (false, Some(e @ ServiceError::Unavailable(_))) => {
                self.cached_prefix(text, bias).ok_or(e)
            }
            (false, Some(e)) => Err(e),
            (false, None) => Err(ServiceError::unavailable("no place provider configured")),
        }
    }

    /// Coordinates of a suggestion, from the provider that issued it.
    pub async fn resolve(
        &self,
        suggestion: &PlaceSuggestion,
        session: &str,
    ) -> ServiceResult<Place> {
        if suggestion.location.is_some() && suggestion.place_id.is_none() {
            return Ok(Place {
                name: suggestion.title.clone(),
                address: suggestion.subtitle.clone(),
                location: suggestion.location.unwrap_or(GeoPoint::new(0.0, 0.0)),
                distance_m: suggestion.distance_m,
                detour_m: None,
                category: None,
                place_id: None,
                open_now: None,
                rating: None,
                brand: None,
            });
        }
        let mut last = ServiceError::not_supported("no provider resolves this suggestion");
        for p in self.ready() {
            match p.resolve(suggestion, session).await {
                Ok(place) => return Ok(place),
                Err(ServiceError::NotSupported(_)) => continue,
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Places around a point, from the first provider that answers.
    pub async fn places(&self, query: &PlaceSearch) -> ServiceResult<Vec<Place>> {
        let mut last = ServiceError::unavailable("no place provider configured");
        for p in self.ready() {
            match p.places(query).await {
                Ok(rows) => return Ok(rows),
                Err(e) => {
                    tracing::debug!(provider = p.name(), kind = e.kind(), "place search failed");
                    last = e;
                }
            }
        }
        Err(last)
    }

    /// Coordinates of the best match for free text, for navigation. Each
    /// provider's one-off autocomplete is tried in order; the first row that
    /// resolves wins. Waits for rate gates instead of refusing.
    pub async fn locate(
        &self,
        text: &str,
        bias: Option<GeoPoint>,
        session: &str,
    ) -> ServiceResult<Place> {
        let mut last = ServiceError::not_found("no place matched");
        for p in self.ready() {
            match p.suggest_once(text, bias, session).await {
                Ok(rows) => {
                    if let Some(first) = rows.into_iter().next() {
                        match p.resolve(&first, session).await {
                            Ok(place) => return Ok(place),
                            Err(e) => last = e,
                        }
                    }
                }
                Err(e) => {
                    tracing::debug!(provider = p.name(), kind = e.kind(), "locate failed");
                    last = e;
                }
            }
        }
        Err(last)
    }

    fn cached(&self, key: &str) -> Option<Vec<PlaceSuggestion>> {
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        cache.iter().find(|e| e.key == key).map(|e| e.rows.clone())
    }

    fn remember(&self, key: String, rows: Vec<PlaceSuggestion>) {
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        cache.retain(|e| e.key != key);
        cache.push_back(CacheEntry { key, rows });
        while cache.len() > CACHE_ENTRIES {
            cache.pop_front();
        }
    }
}

/// The providers in the configured order. One that needs a key is there even
/// without it, because the owner may store the key later.
pub fn providers_from_config(
    client: &reqwest::Client,
    cfg: &GeocoderConfig,
    load: LoadKey,
) -> Vec<Arc<dyn Geocoder>> {
    let key = |path: &Path| {
        if let Err(e) = load(path) {
            tracing::info!(error = %e, "a place provider waits for its key");
        }
        KeyFile::new(path, load.clone())
    };
    cfg.order
        .iter()
        .map(|provider| -> Arc<dyn Geocoder> {
            let client = client.clone();
            match provider {
                GeocoderProvider::Google => {
                    Arc::new(GoogleGeocoder::new(client, cfg, key(&cfg.google_key_file)))
                }
                GeocoderProvider::Mapbox => {
                    Arc::new(MapboxGeocoder::new(client, cfg, key(&cfg.mapbox_key_file)))
                }
                GeocoderProvider::Photon => Arc::new(PhotonGeocoder::new(client, cfg)),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_autocomplete_and_details() {
        let v = json!({"suggestions": [
            {"placePrediction": {"placeId": "ChIJ1", "text": {"text": "Franklin BBQ, Austin"},
             "structuredFormat": {"mainText": {"text": "Franklin Barbecue"}, "secondaryText": {"text": "Austin, TX"}}}},
            {"queryPrediction": {"text": {"text": "franklin"}}}
        ]});
        let rows = parse_google_suggest(&v);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Franklin Barbecue");
        assert_eq!(rows[0].subtitle.as_deref(), Some("Austin, TX"));
        assert_eq!(rows[0].place_id.as_deref(), Some("google:ChIJ1"));

        let d = json!({"id": "ChIJ1", "displayName": {"text": "Franklin Barbecue"},
            "formattedAddress": "900 E 11th St", "location": {"latitude": 30.27, "longitude": -97.73}});
        let p = parse_google_place(&d).unwrap();
        assert_eq!(p.location, GeoPoint::new(30.27, -97.73));
        assert_eq!(p.address.as_deref(), Some("900 E 11th St"));
    }

    #[tokio::test]
    async fn a_key_counts_from_the_moment_it_is_stored() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        crate::install_test_crypto();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Answers with one place named after the key it was sent.
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut seen = Vec::new();
                let mut buf = [0u8; 1024];
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf).await {
                        Ok(n) if n > 0 => seen.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let text = String::from_utf8_lossy(&seen).into_owned();
                let key = text
                    .lines()
                    .find_map(|l| {
                        l.to_lowercase()
                            .strip_prefix("x-goog-api-key: ")
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                let body = json!({"suggestions": [{"placePrediction": {"text": {"text": key}}}]});
                let body = body.to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("key");
        let cfg = GeocoderConfig {
            order: vec![GeocoderProvider::Google],
            google_key_file: file.clone(),
            google_base: format!("http://{addr}"),
            ..GeocoderConfig::default()
        };
        let load: LoadKey = Arc::new(|p: &Path| Secret::from_file(p, false));
        let client = build_client(Duration::from_secs(5)).unwrap();
        let chain = GeocoderChain::new(providers_from_config(&client, &cfg, load), 3);
        assert!(chain.is_empty());
        assert!(chain.suggest("cafe", None, "s").await.is_err());
        for key in ["key-one", "key-two"] {
            std::fs::write(&file, key).unwrap();
            assert!(!chain.is_empty());
            // Another text each time: answers are cached.
            let rows = chain.suggest(&format!("cafe {key}"), None, "s").await;
            assert_eq!(rows.unwrap()[0].title, key);
        }
        std::fs::remove_file(&file).unwrap();
        assert!(chain.is_empty());
    }

    #[test]
    fn google_places_skip_rows_without_location() {
        let v = json!({"places": [
            {"id": "a", "displayName": {"text": "Shell"}, "location": {"latitude": 30.0, "longitude": -97.0}, "types": ["gas_station"]},
            {"id": "b", "displayName": {"text": "No location"}}
        ]});
        let rows = parse_google_places(&v);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].category.as_deref(), Some("gas_station"));
    }

    #[test]
    fn mapbox_suggest_and_retrieve() {
        let s = json!({"suggestions": [{"name": "Franklin Barbecue", "place_formatted": "Austin, Texas", "mapbox_id": "dXJu"}]});
        let rows = parse_mapbox_suggest(&s);
        assert_eq!(rows[0].place_id.as_deref(), Some("mapbox:dXJu"));
        let r = json!({"features": [{"geometry": {"coordinates": [-97.73, 30.27]},
            "properties": {"name": "Franklin Barbecue", "full_address": "900 E 11th St, Austin"}}]});
        let p = parse_mapbox_retrieve(&r).unwrap();
        assert_eq!(p.location, GeoPoint::new(30.27, -97.73));
    }

    #[test]
    fn photon_is_lon_lat_and_builds_an_address() {
        let v = json!({"features": [{
            "geometry": {"type": "Point", "coordinates": [-97.7431, 30.2672]},
            "properties": {"name": "Capitol", "housenumber": "1100", "street": "Congress Ave", "city": "Austin", "state": "Texas", "country": "USA", "osm_value": "government"}
        }]});
        let places = parse_photon(&v);
        assert_eq!(places.len(), 1);
        assert_eq!(places[0].location, GeoPoint::new(30.2672, -97.7431));
        assert_eq!(
            places[0].address.as_deref(),
            Some("1100 Congress Ave, Austin, Texas, USA")
        );
        assert_eq!(places[0].category.as_deref(), Some("government"));
    }

    #[test]
    fn rate_gate_enforces_the_interval() {
        let gate = RateGate::new(Duration::from_secs(60));
        assert!(gate.try_pass());
        assert!(!gate.try_pass());
        let open = RateGate::new(Duration::ZERO);
        assert!(open.try_pass() && open.try_pass());
    }

    #[test]
    fn nominatim_first_match_with_string_coordinates() {
        let v = json!([{"lat": "30.2672", "lon": "-97.7431", "name": "Austin",
            "display_name": "Austin, Travis County, Texas, United States", "type": "city"}]);
        let p = parse_nominatim(&v).unwrap();
        assert_eq!(p.location, GeoPoint::new(30.2672, -97.7431));
        assert_eq!(p.name, "Austin");
        assert_eq!(p.category.as_deref(), Some("city"));
        let unnamed = json!([{"lat": "30.0", "lon": "-97.0",
            "display_name": "Shell, 1 Main St, Austin"}]);
        assert_eq!(parse_nominatim(&unnamed).unwrap().name, "Shell");
        assert!(parse_nominatim(&json!([])).is_none());

        let street = json!({"address": {"house_number": "1", "road": "Invented Street"}});
        assert_eq!(parse_street(&street).as_deref(), Some("Invented Street"));
        let suburb = json!({"address": {"suburb": "Nowhere"}});
        assert_eq!(parse_street(&suburb).as_deref(), Some("Nowhere"));
        assert!(parse_street(&json!({"error": "Unable to geocode"})).is_none());
        assert!(parse_nominatim(&json!([{"lat": "abc", "lon": "1"}])).is_none());
        assert!(
            parse_nominatim(&json!([{"lat": "0", "lon": "0", "name": "null island"}])).is_none()
        );
    }

    #[tokio::test]
    async fn wait_turn_waits_when_short_and_refuses_when_long() {
        let gate = RateGate::new(Duration::from_millis(50));
        assert!(gate.wait_turn(Duration::from_millis(200)).await);
        let started = Instant::now();
        assert!(gate.wait_turn(Duration::from_millis(200)).await);
        assert!(started.elapsed() >= Duration::from_millis(40));
        let strict = RateGate::new(Duration::from_secs(60));
        assert!(strict.wait_turn(Duration::from_millis(1)).await);
        assert!(!strict.wait_turn(Duration::from_millis(1)).await);
    }

    #[tokio::test]
    async fn locate_uses_the_first_provider_that_resolves() {
        struct Fixed(GeoPoint);
        #[async_trait]
        impl Geocoder for Fixed {
            fn name(&self) -> &'static str {
                "fixed"
            }
            async fn suggest(
                &self,
                _: &str,
                _: Option<GeoPoint>,
                _: &str,
            ) -> ServiceResult<Vec<PlaceSuggestion>> {
                Ok(vec![PlaceSuggestion {
                    title: "Fixed".into(),
                    subtitle: None,
                    location: Some(self.0),
                    place_id: None,
                    distance_m: None,
                }])
            }
            async fn resolve(&self, s: &PlaceSuggestion, _: &str) -> ServiceResult<Place> {
                Ok(Place {
                    name: s.title.clone(),
                    address: None,
                    location: self.0,
                    distance_m: None,
                    detour_m: None,
                    category: None,
                    place_id: None,
                    open_now: None,
                    rating: None,
                    brand: None,
                })
            }
            async fn places(&self, _: &PlaceSearch) -> ServiceResult<Vec<Place>> {
                Ok(Vec::new())
            }
        }
        let providers: Vec<Arc<dyn Geocoder>> = vec![Arc::new(Fixed(GeoPoint::new(30.0, -97.0)))];
        let chain = GeocoderChain::new(providers, 3);
        let p = chain.locate("Franklin", None, "s").await.unwrap();
        assert_eq!(p.location, GeoPoint::new(30.0, -97.0));
        let empty = GeocoderChain::new(Vec::new(), 3);
        assert!(empty.locate("Franklin", None, "s").await.is_err());
    }

    /// Counts requests and records when each one started (runtime clock).
    #[derive(Debug, Default)]
    struct CountingTransport {
        starts: Mutex<Vec<Instant>>,
    }

    #[async_trait]
    impl JsonGet for CountingTransport {
        async fn get_json(&self, _url: String) -> ServiceResult<Value> {
            self.starts.lock().unwrap().push(Instant::now());
            Ok(json!({"features": [{
                "geometry": {"type": "Point", "coordinates": [-97.7431, 30.2672]},
                "properties": {"name": "Capitol", "city": "Austin"}
            }]}))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn photon_autocomplete_waits_for_the_gate_instead_of_failing() {
        let transport = Arc::new(CountingTransport::default());
        let photon = PhotonGeocoder::with_transport(transport.clone(), &GeocoderConfig::default());
        let t0 = Instant::now();
        let first = photon.suggest("capi", None, "s").await.unwrap();
        assert_eq!(first.len(), 1);
        // The user pauses 400 ms and types on: inside the one-second window.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let second = photon.suggest("capitol", None, "s").await.unwrap();
        assert_eq!(second.len(), 1);
        let starts = transport.starts.lock().unwrap().clone();
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[0], t0);
        assert!(
            starts[1].duration_since(starts[0]) >= Duration::from_secs(1),
            "second request started {:?} after the first",
            starts[1].duration_since(starts[0])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_keystroke_sends_no_request() {
        let transport = Arc::new(CountingTransport::default());
        let photon = PhotonGeocoder::with_transport(transport.clone(), &GeocoderConfig::default());
        photon.suggest("capi", None, "s").await.unwrap();
        // The next keystroke's lookup is dropped while it waits for the gate.
        let dropped = tokio::time::timeout(
            Duration::from_millis(300),
            photon.suggest("capit", None, "s"),
        )
        .await;
        assert!(dropped.is_err());
        photon.suggest("capitol", None, "s").await.unwrap();
        let starts = transport.starts.lock().unwrap().clone();
        assert_eq!(starts.len(), 2, "the dropped waiter recorded no request");
        assert!(starts[1].duration_since(starts[0]) >= Duration::from_secs(1));
    }

    #[tokio::test]
    async fn busy_provider_falls_back_to_the_cached_shorter_prefix() {
        /// Answers the first call, then reports that it is busy.
        struct OnceThenBusy(std::sync::atomic::AtomicUsize);
        #[async_trait]
        impl Geocoder for OnceThenBusy {
            fn name(&self) -> &'static str {
                "once"
            }
            async fn suggest(
                &self,
                text: &str,
                _: Option<GeoPoint>,
                _: &str,
            ) -> ServiceResult<Vec<PlaceSuggestion>> {
                if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    Ok(vec![PlaceSuggestion {
                        title: format!("row for {text}"),
                        subtitle: None,
                        location: None,
                        place_id: None,
                        distance_m: None,
                    }])
                } else {
                    Err(ServiceError::unavailable("geocoder busy"))
                }
            }
            async fn resolve(&self, _: &PlaceSuggestion, _: &str) -> ServiceResult<Place> {
                Err(ServiceError::not_supported("n/a"))
            }
            async fn places(&self, _: &PlaceSearch) -> ServiceResult<Vec<Place>> {
                Ok(Vec::new())
            }
        }
        let providers: Vec<Arc<dyn Geocoder>> = vec![Arc::new(OnceThenBusy(
            std::sync::atomic::AtomicUsize::new(0),
        ))];
        let chain = GeocoderChain::new(providers, 3);
        let bias = Some(GeoPoint::new(30.0, -97.0));
        let first = chain.suggest("Frank", bias, "s").await.unwrap();
        // Same text typed further, same bias: the earlier rows come back.
        let longer = chain.suggest("Franklin B", bias, "s").await.unwrap();
        assert_eq!(longer, first);
        // Another text, or another bias, has nothing to fall back to.
        assert!(matches!(
            chain.suggest("Austin", bias, "s").await,
            Err(ServiceError::Unavailable(_))
        ));
        assert!(matches!(
            chain.suggest("Franklin B", None, "s").await,
            Err(ServiceError::Unavailable(_))
        ));
    }

    #[test]
    fn cache_key_is_normalised() {
        let a = GeocoderChain::cache_key("  Franklin ", Some(GeoPoint::new(30.12345, -97.0)));
        let b = GeocoderChain::cache_key("franklin", Some(GeoPoint::new(30.12346, -97.0)));
        assert_eq!(a, b);
    }

    #[tokio::test]
    async fn short_prefixes_are_not_queried() {
        let chain = GeocoderChain::new(Vec::new(), 3);
        assert!(chain.suggest("ab", None, "s").await.unwrap().is_empty());
        assert!(chain.suggest("abc", None, "s").await.is_err());
    }

    #[tokio::test]
    async fn chain_caches_answers() {
        struct Counting(std::sync::atomic::AtomicUsize);
        #[async_trait]
        impl Geocoder for Counting {
            fn name(&self) -> &'static str {
                "count"
            }
            async fn suggest(
                &self,
                _: &str,
                _: Option<GeoPoint>,
                _: &str,
            ) -> ServiceResult<Vec<PlaceSuggestion>> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(vec![PlaceSuggestion {
                    title: "x".into(),
                    subtitle: None,
                    location: None,
                    place_id: None,
                    distance_m: None,
                }])
            }
            async fn resolve(&self, _: &PlaceSuggestion, _: &str) -> ServiceResult<Place> {
                Err(ServiceError::not_supported("n/a"))
            }
            async fn places(&self, _: &PlaceSearch) -> ServiceResult<Vec<Place>> {
                Ok(Vec::new())
            }
        }
        let counter = Arc::new(Counting(std::sync::atomic::AtomicUsize::new(0)));
        let providers: Vec<Arc<dyn Geocoder>> = vec![counter.clone()];
        let chain = GeocoderChain::new(providers, 3);
        chain.suggest("Frank", None, "s").await.unwrap();
        chain.suggest("frank", None, "s").await.unwrap();
        assert_eq!(counter.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
