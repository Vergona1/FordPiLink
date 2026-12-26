//! The car tool set: schemas, dispatch and the in-process MCP server.
//!
//! Every tool is implemented on top of the `carlink-core` service traits only,
//! so this module compiles without the sibling crates. [`CarTools`] validates
//! arguments against the schema, applies the motion gates and the phone-call
//! confirmation, calls the service and returns a JSON object with `ok`. The
//! same object goes back to the model (through [`crate::bridge`]) and to the
//! MCP client in [`McpServer`].
//!
//! Gates live here in Rust, not in the prompt:
//! * video tools are refused when `safety.allow_video_in_motion` is off and the
//!   car is moving (default: allowed);
//! * `phone_call` with `confirm_calls` on only dials after a second call with
//!   `confirmed: true` for the same contact or number, within 30 seconds, when a reply was
//!   heard after the first call and the driver's very next words were a clear yes;
//! * `report_road` is seen by other drivers, so it always needs the same yes, for that one kind of
//!   report. No setting turns that off, and outside a voice session it is refused;
//! * `restart_app` needs the same yes when something is lost by it: for all apps at once, and for a
//!   navigation app with a route whose destination is not known here.

use std::borrow::Cow;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use carlink_core::apps::{MusicKind, MusicTarget, SeekTo, VideoTarget};
use carlink_core::config::{Config, CurrentConfig, assistant::McpConfig};
use carlink_core::nav::{
    Destination, DestinationSource, FuelQuery, GeoPoint, MapTurn, NavAction, NavDelivery,
    NavOutcome, NavRequest, Place, PlaceQuery, ReportKind, RouteOption, RoutePreferences,
    RouteProgress,
};
use carlink_core::services::{AppLauncher, MusicPlayer, Navigator, Telephony, VideoPlayer};
use carlink_core::time::Stamp;
use carlink_core::vehicle::VehicleBus;
use carlink_core::{AppId, NavApp, ServiceError, ServiceResult, Shutdown};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    InitializeResult, ListToolsResult, PaginatedRequestParams, ServerCapabilities, Tool,
};
use rmcp::service::{RequestContext, RoleClient, RoleServer, RunningService, ServiceExt};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, ServerHandler};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::AssistantError;
use crate::schema;

/// How long a read-back stays valid for the confirming call.
pub const CALL_CONFIRM_WINDOW: Duration = Duration::from_secs(30);

/// Name the MCP server announces to clients by default.
pub const SERVER_NAME: &str = "carlink-tools";

/// Tools that start media. They are validated now and run after the reply has been spoken and
/// the car audio stream is closed (spec 07 section 10), so the music is not cut by the stream.
const DEFERRED_TOOLS: &[&str] = &[
    "spotify_play",
    "spotify_resume",
    "spotify_queue",
    "spotify_next",
    "spotify_previous",
    "youtube_play",
    "youtube_resume",
];

/// Media actions one turn may collect. More than this is a model gone wrong.
const MAX_DEFERRED: usize = 8;

/// Tools that only look something up. `youtube_search` is not one: it drives the player's page.
/// Nor is `route_options`: it opens the list of routes in the navigation app.
const READ_ONLY_TOOLS: &[&str] = &[
    "youtube_status",
    "spotify_search",
    "spotify_now_playing",
    "search_places",
    "find_fuel",
    "navigation_status",
    "usual_destinations",
    "trip_progress",
    "phone_find_contact",
    "phone_status",
    "get_vehicle_state",
];

/// `true` when the tool changes nothing, so calls of it may run at the same time and in any
/// order. Unknown names count as having an effect.
pub fn is_read_only(name: &str) -> bool {
    READ_ONLY_TOOLS.contains(&name)
}

/// `true` when the tool reads back what it is about to do and waits for the driver's yes.
pub fn asks_first(name: &str) -> bool {
    matches!(name, "phone_call" | "report_road" | "restart_app")
}

const NOT_SURE: &str = "Tell the driver you are not sure that it was done. Do not call again \
                        unless he asks for it.";

/// The result of a call that ran out of time. An action may have gone through all the same.
pub(crate) fn timed_out(name: &str) -> Value {
    if is_read_only(name) {
        return json!({"ok": false, "kind": "timeout", "error": "the tool took too long"});
    }
    json!({"ok": false, "kind": "timeout",
        "error": "the tool took too long: it may or may not have been done",
        "instruction": NOT_SURE})
}

/// Which service a tool belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    /// YouTube in the Chromium kiosk.
    YouTube,
    /// Spotify.
    Spotify,
    /// Waze, Google Maps, places and fuel.
    Navigation,
    /// Calls and contacts.
    Phone,
    /// Vehicle state.
    Vehicle,
    /// Launcher and screens.
    Apps,
}

/// One tool: its name, group, description and JSON Schema for its arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    /// Tool name, also the function name the model sees.
    pub name: &'static str,
    /// Service group.
    pub group: Group,
    /// What the tool does, in words the model can read.
    pub description: &'static str,
    /// JSON Schema of the arguments (`additionalProperties` is false).
    pub input_schema: Value,
}

fn string(desc: &str, max_len: u64) -> Value {
    json!({"type": "string", "description": desc, "maxLength": max_len})
}

fn integer(desc: &str, min: i64, max: i64) -> Value {
    json!({"type": "integer", "description": desc, "minimum": min, "maximum": max})
}

fn number(desc: &str, min: f64, max: f64) -> Value {
    json!({"type": "number", "description": desc, "minimum": min, "maximum": max})
}

fn boolean(desc: &str) -> Value {
    json!({"type": "boolean", "description": desc})
}

fn choice(desc: &str, options: &[&str]) -> Value {
    json!({"type": "string", "description": desc, "enum": options})
}

fn object(props: Vec<(&str, Value)>, required: &[&str]) -> Value {
    let map: Map<String, Value> = props.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    json!({
        "type": "object",
        "properties": map,
        "required": required,
        "additionalProperties": false
    })
}

/// The names of [`ReportKind`].
const REPORT_KINDS: &[&str] = &[
    "police",
    "traffic",
    "crash",
    "hazard",
    "closure",
    "blocked_lane",
    "bad_weather",
];

const MUSIC_KINDS: &[&str] = &["track", "album", "playlist", "artist", "show", "episode"];

/// Built-in screens `open_app` can always open. Apps from the configuration
/// (`apps.waydroid.extra_apps`) are added by [`definitions_for`].
pub const BUILTIN_APPS: &[&str] = &[
    "home",
    "search",
    "waze",
    "google_maps",
    "spotify",
    "youtube",
    "phone",
    "now_playing",
    "settings",
    "starlink",
];

/// The names `open_app` accepts for this configuration: the built-in screens, then the title
/// of every extra Android app the owner configured (spec 08 section 6.9).
pub fn launchable_apps(cfg: &Config) -> Vec<String> {
    let mut names: Vec<String> = BUILTIN_APPS.iter().map(|s| (*s).to_string()).collect();
    for (_package, title) in &cfg.apps.waydroid.extra_apps {
        let title = title.trim();
        if !title.is_empty() && !names.iter().any(|n| n.eq_ignore_ascii_case(title)) {
            names.push(title.to_string());
        }
    }
    names
}

/// The tool set for one configuration: [`definitions`] with the `open_app` list of apps taken
/// from the configuration. This is what a [`CarTools`] validates against and advertises.
pub fn definitions_for(cfg: &Config) -> Vec<ToolDef> {
    let apps = launchable_apps(cfg);
    let mut defs = definitions().to_vec();
    if let Some(def) = defs.iter_mut().find(|d| d.name == "open_app") {
        def.input_schema = open_app_schema(&apps);
    }
    if let Some(def) = defs.iter_mut().find(|d| d.name == "restart_app") {
        def.input_schema = restart_app_schema(&apps);
    }
    defs
}

/// The built-in screens that have nothing to start anew.
const NEVER_RESTARTED: &[&str] = &["home", "phone", "now_playing", "settings"];
/// The word for all apps from Android at once.
const ALL_APPS: &str = "all";

fn restart_app_schema<S: AsRef<str>>(apps: &[S]) -> Value {
    let apps = apps.iter().map(AsRef::as_ref);
    let apps = apps.filter(|name| !NEVER_RESTARTED.contains(name));
    let apps: Vec<&str> = apps.chain([ALL_APPS]).collect();
    object(
        vec![
            ("app", choice("App to restart, or all of them.", &apps)),
            (
                "confirmed",
                boolean("True only after the driver said yes to the read-back."),
            ),
        ],
        &["app"],
    )
}

fn open_app_schema<S: AsRef<str>>(apps: &[S]) -> Value {
    let apps: Vec<&str> = apps.iter().map(AsRef::as_ref).collect();
    object(vec![("app", choice("App to open.", &apps))], &["app"])
}

/// The complete tool set with the built-in apps only, built once. The MCP server and the
/// OpenAI function list are built from the per-configuration copy ([`definitions_for`]).
pub fn definitions() -> &'static [ToolDef] {
    static DEFS: OnceLock<Vec<ToolDef>> = OnceLock::new();
    DEFS.get_or_init(build_definitions)
}

fn build_definitions() -> Vec<ToolDef> {
    let t = |name, group, description, input_schema| ToolDef {
        name,
        group,
        description,
        input_schema,
    };
    let empty = || object(vec![], &[]);
    vec![
        t(
            "youtube_search",
            Group::YouTube,
            "Search YouTube and list the top results.",
            object(
                vec![
                    ("query", string("What to search for.", 120)),
                    ("limit", integer("How many results, 1 to 5.", 1, 5)),
                ],
                &["query"],
            ),
        ),
        t(
            "youtube_play",
            Group::YouTube,
            "Play a YouTube video by id, by URL, or the first search result. Needs one of id, url or query.",
            object(
                vec![
                    ("id", string("YouTube video id.", 20)),
                    ("url", string("A youtube.com or youtu.be watch URL.", 300)),
                    ("query", string("Search text; the first result plays.", 120)),
                ],
                &[],
            ),
        ),
        t(
            "youtube_pause",
            Group::YouTube,
            "Pause the YouTube video.",
            empty(),
        ),
        t(
            "youtube_resume",
            Group::YouTube,
            "Resume the YouTube video.",
            empty(),
        ),
        t(
            "youtube_mute",
            Group::YouTube,
            "Mute the YouTube video sound.",
            empty(),
        ),
        t(
            "youtube_unmute",
            Group::YouTube,
            "Unmute the YouTube video sound.",
            empty(),
        ),
        t(
            "youtube_set_volume",
            Group::YouTube,
            "Set the YouTube player volume.",
            object(
                vec![("percent", integer("Volume 0 to 100.", 0, 100))],
                &["percent"],
            ),
        ),
        t(
            "youtube_seek",
            Group::YouTube,
            "Seek in the YouTube video: absolute position, or a relative jump when relative is true.",
            object(
                vec![
                    (
                        "seconds",
                        number(
                            "Seconds; negative jumps back when relative.",
                            -86_400.0,
                            86_400.0,
                        ),
                    ),
                    (
                        "relative",
                        boolean("Jump relative to the current position."),
                    ),
                ],
                &["seconds"],
            ),
        ),
        t(
            "youtube_next",
            Group::YouTube,
            "Play the next video.",
            empty(),
        ),
        t(
            "youtube_previous",
            Group::YouTube,
            "Play the previous video.",
            empty(),
        ),
        t(
            "youtube_fullscreen",
            Group::YouTube,
            "Show only the picture of the YouTube video or Short on the whole screen, or leave that.",
            object(
                vec![("on", boolean("true for fullscreen, false to leave it."))],
                &["on"],
            ),
        ),
        t(
            "youtube_close",
            Group::YouTube,
            "Stop the YouTube video and close the player.",
            empty(),
        ),
        t(
            "youtube_status",
            Group::YouTube,
            "Report the YouTube player state.",
            empty(),
        ),
        t(
            "spotify_search",
            Group::Spotify,
            "Search Spotify and list the top results.",
            object(
                vec![
                    ("query", string("What to search for.", 120)),
                    ("type", choice("Kind of item.", MUSIC_KINDS)),
                    ("limit", integer("How many results, 1 to 5.", 1, 5)),
                ],
                &["query"],
            ),
        ),
        t(
            "spotify_play",
            Group::Spotify,
            "Play Spotify music: a spotify: URI, or the best match for a query. With neither, resume.",
            object(
                vec![
                    ("uri", string("A spotify: URI.", 120)),
                    ("query", string("Search text; the best match plays.", 120)),
                    ("type", choice("Kind of item for a query.", MUSIC_KINDS)),
                ],
                &[],
            ),
        ),
        t("spotify_pause", Group::Spotify, "Pause Spotify.", empty()),
        t("spotify_resume", Group::Spotify, "Resume Spotify.", empty()),
        t(
            "spotify_next",
            Group::Spotify,
            "Skip to the next Spotify track.",
            empty(),
        ),
        t(
            "spotify_previous",
            Group::Spotify,
            "Go to the previous Spotify track.",
            empty(),
        ),
        t(
            "spotify_queue",
            Group::Spotify,
            "Add a spotify: URI or the best match for a query to the queue.",
            object(
                vec![
                    ("uri", string("A spotify: URI.", 120)),
                    (
                        "query",
                        string("Search text; the best match is queued.", 120),
                    ),
                    ("type", choice("Kind of item for a query.", MUSIC_KINDS)),
                ],
                &[],
            ),
        ),
        t(
            "spotify_set_volume",
            Group::Spotify,
            "Set the Spotify player volume.",
            object(
                vec![("percent", integer("Volume 0 to 100.", 0, 100))],
                &["percent"],
            ),
        ),
        t(
            "spotify_now_playing",
            Group::Spotify,
            "Report what Spotify is playing.",
            empty(),
        ),
        t(
            "spotify_like",
            Group::Spotify,
            "Save or remove the current Spotify track in the library.",
            object(
                vec![("liked", boolean("true to save, false to remove."))],
                &["liked"],
            ),
        ),
        t(
            "navigate",
            Group::Navigation,
            "Start turn-by-turn guidance to a final destination in Waze or Google Maps. Give lat and lon when known. For a stop on the way use add_stop.",
            object(
                vec![
                    (
                        "destination",
                        string(
                            "Address, place name or a short description. Pass home or work as they are.",
                            200,
                        ),
                    ),
                    ("lat", number("Latitude of the destination.", -90.0, 90.0)),
                    (
                        "lon",
                        number("Longitude of the destination.", -180.0, 180.0),
                    ),
                    (
                        "app",
                        choice(
                            "Navigation app; the configured default when absent.",
                            &["waze", "google_maps"],
                        ),
                    ),
                    (
                        "replace",
                        boolean(
                            "true only when the driver clearly wants to go there instead of the active destination.",
                        ),
                    ),
                ],
                &["destination"],
            ),
        ),
        t(
            "add_stop",
            Group::Navigation,
            "Add a stop on the way and keep the active destination. Also for a place from search_places or find_fuel; give its lat and lon.",
            object(
                vec![
                    ("place", string("Address or place name of the stop.", 200)),
                    ("lat", number("Latitude of the stop.", -90.0, 90.0)),
                    ("lon", number("Longitude of the stop.", -180.0, 180.0)),
                ],
                &["place"],
            ),
        ),
        t(
            "remove_stops",
            Group::Navigation,
            "Remove the added stops and keep the destination. To end guidance use cancel_navigation.",
            empty(),
        ),
        t(
            "route_options",
            Group::Navigation,
            "List the alternative routes to the active destination, numbered, with time and roads.",
            empty(),
        ),
        t(
            "choose_route",
            Group::Navigation,
            "Take one of the routes just listed by route_options, by its number. The destination stays.",
            object(
                vec![("number", integer("Number from route_options.", 1, 9))],
                &["number"],
            ),
        ),
        t(
            "turn_map_with_car",
            Group::Navigation,
            "Make the map of Waze turn with the car again, when the driver asks for it because it \
             stays with north at the top or was moved away. A call does one step: back to the car, \
             or Waze's setting for north up.",
            empty(),
        ),
        t(
            "route_preferences",
            Group::Navigation,
            "Avoid or allow toll roads, highways or ferries. Give only what the driver mentioned.",
            object(
                vec![
                    ("avoid_tolls", boolean("true avoids, false allows.")),
                    ("avoid_highways", boolean("true avoids, false allows.")),
                    ("avoid_ferries", boolean("true avoids, false allows.")),
                ],
                &[],
            ),
        ),
        t(
            "trip_progress",
            Group::Navigation,
            "Report the arrival time, the minutes and distance left and the next turn, also of a route the driver started by hand.",
            object(
                vec![(
                    "only_turn",
                    boolean("true when the driver asks only for the next turn; answers at once."),
                )],
                &[],
            ),
        ),
        t(
            "report_road",
            Group::Navigation,
            "Report something on the road here to other drivers. The first call sends nothing: read back what will be reported, and call again with confirmed true only after the driver says yes.",
            object(
                vec![
                    ("kind", choice("What to report.", REPORT_KINDS)),
                    (
                        "confirmed",
                        boolean("true only after the driver confirmed the read-back."),
                    ),
                ],
                &["kind"],
            ),
        ),
        t(
            "search_places",
            Group::Navigation,
            "Search places by text near the car or an explicit point. Use before navigate for categories.",
            object(
                vec![
                    ("query", string("What to look for.", 120)),
                    (
                        "near",
                        choice("Search origin.", &["current_location", "explicit"]),
                    ),
                    (
                        "lat",
                        number("Origin latitude when near is explicit.", -90.0, 90.0),
                    ),
                    (
                        "lon",
                        number("Origin longitude when near is explicit.", -180.0, 180.0),
                    ),
                    (
                        "radius_km",
                        number("Search radius in kilometres.", 0.5, 50.0),
                    ),
                    ("limit", integer("How many results, 1 to 5.", 1, 5)),
                    ("open_now", boolean("Only places open now.")),
                ],
                &["query"],
            ),
        ),
        t(
            "find_fuel",
            Group::Navigation,
            "Find fuel stations near the car, or along the active route. Uses the remaining range when no radius is given.",
            object(
                vec![
                    ("along_route", boolean("Search along the active route.")),
                    (
                        "radius_km",
                        number("Search radius in kilometres.", 1.0, 100.0),
                    ),
                    ("limit", integer("How many results, 1 to 10.", 1, 10)),
                    ("brand", string("Preferred brand.", 40)),
                ],
                &[],
            ),
        ),
        t(
            "cancel_navigation",
            Group::Navigation,
            "Stop navigation guidance.",
            empty(),
        ),
        t(
            "navigation_status",
            Group::Navigation,
            "Report the navigation app and the active destination.",
            empty(),
        ),
        t(
            "usual_destinations",
            Group::Navigation,
            "Names of the places where the driver usually goes from here at this time, the likeliest first. Only when he asks for that, for example \"where do I usually go now\". Pass a name on to navigate as it is.",
            empty(),
        ),
        t(
            "phone_call",
            Group::Phone,
            "Call a contact or a number. The first call reads back who will be called; call again with confirmed true only after the driver says yes.",
            object(
                vec![
                    ("contact", string("Contact name as spoken.", 80)),
                    (
                        "number",
                        string("Phone number, digits with + * # ( ) - allowed.", 20),
                    ),
                    (
                        "confirmed",
                        boolean("true only after the driver confirmed the read-back."),
                    ),
                ],
                &[],
            ),
        ),
        t(
            "phone_answer",
            Group::Phone,
            "Answer the incoming call.",
            empty(),
        ),
        t(
            "phone_hang_up",
            Group::Phone,
            "End or reject the current call.",
            empty(),
        ),
        t(
            "phone_find_contact",
            Group::Phone,
            "Look up contacts by name.",
            object(
                vec![
                    ("query", string("Name to look up.", 80)),
                    ("limit", integer("How many results, 1 to 5.", 1, 5)),
                ],
                &["query"],
            ),
        ),
        t(
            "phone_status",
            Group::Phone,
            "Report the phone and call state.",
            empty(),
        ),
        t(
            "get_vehicle_state",
            Group::Vehicle,
            "Report position, speed, fuel, range, temperature and motion, with the age of each value.",
            empty(),
        ),
        t(
            "open_app",
            Group::Apps,
            "Bring an app to the car screen.",
            open_app_schema(BUILTIN_APPS),
        ),
        t(
            "restart_app",
            Group::Apps,
            "End an app and open it again. Only when the driver asks for a restart: when he says \
             that an app hangs or shows nothing, offer to restart that one app and wait for his \
             answer. Take all apps only when he asks for all of them. When a route or more would be \
             lost the first call restarts nothing: read back what is lost, and call again with \
             confirmed true only after the driver says yes.",
            restart_app_schema(BUILTIN_APPS),
        ),
        t("go_home", Group::Apps, "Return to the launcher.", empty()),
    ]
}

impl std::fmt::Debug for ToolDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolDeps").finish_non_exhaustive()
    }
}

/// Looks a tool up by name in the built-in set.
pub fn definition(name: &str) -> Option<&'static ToolDef> {
    definitions().iter().find(|d| d.name == name)
}

/// Services the tools call. Built once per process and shared.
#[derive(Clone)]
pub struct ToolDeps {
    /// Navigation.
    pub navigator: Arc<dyn Navigator>,
    /// Spotify.
    pub music: Arc<dyn MusicPlayer>,
    /// YouTube.
    pub video: Arc<dyn VideoPlayer>,
    /// Calls and contacts.
    pub telephony: Arc<dyn Telephony>,
    /// Screens and apps.
    pub launcher: Arc<dyn AppLauncher>,
    /// Latest vehicle state.
    pub vehicle: VehicleBus,
}

/// What the driver is asked before it is done. Only one question is open at a time, so that a yes
/// cannot be meant for another.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Question {
    Call {
        number: String,
        name: Option<String>,
        contact: Option<String>,
    },
    Report(ReportKind),
    /// The name of the app, or [`ALL_APPS`].
    Restart(String),
}

#[derive(Debug, Clone)]
struct Pending {
    what: Question,
    at: Instant,
    stage: Stage,
}

/// How far the confirmation has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The model has been told to read it back.
    Asked,
    /// A reply was played since.
    ReadBack,
    /// The driver's next turn is under way, and whether the words so far are a clear yes.
    Answered(bool),
}

impl Pending {
    fn asked(what: Question) -> Self {
        Self {
            what,
            at: Instant::now(),
            stage: Stage::Asked,
        }
    }

    fn agrees(&self, text: &str) -> bool {
        let known = |name: &Option<String>| name.as_deref().map(words).unwrap_or_default();
        let asked = match &self.what {
            Question::Call { name, contact, .. } => {
                let mut asked = words("call dial him her them number");
                asked.extend(known(name));
                asked.extend(known(contact));
                asked
            }
            Question::Report(kind) => {
                let mut asked = words("report send");
                asked.extend(words(spoken_report(*kind)));
                asked
            }
            Question::Restart(app) => {
                let mut asked = words("restart start them all of apps app again anew");
                asked.extend(words(&app.replace('_', " ")));
                asked
            }
        };
        is_clear_yes(text, &asked)
    }
}

/// Takes the open question when it is about the `same` thing, still inside the confirmation
/// window, and the driver has agreed to it in this turn. What the model says about that does not
/// count.
fn take_agreed(
    slot: &mut Option<Pending>,
    same: impl FnOnce(&Question) -> bool,
) -> Option<Question> {
    let pending = slot.as_ref()?;
    if pending.at.elapsed() > CALL_CONFIRM_WINDOW {
        *slot = None;
        return None;
    }
    if pending.stage != Stage::Answered(true) || !same(&pending.what) {
        return None;
    }
    slot.take().map(|p| p.what)
}

/// What the report says, for the read-back.
const fn spoken_report(kind: ReportKind) -> &'static str {
    match kind {
        ReportKind::Police => "police",
        ReportKind::Traffic => "a traffic jam",
        ReportKind::Crash => "a crash",
        ReportKind::Hazard => "a hazard on the road",
        ReportKind::Closure => "a closed road",
        ReportKind::BlockedLane => "a blocked lane",
        ReportKind::BadWeather => "bad weather",
    }
}

/// The tool implementations. One instance per voice session, so that a pending call read-back
/// cannot leak into another session, or one [`immediate`](CarTools::immediate) instance for the
/// external MCP transports.
pub struct CarTools {
    cfg: Arc<Config>,
    /// The same with what the driver has changed since.
    current: CurrentConfig,
    deps: ToolDeps,
    /// The tool set for this configuration ([`definitions_for`]).
    defs: Vec<ToolDef>,
    pending: Mutex<Option<Pending>>,
    /// Media actions validated during this turn, run once the car stream is closed.
    deferred: Mutex<Vec<(&'static str, Value)>>,
    /// Part of a voice session: media waits for the end of the reply, and calls can be
    /// confirmed in a later turn. Off for external MCP clients, which have neither.
    in_session: bool,
    /// Changes when the calls in progress are given up.
    stop: watch::Sender<()>,
}

impl std::fmt::Debug for CarTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CarTools").finish_non_exhaustive()
    }
}

impl CarTools {
    /// Creates the tool set of a voice session. Media actions are collected and only run by
    /// [`run_deferred`](Self::run_deferred).
    pub fn new(cfg: impl Into<CurrentConfig>, deps: ToolDeps) -> Self {
        Self::build(cfg.into(), deps, true)
    }

    /// Creates the tool set for clients outside a voice session ([`serve_http`],
    /// [`serve_stdio`]): media actions run at once, `report_road` is refused, and so is
    /// `phone_call` while `confirm_calls` is on, because nobody can be asked.
    pub fn immediate(cfg: impl Into<CurrentConfig>, deps: ToolDeps) -> Self {
        Self::build(cfg.into(), deps, false)
    }

    fn build(current: CurrentConfig, deps: ToolDeps, in_session: bool) -> Self {
        let cfg = current.get();
        let defs = definitions_for(&cfg);
        Self {
            cfg,
            current,
            deps,
            defs,
            pending: Mutex::new(None),
            deferred: Mutex::new(Vec::new()),
            in_session,
            stop: watch::Sender::new(()),
        }
    }

    /// Marks the start of a new driver turn with what was said, empty when that is not known. A
    /// read-back the driver has heard can be confirmed in this turn if that is a clear yes; any
    /// other one is dropped.
    pub fn begin_user_turn(&self, text: &str) {
        let mut pending = lock(&self.pending);
        *pending = pending.take().filter(|p| p.stage == Stage::ReadBack);
        if let Some(p) = pending.as_mut() {
            p.stage = Stage::Answered(p.agrees(text));
        }
    }

    /// The words of the current turn, when more of them become known after it has begun.
    pub fn user_said(&self, text: &str) {
        if let Some(p) = lock(&self.pending).as_mut()
            && matches!(p.stage, Stage::Answered(_))
        {
            p.stage = Stage::Answered(p.agrees(text));
        }
    }

    /// The driver has heard a reply that was made after the last call that [`asks_first`].
    pub fn reply_heard(&self) {
        if let Some(p) = lock(&self.pending).as_mut()
            && p.stage == Stage::Asked
        {
            p.stage = Stage::ReadBack;
        }
    }

    /// Drops a pending read-back (barge-in, cancel, end of session).
    pub fn clear_pending(&self) {
        *lock(&self.pending) = None;
    }

    /// Gives up every call in progress (a press, the end of the session). Dropping the client's
    /// side of a call does not do that: the MCP server would finish it, and an action would still
    /// happen, or a phone read-back be left behind, after the user had interrupted.
    pub fn cancel_running(&self) {
        self.stop.send_replace(());
    }

    /// The tools of this configuration, as validated and advertised.
    pub fn defs(&self) -> &[ToolDef] {
        &self.defs
    }

    /// True when media actions are waiting to run after the reply.
    pub fn has_deferred(&self) -> bool {
        !lock(&self.deferred).is_empty()
    }

    /// Drops the media actions waiting to run (barge-in, cancel, a call, a failed or timed-out
    /// session). Returns how many were dropped.
    pub fn clear_deferred(&self) -> usize {
        let dropped = std::mem::take(&mut *lock(&self.deferred)).len();
        if dropped > 0 {
            tracing::info!(dropped, "deferred media actions dropped");
        }
        dropped
    }

    /// Runs the media actions deferred during the turn, in order. Each one gets its tool
    /// timeout, so a service that hangs cannot hold up the next voice press. The model was
    /// told that the action was accepted, so the first failure is returned as a text for the
    /// screen.
    pub async fn run_deferred(&self) -> Option<String> {
        let mut failed = None;
        let items = std::mem::take(&mut *lock(&self.deferred));
        for (name, args) in items {
            let what = if name.starts_with("youtube_") {
                "video"
            } else {
                "music"
            };
            let could_not = |why: &str| format!("Could not start the {what}: {why}");
            // The car may have started to move since the action was accepted.
            if self.video_blocked(name, &args) {
                tracing::info!(tool = name, "deferred video not started: the car is moving");
                failed.get_or_insert_with(|| could_not("the car is moving"));
                continue;
            }
            let limit = Duration::from_millis(self.cfg.assistant.tools.timeout_ms(name));
            match tokio::time::timeout(limit, self.dispatch(name, &args)).await {
                Err(_) => {
                    tracing::warn!(
                        tool = name,
                        timeout_ms = limit.as_millis() as u64,
                        "deferred media action timed out"
                    );
                    failed.get_or_insert_with(|| could_not("it took too long"));
                }
                Ok(Err(e)) => {
                    tracing::warn!(tool = name, error = %e.message(), "deferred media action failed");
                    failed.get_or_insert_with(|| could_not(e.message()));
                }
                Ok(Ok(_)) => {}
            }
        }
        failed
    }

    /// Runs one tool call. Always returns a JSON object: `{"ok": true, ...}` or
    /// `{"ok": false, "kind": ..., "error": ...}`. Never panics on any input.
    pub async fn invoke(&self, name: &str, args: &Value) -> Value {
        let Some(def) = self.defs.iter().find(|d| d.name == name) else {
            return fail(&ServiceError::not_found("unknown tool"));
        };
        if let Err(msg) = schema::validate(&def.input_schema, args) {
            return fail(&ServiceError::invalid(msg));
        }
        if !self.cfg.assistant.tools.is_enabled(name) {
            return fail(&ServiceError::denied("this tool is turned off"));
        }
        if self.video_blocked(def.name, args) {
            return fail(&ServiceError::denied(
                "video is blocked while the car is moving",
            ));
        }
        if self.in_session && DEFERRED_TOOLS.contains(&def.name) {
            if let Err(e) = self.check_media_args(def.name, args) {
                return fail(&e);
            }
            let mut deferred = lock(&self.deferred);
            if deferred.len() >= MAX_DEFERRED {
                return fail(&ServiceError::denied("too many media actions in one turn"));
            }
            deferred.push((def.name, args.clone()));
            drop(deferred);
            return ok_with(json!({
                "deferred": true,
                "note": "the media starts after the reply has been spoken"
            }));
        }
        let limit = Duration::from_millis(self.cfg.assistant.tools.timeout_ms(def.name));
        let mut stop = self.stop.subscribe();
        let work = tokio::time::timeout(limit, self.dispatch(name, args));
        let done = tokio::select! {
            biased;
            _ = stop.changed() => {
                return json!({"ok": false, "kind": "cancelled", "error": "interrupted"});
            }
            done = work => done,
        };
        match done {
            Err(_) => timed_out(def.name),
            Ok(Ok(v)) => v,
            Ok(Err(e)) => fail(&e),
        }
    }

    fn video_blocked(&self, name: &str, args: &Value) -> bool {
        let opens_video = matches!(name, "open_app" | "restart_app")
            && opt_str(args, "app").and_then(|a| self.app_id(a)) == Some(AppId::YouTube);
        let shows_video = matches!(
            name,
            "youtube_search"
                | "youtube_play"
                | "youtube_resume"
                | "youtube_next"
                | "youtube_previous"
                | "youtube_fullscreen"
        ) || opens_video;
        if !shows_video {
            return false;
        }
        let state = self.deps.vehicle.snapshot();
        let cfg = self.current.get();
        let motion = cfg.motion(&state, Stamp::now());
        !cfg.safety.video_allowed(motion)
    }

    async fn dispatch(&self, name: &str, args: &Value) -> ServiceResult<Value> {
        match name {
            "youtube_search" => self.youtube_search(args).await,
            "youtube_play" => self.youtube_play(args).await,
            "youtube_pause" => self.video_op(self.deps.video.pause().await).await,
            "youtube_resume" => self.video_op(self.deps.video.resume().await).await,
            "youtube_mute" => self.video_op(self.deps.video.set_muted(true).await).await,
            "youtube_unmute" => self.video_op(self.deps.video.set_muted(false).await).await,
            "youtube_set_volume" => {
                let pct = pct_arg(args)?;
                self.video_op(self.deps.video.set_volume(pct).await).await
            }
            "youtube_seek" => {
                let to = seek_arg(args);
                self.video_op(self.deps.video.seek(to).await).await
            }
            "youtube_next" => self.video_op(self.deps.video.next().await).await,
            "youtube_previous" => self.video_op(self.deps.video.previous().await).await,
            "youtube_fullscreen" => {
                let on = args.get("on").and_then(Value::as_bool).unwrap_or(false);
                let launcher = &self.deps.launcher;
                // A window that nobody sees cannot fill the screen.
                if on && launcher.foreground().await? != AppId::YouTube {
                    launcher.launch(AppId::YouTube).await?;
                }
                self.video_op(self.deps.video.set_fullscreen(on).await)
                    .await
            }
            "youtube_close" => self.video_op(self.deps.video.close().await).await,
            "youtube_status" => {
                let mut status = self.deps.video.status().await?;
                // What the owner typed, and pages such as the sign-in, are nobody's business.
                status.text_field = None;
                status.url = status.url.filter(|u| is_youtube_page(u));
                Ok(ok_with(serde_json::to_value(status).unwrap_or(Value::Null)))
            }
            "spotify_search" => self.spotify_search(args).await,
            "spotify_play" => self.spotify_play(args).await,
            "spotify_pause" => self.music_op(self.deps.music.pause().await).await,
            "spotify_resume" => self.music_op(self.deps.music.resume().await).await,
            "spotify_next" => self.music_op(self.deps.music.next().await).await,
            "spotify_previous" => self.music_op(self.deps.music.previous().await).await,
            "spotify_queue" => self.spotify_queue(args).await,
            "spotify_set_volume" => {
                let pct = pct_arg(args)?;
                self.music_op(self.deps.music.set_volume(pct).await).await
            }
            "spotify_now_playing" => match self.deps.music.now_playing().await? {
                Some(np) => Ok(ok_with(json!({
                    "playing": np.playing,
                    "title": np.title,
                    "artist": np.artist,
                    "album": np.album,
                }))),
                None => Ok(ok_with(json!({"playing": false, "title": null}))),
            },
            "spotify_like" => {
                let liked = args.get("liked").and_then(Value::as_bool).unwrap_or(true);
                self.music_op(self.deps.music.set_liked(liked).await).await
            }
            "navigate" => self.navigate(args).await,
            "add_stop" => self.add_stop(args).await,
            "remove_stops" => Ok(done(
                self.deps.navigator.remove_stops().await,
                |()| json!({"removed": true}),
            )),
            "route_options" => self.route_options().await,
            "choose_route" => {
                // A whole number may come as 2.0.
                let number = args.get("number").and_then(Value::as_f64).unwrap_or(0.0) as u8;
                let taken = self.deps.navigator.choose_route(number).await;
                Ok(done(taken, |route| json!({"taken": route_json(&route)})))
            }
            "route_preferences" => self.route_preferences(args).await,
            "turn_map_with_car" => {
                let turned = self.deps.navigator.turn_map_with_car().await;
                Ok(done(turned, |step| match step {
                    MapTurn::BackToCar => json!({
                        "map": "follows the car again",
                        "note": "if it still has north at the top, call this again"
                    }),
                    MapTurn::NorthUpOff => json!({"map": "turns with the car"}),
                }))
            }
            "trip_progress" => self.trip_progress(args).await,
            "report_road" => self.report_road(args).await,
            "search_places" => self.search_places(args).await,
            "find_fuel" => self.find_fuel(args).await,
            "cancel_navigation" => self.nav_op(self.deps.navigator.cancel().await).await,
            "navigation_status" => {
                let mut st = self.deps.navigator.status().await?;
                let by_hand = st.navigating && st.destination.is_none();
                if !self.in_session {
                    // Where he usually goes is for the driver alone.
                    st.destination = st
                        .destination
                        .filter(|d| d.source != DestinationSource::Learned);
                }
                Ok(ok_with(json!({
                    "ready": st.ready,
                    "navigating": st.navigating,
                    "app": st.app.map(NavApp::display_name),
                    "destination": st.destination.map(|d| d.label),
                    "note": by_hand.then_some(
                        "The driver started this route in the app; its destination is not known here."
                    ),
                })))
            }
            "usual_destinations" => self.usual_destinations().await,
            "phone_call" => self.phone_call(args).await,
            "phone_answer" => self.phone_op(self.deps.telephony.answer().await).await,
            "phone_hang_up" => {
                *lock(&self.pending) = None;
                self.phone_op(self.deps.telephony.hang_up().await).await
            }
            "phone_find_contact" => self.phone_find_contact(args).await,
            "phone_status" => {
                let st = self.deps.telephony.call_state().await?;
                Ok(ok_with(json!({
                    "phone_connected": st.phone_connected,
                    "phone_name": st.phone_name,
                    "status": st.status,
                    "name": st.name,
                    "muted": st.muted,
                    "waiting": st.waiting.map(|w| w.name.unwrap_or_else(|| "unknown caller".into())),
                })))
            }
            "get_vehicle_state" => {
                let state = self.deps.vehicle.snapshot();
                let value =
                    crate::prompt::vehicle_json_full(&state, &self.current.get(), Stamp::now());
                Ok(ok_with(value))
            }
            "open_app" => self.open_app(args).await,
            "restart_app" => self.restart_app(args).await,
            "go_home" => {
                self.deps.launcher.go_home().await?;
                Ok(ok_with(json!({"screen": "home"})))
            }
            other => Err(ServiceError::not_found(format!("unknown tool {other}"))),
        }
    }

    async fn youtube_search(&self, args: &Value) -> ServiceResult<Value> {
        let query = str_arg(args, "query")?;
        let limit = usize_arg(args, "limit", 3);
        let items = self.deps.video.search(query, limit).await?;
        let results: Vec<Value> = items
            .iter()
            .map(|v| json!({"id": v.id, "title": v.title, "channel": v.channel, "duration_s": v.duration_s, "url": v.url}))
            .collect();
        Ok(ok_with(json!({"results": results})))
    }

    async fn youtube_play(&self, args: &Value) -> ServiceResult<Value> {
        let target = self.video_target(args)?;
        let started = self.deps.video.play(target).await?;
        let url = Some(started.url).filter(|u| is_youtube_page(u));
        Ok(ok_with(json!({"title": started.title, "url": url})))
    }

    /// Checks the arguments of a deferred media action now, so a bad target is reported to
    /// the model at once instead of after the reply.
    fn check_media_args(&self, name: &str, args: &Value) -> ServiceResult<()> {
        match name {
            "spotify_play" => music_target(args).map(|_| ()),
            "spotify_queue" => music_target(args)?
                .map(|_| ())
                .ok_or_else(|| ServiceError::invalid("say what to queue")),
            "youtube_play" => self.video_target(args).map(|_| ()),
            _ => Ok(()),
        }
    }

    /// Validates the play arguments and builds the target. Untrusted input: the URL is
    /// normalised, its scheme and userinfo are refused, and its host must be allowed.
    fn video_target(&self, args: &Value) -> ServiceResult<VideoTarget> {
        if let Some(id) = opt_str(args, "id") {
            if !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(ServiceError::invalid(
                    "the video id has unexpected characters",
                ));
            }
            Ok(VideoTarget::Id { id: id.to_string() })
        } else if let Some(url) = opt_str(args, "url") {
            let parsed =
                url::Url::parse(url).map_err(|_| ServiceError::invalid("the URL is not valid"))?;
            if parsed.scheme() != "https" {
                return Err(ServiceError::invalid("the link must be an https address"));
            }
            if !parsed.username().is_empty()
                || parsed.password().is_some()
                || parsed.port().is_some()
            {
                return Err(ServiceError::invalid(
                    "the link must not carry credentials or a port",
                ));
            }
            let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
            if !self
                .cfg
                .apps
                .youtube
                .allowed_hosts
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&host))
            {
                return Err(ServiceError::denied("only YouTube links can be played"));
            }
            Ok(VideoTarget::Url {
                url: parsed.to_string(),
            })
        } else if let Some(query) = opt_str(args, "query") {
            Ok(VideoTarget::Search {
                query: query.to_string(),
            })
        } else {
            Err(ServiceError::invalid("say what to play"))
        }
    }

    async fn video_op(&self, result: ServiceResult<()>) -> ServiceResult<Value> {
        result?;
        Ok(ok_with(json!({})))
    }

    async fn spotify_search(&self, args: &Value) -> ServiceResult<Value> {
        let query = str_arg(args, "query")?;
        let kinds: Vec<MusicKind> = opt_str(args, "type")
            .and_then(music_kind)
            .into_iter()
            .collect();
        let limit = usize_arg(args, "limit", 3);
        let items = self.deps.music.search(query, &kinds, limit).await?;
        let results: Vec<Value> = items
            .iter()
            .map(
                |i| json!({"kind": i.kind, "title": i.title, "subtitle": i.subtitle, "uri": i.uri}),
            )
            .collect();
        Ok(ok_with(json!({"results": results})))
    }

    async fn spotify_play(&self, args: &Value) -> ServiceResult<Value> {
        match music_target(args)? {
            None => {
                self.music_op(self.deps.music.resume().await).await?;
                Ok(ok_with(json!({"resumed": true})))
            }
            Some(target) => {
                let item = self.deps.music.play(target).await?;
                Ok(ok_with(
                    json!({"title": item.title, "subtitle": item.subtitle, "uri": item.uri}),
                ))
            }
        }
    }

    async fn spotify_queue(&self, args: &Value) -> ServiceResult<Value> {
        let target =
            music_target(args)?.ok_or_else(|| ServiceError::invalid("say what to queue"))?;
        let item = self.deps.music.queue(target).await?;
        Ok(ok_with(json!({"queued": item.title, "uri": item.uri})))
    }

    async fn music_op(&self, result: ServiceResult<()>) -> ServiceResult<Value> {
        result?;
        Ok(ok_with(json!({})))
    }

    /// The place the driver named. Home and work are the addresses from the configuration.
    fn destination(&self, text: &str) -> Destination {
        let nav = &self.cfg.nav;
        let known = match text.trim().to_lowercase().as_str() {
            "home" => nav.home.as_deref().map(|address| ("Home", address)),
            "work" => nav.work.as_deref().map(|address| ("Work", address)),
            _ => None,
        };
        match known {
            Some((label, address)) if !address.trim().is_empty() => Destination {
                label: label.into(),
                ..Destination::from_query(address.trim(), DestinationSource::Assistant)
            },
            _ => Destination::from_query(text, DestinationSource::Assistant),
        }
    }

    /// The place in the argument `key`, at `lat` and `lon` when both are given.
    fn place_arg(&self, args: &Value, key: &str) -> ServiceResult<Destination> {
        let text = str_arg(args, key)?;
        let destination = match (
            args.get("lat").and_then(Value::as_f64),
            args.get("lon").and_then(Value::as_f64),
        ) {
            (Some(lat), Some(lon)) => Destination::from_coords(
                text,
                GeoPoint::new(lat, lon),
                DestinationSource::Assistant,
            ),
            _ => self.destination(text),
        };
        destination
            .validate()
            .map_err(|e| ServiceError::invalid(e.to_string()))?;
        Ok(destination)
    }

    async fn navigate(&self, args: &Value) -> ServiceResult<Value> {
        let destination = self.place_arg(args, "destination")?;
        let app = match opt_str(args, "app") {
            Some(a) => NavApp::parse_loose(a),
            None => Some(self.current.get().nav.default_app),
        };
        // Outside a session the banner on the screen asks, as for a destination from a phone.
        let replace = self.in_session && flag(args, "replace") == Some(true);
        if self.in_session
            && !replace
            && let Ok(status) = self.deps.navigator.status().await
            && status.navigating
        {
            return Ok(json!({
                "ok": false,
                "kind": "route_active",
                "error": "not started: a route is already active",
                "active_destination": status.destination.map(|d| d.label),
                "instruction": "Ask the driver whether to go there instead (navigate with replace true) or to stop there on the way (add_stop). If he has already said which, do that now.",
            }));
        }
        let outcome = self
            .deps
            .navigator
            .navigate(NavRequest {
                destination,
                app,
                action: NavAction::Navigate,
                replace_active: replace,
            })
            .await?;
        if outcome.status == NavDelivery::Failed {
            return Err(ServiceError::backend(
                outcome.reason.unwrap_or_else(|| "navigation failed".into()),
            ));
        }
        Ok(ok_with(json!({
            "status": outcome.status,
            "app": outcome.app.display_name(),
            "destination": outcome.destination.label,
            "candidates": candidate_names(&outcome),
            "note": open_step(outcome.status).map(str::to_owned).or(outcome.reason),
        })))
    }

    /// Names only: where the places are stays in the car.
    async fn usual_destinations(&self) -> ServiceResult<Value> {
        if !self.in_session {
            return Err(ServiceError::denied(
                "only the driver can ask for this, by voice",
            ));
        }
        let names = self.deps.navigator.usual_now().await?;
        let note = names
            .is_empty()
            .then_some("Not enough was learned to say where he goes at this time.");
        Ok(ok_with(json!({"places": names, "note": note})))
    }

    async fn add_stop(&self, args: &Value) -> ServiceResult<Value> {
        let stop = self.place_arg(args, "place")?;
        let added = match self.deps.navigator.add_stop(stop).await {
            Ok(outcome) if outcome.status == NavDelivery::Failed => Err(ServiceError::backend(
                outcome
                    .reason
                    .unwrap_or_else(|| "the stop was not added".into()),
            )),
            other => other,
        };
        Ok(done(added, |outcome| {
            json!({
                "added": outcome.status == NavDelivery::Started,
                "stop": outcome.destination.label,
                "candidates": candidate_names(&outcome),
                "note": open_step(outcome.status),
            })
        }))
    }

    async fn route_options(&self) -> ServiceResult<Value> {
        let routes = match self.deps.navigator.route_options().await {
            Ok(routes) if routes.is_empty() => {
                Err(ServiceError::not_found("the app shows no routes"))
            }
            other => other,
        };
        Ok(looked_up(
            routes,
            |routes| json!({"routes": routes.iter().take(5).map(route_json).collect::<Vec<_>>()}),
        ))
    }

    async fn route_preferences(&self, args: &Value) -> ServiceResult<Value> {
        let roads = RoutePreferences {
            avoid_tolls: flag(args, "avoid_tolls"),
            avoid_highways: flag(args, "avoid_highways"),
            avoid_ferries: flag(args, "avoid_ferries"),
        };
        if roads == RoutePreferences::default() {
            return Err(ServiceError::invalid("say which roads to avoid or allow"));
        }
        let set = self.deps.navigator.set_route_preferences(roads).await;
        Ok(done(set, |()| json!({"set": without_nulls(json!(roads))})))
    }

    async fn trip_progress(&self, args: &Value) -> ServiceResult<Value> {
        let navigator = &self.deps.navigator;
        let read = if flag(args, "only_turn") == Some(true) {
            navigator.next_turn().await
        } else {
            navigator.progress().await
        };
        let progress = match read {
            Ok(p) if p == RouteProgress::default() => {
                Err(ServiceError::not_found("the app shows no trip"))
            }
            other => other,
        };
        Ok(looked_up(progress, |p| from_screen(json!(p))))
    }

    /// Other people see a report, so the driver is always asked first.
    async fn report_road(&self, args: &Value) -> ServiceResult<Value> {
        if !self.in_session {
            return Err(ServiceError::denied(
                "reports need a spoken confirmation in a voice session",
            ));
        }
        let kind: ReportKind = serde_json::from_value(args["kind"].clone())
            .map_err(|_| ServiceError::invalid("unknown kind of report"))?;
        let what = Question::Report(kind);
        if flag(args, "confirmed") == Some(true) {
            // Gone before it is sent: another try needs another yes.
            let agreed = take_agreed(&mut lock(&self.pending), |asked| *asked == what);
            if agreed.is_some() {
                let sent = self.deps.navigator.report(kind).await;
                return Ok(done(sent, |()| json!({"reported": spoken_report(kind)})));
            }
        }
        *lock(&self.pending) = Some(Pending::asked(what));
        Ok(ok_with(json!({
            "needs_confirmation": true,
            "will_report": spoken_report(kind),
            "instruction": "Nothing was sent. Ask the driver whether to report this to other drivers and call again with confirmed true only after an explicit yes.",
        })))
    }

    async fn search_places(&self, args: &Value) -> ServiceResult<Value> {
        let text = str_arg(args, "query")?.to_string();
        let near = match opt_str(args, "near") {
            Some("explicit") => Some(point_arg(args)?),
            _ => self.car_position(),
        };
        let query = PlaceQuery {
            text,
            near,
            radius_km: args
                .get("radius_km")
                .and_then(Value::as_f64)
                .map(|v| v as f32),
            limit: args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v.min(5) as u8),
            open_now: args
                .get("open_now")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        let places = self.deps.navigator.search_places(query).await?;
        Ok(ok_with(json!({"results": places_json(&places, 5)})))
    }

    async fn find_fuel(&self, args: &Value) -> ServiceResult<Value> {
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map_or(5, |v| v.clamp(1, 10) as usize);
        let query = FuelQuery {
            along_route: args
                .get("along_route")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            near: self.car_position(),
            radius_km: args
                .get("radius_km")
                .and_then(Value::as_f64)
                .map(|v| v as f32),
            limit: u8::try_from(limit).ok(),
            brand: opt_str(args, "brand").map(str::to_string),
        };
        let places = self.deps.navigator.find_fuel(query).await?;
        Ok(ok_with(json!({"results": places_json(&places, limit)})))
    }

    async fn nav_op(&self, result: ServiceResult<()>) -> ServiceResult<Value> {
        result?;
        Ok(ok_with(json!({})))
    }

    async fn phone_op(&self, result: ServiceResult<()>) -> ServiceResult<Value> {
        result?;
        Ok(ok_with(json!({})))
    }

    async fn phone_find_contact(&self, args: &Value) -> ServiceResult<Value> {
        let query = str_arg(args, "query")?;
        let limit = usize_arg(args, "limit", 3);
        let contacts = self.deps.telephony.find_contacts(query, limit).await?;
        let list: Vec<Value> = contacts
            .iter()
            .map(|c| json!({"name": c.name, "numbers": c.numbers.iter().map(|n| mask(&n.number)).collect::<Vec<_>>()}))
            .collect();
        Ok(ok_with(json!({"contacts": list})))
    }

    async fn phone_call(&self, args: &Value) -> ServiceResult<Value> {
        if !self.in_session && self.cfg.assistant.tools.confirm_calls {
            return Err(ServiceError::denied(
                "calls need a spoken confirmation in a voice session",
            ));
        }
        let contact = opt_str(args, "contact");
        let number_arg = opt_str(args, "number");
        if contact.is_none() && number_arg.is_none() {
            return Err(ServiceError::invalid("say who to call"));
        }
        if let Some(n) = number_arg {
            check_number(n)?;
        }
        let confirmed = args
            .get("confirmed")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if confirmed && let Some((number, name)) = self.take_agreed_call(contact, number_arg) {
            self.deps.telephony.dial(&number).await?;
            return Ok(ok_with(json!({
                "dialed": true,
                "name": name,
            })));
        }

        let (number, name, alternatives) = match number_arg {
            Some(n) => (n.to_string(), None, Vec::new()),
            None => {
                let query = contact.unwrap_or_default();
                let found = self.deps.telephony.find_contacts(query, 3).await?;
                let first = found
                    .first()
                    .ok_or_else(|| ServiceError::not_found(format!("no contact named {query}")))?;
                let number = first
                    .numbers
                    .iter()
                    .find(|n| n.label.eq_ignore_ascii_case("mobile"))
                    .or_else(|| first.numbers.first())
                    .ok_or_else(|| {
                        ServiceError::not_found(format!("{} has no number", first.name))
                    })?
                    .number
                    .clone();
                let alternatives: Vec<String> =
                    found.iter().skip(1).map(|c| c.name.clone()).collect();
                (number, Some(first.name.clone()), alternatives)
            }
        };
        check_number(&number)?;

        if !self.cfg.assistant.tools.confirm_calls {
            self.deps.telephony.dial(&number).await?;
            return Ok(ok_with(json!({"dialed": true, "name": name})));
        }

        *lock(&self.pending) = Some(Pending::asked(Question::Call {
            number: number.clone(),
            name: name.clone(),
            contact: contact.map(str::to_string),
        }));
        Ok(ok_with(json!({
            "needs_confirmation": true,
            "resolved": {
                "name": name.clone().unwrap_or_else(|| "the number".into()),
                "number_masked": mask(&number),
            },
            "alternatives": alternatives,
            "instruction": "Read the name back to the driver and call again with confirmed true only after an explicit yes.",
        })))
    }

    /// The number and name of the call the driver has agreed to, when `contact` or `number`
    /// matches it ([`take_agreed`]).
    fn take_agreed_call(
        &self,
        wanted_contact: Option<&str>,
        wanted_number: Option<&str>,
    ) -> Option<(String, Option<String>)> {
        let agreed = take_agreed(&mut lock(&self.pending), |asked| match asked {
            Question::Call {
                number, contact, ..
            } => {
                let same_contact = wanted_contact.is_some_and(|c| {
                    contact
                        .as_deref()
                        .is_some_and(|p| p.eq_ignore_ascii_case(c))
                });
                same_contact || wanted_number.is_some_and(|n| digits(n) == digits(number))
            }
            Question::Report(_) | Question::Restart(_) => false,
        });
        match agreed {
            Some(Question::Call { number, name, .. }) => Some((number, name)),
            _ => None,
        }
    }

    async fn open_app(&self, args: &Value) -> ServiceResult<Value> {
        let name = str_arg(args, "app")?;
        let app = self
            .app_id(name)
            .ok_or_else(|| ServiceError::invalid("unknown app"))?;
        self.deps.launcher.launch(app).await?;
        Ok(ok_with(json!({"opened": name})))
    }

    /// What a restart of this app, or of all (`None`), takes away for good or for long.
    async fn lost_by_restart(&self, app: Option<&AppId>) -> Option<&'static str> {
        let status = self.deps.navigator.status().await;
        let route = status.as_ref().is_ok_and(|s| s.navigating);
        let Some(app) = app else {
            return Some(if route {
                "All apps are away for about a minute, and the route that runs ends."
            } else {
                "All apps are away for about a minute."
            });
        };
        let its_route = app.nav_app()?;
        let status = status.ok()?;
        let unknown = route
            && status.destination.is_none()
            && status.app.is_none_or(|guiding| guiding == its_route);
        unknown
            .then_some("The route that was started by hand in it ends and cannot be brought back.")
    }

    /// Whether the driver has said yes to this restart. If not he is to be asked.
    fn agreed_to_restart(&self, name: &str, args: &Value) -> ServiceResult<bool> {
        if !self.in_session {
            return Err(ServiceError::denied(
                "this restart needs a spoken confirmation in a voice session",
            ));
        }
        let what = Question::Restart(name.to_lowercase());
        if flag(args, "confirmed") == Some(true)
            && take_agreed(&mut lock(&self.pending), |asked| *asked == what).is_some()
        {
            return Ok(true);
        }
        *lock(&self.pending) = Some(Pending::asked(what));
        Ok(false)
    }

    async fn restart_app(&self, args: &Value) -> ServiceResult<Value> {
        let name = str_arg(args, "app")?;
        let app = if name.eq_ignore_ascii_case(ALL_APPS) {
            None
        } else {
            let app = self.app_id(name);
            Some(app.ok_or_else(|| ServiceError::invalid("unknown app"))?)
        };
        if let Some(lost) = self.lost_by_restart(app.as_ref()).await
            && !self.agreed_to_restart(name, args)?
        {
            return Ok(ok_with(json!({
                "needs_confirmation": true,
                "will_restart": name,
                "lost": lost,
                "instruction": "Nothing was restarted. Tell the driver what is lost, ask whether to go on, and call again with confirmed true only after an explicit yes.",
            })));
        }
        let Some(app) = app else {
            match self.deps.music.restart().await {
                // Spotify is turned off, or plays on another device.
                Ok(_) | Err(ServiceError::NotSupported(_)) => {}
                Err(e) => return Err(e),
            }
            self.deps.launcher.restart_all().await?;
            return Ok(ok_with(json!({
                "restarting": ALL_APPS,
                "note": "the apps are back in about a minute"
            })));
        };
        if app == AppId::Spotify {
            self.deps.music.restart().await?;
        } else {
            self.deps.launcher.restart(app).await?;
        }
        Ok(ok_with(json!({"restarted": name})))
    }

    /// Maps an `open_app` name to an app: an extra Android app from the configuration by its
    /// title or package name, else one of the built-in screens. The assistant overlay itself
    /// is not something the model may open.
    fn app_id(&self, name: &str) -> Option<AppId> {
        let wanted = name.trim();
        let extra = self
            .cfg
            .apps
            .waydroid
            .extra_apps
            .iter()
            .find(|(package, title)| {
                title.trim().eq_ignore_ascii_case(wanted) || package == wanted
            });
        if let Some((package, _)) = extra {
            return Some(AppId::Android(package.clone()));
        }
        AppId::parse_loose(wanted).filter(|app| *app != AppId::Assistant)
    }

    fn car_position(&self) -> Option<GeoPoint> {
        self.deps
            .vehicle
            .snapshot()
            .fresh_position(Stamp::now(), self.cfg.vehicle.max_age_ms)
    }
}

/// Serves the tool set over MCP. Used in-process by [`crate::bridge::ToolBridge`]
/// and, when `mcp.http_enabled` is set, over loopback HTTP.
#[derive(Clone, Debug)]
pub struct McpServer {
    tools: Arc<CarTools>,
    name: String,
}

impl McpServer {
    /// Wraps a tool set, announced as [`SERVER_NAME`].
    pub fn new(tools: Arc<CarTools>) -> Self {
        Self::with_name(tools, SERVER_NAME.to_string())
    }

    /// Wraps a tool set under the name from `mcp.server_name`.
    pub fn with_name(tools: Arc<CarTools>, name: String) -> Self {
        Self { tools, name }
    }
}

/// Starts the in-process MCP server for `tools` and connects a client to it over a duplex
/// pipe. No socket, no authentication surface. Used by [`crate::bridge::ToolBridge`].
pub async fn serve_in_process(
    tools: Arc<CarTools>,
) -> Result<(RunningService<RoleClient, ()>, JoinHandle<()>), AssistantError> {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let server = McpServer::new(tools);
    let server_task = tokio::spawn(async move {
        match server.serve(server_io).await {
            Ok(running) => {
                if let Err(e) = running.waiting().await {
                    tracing::warn!(error = %e, "tool server stopped with an error");
                }
            }
            Err(e) => tracing::warn!(error = %e, "tool server failed to start"),
        }
    });
    let client = ()
        .serve(client_io)
        .await
        .map_err(|e| AssistantError::Config(format!("tool client did not start: {e}")))?;
    Ok((client, server_task))
}

/// Serves the tools over streamable HTTP at `/mcp` on the configured loopback address, until
/// `shutdown`. Refuses any address that is not loopback: the endpoint has no authentication.
/// `tools` must be a [`CarTools::immediate`] instance.
pub async fn serve_http(
    tools: Arc<CarTools>,
    cfg: &McpConfig,
    mut shutdown: Shutdown,
) -> Result<(), AssistantError> {
    let addr: SocketAddr = cfg
        .http_bind
        .parse()
        .map_err(|_| AssistantError::Config("mcp.http_bind is not an address".into()))?;
    if !addr.ip().is_loopback() {
        return Err(AssistantError::Config(
            "mcp.http_bind must be a loopback address".into(),
        ));
    }
    require_immediate(&tools)?;
    let name = cfg.server_name.clone();
    let factory_tools = Arc::clone(&tools);
    let service = StreamableHttpService::new(
        move || {
            Ok(McpServer::with_name(
                Arc::clone(&factory_tools),
                name.clone(),
            ))
        },
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().with_json_response(true),
    );
    let app = axum::Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| AssistantError::Config(format!("cannot bind the MCP endpoint: {e}")))?;
    tracing::info!(%addr, "MCP endpoint listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move { shutdown.wait().await })
        .await
        .map_err(|e| AssistantError::Network(format!("MCP endpoint stopped: {e}")))
}

/// The tools of a voice session would tell an external client "ok" for media that never starts.
fn require_immediate(tools: &CarTools) -> Result<(), AssistantError> {
    if tools.in_session {
        return Err(AssistantError::Config(
            "external MCP transports need CarTools::immediate".into(),
        ));
    }
    Ok(())
}

/// Serves the tools over stdin and stdout until the client disconnects. `tools` must be a
/// [`CarTools::immediate`] instance.
pub async fn serve_stdio(tools: Arc<CarTools>, server_name: &str) -> Result<(), AssistantError> {
    require_immediate(&tools)?;
    let server = McpServer::with_name(tools, server_name.to_string());
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| AssistantError::Config(format!("stdio server did not start: {e}")))?;
    running
        .waiting()
        .await
        .map(|_| ())
        .map_err(|e| AssistantError::Protocol(format!("stdio server stopped: {e}")))
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> InitializeResult {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(&self.name, env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Vehicle tools for the in-car assistant. Every result is a JSON object with ok.",
            )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = self
            .tools
            .defs
            .iter()
            .filter(|d| self.tools.cfg.assistant.tools.is_enabled(d.name))
            .map(|d| {
                let schema: Map<String, Value> =
                    d.input_schema.as_object().cloned().unwrap_or_default();
                Tool::new_with_raw(
                    Cow::Borrowed(d.name),
                    Some(Cow::Borrowed(d.description)),
                    schema,
                )
            })
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = Value::Object(request.arguments.unwrap_or_default());
        let value = self.tools.invoke(&request.name, &args).await;
        Ok(CallToolResult::success(vec![ContentBlock::text(value.to_string())]).into())
    }
}

fn fail(e: &ServiceError) -> Value {
    json!({"ok": false, "kind": e.kind(), "error": e.message()})
}

/// The result of an action in the navigation app, with what to tell the driver when it failed.
fn done<T>(result: ServiceResult<T>, ok: impl FnOnce(T) -> Value) -> Value {
    let e = match result {
        Ok(v) => return ok_with(ok(v)),
        Err(e) => e,
    };
    let instruction = match e {
        ServiceError::NotSupported(_) => {
            "Tell the driver that you cannot do this in the navigation app. It was not done."
        }
        ServiceError::Unavailable(_) => {
            "Tell the driver that you cannot reach the navigation app right now, so this did not work as far as you can tell."
        }
        ServiceError::Timeout(_) | ServiceError::Backend(_) => NOT_SURE,
        _ => "Tell the driver that it did not work, and why. Never say it was done.",
    };
    failed_with(&e, instruction)
}

/// The same for something read from the navigation app.
fn looked_up<T>(result: ServiceResult<T>, ok: impl FnOnce(T) -> Value) -> Value {
    match result {
        Ok(v) => ok_with(ok(v)),
        Err(e) => failed_with(
            &e,
            "Tell the driver that you cannot see this in the navigation app right now. Do not guess.",
        ),
    }
}

fn failed_with(e: &ServiceError, instruction: &str) -> Value {
    let mut out = fail(e);
    out["instruction"] = json!(instruction);
    out
}

/// What is still missing after a request to the navigation app, if anything.
fn open_step(status: NavDelivery) -> Option<&'static str> {
    match status {
        NavDelivery::Started | NavDelivery::Saved => None,
        NavDelivery::PendingConfirm => Some("not done yet: a banner on the screen waits for a tap"),
        NavDelivery::NeedsTap => Some("not done yet: the app waits for a tap on the screen"),
        NavDelivery::Queued => Some("not done yet: the navigation app is not ready"),
        NavDelivery::NeedsChoice => Some("not done: ask which of the candidates is meant"),
        NavDelivery::Failed => Some("not done"),
    }
}

fn candidate_names(outcome: &NavOutcome) -> Vec<String> {
    let places = outcome.candidates.iter().take(3);
    places.map(|p| short(&p.name)).collect()
}

fn route_json(route: &RouteOption) -> Value {
    from_screen(json!(route))
}

/// Longest text of a navigation app that the model gets, characters. Users of
/// Waze can edit names of places; a real one needs no more.
const MAX_SCREEN_TEXT: usize = 80;

fn short(text: &str) -> String {
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    words.chars().take(MAX_SCREEN_TEXT).collect()
}

/// What a navigation app shows, with short texts and without the unknown.
fn from_screen(value: Value) -> Value {
    let mut value = without_nulls(value);
    for field in value.as_object_mut().into_iter().flat_map(Map::values_mut) {
        if let Value::String(text) = field {
            *text = short(text);
        }
    }
    value
}

/// Leaves out what is not known, so that the model does not mention it.
fn without_nulls(mut value: Value) -> Value {
    if let Some(map) = value.as_object_mut() {
        map.retain(|_, v| !v.is_null());
    }
    value
}

fn ok_with(value: Value) -> Value {
    let mut map = match value {
        Value::Object(m) => m,
        other => {
            let mut m = Map::new();
            m.insert("value".into(), other);
            m
        }
    };
    map.insert("ok".into(), Value::Bool(true));
    Value::Object(map)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> ServiceResult<&'a str> {
    opt_str(args, key)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ServiceError::invalid(format!("{key} is missing")))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn flag(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn usize_arg(args: &Value, key: &str, default: usize) -> usize {
    args.get(key)
        .and_then(Value::as_u64)
        .map_or(default, |v| v.clamp(1, 5) as usize)
}

fn pct_arg(args: &Value) -> ServiceResult<u8> {
    args.get("percent")
        .and_then(Value::as_u64)
        .filter(|v| *v <= 100)
        .map(|v| v as u8)
        .ok_or_else(|| ServiceError::invalid("percent must be 0 to 100"))
}

fn seek_arg(args: &Value) -> SeekTo {
    let seconds = args.get("seconds").and_then(Value::as_f64).unwrap_or(0.0);
    if args
        .get("relative")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        SeekTo::Relative { seconds }
    } else {
        SeekTo::Absolute { seconds }
    }
}

fn point_arg(args: &Value) -> ServiceResult<GeoPoint> {
    let lat = args.get("lat").and_then(Value::as_f64);
    let lon = args.get("lon").and_then(Value::as_f64);
    match (lat, lon) {
        (Some(la), Some(lo)) => {
            let p = GeoPoint::new(la, lo);
            if p.is_valid() {
                Ok(p)
            } else {
                Err(ServiceError::invalid("the coordinates are not valid"))
            }
        }
        _ => Err(ServiceError::invalid("explicit search needs lat and lon")),
    }
}

fn music_kind(text: &str) -> Option<MusicKind> {
    Some(match text {
        "track" => MusicKind::Track,
        "album" => MusicKind::Album,
        "playlist" => MusicKind::Playlist,
        "artist" => MusicKind::Artist,
        "show" => MusicKind::Show,
        "episode" => MusicKind::Episode,
        _ => return None,
    })
}

/// Accepts `spotify:<kind>:<id>` and `spotify:user:<name>:playlist:<id>` only, with
/// alphanumeric parts of 1 to 64 characters. Anything else could reach an intent or URL.
fn valid_spotify_uri(uri: &str) -> bool {
    let part_ok =
        |s: &str| (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric());
    let parts: Vec<&str> = uri.split(':').collect();
    match parts.as_slice() {
        ["spotify", kind, id] => MUSIC_KINDS.contains(kind) && part_ok(id),
        ["spotify", "user", user, "playlist", id] => part_ok(user) && part_ok(id),
        _ => false,
    }
}

fn music_target(args: &Value) -> ServiceResult<Option<MusicTarget>> {
    if let Some(uri) = opt_str(args, "uri") {
        if !valid_spotify_uri(uri) {
            return Err(ServiceError::invalid("that is not a Spotify URI"));
        }
        return Ok(Some(MusicTarget::Uri {
            uri: uri.to_string(),
        }));
    }
    if let Some(query) = opt_str(args, "query") {
        return Ok(Some(MusicTarget::Search {
            query: query.to_string(),
            kind: opt_str(args, "type").and_then(music_kind),
        }));
    }
    Ok(None)
}

/// `true` for a page of YouTube itself. Other Google pages, such as accounts.youtube.com, can
/// carry personal data in the address.
fn is_youtube_page(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        matches!(
            u.host_str(),
            Some(
                "youtube.com"
                    | "www.youtube.com"
                    | "m.youtube.com"
                    | "music.youtube.com"
                    | "youtu.be"
            )
        )
    })
}

/// Lower-case words without punctuation.
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace(['\'', '\u{2019}'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !matches!(*w, "uh" | "um" | "oh"))
        .map(str::to_string)
        .collect()
}

/// `true` when `text` is nothing but a yes to "shall I call ...?": it opens with one of a few
/// phrases, and what follows adds nothing but politeness or words of the question
/// (`asked`). Everything else, a question included, is not a yes: asking again costs little.
fn is_clear_yes(text: &str, asked: &[String]) -> bool {
    const OPENINGS: &[&[&str]] = &[
        &["yes"],
        &["yeah"],
        &["yep"],
        &["yup"],
        &["sure"],
        &["ok"],
        &["okay"],
        &["correct"],
        &["absolutely"],
        &["definitely"],
        &["thats", "right"],
        &["thats", "correct"],
        &["go", "ahead"],
        &["do", "it"],
        &["please", "do"],
    ];
    const MORE: &[&str] = &[
        "yes", "please", "go", "ahead", "do", "it", "thats", "correct", "now", "the",
    ];
    if text.contains('?') {
        return false;
    }
    let said = words(text);
    let Some(opening) = OPENINGS
        .iter()
        .find(|o| said.len() >= o.len() && o.iter().zip(&said).all(|(a, b)| a == b))
    else {
        return false;
    };
    // "Yes, thank you" agrees; "okay, thank you" may as well end the conversation.
    let thanks = opening[0].starts_with('y');
    said[opening.len()..].iter().all(|w| {
        MORE.contains(&w.as_str())
            || asked.contains(w)
            || (thanks && matches!(w.as_str(), "thanks" | "thank" | "you"))
    })
}

fn places_json(places: &[Place], max: usize) -> Vec<Value> {
    places
        .iter()
        .take(max)
        .map(|p| {
            json!({
                "name": p.name,
                "address": p.address,
                "lat": p.location.lat,
                "lon": p.location.lon,
                "distance_m": p.distance_m.map(|d| d.round()),
                "open_now": p.open_now,
                "brand": p.brand,
            })
        })
        .collect()
}

fn digits(text: &str) -> String {
    text.chars().filter(char::is_ascii_digit).collect()
}

fn check_number(text: &str) -> ServiceResult<()> {
    let allowed = text
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '*' | '#' | '(' | ')' | '-' | ' '));
    if !allowed || digits(text).len() < 3 || text.chars().count() > 20 {
        return Err(ServiceError::invalid("that is not a phone number"));
    }
    Ok(())
}

/// Masks all but the last four digits for read-back and logs.
pub fn mask(number: &str) -> String {
    let d = digits(number);
    if d.len() <= 4 {
        return "****".into();
    }
    format!("***{}", &d[d.len() - 4..])
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn names_are_unique_and_schemas_are_closed() {
        let defs = definitions();
        let names: HashSet<&str> = defs.iter().map(|d| d.name).collect();
        assert_eq!(names.len(), defs.len());
        assert_eq!(defs.len(), 13 + 10 + 14 + 5 + 1 + 3);
        for d in defs {
            assert_eq!(
                d.input_schema["additionalProperties"],
                json!(false),
                "{}",
                d.name
            );
            assert_eq!(d.input_schema["type"], json!("object"), "{}", d.name);
            assert!(d.description.len() > 10, "{}", d.name);
        }
    }

    #[test]
    fn read_only_tools_exist_and_never_start_media() {
        for name in READ_ONLY_TOOLS {
            assert!(definition(name).is_some(), "{name}");
            assert!(!DEFERRED_TOOLS.contains(name), "{name}");
        }
        for name in [
            "youtube_search",
            "navigate",
            "add_stop",
            "remove_stops",
            "route_options",
            "choose_route",
            "route_preferences",
            "report_road",
            "phone_call",
            "no_such_tool",
        ] {
            assert!(!is_read_only(name), "{name}");
        }
    }

    #[test]
    fn the_report_kinds_are_those_of_the_navigator() {
        for name in REPORT_KINDS {
            let kind: ReportKind = serde_json::from_value(json!(name)).unwrap();
            assert_eq!(json!(kind), json!(name));
            // The driver may answer with the words of the question.
            let asked = Pending::asked(Question::Report(kind));
            let answer = format!("Yes, report {}.", spoken_report(kind));
            assert!(asked.agrees(&answer), "{answer}");
            assert!(!asked.agrees("Yes, call them."), "{name}");
        }
        let asked = Pending::asked(Question::Report(ReportKind::Police));
        assert!(!asked.agrees("Yes, a crash."));
    }

    #[test]
    fn an_agreed_question_expires_and_is_taken_once() {
        let agreed = |at| Pending {
            what: Question::Report(ReportKind::Police),
            at,
            stage: Stage::Answered(true),
        };
        let mut slot = Some(agreed(Instant::now()));
        assert!(take_agreed(&mut slot, |_| false).is_none());
        assert!(take_agreed(&mut slot, |_| true).is_some());
        assert!(take_agreed(&mut slot, |_| true).is_none());

        let late = CALL_CONFIRM_WINDOW + Duration::from_secs(1);
        // Not possible in the first seconds after the computer has started.
        if let Some(at) = Instant::now().checked_sub(late) {
            let mut slot = Some(agreed(at));
            assert!(take_agreed(&mut slot, |_| true).is_none());
            assert!(slot.is_none());
        }
    }

    #[test]
    fn a_timed_out_action_is_never_called_undone() {
        let action = timed_out("add_stop");
        assert!(action["error"].as_str().unwrap().contains("may or may not"));
        assert_eq!(action["instruction"], json!(NOT_SURE));
        assert!(timed_out("trip_progress").get("instruction").is_none());
    }

    #[test]
    fn required_fields_are_declared_properties() {
        for d in definitions() {
            let props = d.input_schema["properties"].as_object().unwrap();
            for r in d.input_schema["required"].as_array().unwrap() {
                assert!(props.contains_key(r.as_str().unwrap()), "{}", d.name);
            }
        }
    }

    #[test]
    fn open_app_lists_the_configured_apps() {
        let mut cfg = Config::default();
        cfg.apps.waydroid.extra_apps = vec![
            ("com.gaiagps".into(), "Gaia GPS".into()),
            ("org.example.dup".into(), "Spotify".into()),
            ("org.example.blank".into(), "  ".into()),
        ];
        let defs = definitions_for(&cfg);
        assert_eq!(defs.len(), definitions().len());
        let open = defs.iter().find(|d| d.name == "open_app").unwrap();
        let names: Vec<&str> = open.input_schema["properties"]["app"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(names.contains(&"Gaia GPS"), "{names:?}");
        assert!(names.contains(&"now_playing"), "{names:?}");
        assert_eq!(names.len(), BUILTIN_APPS.len() + 1, "{names:?}");
        let restart = defs.iter().find(|d| d.name == "restart_app").unwrap();
        let names = &restart.input_schema["properties"]["app"]["enum"];
        assert_eq!(
            *names,
            json!([
                "search",
                "waze",
                "google_maps",
                "spotify",
                "youtube",
                "starlink",
                "Gaia GPS",
                "all"
            ])
        );
        // The built-in set is unchanged by another configuration's apps.
        let builtin = definition("open_app").unwrap();
        assert_eq!(
            builtin.input_schema["properties"]["app"]["enum"]
                .as_array()
                .unwrap()
                .len(),
            BUILTIN_APPS.len()
        );
    }

    #[test]
    fn every_builtin_app_name_is_a_known_app() {
        for name in BUILTIN_APPS {
            assert!(AppId::parse_loose(name).is_some(), "{name}");
        }
    }

    #[test]
    fn numbers_are_masked_to_four_digits() {
        assert_eq!(mask("+1 (512) 555-4821"), "***4821");
        assert_eq!(mask("911"), "****");
    }

    #[test]
    fn number_check() {
        assert!(check_number("+1 (512) 555-4821").is_ok());
        assert!(check_number("12").is_err());
        assert!(check_number("555; rm -rf").is_err());
    }

    #[test]
    fn spotify_uris_are_checked_strictly() {
        assert!(valid_spotify_uri("spotify:track:4uLU6hMCjMI75M1A2tKUQC"));
        assert!(valid_spotify_uri(
            "spotify:user:someone:playlist:37i9dQZF1DXcBWIGoYBM5M"
        ));
        assert!(!valid_spotify_uri("spotify:track:abc;rm"));
        assert!(!valid_spotify_uri("spotify:track:"));
        assert!(!valid_spotify_uri("spotify:track:ab cd"));
        assert!(!valid_spotify_uri("spotify:bogus:abc"));
        assert!(!valid_spotify_uri("https://open.spotify.com/track/abc"));
    }

    #[test]
    fn loose_music_kinds() {
        assert_eq!(music_kind("album"), Some(MusicKind::Album));
        assert_eq!(music_kind("bogus"), None);
    }

    #[test]
    fn ok_wrapping() {
        assert_eq!(ok_with(json!({"a": 1}))["ok"], json!(true));
        let f = fail(&ServiceError::denied("no"));
        assert_eq!(f["ok"], json!(false));
        assert_eq!(f["kind"], json!("denied"));
    }
}
