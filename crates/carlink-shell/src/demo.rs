//! A fake daemon for `--demo`: answers the shell's commands with canned,
//! plausible data and moves the state along on a one-second tick, so every screen
//! can be tried on Windows without a Pi or a car.
//!
//! It is pure: [`FakeDaemon::handle`] and [`FakeDaemon::tick`] only queue
//! [`ShellEvent`]s, which the UI drains with [`FakeDaemon::pop_event`]. The data is
//! invented; nothing here reflects a real account, place or phone.

use std::collections::VecDeque;
use std::sync::Arc;

use carlink_core::apps::SeekTo;
use carlink_core::apps::{CallStatus, MediaSource, MusicKind};
use carlink_core::ipc::DictationCommand;
use carlink_core::ipc::{
    CallCommand, DestinationInput, MusicCommand, PairingCommand, SpotifyCommand, VideoCommand,
};
use carlink_core::ipc::{PairedDevice, PairingState, SettingsSnapshot};
use carlink_core::media::DisplayInfo;
use carlink_core::nav::{Guidance, GuidanceState, NavAction, Turn, TurnKind};
use carlink_core::routine::{PlaceCard, PlaceKind, RoutineCommand, Suggested, UsualPlace};
use carlink_core::vehicle::{
    CarInfo, DataSource, FixQuality, Gear, GeoFix, MotionState, Sourced, VehicleState,
};
use carlink_core::wifi::{
    WifiCommand, WifiLock, WifiNetwork, WifiPassword, WifiState, WifiTrouble,
};
use carlink_core::{
    AppId, AppInfo, AssistantPhase, AssistantSpend, AssistantUiState, CallKind, CallRecord,
    CallState, Contact, ContactsRead, Destination, DestinationSource, DishContact, DishState,
    GeoPoint, LinkPhase, LinkStatus, MusicItem, MusicPage, MusicSection, NavApp, NavDelivery,
    NavOutcome, NavStatus, NowPlaying, PhoneLists, PhoneNumber, Place, PlaceSuggestion,
    ServiceError, ShellCommand, ShellEvent, SignInState, SpotifyAccount, SpotifyStatus, Stamp,
    StarlinkStatus, ToastLevel, VideoItem, VideoStatus, VideoTarget, WaitingCall,
};
use carlink_core::{DictationPhase, DictationState};

/// Ticks (seconds) after which the demo rings with an incoming call.
const INCOMING_CALL_TICK: u64 = 15;
/// Tick at which a phone "sends" a destination.
const ARRIVAL_TICK: u64 = 25;
/// Seconds into the first connected call at which a second one rings.
const WAITING_CALL_AFTER_S: u8 = 8;
/// The phone's signal while the demo car is parked. On the way the phone does not
/// tell it.
const SIGNAL: u8 = 4;
/// Seconds a demo sign-in page stays open before it "succeeds".
const SIGN_IN_S: u8 = 4;

/// Canned places used by autocomplete.
const PLACES: &[(&str, &str, f64, f64)] = &[
    ("Main Street Coffee", "100 Main St", 30.2672, -97.7431),
    ("Lakeside Park", "Lake Road", 30.2600, -97.7500),
    ("Riverside Diner", "12 River Rd", 30.2700, -97.7300),
    ("Airport Parking", "Terminal Drive", 30.1975, -97.6664),
    ("Green Valley Fuel", "Highway 71 exit 4", 30.2100, -97.8000),
];

/// A petrol station of the demo. Distances in metres.
struct Station {
    name: &'static str,
    brand: &'static str,
    address: &'static str,
    at: (f64, f64),
    distance_m: f64,
    detour_m: f64,
    open: bool,
}

/// Canned petrol stations, the nearest first.
const STATIONS: &[Station] = &[
    Station {
        name: "Lakeside Fuel",
        brand: "Lakeside",
        address: "210 Lake Road",
        at: (30.2611, -97.7489),
        distance_m: 640.0,
        detour_m: 90.0,
        open: true,
    },
    Station {
        name: "Green Valley Fuel",
        brand: "Green Valley",
        address: "Highway 71 exit 4",
        at: (30.2100, -97.8000),
        distance_m: 3_900.0,
        detour_m: 450.0,
        open: true,
    },
    Station {
        name: "Hill Country Travel Center and Truck Stop at Cedar Crossing",
        brand: "Hill Country",
        address: "14800 Old Fredericksburg Highway, Frontage Road North",
        at: (30.2350, -97.8900),
        distance_m: 17_300.0,
        detour_m: 2_100.0,
        open: true,
    },
    Station {
        name: "Riverside Gas",
        brand: "Riverside",
        address: "88 River Rd",
        at: (30.2700, -97.4300),
        distance_m: 31_600.0,
        detour_m: 5_400.0,
        open: false,
    },
];

/// Canned music.
const TRACKS: &[(&str, &str)] = &[
    ("Open Road", "Demo Artist"),
    ("Long Drive Home", "Demo Artist"),
    ("Morning Radio", "Sample Band"),
    (
        "The Long Way Home Through the Hill Country (Live at the Lake)",
        "Sample Band and the Travelling Example Orchestra",
    ),
];

/// Canned contacts.
const CONTACTS: &[(&str, &str)] = &[
    ("Alex Demo", "+15125550123"),
    ("Sam Sample", "+15125550199"),
    ("Office", "+15125550100"),
    ("Maximiliana Exampleton-Featherstonehaugh", "+15125550142"),
];

/// Contacts after them: each of these first names with each of these last names.
const FIRST_NAMES: [&str; 20] = [
    "Ada", "Bruno", "Carla", "Dario", "Elin", "Farid", "Greta", "Hugo", "Ines", "Jonas", "Kira",
    "Leo", "Mila", "Nadia", "Otto", "Petra", "Quinn", "Rosa", "Tomas", "Vera",
];
const LAST_NAMES: [&str; 2] = ["Example", "Sample"];

/// The favourites of the made-up iPhone, and what they are called there.
const FAVOURITES: &[(&str, &str, &str)] = &[
    ("Alex Demo", "mobile", "+15125550123"),
    ("Mom", "home", "+15125550111"),
    ("Sam Sample", "mobile", "+15125550199"),
    ("Office", "work", "+15125550100"),
    (
        "Maximiliana Exampleton-Featherstonehaugh",
        "mobile",
        "+15125550142",
    ),
];

/// Its history: who, how many minutes ago, and which way.
const HISTORY: &[(Option<&str>, Option<&str>, u64, CallKind)] = &[
    (Some("Mom"), Some("+15125550111"), 24, CallKind::Missed),
    (
        Some("Alex Demo"),
        Some("+15125550123"),
        95,
        CallKind::Outgoing,
    ),
    (None, Some("+15125550177"), 170, CallKind::Incoming),
    (
        Some("Office"),
        Some("+15125550100"),
        1_300,
        CallKind::Outgoing,
    ),
    (
        Some("Sam Sample"),
        Some("+15125550199"),
        1_420,
        CallKind::Incoming,
    ),
    (None, None, 1_530, CallKind::Missed),
    (
        Some("Alex Demo"),
        Some("+15125550123"),
        2_900,
        CallKind::Incoming,
    ),
    (Some("Mom"), Some("+15125550111"), 4_400, CallKind::Outgoing),
    (
        Some("Office"),
        Some("+15125550100"),
        5_900,
        CallKind::Incoming,
    ),
    (
        Some("Sam Sample"),
        Some("+15125550199"),
        7_300,
        CallKind::Missed,
    ),
    (None, Some("+15125550178"), 8_800, CallKind::Outgoing),
    (
        Some("Alex Demo"),
        Some("+15125550123"),
        10_300,
        CallKind::Incoming,
    ),
    (
        Some("Mom"),
        Some("+15125550111"),
        11_700,
        CallKind::Incoming,
    ),
    (
        Some("Office"),
        Some("+15125550100"),
        13_200,
        CallKind::Outgoing,
    ),
];

/// The lists as the phone sends them.
fn phone_lists(unix_ms: u64) -> PhoneLists {
    let favourite = |(name, label, number): &(&str, &str, &str)| Contact {
        name: (*name).into(),
        numbers: vec![PhoneNumber {
            label: (*label).into(),
            number: (*number).into(),
        }],
        address: None,
    };
    let call =
        |(name, number, min, kind): &(Option<&str>, Option<&str>, u64, CallKind)| CallRecord {
            name: name.map(str::to_owned),
            number: number.map(str::to_owned),
            kind: *kind,
            at_clock_ms: Some(unix_ms.saturating_sub(min * 60_000)),
            at_utc: true,
        };
    PhoneLists {
        favourites: FAVOURITES.iter().map(favourite).collect(),
        favourites_read: ContactsRead::Read,
        calls: HISTORY.iter().map(call).collect(),
        calls_read: ContactsRead::Read,
        ..PhoneLists::default()
    }
}

/// Canned video results.
const VIDEOS: &[(&str, &str, u32)] = &[
    ("Scenic mountain drive", "Road Trips", 612),
    ("Best coffee shops in town", "Local Eats", 845),
    ("Bronco off-road basics", "Trail Notes", 1530),
    ("Relaxing lake sounds", "Calm Water", 3600),
];

/// Made-up networks: the name, how strong, what it asks for, and whether it is known.
const WIFI: &[(&str, u8, WifiLock, bool)] = &[
    ("demo network", 3, WifiLock::Password, true),
    ("Demo Phone", 2, WifiLock::Password, true),
    ("Cabin by the Lake", 0, WifiLock::Password, true),
    ("Blue Door", 3, WifiLock::Password, false),
    ("Coffee Place", 2, WifiLock::Open, false),
    ("Office", 1, WifiLock::Unsupported, false),
];
/// How long joining one takes, s.
const WIFI_JOIN_S: u8 = 3;

fn demo_wifi() -> WifiState {
    let network = |(name, bars, lock, known): &(&str, u8, WifiLock, bool)| WifiNetwork {
        name: (*name).to_owned(),
        bars: *bars,
        lock: *lock,
        known: *known,
        hidden: false,
    };
    WifiState {
        available: true,
        on: true,
        joined: Some(WIFI[0].0.to_owned()),
        online: Some(true),
        networks: WIFI.iter().map(network).collect(),
        looked: true,
        ..WifiState::default()
    }
}

/// The fake daemon.
#[derive(Debug)]
pub struct FakeDaemon {
    out: VecDeque<ShellEvent>,
    display: DisplayInfo,
    settings: SettingsSnapshot,
    pairing: PairingState,
    /// How often a code was asked for: every link is another one.
    pairings: u32,
    recents: Vec<Destination>,
    track: usize,
    playing: bool,
    position_ms: u64,
    volume: u8,
    liked: bool,
    shuffle: bool,
    repeat: carlink_core::RepeatMode,
    video: VideoStatus,
    video_index: usize,
    call: CallState,
    call_ticks_left: u8,
    /// Seconds the first call has been connected; `None` once the second one rang.
    waiting_in: Option<u8>,
    spotify: SpotifyStatus,
    places: Vec<UsualPlace>,
    wifi: WifiState,
    /// The network that is being joined, with its password, and the seconds left.
    wifi_join: Option<(WifiNetwork, Option<WifiPassword>, u8)>,
    /// The sign-in whose page is open, and the seconds left.
    sign_in: Option<(SpotifyAccount, u8)>,
    /// The sign-in page is in front.
    browser_front: bool,
    assistant_step: u8,
    assistant_active: bool,
    nav_app: NavApp,
    navigating: bool,
    /// The microphone button is listening.
    dictating: bool,
    tick_no: u64,
    arrival_sent: bool,
    incoming_sent: bool,
    unix_ms: u64,
}

/// Puts a setting's new value in place. `false` when it has the wrong type.
fn put<T: serde::de::DeserializeOwned>(slot: &mut T, value: &serde_json::Value) -> bool {
    match serde_json::from_value(value.clone()) {
        Ok(new) => {
            *slot = new;
            true
        }
        Err(_) => false,
    }
}

/// The two sizes in which the demo car shows our screen.
const CAR_SIZES: [(u32, u32); 2] = [(1334, 882), (1920, 882)];

fn other_size(display: &DisplayInfo) -> Option<(u32, u32)> {
    let size = (display.width_px, display.height_px);
    CAR_SIZES
        .contains(&size)
        .then(|| CAR_SIZES.into_iter().find(|s| *s != size))?
}

/// `display` with the way to the other size, when it has one of the two.
fn with_other_size(display: DisplayInfo) -> DisplayInfo {
    let other = other_size(&display);
    let place = other.and_then(|size| CAR_SIZES.iter().position(|s| *s == size));
    DisplayInfo {
        largest: other.map(|_| CAR_SIZES[1]).or(display.largest),
        other_area: place
            .and_then(|i| u8::try_from(i).ok())
            .or(display.other_area),
        ..display
    }
}

/// Usual places that somebody could have after some weeks.
pub fn places() -> Vec<UsualPlace> {
    let place = |id: u32, name: &str, visits: u32, far_m: u32| UsualPlace {
        id,
        name: name.to_owned(),
        visits,
        far_m: Some(far_m),
        ..UsualPlace::default()
    };
    vec![
        UsualPlace {
            kind: Some(PlaceKind::Home),
            ..place(1, "Home", 41, 300)
        },
        UsualPlace {
            guess: Some(PlaceKind::Work),
            ..place(2, "", 19, 13_100)
        },
        place(3, "Lakeside Gym", 8, 6_400),
        place(4, "Example Market", 6, 2_900),
        place(5, "", 3, 21_700),
        UsualPlace {
            hidden: true,
            ..place(6, "Sample Street", 3, 9_800)
        },
    ]
}

/// The card over the map for a morning with them.
pub fn place_card() -> PlaceCard {
    let place = |place: u32, name: &str, far_m: u32| Suggested {
        place,
        name: name.to_owned(),
        guess: None,
        far_m: Some(far_m),
    };
    PlaceCard {
        id: 1,
        first: Suggested {
            guess: Some(PlaceKind::Work),
            ..place(2, "Work", 13_100)
        },
        others: vec![
            place(3, "Lakeside Gym", 6_400),
            place(4, "Example Market", 2_900),
        ],
        on_the_way: false,
        timeout_s: 20,
    }
}

/// What the daemon can say of the next turn, for the demo and for pictures: `turn`,
/// `maps` (as Google Maps tells it), `unknown`, `no-distance`, `rest`, `long`,
/// `roundabout`, `enter` (one without a number), `time` and `clock` (only what is
/// left of the drive), `exit`, `arrive`, `arrived`, `rerouting`. The roads do not exist.
pub fn turn(name: &str) -> Option<Guidance> {
    let next = |kind, road: &str, metres| Guidance {
        app: Some(NavApp::Waze),
        turns: vec![Turn {
            kind,
            road: Some(road.into()),
            metres: None,
        }],
        metres_to_turn: metres,
        metres_left: Some(19_300),
        seconds_left: Some(18 * 60),
        ..Guidance::default()
    };
    let state = |state| Guidance {
        state,
        ..Guidance::default()
    };
    Some(match name {
        "turn" => {
            let mut now = next(TurnKind::Right, "Demo Street", Some(152));
            now.turns.push(Turn {
                road: Some("Sample Avenue".into()),
                ..Turn::default()
            });
            now
        }
        "maps" => Guidance {
            app: Some(NavApp::GoogleMaps),
            // Noon of a day in 2025, in New York.
            arrival: Some(1_750_003_200),
            ..next(TurnKind::Left, "toward Demo Street", Some(640))
        },
        "unknown" => next(TurnKind::Unknown, "Demo Street", Some(152)),
        "no-distance" => next(TurnKind::Right, "Demo Street", None),
        "rest" => Guidance {
            turns: Vec::new(),
            metres_to_turn: None,
            ..next(TurnKind::Unknown, "", None)
        },
        "long" => next(
            TurnKind::SlightLeft,
            "North Demonstration Boulevard of the Long Names / Sample State Highway 1234 East",
            Some(1_126),
        ),
        "roundabout" => next(TurnKind::Roundabout { exit: 2 }, "Demo Circle", Some(290)),
        "enter" => next(TurnKind::Roundabout { exit: 0 }, "Demo Circle", Some(290)),
        "time" => Guidance {
            seconds_left: Some(4_800),
            ..Guidance::default()
        },
        "clock" => Guidance {
            // 12:45 PM in New York.
            arrival: Some(1_750_005_900),
            ..Guidance::default()
        },
        "exit" => next(TurnKind::ExitRight, "Exit 12: Demo Road", Some(1_610)),
        "arrive" => next(TurnKind::Arrive, "Demo Street", Some(60)),
        "arrived" => state(GuidanceState::Arrived),
        "rerouting" => state(GuidanceState::Rerouting),
        _ => return None,
    })
}

impl FakeDaemon {
    /// A daemon reporting `display` to the car, with `unix_ms` as its clock.
    pub fn new(display: DisplayInfo, unix_ms: u64) -> Self {
        let display = with_other_size(display);
        let mut daemon = Self {
            out: VecDeque::new(),
            display,
            settings: SettingsSnapshot {
                default_nav_app: NavApp::Waze,
                allow_video_in_motion: true,
                allow_keyboard_in_motion: true,
                bluetooth: true,
                phone_auto_connect: true,
                phone_audio: true,
                phone_to_spotify: true,
                imperial_units: true,
                assistant_enabled: true,
                openai_key: Some("not used in demo mode".into()),
                assistant_spend: Some(AssistantSpend {
                    today_usd: 0.35,
                    month_usd: 4.1,
                    daily_budget_usd: 2.0,
                }),
                spotify_account: None,
                wifi_ssid: Some("demo network".into()),
                online: Some(true),
                clock_unsure: false,
                version: env!("CARGO_PKG_VERSION").into(),
                pick_up: true,
                play_at_start: true,
                shorts_autoplay: false,
                suggest_places: true,
                look_up_streets: false,
                look: Default::default(),
                map_scale_pct: Some(70),
            },
            places: places(),
            pairing: PairingState::default(),
            pairings: 0,
            recents: vec![Destination::from_coords(
                "Lakeside Park",
                GeoPoint::new(30.2600, -97.7500),
                DestinationSource::Favourite,
            )],
            track: 0,
            playing: false,
            position_ms: 42_000,
            volume: 40,
            liked: false,
            shuffle: false,
            repeat: carlink_core::RepeatMode::Off,
            video: VideoStatus::default(),
            video_index: 0,
            call: CallState {
                phone_connected: true,
                phone_name: Some("Demo iPhone".into()),
                signal: Some(SIGNAL),
                battery: Some(3),
                contacts: ContactsRead::Read,
                contacts_at_unix_ms: Some(crate::app::unix_ms()),
                can_add: true,
                ..CallState::default()
            },
            call_ticks_left: 0,
            waiting_in: Some(WAITING_CALL_AFTER_S),
            spotify: SpotifyStatus {
                web_api: SignInState::SignedOut,
                connect_device: SignInState::SignedOut,
                detail: None,
            },
            wifi: demo_wifi(),
            wifi_join: None,
            sign_in: None,
            browser_front: false,
            assistant_step: 0,
            assistant_active: false,
            nav_app: NavApp::Waze,
            navigating: false,
            dictating: false,
            tick_no: 0,
            arrival_sent: false,
            incoming_sent: false,
            unix_ms,
        };
        daemon.pairing.bluetooth_devices = vec![("00:11:22:33:44:55".into(), "Demo iPhone".into())];
        daemon.pairing.http_devices = vec![PairedDevice {
            device_id: "demo-1".into(),
            name: "Demo phone".into(),
            created_unix_ms: unix_ms,
            last_used_unix_ms: None,
        }];
        daemon.push(ShellEvent::Hello {
            version: carlink_core::ipc::IPC_VERSION,
        });
        daemon.push(ShellEvent::Link(LinkStatus {
            phase: LinkPhase::Streaming,
            detail: Some("demo: no car attached".into()),
            attempt: 1,
        }));
        daemon.push(ShellEvent::Display { display });
        daemon.push(ShellEvent::NightMode { night: false });
        daemon.push(ShellEvent::Gates {
            keyboard_allowed: true,
            video_allowed: true,
        });
        daemon.push(ShellEvent::Apps { apps: demo_apps() });
        daemon.push(ShellEvent::Foreground { app: AppId::Home });
        daemon.push(ShellEvent::Settings(daemon.settings.clone()));
        daemon.push(ShellEvent::Starlink(demo_dish()));
        daemon.push(ShellEvent::Wifi(daemon.wifi.clone()));
        daemon.push(ShellEvent::Spotify(daemon.spotify.clone()));
        daemon.push(ShellEvent::Pairing(daemon.pairing.clone()));
        daemon.push(ShellEvent::Recents {
            items: daemon.recents.clone(),
        });
        daemon.push(ShellEvent::Call(daemon.call.clone()));
        daemon.push(ShellEvent::PhoneLists(phone_lists(unix_ms)));
        daemon.push(ShellEvent::Assistant(AssistantUiState::default()));
        daemon.push(ShellEvent::Nav(NavStatus {
            ready: true,
            app: None,
            navigating: false,
            destination: None,
        }));
        daemon.push_now_playing();
        daemon.push(ShellEvent::Vehicle {
            state: Box::new(vehicle_state(0, unix_ms)),
            motion: MotionState::Parked,
        });
        daemon
    }

    fn push_turn(&mut self) {
        let guidance = self.navigating.then(|| {
            let mut now = turn("turn").unwrap_or_default();
            now.app = Some(self.nav_app);
            // Some way each second, and then the same turn again.
            let gone = (self.tick_no % 40) as u32 * 14;
            now.metres_to_turn = now.metres_to_turn.map(|m| (m + 400).saturating_sub(gone));
            now
        });
        self.push(ShellEvent::Turns { guidance });
    }

    /// The next queued event, if any.
    pub fn pop_event(&mut self) -> Option<ShellEvent> {
        self.out.pop_front()
    }

    /// Number of events waiting.
    pub fn pending(&self) -> usize {
        self.out.len()
    }

    fn push(&mut self, event: ShellEvent) {
        self.out.push_back(event);
    }

    fn push_now_playing(&mut self) {
        let now = self.now_playing();
        self.push(ShellEvent::NowPlaying { now: Some(now) });
    }

    fn now_playing(&self) -> NowPlaying {
        let (title, artist) = TRACKS[self.track % TRACKS.len()];
        NowPlaying {
            source: MediaSource::Spotify,
            title: title.into(),
            artist: Some(artist.into()),
            album: Some("Demo Album".into()),
            uri: Some(format!("spotify:track:demo{}", self.track)),
            artist_uri: Some("spotify:artist:demo".into()),
            album_uri: Some("spotify:album:demo".into()),
            shuffle: Some(self.shuffle),
            repeat: Some(self.repeat),
            context_title: Some("Liked Songs".into()),
            context_uri: Some(MusicPage::LIKED.into()),
            image_url: Some(format!("demo:{}", self.track % TRACKS.len())),
            duration_ms: Some(215_000),
            position_ms: Some(self.position_ms),
            playing: self.playing,
            device: None,
            volume_pct: Some(self.volume),
            liked: Some(self.liked),
            updated_unix_ms: self.unix_ms,
        }
    }

    fn routine_cmd(&mut self, cmd: RoutineCommand) {
        let find = |places: &mut Vec<UsualPlace>, id: u32| places.iter().position(|p| p.id == id);
        match cmd {
            RoutineCommand::Go { .. } | RoutineCommand::Close { .. } => {
                return self.push(ShellEvent::PlaceCard { card: None });
            }
            RoutineCommand::List => {}
            RoutineCommand::DeleteAll => self.places.clear(),
            RoutineCommand::Delete { place } => self.places.retain(|p| p.id != place),
            RoutineCommand::SetKind { place, kind } => {
                if let Some(i) = find(&mut self.places, place) {
                    let name = kind.map_or(String::new(), |kind| kind.name().to_owned());
                    let place = &mut self.places[i];
                    (place.kind, place.guess, place.name) = (kind, None, name);
                }
            }
            RoutineCommand::Rename { place, name } => {
                if let Some(i) = find(&mut self.places, place) {
                    self.places[i].name = name;
                    self.places[i].guess = None;
                }
            }
            RoutineCommand::Hide { place, hidden } => {
                if let Some(i) = find(&mut self.places, place) {
                    self.places[i].hidden = hidden;
                }
            }
        }
        self.push(ShellEvent::UsualPlaces {
            items: self.places.clone(),
        });
    }

    /// Answers one command from the shell.
    pub fn handle(&mut self, cmd: ShellCommand) {
        match cmd {
            ShellCommand::Hello { .. }
            | ShellCommand::ScreenChanged { .. }
            | ShellCommand::TypeText { .. } => {}
            ShellCommand::Zoom { percent } => {
                self.settings.look.app_size_pct = percent;
                self.push(ShellEvent::Settings(self.settings.clone()));
            }
            ShellCommand::SwitchScreenSize => self.switch_size(),
            ShellCommand::Dictate { op } => self.dictate(op),
            ShellCommand::Launch { app } => self.launch(app),
            ShellCommand::RestartApp { app } => {
                if app == AppId::YouTube {
                    self.video.open = false;
                }
                if app != AppId::Spotify {
                    self.launch(app);
                }
            }
            ShellCommand::RestartAll => {}
            ShellCommand::TurnMapWithCar => self.launch(AppId::Waze),
            ShellCommand::AccountBack => self.launch(AppId::Starlink),
            ShellCommand::GoHome => {
                self.browser_front = false;
                self.push(ShellEvent::Foreground { app: AppId::Home });
            }
            ShellCommand::Suggest {
                request_id, text, ..
            } => {
                let items = suggestions_for(&text);
                self.push(ShellEvent::Suggestions { request_id, items });
            }
            ShellCommand::Navigate {
                request_id,
                input,
                app,
                action,
            } => self.navigate(request_id, input, app, action),
            ShellCommand::CancelNavigation => {
                self.navigating = false;
                self.push(ShellEvent::Nav(self.nav_status()));
                self.push_turn();
            }
            ShellCommand::FindFuel { request_id } => {
                let items = STATIONS
                    .iter()
                    .map(|s| Place {
                        name: s.name.into(),
                        address: Some(s.address.into()),
                        location: GeoPoint::new(s.at.0, s.at.1),
                        distance_m: Some(s.distance_m),
                        detour_m: Some(s.detour_m),
                        category: Some("gas_station".into()),
                        place_id: None,
                        open_now: Some(s.open),
                        rating: Some(4.2),
                        brand: Some(s.brand.into()),
                    })
                    .collect();
                self.push(ShellEvent::Places { request_id, items });
            }
            ShellCommand::GetRecents => self.push(ShellEvent::Recents {
                items: self.recents.clone(),
            }),
            ShellCommand::ResolveArrival { accept, .. } => {
                if accept {
                    self.navigating = true;
                    self.push(ShellEvent::Nav(self.nav_status()));
                    self.push_turn();
                }
            }
            ShellCommand::Music(cmd) => self.music(cmd),
            ShellCommand::Video(cmd) => self.video(cmd),
            ShellCommand::Call(cmd) => self.call(cmd),
            // Every demo sign-in succeeds after a few seconds of an empty "page".
            ShellCommand::Spotify(SpotifyCommand::SignIn { account }) => {
                if let Some((other, _)) = self.sign_in.take() {
                    self.set_sign_in(other, SignInState::SignedOut);
                }
                self.sign_in = Some((account, SIGN_IN_S));
                self.set_sign_in(account, SignInState::InProgress);
                self.push(ShellEvent::Spotify(self.spotify.clone()));
                self.push(ShellEvent::Foreground {
                    app: AppId::Browser,
                });
                self.browser_front = true;
            }
            ShellCommand::Spotify(SpotifyCommand::GetStatus) => {
                self.push(ShellEvent::Spotify(self.spotify.clone()));
            }
            ShellCommand::Pairing(cmd) => self.pairing_cmd(cmd),
            ShellCommand::Wifi(cmd) => self.wifi_cmd(cmd),
            ShellCommand::Routine(cmd) => self.routine_cmd(cmd),
            ShellCommand::Assistant { start } => {
                if start {
                    self.assistant_active = true;
                    self.assistant_step = 0;
                    self.push_assistant(
                        AssistantPhase::Opening,
                        "",
                        "",
                        None,
                        Some("opening the microphone"),
                    );
                } else {
                    self.assistant_active = false;
                    self.push(ShellEvent::Assistant(AssistantUiState::default()));
                }
            }
            ShellCommand::SetSetting { key, value } => self.set_setting(&key, &value),
            ShellCommand::GetSettings => self.push(ShellEvent::Settings(self.settings.clone())),
            ShellCommand::Ping => self.push(ShellEvent::Pong),
        }
    }

    /// The car follows at once.
    fn switch_size(&mut self) {
        let Some((width, height)) = other_size(&self.display) else {
            return;
        };
        let display = DisplayInfo::new(width, height, self.display.max_fps);
        self.display = with_other_size(display);
        self.push(ShellEvent::Display {
            display: self.display,
        });
    }

    fn nav_status(&self) -> NavStatus {
        NavStatus {
            ready: true,
            app: Some(self.nav_app),
            navigating: self.navigating,
            destination: self.recents.first().cloned(),
        }
    }

    fn set_sign_in(&mut self, account: SpotifyAccount, state: SignInState) {
        match account {
            SpotifyAccount::WebApi => self.spotify.web_api = state,
            SpotifyAccount::ConnectDevice => self.spotify.connect_device = state,
        }
    }

    fn launch(&mut self, app: AppId) {
        self.browser_front = false;
        match app {
            // A running player only comes to the front, as with the real daemon.
            AppId::YouTube if self.video.open => self.push(ShellEvent::Foreground { app }),
            AppId::YouTube => {
                self.video.open = true;
                self.video.playing = true;
                self.video.title = Some(VIDEOS[self.video_index % VIDEOS.len()].0.into());
                self.video.url = Some("https://www.youtube.com/watch?v=demo".into());
                self.video.duration_s = Some(612.0);
                self.video.position_s = Some(0.0);
                self.push(ShellEvent::Video(self.video.clone()));
                self.push(ShellEvent::Foreground { app });
            }
            AppId::Waze | AppId::GoogleMaps => {
                self.nav_app = if app == AppId::Waze {
                    NavApp::Waze
                } else {
                    NavApp::GoogleMaps
                };
                self.push(ShellEvent::Foreground { app });
            }
            other => self.push(ShellEvent::Foreground { app: other }),
        }
    }

    fn navigate(
        &mut self,
        request_id: u64,
        input: DestinationInput,
        app: Option<NavApp>,
        action: NavAction,
    ) {
        let destination = match input {
            DestinationInput::Text { text } => {
                Destination::from_query(text, DestinationSource::Screen)
            }
            DestinationInput::Suggestion { suggestion, .. } => match suggestion.location {
                Some(point) => {
                    Destination::from_coords(suggestion.title, point, DestinationSource::Screen)
                }
                None => Destination::from_query(suggestion.title, DestinationSource::Screen),
            },
            DestinationInput::Place { place } => place.to_destination(DestinationSource::Screen),
            DestinationInput::Known { destination } => destination,
        };
        let app = app.unwrap_or(self.settings.default_nav_app);
        self.nav_app = app;
        let status = match action {
            NavAction::Navigate => NavDelivery::Started,
            NavAction::Preview => NavDelivery::Started,
            NavAction::Save => NavDelivery::Saved,
        };
        self.navigating = action == NavAction::Navigate;
        self.recents.retain(|d| d.label != destination.label);
        self.recents.insert(0, destination.clone());
        self.recents.truncate(50);
        self.push(ShellEvent::NavResult {
            request_id,
            result: Ok(NavOutcome {
                status,
                destination: destination.clone(),
                app,
                candidates: Vec::new(),
                reason: None,
            }),
        });
        self.push(ShellEvent::Nav(NavStatus {
            ready: true,
            app: Some(app),
            navigating: self.navigating,
            destination: Some(destination),
        }));
        self.push_turn();
        self.push(ShellEvent::Recents {
            items: self.recents.clone(),
        });
    }

    fn music(&mut self, cmd: MusicCommand) {
        match cmd {
            MusicCommand::Search { request_id, .. } => {
                // The demo has a fixed catalogue; every search returns it.
                let mut items = demo_songs(6);
                items.extend(demo_shelf(MusicKind::Artist, 4));
                items.extend(demo_shelf(MusicKind::Album, 6));
                self.push(ShellEvent::MusicResults { request_id, items });
            }
            MusicCommand::Play { target } => {
                // The demo plays the next canned track whatever was asked for.
                let _ = target;
                self.track = self.track.wrapping_add(1);
                self.playing = true;
                self.position_ms = 0;
                self.push_now_playing();
            }
            MusicCommand::Queue { .. } => {
                self.push(ShellEvent::Toast {
                    level: ToastLevel::Info,
                    text: "Added to the queue".into(),
                });
            }
            MusicCommand::Pause => {
                self.playing = false;
                self.push_now_playing();
            }
            MusicCommand::Resume => {
                self.playing = true;
                self.push_now_playing();
            }
            MusicCommand::Next => {
                self.track = self.track.wrapping_add(1);
                self.position_ms = 0;
                self.push_now_playing();
            }
            MusicCommand::Previous => {
                self.track = self.track.wrapping_sub(1);
                self.position_ms = 0;
                self.push_now_playing();
            }
            MusicCommand::Seek { to } => {
                self.position_ms = match to {
                    SeekTo::Absolute { seconds } => (seconds.max(0.0) * 1000.0) as u64,
                    SeekTo::Relative { seconds } => {
                        let delta = (seconds * 1000.0) as i64;
                        (self.position_ms as i64 + delta).max(0) as u64
                    }
                };
                self.push_now_playing();
            }
            MusicCommand::SetVolume { percent } => {
                self.volume = percent.min(100);
                self.push_now_playing();
            }
            MusicCommand::Browse { request_id, uri } => {
                let result = Ok(Box::new(demo_page(&uri)));
                self.push(ShellEvent::MusicPage { request_id, result });
            }
            MusicCommand::Picture { url } => {
                let data = Some(demo_cover(&url));
                self.push(ShellEvent::Picture { url, data });
            }
            MusicCommand::Radio { .. } => {
                self.track = self.track.wrapping_add(1);
                self.playing = true;
                self.position_ms = 0;
                self.push_now_playing();
            }
            MusicCommand::SetShuffle { on } => {
                self.shuffle = on;
                self.push_now_playing();
            }
            MusicCommand::SetRepeat { mode } => {
                self.repeat = mode;
                self.push_now_playing();
            }
            MusicCommand::SetLiked { liked } => {
                self.liked = liked;
                self.push_now_playing();
            }
        }
    }

    fn video(&mut self, cmd: VideoCommand) {
        match cmd {
            VideoCommand::Search { request_id, .. } => {
                let items = VIDEOS
                    .iter()
                    .enumerate()
                    .map(|(i, (title, channel, duration))| VideoItem {
                        id: format!("demo{i}"),
                        title: (*title).into(),
                        channel: Some((*channel).into()),
                        duration_s: Some(*duration),
                        url: format!("https://www.youtube.com/watch?v=demo{i}"),
                    })
                    .collect();
                self.push(ShellEvent::VideoResults { request_id, items });
            }
            VideoCommand::Play { target } => {
                let title = match target {
                    VideoTarget::Id { id } => format!("Video {id}"),
                    VideoTarget::Url { url } => url,
                    VideoTarget::Search { query } => query,
                };
                self.video.open = true;
                self.video.playing = true;
                self.video.title = Some(title);
                self.video.position_s = Some(0.0);
                self.video.duration_s = Some(612.0);
                self.push(ShellEvent::Video(self.video.clone()));
                self.push(ShellEvent::Foreground {
                    app: AppId::YouTube,
                });
            }
            VideoCommand::Pause => self.set_video(|v| v.playing = false),
            VideoCommand::Resume => self.set_video(|v| v.playing = true),
            VideoCommand::SetMuted { muted } => self.set_video(|v| v.muted = muted),
            VideoCommand::SetVolume { percent } => {
                self.set_video(|v| v.volume_pct = Some(percent.min(100)))
            }
            VideoCommand::Seek { to } => {
                let target = match to {
                    SeekTo::Absolute { seconds } => seconds,
                    SeekTo::Relative { seconds } => self.video.position_s.unwrap_or(0.0) + seconds,
                };
                self.set_video(|v| v.position_s = Some(target.max(0.0)));
            }
            VideoCommand::Next => {
                self.video_index = self.video_index.wrapping_add(1);
                let title = VIDEOS[self.video_index % VIDEOS.len()].0;
                self.set_video(|v| v.title = Some(title.into()));
            }
            VideoCommand::Previous => {
                self.video_index = self.video_index.wrapping_sub(1);
                let title = VIDEOS[self.video_index % VIDEOS.len()].0;
                self.set_video(|v| v.title = Some(title.into()));
            }
            // The demo has one page, so there is nothing to go back to.
            VideoCommand::Back => self.push(ShellEvent::Foreground { app: AppId::Home }),
            VideoCommand::LeaveField => self.set_video(|v| v.text_field = None),
            VideoCommand::SetFullscreen { fullscreen } => {
                self.set_video(|v| v.fullscreen = fullscreen)
            }
            VideoCommand::Close => {
                self.video = VideoStatus::default();
                self.push(ShellEvent::Video(self.video.clone()));
                self.push(ShellEvent::Foreground { app: AppId::Home });
            }
        }
    }

    fn set_video(&mut self, change: impl FnOnce(&mut VideoStatus)) {
        if self.video.open {
            change(&mut self.video);
            self.push(ShellEvent::Video(self.video.clone()));
        } else {
            self.push(ShellEvent::CommandFailed {
                command: "video".into(),
                error: ServiceError::unavailable("no video is open"),
            });
        }
    }

    fn call(&mut self, cmd: CallCommand) {
        match cmd {
            CallCommand::Dial { number } => {
                // A connected call goes on hold.
                if self.call.status == CallStatus::Active {
                    self.call.held = Some(self.current_party());
                }
                self.call.status = CallStatus::Dialing;
                self.call.number = Some(number);
                self.call.name = None;
                self.call.incoming = false;
                self.call_ticks_left = 2;
                self.push(ShellEvent::Call(self.call.clone()));
            }
            CallCommand::Answer => {
                if let Some(next) = self.call.waiting.take() {
                    self.call.held = Some(self.current_party());
                    self.set_party(next);
                    self.begin_active();
                } else if self.call.status == CallStatus::Incoming {
                    self.begin_active();
                }
            }
            CallCommand::RejectWaiting => {
                self.call.waiting = None;
                self.push(ShellEvent::Call(self.call.clone()));
            }
            CallCommand::Swap => {
                if let Some(other) = self.call.held.take() {
                    self.call.held = Some(self.current_party());
                    self.set_party(other);
                } else {
                    self.call.status = match self.call.status {
                        CallStatus::Active => CallStatus::Held,
                        CallStatus::Held => CallStatus::Active,
                        other => other,
                    };
                }
                self.push(ShellEvent::Call(self.call.clone()));
            }
            // Ending one of two calls goes on with the other.
            CallCommand::HangUp if self.call.held.is_some() => {
                if let Some(other) = self.call.held.take() {
                    self.set_party(other);
                }
                self.push(ShellEvent::Call(self.call.clone()));
            }
            CallCommand::HangUp | CallCommand::HangUpAll => {
                self.call.held = None;
                self.call.waiting = None;
                self.call.status = CallStatus::Idle;
                self.call.number = None;
                self.call.name = None;
                self.call.active_since_unix_ms = None;
                self.call.muted = false;
                self.call_ticks_left = 0;
                self.push(ShellEvent::Call(self.call.clone()));
            }
            CallCommand::Dtmf { digits } => self.push(ShellEvent::Toast {
                level: ToastLevel::Info,
                text: format!("sent {digits}"),
            }),
            CallCommand::SetMuted { muted } => {
                self.call.muted = muted;
                self.push(ShellEvent::Call(self.call.clone()));
            }
            CallCommand::SetAudio { in_car } => {
                self.call.audio_in_car = Some(in_car);
                self.push(ShellEvent::Call(self.call.clone()));
            }
            CallCommand::ReadLists => {
                self.push(ShellEvent::PhoneLists(phone_lists(self.unix_ms)));
            }
            CallCommand::FindContacts { request_id, query } => {
                let q = query.to_lowercase();
                let known = CONTACTS.iter().map(|(n, d)| ((*n).into(), (*d).into()));
                // More of them than the screen has room for.
                let more = (0..FIRST_NAMES.len() * LAST_NAMES.len()).map(|n| {
                    let first = FIRST_NAMES[n / LAST_NAMES.len()];
                    let last = LAST_NAMES[n % LAST_NAMES.len()];
                    (format!("{first} {last}"), format!("+151255502{n:02}"))
                });
                let items = known
                    .chain(more)
                    .filter(|(name, _): &(String, String)| name.to_lowercase().contains(&q))
                    .map(|(name, number)| Contact {
                        // One of them has a second number to pick from.
                        numbers: std::iter::once(PhoneNumber {
                            label: "mobile".into(),
                            number,
                        })
                        .chain((name == "Ada Sample").then(|| PhoneNumber {
                            label: "work".into(),
                            number: "+15125550160".into(),
                        }))
                        .collect(),
                        name,
                        address: None,
                    })
                    .collect();
                self.push(ShellEvent::Contacts { request_id, items });
            }
        }
    }

    fn current_party(&self) -> WaitingCall {
        WaitingCall {
            number: self.call.number.clone(),
            name: self.call.name.clone(),
            incoming: self.call.incoming,
        }
    }

    fn set_party(&mut self, party: WaitingCall) {
        self.call.number = party.number;
        self.call.name = party.name;
        self.call.incoming = party.incoming;
    }

    fn begin_active(&mut self) {
        self.call.status = CallStatus::Active;
        self.call.active_since_unix_ms = Some(self.unix_ms);
        self.push(ShellEvent::Call(self.call.clone()));
    }

    fn wifi_cmd(&mut self, cmd: WifiCommand) {
        match cmd {
            WifiCommand::Look => return,
            WifiCommand::SetOn { on } => {
                self.wifi.on = on;
                self.wifi_join = None;
                self.wifi.joining = None;
                self.wifi.joined = on.then(|| WIFI[0].0.to_owned());
                self.wifi.online = Some(on);
            }
            WifiCommand::Join {
                name,
                password,
                hidden,
            } => {
                self.wifi.joining = Some(name.clone());
                self.wifi.failed = None;
                let network = self.wifi.network(&name).cloned();
                let network = network.unwrap_or(WifiNetwork {
                    name,
                    bars: if hidden { 2 } else { 0 },
                    ..WifiNetwork::default()
                });
                self.wifi_join = Some((network, password, WIFI_JOIN_S));
            }
            WifiCommand::Forget { name } => {
                if self.wifi.joined.as_ref() == Some(&name) {
                    self.wifi.joined = None;
                    self.wifi.online = Some(false);
                }
                self.wifi.networks.retain(|n| n.name != name || n.bars > 0);
                for network in &mut self.wifi.networks {
                    network.known &= network.name != name;
                }
            }
        }
        self.tell_wifi();
    }

    /// The Wi-Fi, and what the dock shows of it.
    fn tell_wifi(&mut self) {
        self.settings.wifi_ssid = self.wifi.joined.clone();
        self.settings.online = self.wifi.online;
        self.push(ShellEvent::Wifi(self.wifi.clone()));
        self.push(ShellEvent::Settings(self.settings.clone()));
    }

    /// The network is joined, or not: eight zeros are the wrong password of the demo.
    fn finish_wifi(&mut self, mut network: WifiNetwork, password: Option<WifiPassword>) {
        self.wifi.joining = None;
        let trouble = if network.bars == 0 {
            Some(WifiTrouble::OutOfRange)
        } else if password.is_some_and(|p| p.expose() == "00000000") {
            Some(WifiTrouble::WrongPassword)
        } else {
            None
        };
        if let Some(trouble) = trouble {
            self.wifi.failed = Some((network.name, trouble));
        } else {
            self.wifi.joined = Some(network.name.clone());
            network.known = true;
            self.wifi.networks.retain(|n| n.name != network.name);
            self.wifi.networks.insert(0, network);
            self.wifi.online = Some(true);
        }
        self.tell_wifi();
    }

    fn pairing_cmd(&mut self, cmd: PairingCommand) {
        match cmd {
            PairingCommand::StartHttpPairing => {
                self.pairing.http_code = Some("428193".into());
                self.pairing.http_code_expires_s = Some(120);
                self.pairing.http_url = Some("http://fordpilink.local:8787/".into());
                self.pairings += 1;
                self.pairing.setup_link = Some(format!(
                    "http://192.168.1.50:8787/#pair=demo-only-not-a-secret-{:04}",
                    self.pairings
                ));
            }
            PairingCommand::CancelHttpPairing => {
                self.pairing.http_code = None;
                self.pairing.http_code_expires_s = None;
                self.pairing.http_url = None;
                self.pairing.setup_link = None;
            }
            PairingCommand::RevokeHttpDevice { device_id } => {
                self.pairing
                    .http_devices
                    .retain(|d| d.device_id != device_id);
            }
            PairingCommand::StartBluetoothPairing => {
                self.pairing.bluetooth_discoverable = true;
                self.pairing.bluetooth_candidate = Some("Demo phone".into());
                self.pairing.bluetooth_passkey = Some("123456".into());
            }
            PairingCommand::CancelBluetoothPairing => {
                self.pairing.bluetooth_discoverable = false;
                self.pairing.bluetooth_candidate = None;
                self.pairing.bluetooth_passkey = None;
            }
            PairingCommand::ConfirmBluetoothPasskey { .. } => {
                self.pairing.bluetooth_passkey = None;
                self.pairing.bluetooth_candidate = None;
            }
            // The phone of the demo says no again.
            PairingCommand::ConnectBluetooth => return,
            PairingCommand::ForgetBluetoothDevice { address } => {
                self.pairing
                    .bluetooth_devices
                    .retain(|(a, _)| *a != address);
            }
        }
        self.push(ShellEvent::Pairing(self.pairing.clone()));
    }

    fn set_setting(&mut self, key: &str, value: &serde_json::Value) {
        let applied = match key {
            "safety.allow_video_in_motion" | "safety.allow_keyboard_in_motion" => {
                match value.as_bool() {
                    Some(v) if key == "safety.allow_video_in_motion" => {
                        self.settings.allow_video_in_motion = v;
                        true
                    }
                    Some(v) => {
                        self.settings.allow_keyboard_in_motion = v;
                        true
                    }
                    None => false,
                }
            }
            "general.units" => match value.as_str() {
                Some(v) => {
                    self.settings.imperial_units = v == "imperial";
                    true
                }
                None => false,
            },
            "nav.default_app" => match serde_json::from_value::<NavApp>(value.clone()) {
                Ok(app) => {
                    self.settings.default_nav_app = app;
                    true
                }
                Err(_) => false,
            },
            "phone.bluetooth" => put(&mut self.settings.bluetooth, value),
            "phone.auto_connect" => put(&mut self.settings.phone_auto_connect, value),
            "general.pick_up" => put(&mut self.settings.pick_up, value),
            "general.play_at_start" => put(&mut self.settings.play_at_start, value),
            "apps.youtube.shorts_autoplay" => put(&mut self.settings.shorts_autoplay, value),
            "nav.suggest_places" => put(&mut self.settings.suggest_places, value),
            "nav.look_up_streets" => put(&mut self.settings.look_up_streets, value),
            "phone.play_audio" => put(&mut self.settings.phone_audio, value),
            "phone.to_spotify" => put(&mut self.settings.phone_to_spotify, value),
            "shell.theme" => put(&mut self.settings.look.theme, value),
            "shell.map_quality" => put(&mut self.settings.look.map_quality, value),
            "shell.reduce_motion" => put(&mut self.settings.look.reduce_motion, value),
            "shell.home" => put(&mut self.settings.look.home, value),
            _ => {
                self.push(ShellEvent::CommandFailed {
                    command: "set_setting".into(),
                    error: ServiceError::invalid(format!("unknown setting {key}")),
                });
                return;
            }
        };
        if !applied {
            self.push(ShellEvent::CommandFailed {
                command: "set_setting".into(),
                error: ServiceError::invalid(format!("bad value for {key}")),
            });
            return;
        }
        self.push(ShellEvent::Settings(self.settings.clone()));
        if key.starts_with("safety.") {
            self.push(ShellEvent::Gates {
                keyboard_allowed: self.settings.allow_keyboard_in_motion,
                video_allowed: self.settings.allow_video_in_motion,
            });
        }
    }

    /// The demo hears the same words every time.
    fn dictate(&mut self, op: DictationCommand) {
        let steps: &[(DictationPhase, &str)] = match op {
            DictationCommand::Start => &[
                (DictationPhase::Opening, ""),
                (DictationPhase::Listening, "bronco"),
            ],
            DictationCommand::Stop => &[(DictationPhase::Idle, "bronco trail")],
            DictationCommand::Cancel => &[(DictationPhase::Idle, "")],
        };
        for (phase, text) in steps {
            self.push(ShellEvent::Dictation(DictationState {
                phase: *phase,
                text: (*text).into(),
                ..DictationState::default()
            }));
        }
        self.dictating = op == DictationCommand::Start;
    }

    fn push_assistant(
        &mut self,
        phase: AssistantPhase,
        user: &str,
        reply: &str,
        tool: Option<&str>,
        detail: Option<&str>,
    ) {
        self.push(ShellEvent::Assistant(AssistantUiState {
            phase,
            user_text: user.into(),
            assistant_text: reply.into(),
            active_tool: tool.map(str::to_owned),
            detail: detail.map(str::to_owned),
            mic_level: 0.0,
        }));
    }

    /// Advances the demo by one second of wall time (`unix_ms` is the new clock).
    pub fn tick(&mut self, unix_ms: u64) {
        self.unix_ms = unix_ms;
        self.tick_no += 1;
        if self.dictating && self.tick_no.is_multiple_of(3) {
            self.dictate(DictationCommand::Stop);
        }
        let t = self.tick_no;

        // Vehicle: parked for a minute, then driving for a minute.
        let moving = (t / 60) % 2 == 1;
        let speed = if moving {
            13.0 + (t as f32 / 4.0).sin() * 4.0
        } else {
            0.0
        };
        let state = Box::new(vehicle_state_with(speed, moving, unix_ms));
        let motion = if moving {
            MotionState::Moving
        } else {
            MotionState::Parked
        };
        self.push(ShellEvent::Vehicle { state, motion });
        let signal = (!moving).then_some(SIGNAL);
        if self.call.signal != signal {
            self.call.signal = signal;
            self.push(ShellEvent::Call(self.call.clone()));
        }

        if self.navigating {
            self.push_turn();
        }
        if self.playing {
            self.position_ms = self.position_ms.saturating_add(1000);
            if t.is_multiple_of(5) {
                self.push_now_playing();
            }
        }
        if self.video.open && self.video.playing {
            let next = self.video.position_s.unwrap_or(0.0) + 1.0;
            self.video.position_s = Some(next);
            if t.is_multiple_of(5) {
                self.push(ShellEvent::Video(self.video.clone()));
            }
        }

        if self.call_ticks_left > 0 {
            self.call_ticks_left -= 1;
            if self.call_ticks_left == 0 {
                match self.call.status {
                    CallStatus::Dialing => {
                        self.call.status = CallStatus::Alerting;
                        self.call_ticks_left = 2;
                        self.push(ShellEvent::Call(self.call.clone()));
                    }
                    CallStatus::Alerting => self.begin_active(),
                    _ => {}
                }
            }
        }
        if t == INCOMING_CALL_TICK && !self.incoming_sent && !self.call.status.is_in_call() {
            self.incoming_sent = true;
            self.call.status = CallStatus::Incoming;
            self.call.number = Some("+15125550123".into());
            self.call.name = Some("Alex Demo".into());
            self.call.incoming = true;
            self.push(ShellEvent::Call(self.call.clone()));
        }
        if self.call.status == CallStatus::Active
            && let Some(left) = self.waiting_in
        {
            self.waiting_in = left.checked_sub(1);
            if self.waiting_in.is_none() {
                self.call.waiting = Some(WaitingCall {
                    number: Some("+15125550199".into()),
                    name: Some("Sam Sample".into()),
                    incoming: true,
                });
                self.push(ShellEvent::Call(self.call.clone()));
            }
        }
        if let Some((network, password, left)) = self.wifi_join.take() {
            if left > 1 {
                self.wifi_join = Some((network, password, left - 1));
            } else {
                self.finish_wifi(network, password);
            }
        }
        if let Some((account, left)) = self.sign_in {
            if left > 1 {
                self.sign_in = Some((account, left - 1));
            } else {
                self.finish_sign_in(account);
            }
        }
        self.after_tick(t, unix_ms);
    }

    fn finish_sign_in(&mut self, account: SpotifyAccount) {
        self.sign_in = None;
        self.set_sign_in(account, SignInState::SignedIn);
        self.push(ShellEvent::Spotify(self.spotify.clone()));
        self.settings.spotify_account = Some("demo account".into());
        self.push(ShellEvent::Settings(self.settings.clone()));
        if std::mem::take(&mut self.browser_front) {
            self.push(ShellEvent::Foreground { app: AppId::Home });
        }
    }

    fn after_tick(&mut self, t: u64, unix_ms: u64) {
        if t == ARRIVAL_TICK && !self.arrival_sent {
            self.arrival_sent = true;
            let mut dest =
                Destination::from_query("Coffee near the lake", DestinationSource::Shortcut);
            dest.sender = Some("Demo iPhone".into());
            dest.received_unix_ms = unix_ms;
            self.push(ShellEvent::Arrival {
                destination: dest,
                timeout_s: 20,
            });
        }
        if self.assistant_active {
            self.advance_assistant();
        }
    }

    fn advance_assistant(&mut self) {
        self.assistant_step = self.assistant_step.saturating_add(1);
        match self.assistant_step {
            1 => self.push_assistant(AssistantPhase::Listening, "", "", None, None),
            2..=3 => self.push_assistant(
                AssistantPhase::Listening,
                if self.assistant_step == 3 {
                    "how far can I drive"
                } else {
                    "how"
                },
                "",
                None,
                None,
            ),
            4 => self.push_assistant(
                AssistantPhase::Thinking,
                "how far can I drive",
                "",
                Some("get_vehicle_state"),
                None,
            ),
            5 => self.push_assistant(
                AssistantPhase::Speaking,
                "how far can I drive",
                "About 240 miles, and the tank is about two-thirds full.",
                None,
                None,
            ),
            _ => {
                self.assistant_active = false;
                self.push(ShellEvent::Assistant(AssistantUiState::default()));
            }
        }
    }
}

/// A dish that works well.
fn demo_dish() -> StarlinkStatus {
    StarlinkStatus {
        contact: DishContact::Reached,
        state: DishState::Online,
        obstructed: Some(false),
        obstructed_pct: Some(0.0),
        down_bps: Some(124_000_000.0),
        up_bps: Some(14_200_000.0),
        latency_ms: Some(31.0),
        uptime_s: Some(3 * 3600 + 12 * 60),
        alerts: Vec::new(),
    }
}

fn demo_apps() -> Vec<AppInfo> {
    let entries = [
        (AppId::Search, "Destination"),
        (AppId::Waze, "Waze"),
        (AppId::GoogleMaps, "Google Maps"),
        (AppId::Spotify, "Spotify"),
        (AppId::YouTube, "YouTube"),
        (AppId::Phone, "Phone"),
        (AppId::Assistant, "Assistant"),
        (AppId::Settings, "Settings"),
        (AppId::Starlink, "Starlink"),
    ];
    entries
        .into_iter()
        .map(|(id, title)| AppInfo {
            id,
            title: title.into(),
            available: true,
            running: false,
        })
        .collect()
}

fn suggestions_for(text: &str) -> Vec<PlaceSuggestion> {
    let needle = text.trim().to_lowercase();
    let mut items: Vec<PlaceSuggestion> = PLACES
        .iter()
        .filter(|(name, _, _, _)| name.to_lowercase().contains(&needle))
        .map(|(name, address, lat, lon)| PlaceSuggestion {
            title: (*name).into(),
            subtitle: Some((*address).into()),
            location: Some(GeoPoint::new(*lat, *lon)),
            place_id: Some(format!("demo:{name}")),
            distance_m: Some(2000.0),
        })
        .collect();
    if items.len() < 5 && !needle.is_empty() {
        items.push(PlaceSuggestion {
            title: format!("{} Avenue", text.trim()),
            subtitle: Some("Demo city".into()),
            location: None,
            place_id: None,
            distance_m: None,
        });
    }
    items.truncate(5);
    items
}

fn vehicle_state(speed: u32, unix_ms: u64) -> VehicleState {
    vehicle_state_with(speed as f32, speed > 0, unix_ms)
}

fn vehicle_state_with(speed: f32, moving: bool, unix_ms: u64) -> VehicleState {
    let at = Stamp::new(0, unix_ms);
    let gear = if moving { Gear::Drive } else { Gear::Park };
    let mut state = VehicleState {
        speed_mps: Some(Sourced::new(speed.max(0.0), DataSource::Iap2Location, at)),
        gear: Some(Sourced::new(gear, DataSource::Iap2Location, at)),
        parked: Some(Sourced::new(!moving, DataSource::Derived, at)),
        fuel_level_pct: Some(Sourced::new(62.0, DataSource::Obd2, at)),
        range_km: Some(Sourced::new(385.0, DataSource::Iap2VehicleStatus, at)),
        outside_temp_c: Some(Sourced::new(24.0, DataSource::Iap2VehicleStatus, at)),
        battery_volts: Some(Sourced::new(13.9, DataSource::Obd2, at)),
        car: Some(Arc::new(CarInfo {
            name: Some("Demo head unit".into()),
            manufacturer: Some("Demo".into()),
            model: Some("Demo model".into()),
            ..CarInfo::default()
        })),
        ..VehicleState::default()
    };
    state.position = Some(Sourced::new(
        GeoFix::new(GeoPoint::new(30.2672, -97.7431), FixQuality::DeadReckoning),
        DataSource::Iap2Location,
        at,
    ));
    state
}

/// Invented names for the music pages of the demo.
const ALBUMS: &[&str] = &[
    "Blue Ridge",
    "Low Tide",
    "Paper Maps",
    "Night Shift",
    "Copper Sky",
    "Two Lanes",
    "Weather Station",
    "Slow Rivers",
];

fn demo_songs(count: usize) -> Vec<MusicItem> {
    const MORE: &[&str] = &[
        "Gravel",
        "Halfway There",
        "Porch Light",
        "Mile Marker",
        "Undertow",
    ];
    let names = TRACKS
        .iter()
        .map(|(title, _)| *title)
        .chain(MORE.iter().copied());
    names
        .cycle()
        .take(count)
        .enumerate()
        .map(|(i, title)| MusicItem {
            kind: MusicKind::Track,
            uri: format!("spotify:track:demo{i}"),
            title: title.into(),
            subtitle: Some(TRACKS[i % TRACKS.len()].1.into()),
            duration_ms: Some(171_000 + i as u64 * 13_000),
            image_url: Some(format!("demo:{i}")),
            artist_uri: None,
            album_uri: None,
        })
        .collect()
}

fn demo_shelf(kind: MusicKind, count: usize) -> Vec<MusicItem> {
    let word = match kind {
        MusicKind::Artist => "artist",
        MusicKind::Playlist => "playlist",
        _ => "album",
    };
    (0..count)
        .map(|i| MusicItem {
            kind,
            uri: format!("spotify:{word}:demo{i}"),
            title: ALBUMS[(i + word.len()) % ALBUMS.len()].into(),
            subtitle: (kind == MusicKind::Album).then(|| "Demo Artist".into()),
            duration_ms: None,
            image_url: Some(format!("demo:{}", i * 5 + word.len())),
            artist_uri: None,
            album_uri: None,
        })
        .collect()
}

fn demo_page(uri: &str) -> MusicPage {
    let section = |title: &str, items| MusicSection {
        title: title.into(),
        items,
    };
    let page = |title: &str, subtitle: &str, sections| MusicPage {
        uri: uri.into(),
        title: title.into(),
        subtitle: Some(subtitle.into()),
        image_url: Some("demo:2".into()),
        play_uri: Some(uri.into()),
        sections,
        ..MusicPage::default()
    };
    if uri == MusicPage::LIBRARY {
        let mut own = demo_shelf(MusicKind::Playlist, 7);
        own[0].uri = MusicPage::LIKED.into();
        own[0].title = "Liked Songs".into();
        MusicPage {
            title: "Your Library".into(),
            image_url: None,
            play_uri: None,
            sections: vec![
                section("Playlists", own),
                section("Artists", demo_shelf(MusicKind::Artist, 6)),
                section("Albums", demo_shelf(MusicKind::Album, 8)),
            ],
            ..page("", "", Vec::new())
        }
    } else if uri == MusicPage::LIKED {
        page("Liked Songs", "14 songs", vec![section("", demo_songs(14))])
    } else if uri == MusicPage::HOME {
        let mut mixes = demo_shelf(MusicKind::Playlist, 6);
        for (i, mix) in mixes.iter_mut().enumerate() {
            mix.title = format!("Daily Mix {}", i + 1);
            mix.subtitle = Some("Made for you".into());
        }
        let mut own = demo_shelf(MusicKind::Playlist, 7);
        own[0].uri = MusicPage::LIKED.into();
        own[0].title = "Liked Songs".into();
        MusicPage {
            title: "Home".into(),
            image_url: None,
            play_uri: None,
            sections: vec![
                section("", own[..4].to_vec()),
                section("Made for you", mixes),
                section("Your playlists", own),
                section("Recently played", demo_shelf(MusicKind::Album, 8)),
            ],
            ..page("", "", Vec::new())
        }
    } else if uri.starts_with("spotify:artist:") {
        MusicPage {
            radio: true,
            ..page(
                "Demo Artist",
                "Artist",
                vec![
                    section("Popular", demo_songs(5)),
                    section("Albums", demo_shelf(MusicKind::Album, 6)),
                    section("Fans also like", demo_shelf(MusicKind::Artist, 6)),
                ],
            )
        }
    } else if uri.starts_with("spotify:album:") {
        MusicPage {
            artist_uri: Some("spotify:artist:demo".into()),
            ..page(
                "Demo Album",
                "Demo Artist, 2026",
                vec![section("", demo_songs(9))],
            )
        }
    } else {
        page(
            "Demo playlist",
            "14 songs",
            vec![section("", demo_songs(14))],
        )
    }
}

/// A cover of our own, drawn from the number at the end of `url`.
fn demo_cover(url: &str) -> String {
    use base64::Engine as _;
    let n: f32 = url
        .rsplit(':')
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0.0);
    let wave = |phase: f32| 0.5 + 0.5 * (n * 1.7 + phase).sin();
    let sky = [wave(0.0), wave(2.1), wave(4.2)];
    let land = [wave(3.0), wave(5.1), wave(1.2)];
    let size = 240_u32;
    let picture = image::RgbImage::from_fn(size, size, |x, y| {
        let (u, v) = (x as f32 / size as f32, y as f32 / size as f32);
        let sun = (u - 0.3 - 0.4 * wave(1.0)).hypot(v - 0.34) < 0.13 + 0.08 * wave(2.0);
        let hill = v > 0.62 + 0.13 * (u * (4.0 + n % 4.0) + n).sin();
        let near = v > 0.8 + 0.08 * (u * (6.0 + n % 3.0) + n * 2.0).cos();
        image::Rgb(std::array::from_fn(|i| {
            let shade = if near {
                land[i] * 0.35
            } else if hill {
                land[i] * 0.75
            } else if sun {
                0.95 - 0.25 * land[i]
            } else {
                sky[i] * (0.55 + 0.4 * v)
            };
            (shade * 255.0) as u8
        }))
    });
    let mut file = std::io::Cursor::new(Vec::new());
    let _ = picture.write_to(&mut file, image::ImageFormat::Png);
    base64::engine::general_purpose::STANDARD.encode(file.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daemon() -> FakeDaemon {
        FakeDaemon::new(DisplayInfo::new(1920, 720, 30), 1_700_000_000_000)
    }

    fn drain(d: &mut FakeDaemon) -> Vec<ShellEvent> {
        std::iter::from_fn(|| d.pop_event()).collect()
    }

    #[test]
    fn the_dock_of_the_demo_follows_the_wifi() {
        let mut daemon = daemon();
        for on in [false, true] {
            daemon.wifi_cmd(WifiCommand::SetOn { on });
            let mut settings = drain(&mut daemon).into_iter().filter_map(|e| match e {
                ShellEvent::Settings(s) => Some(s),
                _ => None,
            });
            let last = settings.next_back().unwrap();
            assert_eq!(last.wifi_ssid.is_some(), on);
            assert_eq!(last.online, Some(on));
        }
    }

    #[test]
    fn the_demo_car_switches_between_its_two_sizes() {
        let mut daemon = FakeDaemon::new(DisplayInfo::new(1334, 882, 30), 0);
        let mut switched = |tap: bool| {
            if tap {
                daemon.handle(ShellCommand::SwitchScreenSize);
            }
            let mut last = None;
            while let Some(event) = daemon.pop_event() {
                if let ShellEvent::Display { display } = event {
                    last = Some((display.width_px, display.other_area, display.largest));
                }
            }
            last
        };
        let largest = Some((1920, 882));
        assert_eq!(switched(false), Some((1334, Some(1), largest)));
        assert_eq!(switched(true), Some((1920, Some(0), largest)));
        assert_eq!(switched(true), Some((1334, Some(1), largest)));
        // Another screen has one size.
        let mut other = FakeDaemon::new(DisplayInfo::new(800, 480, 30), 0);
        while other.pop_event().is_some() {}
        other.handle(ShellCommand::SwitchScreenSize);
        assert_eq!(other.pending(), 0);
    }

    #[test]
    fn starts_with_hello_display_and_launcher() {
        let mut d = daemon();
        let events = drain(&mut d);
        assert!(matches!(events[0], ShellEvent::Hello { .. }));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ShellEvent::Display { display } if display.width_px == 1920))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ShellEvent::Foreground { app: AppId::Home }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ShellEvent::Apps { apps } if apps.len() == 9))
        );
        assert_eq!(d.pending(), 0);
    }

    #[test]
    fn suggestions_echo_the_request_id() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Suggest {
            request_id: 42,
            text: "lake".into(),
            session: "s".into(),
        });
        match d.pop_event() {
            Some(ShellEvent::Suggestions { request_id, items }) => {
                assert_eq!(request_id, 42);
                assert_eq!(items[0].title, "Lakeside Park");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn navigation_starts_and_cancels() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Navigate {
            request_id: 5,
            input: DestinationInput::Text {
                text: "airport".into(),
            },
            app: None,
            action: NavAction::Navigate,
        });
        let events = drain(&mut d);
        assert!(events.iter().any(|e| matches!(
            e,
            ShellEvent::NavResult { request_id: 5, result: Ok(o) } if o.status == NavDelivery::Started
        )));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ShellEvent::Nav(s) if s.navigating))
        );
        d.handle(ShellCommand::CancelNavigation);
        assert!(matches!(d.pop_event(), Some(ShellEvent::Nav(s)) if !s.navigating));
    }

    #[test]
    fn dial_rings_then_connects() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Call(CallCommand::Dial {
            number: "+15125550100".into(),
        }));
        assert_eq!(d.call.status, CallStatus::Dialing);
        for second in 1..=5 {
            d.tick(1_700_000_000_000 + second * 1000);
        }
        assert_eq!(d.call.status, CallStatus::Active);
        d.handle(ShellCommand::Call(CallCommand::HangUp));
        assert_eq!(d.call.status, CallStatus::Idle);
    }

    #[test]
    fn incoming_call_is_answered() {
        let mut d = daemon();
        drain(&mut d);
        for second in 1..=INCOMING_CALL_TICK {
            d.tick(1_700_000_000_000 + second * 1000);
        }
        assert_eq!(d.call.status, CallStatus::Incoming);
        d.handle(ShellCommand::Call(CallCommand::Answer));
        assert_eq!(d.call.status, CallStatus::Active);
    }

    #[test]
    fn a_second_call_waits_is_answered_and_swapped() {
        let mut d = daemon();
        d.handle(ShellCommand::Call(CallCommand::Dial {
            number: "+15125550100".into(),
        }));
        for second in 1..=30 {
            d.tick(1_700_000_000_000 + second * 1000);
        }
        assert!(d.call.waiting.is_some());
        d.handle(ShellCommand::Call(CallCommand::Answer));
        assert_eq!(d.call.waiting, None);
        assert_eq!(d.call.name.as_deref(), Some("Sam Sample"));
        d.handle(ShellCommand::Call(CallCommand::Swap));
        assert_eq!(d.call.number.as_deref(), Some("+15125550100"));
        d.handle(ShellCommand::Call(CallCommand::HangUp));
        assert_eq!(d.call.name.as_deref(), Some("Sam Sample"));
        assert_eq!(d.call.status, CallStatus::Active);
        d.handle(ShellCommand::Call(CallCommand::HangUp));
        assert_eq!(d.call.status, CallStatus::Idle);
    }

    #[test]
    fn a_sign_in_shows_the_browser_and_then_comes_home() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Spotify(SpotifyCommand::SignIn {
            account: SpotifyAccount::ConnectDevice,
        }));
        let events = drain(&mut d);
        assert!(events.iter().any(|e| matches!(
            e,
            ShellEvent::Foreground {
                app: AppId::Browser
            }
        )));
        assert_eq!(d.spotify.connect_device, SignInState::InProgress);
        assert_eq!(d.spotify.web_api, SignInState::SignedOut);
        for second in 1..=u64::from(SIGN_IN_S) {
            d.tick(1_700_000_000_000 + second * 1000);
        }
        assert_eq!(d.spotify.connect_device, SignInState::SignedIn);
        assert!(
            drain(&mut d)
                .iter()
                .any(|e| matches!(e, ShellEvent::Foreground { app: AppId::Home }))
        );
    }

    #[test]
    fn pairing_code_round_trip() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Pairing(PairingCommand::StartHttpPairing));
        assert!(matches!(
            d.pop_event(),
            Some(ShellEvent::Pairing(p)) if p.http_code.as_deref() == Some("428193")
        ));
        d.handle(ShellCommand::Pairing(PairingCommand::RevokeHttpDevice {
            device_id: "demo-1".into(),
        }));
        assert!(matches!(
            d.pop_event(),
            Some(ShellEvent::Pairing(p)) if p.http_devices.is_empty()
        ));
    }

    #[test]
    fn unknown_setting_is_a_failure_not_a_panic() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::SetSetting {
            key: "no.such.key".into(),
            value: serde_json::json!(true),
        });
        assert!(matches!(
            d.pop_event(),
            Some(ShellEvent::CommandFailed { .. })
        ));
        d.handle(ShellCommand::SetSetting {
            key: "safety.allow_keyboard_in_motion".into(),
            value: serde_json::json!(false),
        });
        let events = drain(&mut d);
        assert!(events.iter().any(|e| matches!(
            e,
            ShellEvent::Gates {
                keyboard_allowed: false,
                ..
            }
        )));
    }

    #[test]
    fn assistant_script_runs_to_completion() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Assistant { start: true });
        assert!(matches!(
            d.pop_event(),
            Some(ShellEvent::Assistant(a)) if a.phase == AssistantPhase::Opening
        ));
        let mut saw_speaking = false;
        for second in 1..=10 {
            d.tick(1_700_000_000_000 + second * 1000);
            for event in drain(&mut d) {
                if let ShellEvent::Assistant(a) = event {
                    saw_speaking |= a.phase == AssistantPhase::Speaking;
                }
            }
        }
        assert!(saw_speaking);
        assert!(!d.assistant_active);
    }

    #[test]
    fn vehicle_ticks_alternate_parked_and_moving() {
        let mut d = daemon();
        drain(&mut d);
        d.tick(1_700_000_001_000);
        let first = drain(&mut d);
        assert!(first.iter().any(|e| matches!(
            e,
            ShellEvent::Vehicle {
                motion: MotionState::Parked,
                ..
            }
        )));
        for second in 2..=61 {
            d.tick(1_700_000_000_000 + second * 1000);
        }
        let moving = drain(&mut d);
        assert!(moving.iter().any(|e| matches!(
            e,
            ShellEvent::Vehicle {
                motion: MotionState::Moving,
                ..
            }
        )));
    }

    #[test]
    fn the_signal_is_told_while_parked_and_not_on_the_way() {
        let mut d = daemon();
        let mut told = Vec::new();
        for second in 0..=125 {
            if second > 0 {
                d.tick(1_700_000_000_000 + second * 1000);
            }
            for event in drain(&mut d) {
                if let ShellEvent::Call(call) = event {
                    assert!(call.phone_connected);
                    told.push(call.signal);
                }
            }
        }
        told.dedup();
        assert_eq!(told, [Some(SIGNAL), None, Some(SIGNAL)]);
    }

    #[test]
    fn music_transport_updates_now_playing() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Music(MusicCommand::Next));
        match d.pop_event() {
            Some(ShellEvent::NowPlaying { now: Some(np) }) => assert_eq!(np.title, TRACKS[1].0),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn video_needs_an_open_player_for_controls() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::Video(VideoCommand::Pause));
        assert!(matches!(
            d.pop_event(),
            Some(ShellEvent::CommandFailed { .. })
        ));
        d.handle(ShellCommand::Video(VideoCommand::Play {
            target: VideoTarget::Search {
                query: "trail".into(),
            },
        }));
        let events = drain(&mut d);
        assert!(events.iter().any(|e| matches!(
            e,
            ShellEvent::Foreground {
                app: AppId::YouTube
            }
        )));
    }

    #[test]
    fn arrival_from_the_phone_appears_once() {
        let mut d = daemon();
        drain(&mut d);
        let mut arrivals = 0;
        for second in 1..=40 {
            d.tick(1_700_000_000_000 + second * 1000);
            arrivals += drain(&mut d)
                .iter()
                .filter(|e| matches!(e, ShellEvent::Arrival { .. }))
                .count();
        }
        assert_eq!(arrivals, 1);
    }

    #[test]
    fn suggestion_list_is_capped() {
        assert!(suggestions_for("a").len() <= 5);
        assert!(suggestions_for("").len() <= 5);
        let s = suggestions_for("Main Street Coffee shop");
        assert!(s.len() <= 5);
    }

    #[test]
    fn places_have_locations() {
        let mut d = daemon();
        drain(&mut d);
        d.handle(ShellCommand::FindFuel { request_id: 1 });
        match d.pop_event() {
            Some(ShellEvent::Places { items, .. }) => {
                assert_eq!(items.len(), STATIONS.len());
                assert!(items.iter().all(|p| p.location.is_valid()));
                let far: Vec<f64> = items.iter().filter_map(|p| p.distance_m).collect();
                assert!(far.is_sorted_by(|a, b| a < b), "{far:?}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
