//! The words and names by which the driver knows Waze's elements.
//!
//! None of the defaults has been seen on the installed Waze; they come from
//! its help pages and from other projects. An override file corrects them
//! without a new build. It is TOML, one table per element:
//!
//! ```toml
//! # Only the lists given here are replaced; the rest keeps its default.
//! [map_report]
//! desc = ["Report an event"]
//! res = ["reportFab"]
//!
//! [go_now]
//! text = ["Go now", "Start"]
//! ```
//!
//! - `text`: the whole visible text, or the whole text for screen readers
//! - `desc`: the whole text for screen readers
//! - `res`: the resource name without the package; the first one found counts
//! - `words`: words that occur in a longer text; the last resort
//!
//! Upper and lower case do not matter, except in `res`. `[]` empties a list.
//! The element names are those in quotes in this file. Each list stands on one
//! line, in double quotes: that is all of TOML this file needs, and all that is
//! read. With any mistake in it the whole file is ignored.

use std::fmt;
use std::path::Path;

use carlink_core::fsutil;
use carlink_core::nav::ReportKind;

/// Longest entry, characters.
const MAX_ENTRY: usize = 80;

/// Most entries of one list.
const MAX_ENTRIES: usize = 24;

/// Largest override file, bytes.
const MAX_FILE: usize = 64 * 1024;

/// How one element is recognised.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Label {
    pub text: Vec<String>,
    pub desc: Vec<String>,
    pub res: Vec<String>,
    pub words: Vec<String>,
}

macro_rules! elements {
    ($($(#[$doc:meta])* $el:ident = $name:literal {
        $($list:ident: $entries:expr,)*
    })*) => {
        /// An element of Waze.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(super) enum El { $($(#[$doc])* $el,)* }

        impl El {
            pub const ALL: &[El] = &[$(El::$el,)*];

            /// Its name in the override file.
            pub const fn name(self) -> &'static str {
                match self { $(El::$el => $name,)* }
            }

            #[allow(clippy::needless_update)]
            fn default_label(self) -> Label {
                match self {
                    $(El::$el => Label {
                        $($list: folded(&$entries, stringify!($list)),)*
                        ..Label::default()
                    },)*
                }
            }
        }
    };
}

/// The entries of the list `key` in the form they are compared in.
fn folded<S: AsRef<str>>(entries: &[S], key: &str) -> Vec<String> {
    let entry = |e: &S| match key {
        "res" => e.as_ref().trim().to_owned(),
        _ => fold(e.as_ref()),
    };
    entries.iter().map(entry).collect()
}

elements! {
    /// The button on the map that opens the report menu.
    MapReport = "map_report" {
        desc: ["Report", "Report button", "Add a report"],
        res: ["mapReportButtonView", "mainReportButton"],
    }
    /// The heading of the report menu.
    ReportMenu = "report_menu" { text: ["What do you see?"], }
    /// The tiles of the report menu; also the heading of the second screen.
    Police = "police" { text: ["Police"], }
    Traffic = "traffic" { text: ["Traffic"], }
    Crash = "crash" { text: ["Crash"], }
    Hazard = "hazard" { text: ["Hazard"], }
    Closure = "closure" { text: ["Closure"], }
    BlockedLane = "blocked_lane" { text: ["Blocked lane"], }
    BadWeather = "bad_weather" { text: ["Bad weather"], }
    /// Choices of the second screen that belong to one kind only. They prove
    /// which kind is open and are never pressed.
    PoliceDetail = "police_detail" { text: ["Mobile camera", "Hidden"], }
    TrafficDetail = "traffic_detail" { text: ["Heavy", "Standstill"], }
    CrashDetail = "crash_detail" { text: ["Pile-up"], }
    HazardDetail = "hazard_detail" {
        text: ["Construction", "Car on shoulder", "Broken traffic light", "Pothole", "Object"],
    }
    ClosureDetail = "closure_detail" {}
    BlockedLaneDetail = "blocked_lane_detail" { text: ["Left lane", "Right lane", "Center lane"], }
    BadWeatherDetail = "bad_weather_detail" {
        text: ["Slippery road", "Flood", "Unplowed road", "Fog", "Icy road"],
    }
    /// Sends the report.
    SendReport = "send_report" { text: ["Report"], }
    /// Closes the second screen without a report.
    CancelReport = "cancel_report" { text: ["Cancel"], }
    /// Shown after a report went out.
    ReportThanks = "report_thanks" {
        res: ["alerterTitle"],
        words: ["thanks! you helped", "thanks for reporting", "report sent"],
    }
    /// Alerts of other drivers (`res`: how the names begin). Their buttons are
    /// public votes: everything in them is left alone.
    Alert = "alert" { res: ["genTakeOver"], }
    /// Closes a harmless tip or declines an offer.
    DismissTip = "dismiss_tip" {
        text: ["Got it", "Not now", "No thanks", "Maybe later", "Dismiss"],
    }
    /// With one of these on the screen no tip is closed.
    HandsOff = "hands_off" {
        words: [
            "agree", "accept", "consent", "terms", "privacy", "policy", "sign in", "log in",
            "sign up", "password", "allow", "permission", "subscribe", "buy", "pay", "purchase",
        ],
    }
    /// The trip bar; pressing it opens the trip panel.
    TripBar = "trip_bar" {
        res: ["lblArrivalTime", "lblTimeToDestination", "lblDistanceToDestination", "navBarEta"],
    }
    ArrivalTime = "arrival_time" { res: ["lblArrivalTime"], }
    TimeLeft = "time_left" { res: ["lblTimeToDestination", "navBarEta"], }
    DistanceLeft = "distance_left" { res: ["lblDistanceToDestination"], }
    /// The turn card.
    TurnDistance = "turn_distance" { res: ["navBarDistance"], }
    TurnStreet = "turn_street" { res: ["navBarStreetLine"], }
    TurnToward = "turn_toward" { res: ["navBarTowardStreetLine"], }
    /// Usually a picture without any words.
    TurnDirection = "turn_direction" { res: ["navBarDirection"], }
    /// Ends guidance, in the trip panel.
    StopGuidance = "stop_guidance" { text: ["Stop"], }
    /// In the trip panel and on the page of a place.
    AddStop = "add_stop" {
        text: ["Add a stop", "Add stop"],
        res: ["btnAddAStop", "addAStopWidget"],
    }
    /// The stop in the trip panel.
    StopRow = "stop_row" { res: ["andThenContainer"], }
    RemoveStop = "remove_stop" { text: ["Remove", "Remove stop"], }
    NewDrive = "new_drive" { text: ["New drive"], }
    Go = "go" { text: ["Go"], }
    GoNow = "go_now" { text: ["Go now"], }
    /// The text field of a search; without a name the only text field counts.
    SearchField = "search_field" {}
    /// Marks a paid search result, which is never chosen.
    Advert = "advert" { text: ["Ad"], words: ["sponsored", "promoted"], }
    AlternateRoutes = "alternate_routes" { text: ["Alternate routes", "Routes", "View routes"], }
    RouteList = "route_list" { text: ["Choose a route", "Select route"], }
    RouteVia = "route_via" { res: ["lblVia"], }
    RouteBadge = "route_badge" { text: ["Best", "Best route", "Fastest", "Shortest", "Eco"], }
    RouteToll = "route_toll" { words: ["toll", "tolls"], }
    RouteActive = "route_active" { text: ["Current route", "Your route"], }
    MainMenu = "main_menu" { text: ["Menu", "My Waze", "Main menu"], }
    Settings = "settings" { text: ["Settings"], }
    NavigationSettings = "navigation_settings" { text: ["Navigation"], }
    /// The page with the look of the map.
    MapDisplay = "map_display" { text: ["Map display", "Display & map", "Map and display"], }
    /// The switch that keeps north at the top.
    NorthUp = "north_up" {
        text: ["Keep map north up", "Keep north up", "Lock north up", "Lock north-up mode"],
    }
    /// On the map while it was moved away from the car.
    Recenter = "recenter" { text: ["Re-center", "Recenter", "Re-centre", "Recentre"], }
    AvoidTolls = "avoid_tolls" { text: ["Avoid toll roads", "Avoid tolls"], }
    AvoidHighways = "avoid_highways" { text: ["Avoid freeways", "Avoid highways"], }
    AvoidFerries = "avoid_ferries" { text: ["Avoid ferries"], }
    /// The words of a switch that does not say its state otherwise.
    SwitchOn = "switch_on" { text: ["On"], }
    SwitchOff = "switch_off" { text: ["Off"], }
}

impl El {
    pub const KINDS: [El; 7] = [
        El::Police,
        El::Traffic,
        El::Crash,
        El::Hazard,
        El::Closure,
        El::BlockedLane,
        El::BadWeather,
    ];

    /// The settings that are switches.
    pub const SWITCHES: [El; 4] = [
        El::AvoidTolls,
        El::AvoidHighways,
        El::AvoidFerries,
        El::NorthUp,
    ];

    /// The tile of a report.
    pub const fn kind(kind: ReportKind) -> El {
        match kind {
            ReportKind::Police => El::Police,
            ReportKind::Traffic => El::Traffic,
            ReportKind::Crash => El::Crash,
            ReportKind::Hazard => El::Hazard,
            ReportKind::Closure => El::Closure,
            ReportKind::BlockedLane => El::BlockedLane,
            ReportKind::BadWeather => El::BadWeather,
        }
    }

    /// The choices that only this tile leads to.
    pub const fn detail(self) -> Option<El> {
        Some(match self {
            El::Police => El::PoliceDetail,
            El::Traffic => El::TrafficDetail,
            El::Crash => El::CrashDetail,
            El::Hazard => El::HazardDetail,
            El::Closure => El::ClosureDetail,
            El::BlockedLane => El::BlockedLaneDetail,
            El::BadWeather => El::BadWeatherDetail,
            _ => return None,
        })
    }

    /// The driver may press it.
    pub const fn is_button(self) -> bool {
        matches!(
            self,
            El::MapReport
                | El::Police
                | El::Traffic
                | El::Crash
                | El::Hazard
                | El::Closure
                | El::BlockedLane
                | El::BadWeather
                | El::SendReport
                | El::CancelReport
                | El::DismissTip
                | El::TripBar
                | El::StopGuidance
                | El::AddStop
                | El::StopRow
                | El::RemoveStop
                | El::NewDrive
                | El::Go
                | El::GoNow
                | El::AlternateRoutes
                | El::MainMenu
                | El::Settings
                | El::NavigationSettings
                | El::MapDisplay
                | El::Recenter
        )
    }

    /// Its text may end with a countdown: "Report (4)".
    pub const fn counts_down(self) -> bool {
        matches!(self, El::SendReport | El::Go | El::GoNow)
    }
}

/// How all elements are recognised.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Labels(Vec<Label>);

impl fmt::Debug for Labels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Labels({})", self.0.len())
    }
}

impl Default for Labels {
    fn default() -> Self {
        Self(El::ALL.iter().map(|el| el.default_label()).collect())
    }
}

impl Labels {
    pub fn get(&self, el: El) -> &Label {
        // `ALL` lists the elements in the order of the enum.
        &self.0[el as usize]
    }

    /// The defaults with the corrections of `file`. A missing file is normal;
    /// a bad one is ignored with a warning.
    pub fn load(file: Option<&Path>) -> Self {
        let Some(path) = file else {
            return Self::default();
        };
        let bytes = match fsutil::read_optional(path) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Self::default(),
            Err(e) => {
                tracing::warn!(error = %e, "the Waze label file cannot be read; using the defaults");
                return Self::default();
            }
        };
        let text = std::str::from_utf8(&bytes).map_err(|_| "it is not UTF-8".to_owned());
        text.and_then(Self::with_overrides).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "the Waze label file is not valid; using the defaults");
            Self::default()
        })
    }

    /// The error names a line, never its content.
    pub fn with_overrides(text: &str) -> Result<Self, String> {
        if text.len() > MAX_FILE {
            return Err("it is too large".into());
        }
        let mut labels = Self::default();
        let mut current: Option<El> = None;
        // Tables have the key "".
        let mut seen: Vec<(El, &str)> = Vec::new();
        for (number, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            let bad = |what: &str| format!("line {}: {what}", number + 1);
            let line = line.trim();
            if is_comment(line) {
                continue;
            }
            let (el, key) = if let Some(rest) = line.strip_prefix('[') {
                let (name, after) = rest.split_once(']').ok_or_else(|| bad("no closing ]"))?;
                if !is_comment(after) {
                    return Err(bad("something follows the ]"));
                }
                let el = El::ALL.iter().find(|el| el.name() == name.trim());
                let el = *el.ok_or_else(|| bad("no such element"))?;
                current = Some(el);
                (el, "")
            } else {
                let (key, value) = line.split_once('=').ok_or_else(|| bad("no = in it"))?;
                let el = current.ok_or_else(|| bad("no [element] before it"))?;
                let key = key.trim();
                let label = &mut labels.0[el as usize];
                let list = match key {
                    "text" => &mut label.text,
                    "desc" => &mut label.desc,
                    "res" => &mut label.res,
                    "words" => &mut label.words,
                    _ => return Err(bad("not text, desc, res or words")),
                };
                let entries = entries(value).ok_or_else(|| bad("not a list of texts"))?;
                *list = folded(&entries, key);
                (el, key)
            };
            if seen.contains(&(el, key)) {
                return Err(bad("this is there twice"));
            }
            seen.push((el, key));
        }
        Ok(labels)
    }
}

fn is_comment(line: &str) -> bool {
    let line = line.trim();
    line.is_empty() || line.starts_with('#')
}

/// `["a", "b"] # comment`. Such a list reads the same in TOML and in JSON.
fn entries(value: &str) -> Option<Vec<String>> {
    let mut stream = serde_json::Deserializer::from_str(value).into_iter::<Vec<String>>();
    let entries = stream.next()?.ok()?;
    let usable = |e: &String| {
        !fold(e).is_empty() && e.chars().count() <= MAX_ENTRY && !e.chars().any(char::is_control)
    };
    let usable = entries.len() <= MAX_ENTRIES && entries.iter().all(usable);
    (usable && is_comment(value.get(stream.byte_offset()..)?)).then_some(entries)
}

/// The form in which texts are compared: lower case, single spaces, plain
/// apostrophes, no dots or colons at the end.
pub(super) fn fold(text: &str) -> String {
    let text = text.replace(['\u{2019}', '\u{2018}'], "'").to_lowercase();
    let words: Vec<&str> = text.split_whitespace().collect();
    let joined = words.join(" ");
    let end = ['.', '\u{2026}', ':', ' '];
    joined.trim_end_matches(end).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_element_finds_its_own_label() {
        let mut names: Vec<&str> = El::ALL.iter().map(|el| el.name()).collect();
        for (i, el) in El::ALL.iter().enumerate() {
            assert_eq!(*el as usize, i);
        }
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), El::ALL.len());
    }

    #[test]
    fn an_override_replaces_only_what_it_gives() {
        let labels = Labels::with_overrides(
            "# corrected\n[go_now] # button\ntext = [\"Start  Drive\", \"GO\"] # two\nres = []\n\n\
             [map_report]\nres = [\"reportFab\"]\n",
        )
        .unwrap();
        assert_eq!(labels.get(El::GoNow).text, ["start drive", "go"]);
        assert_eq!(labels.get(El::MapReport).res, ["reportFab"]);
        assert_eq!(labels.get(El::MapReport).desc[0], "report");
        assert_eq!(labels.get(El::Go), Labels::default().get(El::Go));
    }

    #[test]
    fn mistakes_are_refused_without_repeating_the_text() {
        for bad in [
            "[no_such_element]\n",
            "text = [\"a\"]\n",
            "[go]\ntext = \"secret\"\n",
            "[go]\ntext = [\"\"]\n",
            "[go]\ntext = [\"secret\"\n",
            "[go]\ntext = [\"secret\"] secret\n",
            "[go]\nlabel = [\"secret\"]\n",
            "[go]\ntext = [\"a\"]\ntext = [\"b\"]\n",
            "[go]\n[go]\n",
            "[go\n",
            "secret\n",
        ] {
            let error = Labels::with_overrides(bad).unwrap_err();
            assert!(!error.contains("secret"), "{error}");
        }
    }

    #[test]
    fn a_bad_or_missing_file_leaves_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("waze-labels.toml");
        assert_eq!(Labels::load(Some(&path)), Labels::default());
        std::fs::write(&path, "[go]\ntext = [").unwrap();
        assert_eq!(Labels::load(Some(&path)), Labels::default());
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        assert_eq!(Labels::load(Some(&path)), Labels::default());
        std::fs::write(&path, "[go]\ntext = [\"Los\"]").unwrap();
        assert_eq!(Labels::load(Some(&path)).get(El::Go).text, ["los"]);
    }
}
