//! Destinations, places and navigation requests.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::CoreError;

/// Navigation apps we can start (Android apps inside Waydroid).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NavApp {
    /// Waze (`com.waze`).
    #[default]
    Waze,
    /// Google Maps (`com.google.android.apps.maps`).
    #[serde(alias = "gmaps", alias = "google")]
    GoogleMaps,
}

impl NavApp {
    /// Android package name.
    pub const fn package(self) -> &'static str {
        match self {
            Self::Waze => "com.waze",
            Self::GoogleMaps => "com.google.android.apps.maps",
        }
    }

    /// Name for the UI and for speech.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Waze => "Waze",
            Self::GoogleMaps => "Google Maps",
        }
    }

    /// Parses the loose names accepted from HTTP, voice and config
    /// (`waze`, `gmaps`, `google maps`, ...). `default` and unknown give `None`.
    pub fn parse_loose(text: &str) -> Option<Self> {
        let key: String = text
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_lowercase();
        match key.as_str() {
            "waze" => Some(Self::Waze),
            "gmaps" | "google" | "googlemaps" | "maps" => Some(Self::GoogleMaps),
            _ => None,
        }
    }
}

/// A WGS84 coordinate in degrees.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GeoPoint {
    /// Latitude, -90..=90.
    pub lat: f64,
    /// Longitude, -180..=180.
    pub lon: f64,
}

impl GeoPoint {
    /// Mean Earth radius in metres.
    pub const EARTH_RADIUS_M: f64 = 6_371_008.8;

    /// Builds a point without checking it; see [`GeoPoint::is_valid`].
    pub const fn new(lat: f64, lon: f64) -> Self {
        Self { lat, lon }
    }

    /// `true` for finite coordinates inside the valid ranges, excluding the
    /// (0, 0) "null island" that receivers report before a fix.
    pub fn is_valid(&self) -> bool {
        self.lat.is_finite()
            && self.lon.is_finite()
            && (-90.0..=90.0).contains(&self.lat)
            && (-180.0..=180.0).contains(&self.lon)
            && !(self.lat == 0.0 && self.lon == 0.0)
    }

    /// Great-circle distance in metres (haversine).
    pub fn distance_m(&self, other: &GeoPoint) -> f64 {
        let (lat1, lat2) = (self.lat.to_radians(), other.lat.to_radians());
        let dlat = lat2 - lat1;
        let dlon = (other.lon - self.lon).to_radians();
        let a = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
        2.0 * Self::EARTH_RADIUS_M * a.sqrt().min(1.0).asin()
    }

    /// Initial bearing towards `other`, degrees true, 0..360.
    pub fn bearing_deg(&self, other: &GeoPoint) -> f64 {
        let (lat1, lat2) = (self.lat.to_radians(), other.lat.to_radians());
        let dlon = (other.lon - self.lon).to_radians();
        let y = dlon.sin() * lat2.cos();
        let x = lat1.cos() * lat2.sin() - lat1.sin() * lat2.cos() * dlon.cos();
        y.atan2(x).to_degrees().rem_euclid(360.0)
    }

    /// `"lat,lon"` with six decimals, the form used in intent URIs.
    pub fn to_uri_pair(&self) -> String {
        format!("{:.6},{:.6}", self.lat, self.lon)
    }
}

/// What to do with a destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NavAction {
    /// Start turn-by-turn guidance.
    #[default]
    Navigate,
    /// Show it on the map without starting guidance.
    Preview,
    /// Only store it in recents.
    Save,
}

/// Where a destination came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DestinationSource {
    /// Typed on the car screen.
    Screen,
    /// The iOS Share Sheet shortcut.
    Shortcut,
    /// The web page served by the Pi.
    WebApp,
    /// The voice assistant.
    Assistant,
    /// A favourite or a recent entry.
    Favourite,
    /// A contact's address.
    Contact,
    /// A place that was learned from earlier drives. It stays out of the recents and
    /// of what a phone or the web page is told.
    Learned,
}

/// A share URL that only its own app understands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Passthrough {
    /// The app the URL belongs to.
    pub app: NavApp,
    /// The original URL.
    pub url: String,
}

/// A normalised destination.
///
/// Invariant: at least one of `coords`, `query`, `passthrough` is set
/// ([`Destination::validate`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Destination {
    /// Stable id (recents, arrival banners, HTTP replies).
    pub id: Uuid,
    /// Human text for banners and recents.
    pub label: String,
    /// Coordinates when known.
    #[serde(default)]
    pub coords: Option<GeoPoint>,
    /// Free text or address when coordinates are unknown.
    #[serde(default)]
    pub query: Option<String>,
    /// Original share URL, valid only for its own app.
    #[serde(default)]
    pub passthrough: Option<Passthrough>,
    /// Origin.
    pub source: DestinationSource,
    /// Name of the sending device for banners ("Dan's iPhone").
    #[serde(default)]
    pub sender: Option<String>,
    /// Wall-clock receive time, ms since the Unix epoch.
    pub received_unix_ms: u64,
}

impl Destination {
    /// A destination with known coordinates.
    pub fn from_coords(
        label: impl Into<String>,
        coords: GeoPoint,
        source: DestinationSource,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            label: label.into(),
            coords: Some(coords),
            query: None,
            passthrough: None,
            source,
            sender: None,
            received_unix_ms: crate::time::unix_ms(),
        }
    }

    /// A destination known only as text; the label is the text itself.
    pub fn from_query(query: impl Into<String>, source: DestinationSource) -> Self {
        let query: String = query.into();
        Self {
            id: Uuid::new_v4(),
            label: query.clone(),
            coords: None,
            query: Some(query),
            passthrough: None,
            source,
            sender: None,
            received_unix_ms: crate::time::unix_ms(),
        }
    }

    /// Checks the invariant and the coordinate range.
    pub fn validate(&self) -> Result<(), CoreError> {
        let has_query = self.query.as_deref().is_some_and(|q| !q.trim().is_empty());
        let has_pass = self
            .passthrough
            .as_ref()
            .is_some_and(|p| !p.url.trim().is_empty());
        match self.coords {
            Some(c) if !c.is_valid() => Err(CoreError::Invalid(
                "destination coordinates are out of range".into(),
            )),
            Some(_) => Ok(()),
            None if has_query || has_pass => Ok(()),
            None => Err(CoreError::Invalid(
                "destination needs coordinates, a query or a share URL".into(),
            )),
        }
    }
}

/// A place returned by search.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Place {
    /// Name.
    pub name: String,
    /// Postal address or vicinity text.
    #[serde(default)]
    pub address: Option<String>,
    /// Location.
    pub location: GeoPoint,
    /// Distance from the search origin, metres.
    #[serde(default)]
    pub distance_m: Option<f64>,
    /// Extra driving distance if added to the active route, metres.
    #[serde(default)]
    pub detour_m: Option<f64>,
    /// Category ("gas_station", "restaurant").
    #[serde(default)]
    pub category: Option<String>,
    /// Provider-specific id usable for a details lookup.
    #[serde(default)]
    pub place_id: Option<String>,
    /// Open right now, when the provider knows.
    #[serde(default)]
    pub open_now: Option<bool>,
    /// Rating 0..5.
    #[serde(default)]
    pub rating: Option<f32>,
    /// Brand ("Shell", "Buc-ee's") for fuel stops.
    #[serde(default)]
    pub brand: Option<String>,
}

impl Place {
    /// Turns the place into a destination.
    pub fn to_destination(&self, source: DestinationSource) -> Destination {
        Destination::from_coords(self.name.clone(), self.location, source)
    }
}

/// One autocomplete row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaceSuggestion {
    /// Main line.
    pub title: String,
    /// Second line (city, region).
    #[serde(default)]
    pub subtitle: Option<String>,
    /// Coordinates when the provider returns them with the suggestion.
    #[serde(default)]
    pub location: Option<GeoPoint>,
    /// Provider id to resolve when the row is chosen.
    #[serde(default)]
    pub place_id: Option<String>,
    /// Distance from the car, metres.
    #[serde(default)]
    pub distance_m: Option<f64>,
}

/// A place search.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaceQuery {
    /// Free text ("tacos", "Franklin Barbecue Austin").
    pub text: String,
    /// Search origin; the car position when `None`.
    pub near: Option<GeoPoint>,
    /// Radius in km; provider default when `None`.
    pub radius_km: Option<f32>,
    /// Maximum results (implementations cap at 20).
    pub limit: Option<u8>,
    /// Only places open now.
    pub open_now: bool,
}

/// A fuel-stop search.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FuelQuery {
    /// Search along the active route instead of around a point.
    pub along_route: bool,
    /// Search origin; the car position when `None`.
    pub near: Option<GeoPoint>,
    /// Radius in km; when `None` the implementation derives it from the
    /// remaining range.
    pub radius_km: Option<f32>,
    /// Maximum results.
    pub limit: Option<u8>,
    /// Preferred brand.
    pub brand: Option<String>,
}

/// A request to start navigation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NavRequest {
    /// Where to.
    pub destination: Destination,
    /// Which app; the configured default when `None`.
    #[serde(default)]
    pub app: Option<NavApp>,
    /// What to do.
    #[serde(default)]
    pub action: NavAction,
    /// Replace an active route without asking on screen. Only on-screen input
    /// and an explicit spoken confirmation set this.
    #[serde(default)]
    pub replace_active: bool,
}

/// How a navigation request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NavDelivery {
    /// The app is navigating (or previewing).
    Started,
    /// A banner on the car screen is waiting for a tap.
    PendingConfirm,
    /// The app shows a results list that needs a tap.
    NeedsTap,
    /// Stored only.
    Saved,
    /// Geocoding was ambiguous; see `candidates`.
    NeedsChoice,
    /// Stored and will start when the navigation app is ready.
    Queued,
    /// Could not be delivered; see `reason`.
    Failed,
}

/// Result of [`crate::services::Navigator::navigate`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NavOutcome {
    /// What happened.
    pub status: NavDelivery,
    /// The destination as resolved (coordinates filled in when geocoded).
    pub destination: Destination,
    /// The app used.
    pub app: NavApp,
    /// Alternatives when `status` is `NeedsChoice`.
    #[serde(default)]
    pub candidates: Vec<Place>,
    /// Short reason when `status` is `Failed`.
    #[serde(default)]
    pub reason: Option<String>,
}

/// What was done to make a map turn with the car.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapTurn {
    /// The map had been moved away, and follows the car again. A "north up" of the app
    /// was not looked at.
    BackToCar,
    /// "North up" is off.
    NorthUpOff,
}

/// What a driver can report to other drivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportKind {
    /// Police.
    Police,
    /// Slow or standing traffic.
    Traffic,
    /// A crash.
    Crash,
    /// Something dangerous on the road or the shoulder.
    Hazard,
    /// A closed road.
    Closure,
    /// A blocked lane.
    BlockedLane,
    /// Bad weather.
    BadWeather,
}

/// Roads to avoid. `None` leaves a setting as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RoutePreferences {
    /// Toll roads.
    pub avoid_tolls: Option<bool>,
    /// Highways.
    pub avoid_highways: Option<bool>,
    /// Ferries.
    pub avoid_ferries: Option<bool>,
}

/// One of the routes an app offers to the active destination.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RouteOption {
    /// Place in the list, from 1.
    pub number: u8,
    /// The roads it takes ("I-35 N"), as the app words it.
    pub via: Option<String>,
    /// Driving time, minutes.
    pub minutes: Option<u32>,
    /// Length as the app words it ("12 mi").
    pub distance: Option<String>,
    /// It has a toll.
    pub toll: bool,
    /// The one in use.
    pub active: bool,
}

/// What the app says about the drive, in its own words. A field it does not
/// show is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RouteProgress {
    /// Time of arrival ("5:42 PM").
    pub arrival: Option<String>,
    /// Minutes left.
    pub minutes_left: Option<u32>,
    /// Distance left ("12 mi").
    pub distance_left: Option<String>,
    /// The next manoeuvre or street ("Turn right onto Main St").
    pub next_turn: Option<String>,
    /// How far it is ("0.4 mi").
    pub next_turn_distance: Option<String>,
}

/// What the driver does at a turn. Whoever reads the route never guesses: a
/// direction that is not certain is [`TurnKind::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnKind {
    /// Not known. It is shown without an arrow.
    #[default]
    Unknown,
    /// Stay on the road.
    Straight,
    /// Left, about 90 degrees.
    Left,
    /// Right, about 90 degrees.
    Right,
    /// A slight left onto another road.
    SlightLeft,
    /// A slight right onto another road.
    SlightRight,
    /// A sharp left.
    SharpLeft,
    /// A sharp right.
    SharpRight,
    /// Turn around.
    UTurn,
    /// Leave the highway on the left.
    ExitLeft,
    /// Leave the highway on the right.
    ExitRight,
    /// Through a roundabout.
    Roundabout {
        /// Which exit to take, from 1; 0 when it is not known.
        exit: u8,
    },
    /// The destination.
    Arrive,
}

/// One turn of the route.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Turn {
    /// What to do.
    pub kind: TurnKind,
    /// The road after the turn.
    pub road: Option<String>,
    /// Length of the stretch that ends at this turn, metres. It stays the same
    /// while the car drives; [`Guidance::metres_to_turn`] counts down.
    pub metres: Option<u32>,
}

/// How the route stands. No route at all is no [`Guidance`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuidanceState {
    /// The turns are valid.
    #[default]
    Active,
    /// At the destination.
    Arrived,
    /// The route is being loaded.
    Loading,
    /// The app does not know where the car is.
    Locating,
    /// The app looks for a new route.
    Rerouting,
}

/// The next turns, for the car's own displays. A field that is not known is
/// `None`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Guidance {
    /// How the route stands.
    pub state: GuidanceState,
    /// The app that says it. It may be another than the one in [`NavStatus`], which
    /// knows nothing of a route that was started by hand.
    pub app: Option<NavApp>,
    /// The road the car is on.
    pub road: Option<String>,
    /// Name of the destination.
    pub destination: Option<String>,
    /// The turns ahead, the next one first.
    pub turns: Vec<Turn>,
    /// Metres to the first of `turns`.
    pub metres_to_turn: Option<u32>,
    /// Metres to the destination.
    pub metres_left: Option<u32>,
    /// Seconds to the destination.
    pub seconds_left: Option<u64>,
    /// Time of arrival, seconds since the Unix epoch.
    pub arrival: Option<u64>,
}

impl Guidance {
    /// A reading is shown as it is for this long.
    pub const FRESH: Duration = Duration::from_secs(3);
    /// After [`FRESH`](Self::FRESH) the distance may be counted down for this
    /// much longer.
    pub const COUNT_DOWN: Duration = Duration::from_secs(5);
    /// The car has passed a turn when it drove this much further than the
    /// distance to it, metres.
    pub const PASSED_M: f64 = 15.0;

    /// What may still be shown of a reading of this `age`. `driven_m` is the
    /// way since the reading by the wheel speed; without it nothing is shown
    /// once the reading is no longer fresh. After the turn nothing is shown.
    pub fn counted_down(&self, age: Duration, driven_m: Option<f64>) -> Option<Self> {
        let driven = driven_m.filter(|m| m.is_finite() && *m >= 0.0);
        let passed = driven
            .zip(self.metres_to_turn)
            .is_some_and(|(driven, turn)| driven > f64::from(turn) + Self::PASSED_M);
        if passed || age > Self::FRESH + Self::COUNT_DOWN {
            return None;
        }
        if age <= Self::FRESH {
            return Some(self.clone());
        }
        let driven = driven? as u32;
        let less = |metres: Option<u32>| metres.map(|m| m.saturating_sub(driven));
        Some(Self {
            metres_to_turn: less(self.metres_to_turn),
            metres_left: less(self.metres_left),
            ..self.clone()
        })
    }
}

/// Navigation status for the shell, the HTTP API and the assistant.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NavStatus {
    /// The Android container is up and the apps can be started.
    pub ready: bool,
    /// The app in use.
    pub app: Option<NavApp>,
    /// Guidance is believed to be active.
    pub navigating: bool,
    /// The active destination.
    pub destination: Option<Destination>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_and_bearing() {
        let austin = GeoPoint::new(30.2672, -97.7431);
        let dallas = GeoPoint::new(32.7767, -96.7970);
        let d = austin.distance_m(&dallas);
        assert!((d - 293_000.0).abs() < 3_000.0, "{d}");
        let b = austin.bearing_deg(&dallas);
        assert!((b - 17.5).abs() < 2.0, "{b}");
        assert!(austin.distance_m(&austin) < 1e-6);
        assert_eq!(austin.to_uri_pair(), "30.267200,-97.743100");
    }

    #[test]
    fn an_old_reading_counts_down_for_a_while_and_then_goes() {
        let read = Guidance {
            metres_to_turn: Some(100),
            metres_left: Some(1_000),
            ..Guidance::default()
        };
        let at = |s: f64, driven| read.counted_down(Duration::from_secs_f64(s), driven);
        assert_eq!(at(3.0, Some(45.0)), Some(read.clone()));
        let later = at(4.0, Some(60.5)).unwrap();
        assert_eq!(later.metres_to_turn, Some(40));
        assert_eq!(later.metres_left, Some(940));
        assert_eq!(at(8.0, Some(115.0)).unwrap().metres_to_turn, Some(0));
        assert_eq!(at(8.1, Some(60.0)), None);
        // The turn is behind the car, also soon after the reading.
        assert_eq!(at(8.0, Some(116.0)), None);
        assert_eq!(at(1.5, Some(116.0)), None);
        // The way is not known without a speed.
        assert_eq!(at(3.1, None), None);
        assert_eq!(at(3.1, Some(f64::NAN)), None);
    }

    #[test]
    fn point_validity() {
        assert!(GeoPoint::new(30.0, -97.0).is_valid());
        assert!(!GeoPoint::new(0.0, 0.0).is_valid());
        assert!(!GeoPoint::new(90.5, 0.0).is_valid());
        assert!(!GeoPoint::new(f64::NAN, 0.0).is_valid());
    }

    #[test]
    fn nav_app_names() {
        assert_eq!(NavApp::parse_loose("Google Maps"), Some(NavApp::GoogleMaps));
        assert_eq!(NavApp::parse_loose("gmaps"), Some(NavApp::GoogleMaps));
        assert_eq!(NavApp::parse_loose("WAZE"), Some(NavApp::Waze));
        assert_eq!(NavApp::parse_loose("default"), None);
        let parsed: NavApp = serde_json::from_str(r#""gmaps""#).unwrap();
        assert_eq!(parsed, NavApp::GoogleMaps);
        assert_eq!(
            serde_json::to_string(&NavApp::GoogleMaps).unwrap(),
            r#""google_maps""#
        );
    }

    #[test]
    fn destination_invariant() {
        let ok = Destination::from_query("1600 Pennsylvania Ave", DestinationSource::Screen);
        assert!(ok.validate().is_ok());
        let mut empty = ok.clone();
        empty.query = Some("  ".into());
        assert!(empty.validate().is_err());
        let bad =
            Destination::from_coords("x", GeoPoint::new(123.0, 0.0), DestinationSource::Assistant);
        assert!(bad.validate().is_err());
        let json = serde_json::to_string(&ok).unwrap();
        assert_eq!(serde_json::from_str::<Destination>(&json).unwrap(), ok);
    }
}
