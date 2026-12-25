//! Operates Waze through [`crate::app_screen::AppScreen`].
//!
//! Waze has no interface for reports, stops, routes and its settings, so this
//! presses its buttons, step by step, and reads after each press what is on the
//! screen. The rules:
//!
//! - Only elements of the label table (`waze/labels.rs`) are pressed, never a
//!   position on the screen, and nothing when two elements fit equally well.
//!   Search results and routes are pressed as entries of their lists.
//! - Every task has a time limit and closes what it has opened.
//! - The second report screen sends itself after a few seconds, so the driver's
//!   yes comes before [`Waze::report`]. "Report" is pressed only on the sheet of
//!   the right kind and only once; an outcome that is not known is said to be so.
//! - What is on the screen never reaches a log.
//!
//! No label has been seen on the installed Waze yet. [`WazeOptions::labels`] is
//! a file that corrects them, read again for every task (its format is in
//! `waze/labels.rs`), and [`WazeOptions::diagnostic`] shows what to correct.

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use carlink_core::error::{ServiceError, ServiceResult};
use carlink_core::nav::{ReportKind, RouteOption, RoutePreferences, RouteProgress};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::time::{Instant, timeout};

use crate::app_screen::AppScreen;

mod labels;
mod note;
mod run;
#[cfg(test)]
mod tests;
mod view;

use run::Run;

/// The resource names in Waze's turn panel, for [`crate::turns`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnLabels {
    pub distance: Vec<String>,
    pub street: Vec<String>,
    pub toward: Vec<String>,
    pub direction: Vec<String>,
}

impl TurnLabels {
    /// With the corrections of the label file.
    pub fn load(file: Option<&std::path::Path>) -> Self {
        let labels = labels::Labels::load(file);
        let names = |el| labels.get(el).res.clone();
        Self {
            distance: names(labels::El::TurnDistance),
            street: names(labels::El::TurnStreet),
            toward: names(labels::El::TurnToward),
            direction: names(labels::El::TurnDirection),
        }
    }

    /// All of them, the surest first.
    pub fn all(&self) -> impl Iterator<Item = &String> {
        let lists = [&self.distance, &self.street, &self.toward, &self.direction];
        lists.into_iter().flatten()
    }
}

impl Default for TurnLabels {
    fn default() -> Self {
        Self::load(None)
    }
}

/// Time for a task, without closing afterwards (2.5 s for each screen it opened).
const LIMIT: Duration = Duration::from_secs(12);

/// Time for a report up to the press that opens its second screen; that one has
/// [`REPORTING`] of its own.
const REPORT_LIMIT: Duration = Duration::from_secs(8);

/// Time for a task with a search or several pages.
const LONG_LIMIT: Duration = Duration::from_secs(16);

/// Time for the second screen of a report, from the press that opens it.
const REPORTING: Duration = Duration::from_secs(8);

/// The rest of a report whose second screen is open when it is told to leave,
/// closing included, takes less than this.
pub const REPORT_REST: Duration = Duration::from_secs(11);

/// Time for one look before a new destination is opened.
const GLANCE: Duration = Duration::from_millis(800);

/// How long a task waits for the one before it, which may still have several
/// screens to close.
const TURN: Duration = Duration::from_secs(15);

/// Waze asks for at most one report a minute and blocks reporting otherwise.
const REPORT_PAUSE: Duration = Duration::from_secs(60);

/// How long the numbers of a route list hold.
const ROUTES_KNOWN: Duration = Duration::from_secs(5 * 60);

/// Files of the driver, both optional.
#[derive(Debug, Clone, Default)]
pub struct WazeOptions {
    /// Corrected labels. The file need not exist.
    pub labels: Option<PathBuf>,
    /// Where to write what an unknown screen is made of: names, classes and
    /// flags, no texts. One file, replaced each time. `None` writes nothing.
    pub diagnostic: Option<PathBuf>,
}

/// What came of [`Waze::add_stop`].
#[derive(Clone, PartialEq, Eq)]
pub enum StopOutcome {
    /// The stop is on the route.
    Added,
    /// No result was clearly the one; these were found, perhaps none. Nothing
    /// has changed.
    Choices(Vec<String>),
}

/// What one short look at Waze shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shows {
    /// A route is driven.
    Drive,
    /// The map without a route.
    Map,
    /// It still loads, asks something, or shows another page.
    Other,
}

/// Places do not go into logs.
impl fmt::Debug for StopOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Added => f.write_str("Added"),
            Self::Choices(choices) => write!(f, "Choices({})", choices.len()),
        }
    }
}

/// What the tasks that are going on are told. Each number grows when the order
/// is given; a task obeys those given after its [`Waze`] was handed out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Orders {
    close: u64,
    leave: u64,
    shut: u64,
}

/// The strongest order for a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Order {
    Go,
    /// Take no further step, and close what was opened.
    Close,
    /// Another screen comes: press nothing more. A report whose second screen
    /// is open goes on, because that screen sends itself.
    Leave,
    /// Press nothing more, whatever is open.
    Shut,
}

impl Orders {
    fn since(self, start: Self) -> Order {
        if self.shut != start.shut {
            Order::Shut
        } else if self.leave != start.leave {
            Order::Leave
        } else if self.close != start.close {
            Order::Close
        } else {
            Order::Go
        }
    }
}

struct Inner {
    screen: Arc<dyn AppScreen>,
    options: WazeOptions,
    /// One task at a time.
    busy: Arc<AsyncMutex<()>>,
    orders: watch::Sender<Orders>,
    /// When a report last went out, or may have.
    reported: Mutex<Option<Instant>>,
    /// The routes the driver was told.
    routes: Mutex<Option<(Instant, Vec<RouteOption>)>>,
}

impl Inner {
    fn check_report_pause(&self) -> ServiceResult<()> {
        let last = *self.reported.lock().unwrap_or_else(PoisonError::into_inner);
        let left = last.and_then(|at| REPORT_PAUSE.checked_sub(at.elapsed()));
        match left.filter(|left| !left.is_zero()) {
            Some(left) => Err(ServiceError::Denied(format!(
                "Waze takes about one report a minute; the next one can go out in {} seconds",
                left.as_secs() + 1
            ))),
            None => Ok(()),
        }
    }

    fn set_reported(&self, at: Option<Instant>) {
        *self.reported.lock().unwrap_or_else(PoisonError::into_inner) = at;
    }

    /// An empty list forgets them.
    fn remember_routes(&self, routes: &[RouteOption]) {
        let told = (!routes.is_empty()).then(|| (Instant::now(), routes.to_vec()));
        *self.routes.lock().unwrap_or_else(PoisonError::into_inner) = told;
    }

    fn told_routes(&self) -> Option<Vec<RouteOption>> {
        let told = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
        let fresh = told.as_ref().filter(|(at, _)| at.elapsed() < ROUTES_KNOWN);
        fresh.map(|(_, routes)| routes.clone())
    }
}

/// The driver for Waze. Waze has to be the app in front.
///
/// A task runs to its end even when the caller stops waiting: a report screen
/// left open would send itself. [`Waze::wind_down`] and [`Waze::leave`] end it.
#[derive(Clone)]
pub struct Waze(Arc<Inner>, Orders);

impl fmt::Debug for Waze {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Waze").finish_non_exhaustive()
    }
}

/// Runs one method of [`Run`] as a task of its own and closes afterwards.
/// `$first` comes before its first look and has a time limit of its own.
macro_rules! task {
    ($waze:expr, $name:literal, $limit:expr, |$run:ident| $work:expr) => {
        task!($waze, $name, $limit, async { Ok(()) }, |$run| $work)
    };
    ($waze:expr, $name:literal, $limit:expr, $first:expr, |$run:ident| $work:expr) => {{
        let Waze(inner, since) = $waze.clone();
        let first = $first;
        let work = async move {
            let busy = inner.busy.clone().lock_owned();
            let busy = timeout(TURN, busy).await.map_err(|_| still_busy())?;
            let started = Instant::now();
            let mut orders = inner.orders.subscribe();
            tokio::select! {
                biased;
                _ = orders.wait_for(|now| now.since(since) >= Order::Leave) => {
                    return Err(called_off());
                }
                done = first => done?,
            }
            let mut $run = Run::begin(inner, since, busy, $limit).await?;
            let result = $work.await;
            $run.finish().await;
            let ms = started.elapsed().as_millis() as u64;
            match &result {
                Ok(_) => tracing::info!(task = $name, ms, "done in Waze"),
                Err(e) => tracing::info!(task = $name, ms, kind = e.kind(), "not done in Waze"),
            }
            result
        };
        match tokio::spawn(work).await {
            Ok(result) => result,
            Err(_) => Err(ServiceError::Backend(
                "operating Waze broke off; look at Waze before trying again".into(),
            )),
        }
    }};
}

impl Waze {
    /// A driver that reads and presses through `screen`.
    pub fn new(screen: Arc<dyn AppScreen>, options: WazeOptions) -> Self {
        let inner = Inner {
            screen,
            options,
            busy: Arc::default(),
            orders: watch::Sender::default(),
            reported: Mutex::default(),
            routes: Mutex::default(),
        };
        Self(Arc::new(inner), Orders::default())
    }

    /// The same driver for new tasks: orders given before do not concern them.
    pub fn renewed(&self) -> Self {
        Self(self.0.clone(), *self.0.orders.borrow())
    }

    /// The tasks that are going on take no further step and close what they
    /// have opened.
    pub fn wind_down(&self) {
        self.0.orders.send_modify(|o| o.close += 1);
    }

    /// The tasks that are going on press nothing more, because another screen
    /// comes. Only a report whose second screen is open goes on, for
    /// [`REPORT_REST`] at most. The listed routes are forgotten.
    pub fn leave(&self) {
        self.0.orders.send_modify(|o| o.leave += 1);
        self.0.remember_routes(&[]);
    }

    /// Like [`Waze::leave`], for a report too.
    pub fn shut_out(&self) {
        self.0.orders.send_modify(|o| o.shut += 1);
    }

    /// Waits until no task is going on. A look from outside would disturb it.
    pub async fn idle(&self) -> ServiceResult<()> {
        let idle = timeout(TURN, self.0.busy.lock()).await;
        idle.map(drop).map_err(|_| still_busy())
    }

    /// Waze can be read and pressed now.
    pub fn is_ready(&self) -> bool {
        self.0.screen.is_ready()
    }

    /// Reports something at the car's position. Other people see it at once,
    /// so ask the driver before calling this. `Denied` within a minute of the
    /// last one.
    pub async fn report(&self, kind: ReportKind) -> ServiceResult<()> {
        self.report_by(kind, Instant::now() + REPORT_LIMIT).await
    }

    /// [`Waze::report`], but nothing goes out when the report could not be
    /// opened by `latest`: the car is somewhere else by then.
    pub async fn report_by(&self, kind: ReportKind, latest: Instant) -> ServiceResult<()> {
        let limit = REPORT_LIMIT.min(latest.saturating_duration_since(Instant::now()));
        let done = task!(self, "report", limit, |run| run.report(kind, latest));
        done.map_err(|e| match e {
            // Once the second screen may be open, the error is another one.
            ServiceError::Timeout(_) => ServiceError::unavailable(
                "Waze did not open its report menu in time; nothing was reported",
            ),
            e => e,
        })
    }

    /// Searches for a stop in Waze and adds it when one result clearly has this
    /// name, and this address if there is one. Waze lists places near the car
    /// and the route first.
    pub async fn add_stop(&self, name: &str, address: Option<&str>) -> ServiceResult<StopOutcome> {
        let (name, address) = (name.trim().to_owned(), address.map(str::to_owned));
        if name.is_empty() {
            return Err(ServiceError::invalid("a stop needs a name"));
        }
        task!(self, "add_stop", LONG_LIMIT, |run| run
            .add_stop(&name, address.as_deref()))
    }

    /// Adds the place whose page `open` opens: `waze://?ll=LAT,LON` (without
    /// `navigate=yes`) during a drive. The page itself is not compared with
    /// anything, and is closed also when the caller stops waiting.
    pub async fn add_opened_stop(
        &self,
        open: impl Future<Output = ServiceResult<()>> + Send + 'static,
    ) -> ServiceResult<()> {
        task!(self, "add_opened_stop", LONG_LIMIT, open, |run| run
            .add_opened_stop())
    }

    /// Takes the stop off the route. `NotFound` when Waze shows none.
    pub async fn remove_stops(&self) -> ServiceResult<()> {
        task!(self, "remove_stops", LIMIT, |run| run.remove_stops())
    }

    /// The routes Waze offers. During a drive it may list only the others.
    pub async fn route_options(&self) -> ServiceResult<Vec<RouteOption>> {
        task!(self, "route_options", LIMIT, |run| run.route_options())
    }

    /// Takes a route by its number in the list last returned by
    /// [`Waze::route_options`], even when Waze has another order by now.
    pub async fn choose_route(&self, number: u8) -> ServiceResult<RouteOption> {
        task!(self, "choose_route", LONG_LIMIT, |run| run
            .choose_route(number))
    }

    /// Changes the settings of Waze. They stay for later drives.
    pub async fn set_route_preferences(&self, roads: RoutePreferences) -> ServiceResult<()> {
        if roads == RoutePreferences::default() {
            return Err(ServiceError::invalid("no kind of road was given"));
        }
        task!(self, "set_route_preferences", LONG_LIMIT, |run| run
            .set_route_preferences(roads))
    }

    /// Brings the map back to the car. `false` when it was not moved away.
    pub async fn recenter(&self) -> ServiceResult<bool> {
        task!(self, "recenter", LIMIT, |run| run.recenter())
    }

    /// Lets the map turn with the car: opens the settings of Waze over the map, and
    /// switches "north up" off.
    pub async fn north_up_off(&self) -> ServiceResult<()> {
        task!(self, "north_up_off", LONG_LIMIT, |run| run.north_up_off())
    }

    /// What the map shows about the drive. `NotFound` without a route.
    pub async fn progress(&self) -> ServiceResult<RouteProgress> {
        task!(self, "progress", LIMIT, |run| run.progress())
    }

    /// The drive as one short look shows it, for [`Waze::start_opened_drive`].
    pub async fn glance(&self) -> Option<RouteProgress> {
        let seen = task!(self, "glance", GLANCE, |run| run.glance());
        seen.ok().flatten()
    }

    /// One short look. `None` when Waze is not in front or does not answer.
    pub async fn shows(&self) -> Option<Shows> {
        let seen = task!(self, "shows", GLANCE, |run| run.shows());
        seen.ok()
    }

    /// Ends guidance with Waze's own button. When no route is seen the error is
    /// that of [`no_route_in`].
    pub async fn stop_guidance(&self) -> ServiceResult<()> {
        task!(self, "stop_guidance", LIMIT, |run| run.stop_guidance())
    }

    /// Call it right after a link with `navigate=yes`: answers "New drive" and
    /// presses "Go now" if Waze waits for that. `before` is the drive before the
    /// link. An error when neither a question nor another drive was seen.
    pub async fn start_opened_drive(&self, before: Option<RouteProgress>) -> ServiceResult<()> {
        task!(self, "start_opened_drive", LIMIT, |run| run
            .start_opened_drive(before))
    }
}

const NO_ROUTE: &str = "no route is active in Waze";

/// The error says that Waze shows no route, and not that something else is
/// missing.
pub fn no_route_in(error: &ServiceError) -> bool {
    matches!(error, ServiceError::NotFound(why) if why == NO_ROUTE)
}

fn still_busy() -> ServiceError {
    ServiceError::unavailable("Waze is still busy with the last request")
}

fn called_off() -> ServiceError {
    ServiceError::unavailable("this was called off")
}
