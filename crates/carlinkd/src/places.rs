//! Usual places (`nav.suggest_places`): learns from each drive where it goes, and asks
//! "Going to Work?" when a map opens. The thinking is in `carlink_apps::routine`; here is
//! what it sees of the car, its file and the card.
//!
//! The card comes only when the map is there and calm: no route, no call, no assistant, no
//! other card, no app that opens. It goes with the first of them, when the drive goes
//! elsewhere, or by itself. Whether the car moves makes no difference.
//!
//! `<data_dir>/usual_places.json` (0600, replaced as a whole) says where somebody lives and
//! works. Its content is never logged, and the car screen gets names without coordinates.

use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use carlink_apps::navigation::NavigationService;
use carlink_apps::routine::{Look, Routine, local_seconds};
use carlink_core::apps::AssistantPhase;
use carlink_core::fsutil::{self, read_optional, write_atomic_private};
use carlink_core::routine::{LearnedPlaces, Named, PlaceCard, PlaceKind, RoutineCommand};
use carlink_core::services::Navigator;
use carlink_core::{
    CallStatus, DataSource, Destination, DestinationSource, Gear, GeoPoint, NavAction, NavApp,
    NavDelivery, NavOutcome, NavRequest, ServiceError, ServiceResult, ShellEvent, Shutdown, Stamp,
    VehicleBus,
};
use tokio::sync::{Mutex, Notify};
use tokio::time::{Instant, MissedTickBehavior, timeout};

use crate::hub::{Hub, Snapshot};
use crate::resume::Clock;
use crate::settings::Settings;

const LOOK: Duration = Duration::from_secs(1);

/// The map must be calm for this long before anything lies over it.
const CALM: Duration = Duration::from_millis(1_500);

/// A card belongs to the opening of the map. Later nobody expects it any more. The time
/// and the position can come some moments after the start of the car.
const OPENED: Duration = Duration::from_secs(180);

/// ... and once both are there it comes soon or not at all: then the driver may be busy
/// in the app.
const SOON: Duration = Duration::from_secs(20);

/// How long the card stays, s.
const CARD_S: u32 = 20;

/// The look for a route that was started by hand takes some seconds.
const ROUTE_LOOK: Duration = Duration::from_secs(12);

/// A position with a larger error says nothing about a place, m.
const GOOD_FIX_M: f32 = 100.0;

/// The assistant has just told these names; so long they can be used.
const TOLD: Duration = Duration::from_secs(120);

/// How many earlier destinations may give a place its name.
const RECENTS: usize = 200;

/// What this needs of the navigation.
#[async_trait]
pub trait Maps: Send + Sync {
    async fn navigate(&self, request: NavRequest) -> ServiceResult<NavOutcome>;
    /// See [`NavigationService::may_have_route_in`].
    async fn may_have_route_in(&self, front: NavApp) -> bool;
    /// See [`NavigationService::note_question`].
    fn note_question(&self, there: bool);
    fn is_under_way(&self) -> bool;
    async fn recents(&self) -> Vec<Destination>;
    async fn street_at(&self, at: GeoPoint) -> ServiceResult<String>;
}

#[async_trait]
impl Maps for NavigationService {
    async fn navigate(&self, request: NavRequest) -> ServiceResult<NavOutcome> {
        Navigator::navigate(self, request).await
    }
    async fn may_have_route_in(&self, front: NavApp) -> bool {
        Self::may_have_route_in(self, front).await
    }
    fn note_question(&self, there: bool) {
        Self::note_question(self, there);
    }
    fn is_under_way(&self) -> bool {
        Self::is_under_way(self)
    }
    async fn recents(&self) -> Vec<Destination> {
        let recents = Navigator::recents(self, RECENTS).await;
        recents.unwrap_or_default()
    }
    async fn street_at(&self, at: GeoPoint) -> ServiceResult<String> {
        Self::street_at(self, at).await
    }
}

/// What this uses.
pub struct Deps {
    pub hub: Arc<Hub>,
    pub settings: Arc<Settings>,
    pub vehicle: VehicleBus,
    pub clock: Arc<dyn Clock>,
    pub maps: Arc<dyn Maps>,
    pub file: PathBuf,
}

/// The card on the screen.
struct Shown {
    card: PlaceCard,
    app: NavApp,
    until: Instant,
}

/// The map in front.
struct Opened {
    app: NavApp,
    at: Instant,
    /// Since when nothing else goes on.
    calm: Option<Instant>,
    /// Since when all is known that a guess needs.
    ready: Option<Instant>,
    /// The card came, or cannot come any more.
    done: bool,
}

struct Inner {
    routine: Routine,
    loaded: bool,
    shown: Option<Shown>,
    opened: Option<Opened>,
    cards: u64,
    told: Option<(Instant, Vec<(String, u32)>)>,
}

/// See the module documentation.
pub struct Places {
    deps: Deps,
    inner: StdMutex<Inner>,
    /// Held for each access to the file, so that an older state never replaces a newer one.
    file: Mutex<()>,
    /// A drive ended, and its place may want the name of its street.
    nameless: Notify,
    started: Instant,
}

/// A route runs.
fn routed(s: &Snapshot) -> bool {
    s.nav.navigating || s.turns.is_some()
}

/// The map in front, if nothing speaks against a card over it.
fn calm_map(s: &Snapshot) -> bool {
    let android = &s.android;
    let opens = android.phase.is_starting()
        || android.opening.is_some()
        || android.drawing.is_some()
        || android.fitting.is_some();
    s.call.status == CallStatus::Idle
        && s.assistant.phase == AssistantPhase::Idle
        && s.arrival.is_none()
        && !routed(s)
        && !opens
}

impl Places {
    pub fn new(deps: Deps) -> Arc<Self> {
        Arc::new(Self {
            deps,
            inner: StdMutex::new(Inner {
                routine: Routine::default(),
                loaded: false,
                shown: None,
                opened: None,
                cards: 0,
                told: None,
            }),
            file: Mutex::new(()),
            nameless: Notify::new(),
            started: Instant::now(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_on(&self) -> bool {
        self.deps.settings.current().nav.suggest_places
    }

    fn local_s(&self) -> Option<i64> {
        self.deps.clock.now().and_then(local_seconds)
    }

    /// Reads the file once.
    async fn load(&self) {
        let _file = self.file.lock().await;
        if self.lock().loaded {
            return;
        }
        let path = self.deps.file.clone();
        let read = tokio::task::spawn_blocking(move || read_optional(&path)).await;
        let routine = match read {
            Ok(Ok(Some(bytes))) => Routine::from_bytes(&bytes).unwrap_or_else(|| {
                tracing::warn!("the file of the usual places is not usable; learning anew");
                Routine::default()
            }),
            Ok(Ok(None)) => Routine::default(),
            Ok(Err(_)) | Err(_) => {
                tracing::warn!("the file of the usual places is not readable; learning anew");
                Routine::default()
            }
        };
        let mut inner = self.lock();
        inner.routine = routine;
        inner.loaded = true;
    }

    /// Writes what is known now. Without anything there is no file.
    async fn save(&self) -> ServiceResult<()> {
        let _file = self.file.lock().await;
        let bytes = {
            let inner = self.lock();
            if inner.routine.is_empty() {
                None
            } else {
                inner.routine.to_bytes()
            }
        };
        let path = self.deps.file.clone();
        let written = tokio::task::spawn_blocking(move || match bytes {
            Some(bytes) => write_atomic_private(&path, &bytes),
            None => fsutil::remove(&path),
        });
        if matches!(written.await, Ok(Ok(()))) {
            return Ok(());
        }
        tracing::warn!("the usual places were not saved");
        Err(ServiceError::backend("could not write to the card"))
    }

    pub async fn run(self: Arc<Self>, shutdown: Shutdown) {
        self.load().await;
        tokio::select! {
            () = self.follow(shutdown) => {}
            () = self.streets() => {}
        }
    }

    /// Asks for streets beside the drive: without a network an answer takes long, and the
    /// next drive and the card must not wait for it.
    async fn streets(&self) {
        loop {
            self.nameless.notified().await;
            self.ask_street().await;
        }
    }

    async fn follow(&self, mut shutdown: Shutdown) {
        let mut every = tokio::time::interval(LOOK);
        every.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = shutdown.wait() => return,
                _ = every.tick() => self.look().await,
            }
        }
    }

    /// One second.
    async fn look(&self) {
        if !self.is_on() {
            self.withdraw();
            let forgot = {
                let mut inner = self.lock();
                inner.opened = None;
                inner.told = None;
                inner.routine.stop()
            };
            if forgot {
                let _ = self.save().await;
            }
            return;
        }
        let look = self.car();
        let step = self.lock().routine.look(&look);
        if step.ended {
            self.name_places().await;
        }
        if step.save {
            // Tried again with the next change.
            let _ = self.save().await;
        }
        if step.ended {
            self.nameless.notify_one();
        }
        self.card(look.local_s).await;
    }

    /// The car as it is now.
    fn car(&self) -> Look {
        let now = Stamp::now();
        let max_age = self.deps.settings.current().vehicle.max_age_ms;
        let (position, in_park) = self.deps.vehicle.read(|v| {
            let fix = v.position.as_ref().filter(|p| p.is_fresh(now, max_age));
            let good = fix.filter(|p| {
                let error = p.value.accuracy_m.unwrap_or(0.0);
                p.value.quality.is_valid() && error <= GOOD_FIX_M
            });
            let gear = v.gear.as_ref().filter(|g| g.is_fresh(now, max_age));
            let gear = gear.filter(|g| g.value != Gear::Unknown);
            // What was only worked out from the speed is no gear: a car can stand in traffic.
            let brake = v
                .parked
                .as_ref()
                .filter(|p| p.is_fresh(now, max_age) && p.source != DataSource::Derived);
            let in_park = gear
                .map(|g| g.value == Gear::Park)
                .or_else(|| brake.map(|p| p.value));
            (good.map(|p| p.value.point), in_park)
        });
        Look {
            at_s: self.started.elapsed().as_secs(),
            local_s: self.local_s(),
            position,
            in_park,
        }
    }

    /// Names for new places: what the driver has called a destination there.
    async fn name_places(&self) {
        let known: Vec<(GeoPoint, String)> = self
            .deps
            .maps
            .recents()
            .await
            .into_iter()
            .filter_map(|d| Some((d.coords?, d.label)))
            .collect();
        self.lock().routine.find_names(&known);
    }

    /// Else the street, once.
    async fn ask_street(&self) {
        if !self.is_on() || !self.deps.settings.current().nav.look_up_streets {
            return;
        }
        let nameless = self.lock().routine.wants_street();
        let Some((id, at)) = nameless else { return };
        let street = match self.deps.maps.street_at(at).await {
            Ok(street) => Some(street),
            Err(ServiceError::NotFound(_)) => None,
            // Without internet it is asked after another drive.
            Err(_) => return,
        };
        if !self.is_on() {
            return;
        }
        self.lock().routine.street_found(id, street.as_deref());
        let _ = self.save().await;
    }

    /// Shows the card, or takes it away.
    async fn card(&self, local_s: Option<i64>) {
        let hub = &self.deps.hub;
        let (screen, starts) = (hub.has_screen(), self.deps.maps.is_under_way());
        let (front, calm, route) = hub.read(|s| {
            let calm = screen && !starts && calm_map(s);
            (s.front().nav_app(), calm, starts || routed(s))
        });
        let now = Instant::now();
        let ask = {
            let mut inner = self.lock();
            let stays = inner.shown.as_ref().map(|shown| {
                calm && front == Some(shown.app)
                    && now < shown.until
                    && !inner.routine.goes_elsewhere(shown.card.first.place)
            });
            if stays == Some(false) {
                drop(inner);
                return self.withdraw();
            }
            match front {
                None => inner.opened = None,
                Some(app) if inner.opened.as_ref().is_none_or(|o| o.app != app) => {
                    inner.opened = Some(Opened {
                        app,
                        at: now,
                        calm: None,
                        ready: None,
                        done: false,
                    });
                }
                Some(_) => {}
            }
            let may = stays.is_none() && inner.routine.may_ask();
            let known = local_s.is_some() && inner.routine.is_ready();
            let Some(opened) = &mut inner.opened else {
                return;
            };
            if calm {
                opened.calm.get_or_insert(now);
            } else {
                opened.calm = None;
            }
            let ripe = opened.calm.is_some_and(|since| now - since >= CALM);
            // Who has just had a route does not want to be asked for the next one.
            opened.done |= route;
            if ripe && known {
                opened.ready.get_or_insert(now);
            }
            let soon = opened.ready.is_some_and(|since| now - since < SOON);
            let ask = may && ripe && soon && !opened.done && now - opened.at < OPENED;
            let app = opened.app;
            let time = local_s.filter(|_| ask);
            time.filter(|time| inner.routine.guess(*time).is_some())
                .map(|time| (app, time))
        };
        let Some((app, time)) = ask else { return };

        // A route that the driver started by hand in the app.
        let route = timeout(ROUTE_LOOK, self.deps.maps.may_have_route_in(app)).await;
        if route.unwrap_or(true) {
            if let Some(opened) = &mut self.lock().opened {
                opened.done = true;
            }
            return;
        }
        let still = hub.read(|s| s.front().nav_app() == Some(app) && calm_map(s));
        if !still || self.deps.maps.is_under_way() || !self.is_on() {
            return;
        }
        let card = {
            let mut inner = self.lock();
            let Some(guess) = inner.routine.guess(time) else {
                return;
            };
            inner.cards += 1;
            let card = PlaceCard {
                id: inner.cards,
                first: guess.first,
                others: guess.others,
                on_the_way: guess.on_the_way,
                timeout_s: CARD_S,
            };
            if let Some(opened) = &mut inner.opened {
                opened.done = true;
            }
            inner.routine.note_shown();
            inner.shown = Some(Shown {
                card: card.clone(),
                app,
                until: Instant::now() + Duration::from_secs(u64::from(CARD_S)),
            });
            card
        };
        tracing::info!(others = card.others.len(), "asks about a usual place");
        self.show(Some(card));
    }

    fn withdraw(&self) {
        if self.lock().shown.take().is_some() {
            self.show(None);
        }
    }

    fn show(&self, card: Option<PlaceCard>) {
        self.deps.maps.note_question(card.is_some());
        self.deps.hub.show(ShellEvent::PlaceCard { card });
    }

    /// The places for the settings.
    pub async fn list(&self) -> ShellEvent {
        self.load().await;
        ShellEvent::UsualPlaces {
            items: self.lock().routine.places(),
        }
    }

    /// Does what was asked on the screen.
    pub async fn perform(&self, command: RoutineCommand) -> ServiceResult<()> {
        self.load().await;
        let gone = || ServiceError::not_found("this place is no longer there");
        let done = match command {
            RoutineCommand::List => return Ok(()),
            RoutineCommand::Go { card, place } => return self.go(card, place).await,
            RoutineCommand::Close { card } => {
                let mut inner = self.lock();
                if inner.shown.as_ref().is_none_or(|s| s.card.id != card) {
                    return Ok(());
                }
                inner.routine.note_done();
                true
            }
            RoutineCommand::SetKind { place, kind } => self.lock().routine.set_kind(place, kind),
            RoutineCommand::Rename { place, name } => self.lock().routine.rename(place, &name),
            RoutineCommand::Hide { place, hidden } => self.lock().routine.hide(place, hidden),
            RoutineCommand::Delete { place } => self.lock().routine.delete(place),
            RoutineCommand::DeleteAll => {
                let mut inner = self.lock();
                inner.routine = Routine::default();
                inner.told = None;
                true
            }
        };
        if !done {
            return Err(gone());
        }
        // Its names or places may have changed.
        self.withdraw();
        self.save().await
    }

    /// One tap: the route starts in the app that is open.
    async fn go(&self, card: u64, place: u32) -> ServiceResult<()> {
        let (app, at, name) = {
            let mut inner = self.lock();
            let shown = inner.shown.take_if(|s| s.card.id == card);
            let shown = shown.ok_or_else(|| ServiceError::not_found("the card has gone"))?;
            let mut choices = std::iter::once(&shown.card.first).chain(&shown.card.others);
            let choice = choices.find(|c| c.place == place);
            let found = inner.routine.destination(place);
            let (choice, (at, name)) = choice
                .zip(found)
                .ok_or_else(|| ServiceError::not_found("this place is no longer there"))?;
            inner.routine.note_done();
            if let Some(kind) = choice.guess {
                // The card has asked just this.
                inner.routine.set_kind(place, Some(kind));
            }
            (shown.app, at, name)
        };
        self.show(None);
        let request = NavRequest {
            destination: learned(at, name),
            app: Some(app),
            action: NavAction::Navigate,
            // Tapped on the screen: that is the confirmation.
            replace_active: true,
        };
        let outcome = self.deps.maps.navigate(request).await;
        let _ = self.save().await;
        let outcome = outcome?;
        if outcome.status == NavDelivery::Failed {
            let why = outcome.reason;
            return Err(ServiceError::backend(
                why.unwrap_or_else(|| "navigation did not start".into()),
            ));
        }
        Ok(())
    }
}

fn learned(at: GeoPoint, name: String) -> Destination {
    let name = if name.is_empty() {
        "Your usual place".to_owned()
    } else {
        name
    };
    Destination::from_coords(name, at, DestinationSource::Learned)
}

impl LearnedPlaces for Places {
    fn named(&self, name: &str, spoken: bool) -> Named {
        if !self.is_on() {
            return Named::Nothing;
        }
        let inner = self.lock();
        let told = inner.told.as_ref().filter(|(at, _)| at.elapsed() < TOLD);
        let told = told.filter(|_| spoken).and_then(|(_, names)| {
            let same = |t: &&(String, u32)| t.0.eq_ignore_ascii_case(name.trim());
            names.iter().find(same).map(|t| t.1)
        });
        let place = inner.routine.named(name).or(told);
        if let Some((at, name)) = place.and_then(|id| inner.routine.destination(id)) {
            return Named::Place(Box::new(learned(at, name)));
        }
        match PlaceKind::from_word(name) {
            Some(kind) if inner.routine.has_guess(kind) => Named::OnlyGuessed(kind),
            _ => Named::Nothing,
        }
    }

    fn usual_now(&self) -> Option<Vec<String>> {
        if !self.is_on() {
            return None;
        }
        let time = self.local_s();
        let mut inner = self.lock();
        let guess = time.and_then(|time| inner.routine.guess(time));
        let names: Vec<(String, u32)> = guess
            .into_iter()
            .flat_map(|g| std::iter::once(g.first).chain(g.others))
            .filter(|s| !s.name.is_empty())
            .map(|s| (s.name, s.place))
            .collect();
        let told = names.iter().map(|(name, _)| name.clone()).collect();
        inner.told = Some((Instant::now(), names));
        Some(told)
    }
}

/// The car screen needs no coordinates of a usual place.
pub fn without_place(event: &ShellEvent) -> Option<ShellEvent> {
    let secret = |d: &Destination| d.source == DestinationSource::Learned && d.coords.is_some();
    let blank = |d: &Destination| Destination {
        coords: None,
        ..d.clone()
    };
    match event {
        ShellEvent::Nav(status) if status.destination.as_ref().is_some_and(secret) => {
            let mut status = status.clone();
            status.destination = status.destination.as_ref().map(blank);
            Some(ShellEvent::Nav(status))
        }
        ShellEvent::Arrival {
            destination,
            timeout_s,
        } if secret(destination) => Some(ShellEvent::Arrival {
            destination: blank(destination),
            timeout_s: *timeout_s,
        }),
        ShellEvent::ContinueRoute {
            destination,
            timeout_s,
        } if secret(destination) => Some(ShellEvent::ContinueRoute {
            destination: blank(destination),
            timeout_s: *timeout_s,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
