//! Learns where drives usually go, from the position and the gear of the car.
//!
//! This is only the thinking: no file, no clock, no network. The daemon hands in one
//! [`Look`] a second, keeps [`Routine::to_bytes`] in a private file and asks
//! [`Routine::guess`] when a map opens.
//!
//! - `drive` finds where drives begin and end.
//! - `guess` says where this one may go, or nothing. No suggestion is better than a
//!   wrong one.
//!
//! Times are seconds of the local clock, counted as if there were no time zones: habits
//! follow the clock on the wall. What is kept are places, the drives between them, and
//! for each pair the squares of about a kilometre that the way crosses. Nothing here has
//! a `Debug` that shows a place.

mod drive;
mod guess;

#[cfg(test)]
mod tests;

use std::collections::HashSet;

use carlink_core::nav::GeoPoint;
use carlink_core::routine::{MAX_PLACE_NAME, PlaceKind, UsualPlace};
use serde::{Deserialize, Serialize};

pub use drive::{Look, Step};
pub use guess::Guess;

/// A file of another version is not read.
const VERSION: u32 = 1;

/// Drives that end this near each other end at the same place: one does not always park
/// at the same spot, and GPS drifts between houses.
const SAME_PLACE_M: f64 = 200.0;
/// Two places whose middles came this near are one.
const MERGE_M: f64 = 120.0;
/// The middle of a place follows new drives as if there had been no more than this many.
const MIDDLE_CAP: u32 = 20;

/// What is kept at most.
const TRIPS: usize = 600;
const TRIP_AGE_S: i64 = 365 * DAY_S;
const PLACES: usize = 80;
const WAYS: usize = 40;
const CELLS: usize = 300;

/// So near Home or Work a street says where those are.
const TELLS_M: f64 = 500.0;

const DAY_S: i64 = 86_400;

/// A square of about a kilometre.
type Cell = (i32, i32);

fn cell(p: GeoPoint) -> Cell {
    // One width for a whole degree, so that the same spot is always the same square.
    let width = p.lat.round().to_radians().cos().max(0.05);
    let part = |v: f64| (v * 100.0).floor() as i32;
    (part(p.lat), part(p.lon * width))
}

/// The middle of a square.
fn middle(c: Cell) -> GeoPoint {
    let lat = (f64::from(c.0) + 0.5) / 100.0;
    let width = lat.round().to_radians().cos().max(0.05);
    GeoPoint {
        lat,
        lon: (f64::from(c.1) + 0.5) / 100.0 / width,
    }
}

fn near(a: Cell, b: Cell) -> bool {
    a.0.abs_diff(b.0) <= 1 && a.1.abs_diff(b.1) <= 1
}

#[derive(Clone, Serialize, Deserialize)]
struct Place {
    id: u32,
    at: GeoPoint,
    #[serde(default)]
    visits: u32,
    /// The owner's name for it.
    #[serde(default)]
    given: Option<String>,
    /// A name that was found: a destination of his, or a street.
    #[serde(default)]
    found: Option<String>,
    #[serde(default)]
    kind: Option<PlaceKind>,
    /// The owner said that it is neither Home nor Work.
    #[serde(default)]
    neither: bool,
    #[serde(default)]
    hidden: bool,
    /// Its street was asked for.
    #[serde(default)]
    looked_up: bool,
}

impl Place {
    /// The owner did something with it.
    fn is_his(&self) -> bool {
        self.given.is_some() || self.kind.is_some() || self.neither || self.hidden
    }

    fn name(&self) -> &str {
        if let Some(kind) = self.kind {
            return kind.name();
        }
        let name = self.given.as_deref().or(self.found.as_deref());
        name.unwrap_or_default()
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Trip {
    /// `None` when that place was deleted.
    from: Option<u32>,
    to: u32,
    /// `None` when the clock was not right in the whole drive.
    left: Option<i64>,
    arrived: Option<i64>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Way {
    from: u32,
    to: u32,
    trips: u32,
    /// Squares, and in how many of the trips they were crossed.
    cells: Vec<(Cell, u32)>,
}

/// The drive that goes on.
#[derive(Clone, Serialize, Deserialize)]
struct Open {
    from: Option<u32>,
    left: Option<i64>,
    /// Where the car was when this was saved, and when it came there.
    last: GeoPoint,
    seen: Option<i64>,
    /// It stood in P then.
    #[serde(default)]
    in_park: bool,
    cells: Vec<Cell>,
    asked: Asked,
}

/// Whether this drive was asked about.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
struct Asked {
    /// The card was answered or closed.
    done: bool,
    shown: u8,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Learned {
    version: u32,
    next: u32,
    places: Vec<Place>,
    /// The oldest first.
    trips: Vec<Trip>,
    /// The one that was used longest ago first.
    ways: Vec<Way>,
    open: Option<Open>,
    /// Where the last drive ended. When the Pi or its GPS is later than the driver, this
    /// is where he left.
    rest: Option<GeoPoint>,
}

impl Default for Learned {
    fn default() -> Self {
        Self {
            version: VERSION,
            next: 1,
            places: Vec::new(),
            trips: Vec::new(),
            ways: Vec::new(),
            open: None,
            rest: None,
        }
    }
}

impl Learned {
    fn place(&self, id: u32) -> Option<&Place> {
        self.places.iter().find(|p| p.id == id)
    }

    fn place_mut(&mut self, id: u32) -> Option<&mut Place> {
        self.places.iter_mut().find(|p| p.id == id)
    }

    /// The place where this point belongs.
    fn at(&self, point: GeoPoint) -> Option<u32> {
        let far = |p: &Place| p.at.distance_m(&point);
        let nearest = self
            .places
            .iter()
            .min_by(|a, b| far(a).total_cmp(&far(b)))?;
        (far(nearest) <= SAME_PLACE_M).then_some(nearest.id)
    }

    fn at_or_new(&mut self, point: GeoPoint) -> u32 {
        if let Some(id) = self.at(point) {
            return id;
        }
        let id = self.next;
        self.next += 1;
        self.places.push(Place {
            id,
            at: point,
            visits: 0,
            given: None,
            found: None,
            kind: None,
            neither: false,
            hidden: false,
            looked_up: false,
        });
        id
    }

    /// A drive ended at `point`.
    fn arrive(&mut self, open: &Open, point: GeoPoint, arrived: Option<i64>) {
        let start = open.from.and_then(|id| self.place(id)).map(|p| p.at);
        if start.is_some_and(|start| start.distance_m(&point) < drive::NO_TRIP_M) {
            return;
        }
        let to = self.at_or_new(point);
        if let Some(place) = self.place_mut(to) {
            let share = 1.0 / f64::from(place.visits.min(MIDDLE_CAP - 1) + 1);
            place.at.lat += (point.lat - place.at.lat) * share;
            place.at.lon += (point.lon - place.at.lon) * share;
            place.visits = place.visits.saturating_add(1);
        }
        self.trips.push(Trip {
            from: open.from,
            to,
            left: open.left,
            arrived,
        });
        if let Some(from) = open.from {
            self.went(from, to, &open.cells);
        }
        self.merge(to);
        self.prune();
    }

    fn went(&mut self, from: u32, to: u32, cells: &[Cell]) {
        let known = self.ways.iter().position(|w| (w.from, w.to) == (from, to));
        let mut way = known.map_or_else(
            || Way {
                from,
                to,
                trips: 0,
                cells: Vec::new(),
            },
            |i| self.ways.remove(i),
        );
        way.trips += 1;
        for cell in cells {
            match way.cells.iter_mut().find(|(c, _)| c == cell) {
                Some((_, count)) => *count += 1,
                None => way.cells.push((*cell, 1)),
            }
        }
        if way.trips >= MIDDLE_CAP {
            // Another way becomes the usual one after some weeks.
            way.trips /= 2;
            way.cells.iter_mut().for_each(|(_, count)| *count /= 2);
            way.cells.retain(|(_, count)| *count > 0);
        }
        way.cells
            .sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        way.cells.truncate(CELLS);
        self.ways.push(way);
    }

    /// Joins a place with another whose middle has come close.
    fn merge(&mut self, id: u32) {
        let Some(at) = self.place(id).map(|p| p.at) else {
            return;
        };
        let twin = |p: &&Place| p.id != id && p.at.distance_m(&at) <= MERGE_M;
        let Some(twin) = self.places.iter().find(twin).cloned() else {
            return;
        };
        let Some(place) = self.place_mut(id) else {
            return;
        };
        // Two that the owner knows apart stay two.
        if place.is_his() && twin.is_his() {
            return;
        }
        place.visits = place.visits.saturating_add(twin.visits);
        place.given = place.given.take().or(twin.given);
        place.found = place.found.take().or(twin.found);
        place.kind = place.kind.or(twin.kind);
        place.neither |= twin.neither;
        place.hidden |= twin.hidden;
        place.looked_up |= twin.looked_up;
        self.places.retain(|p| p.id != twin.id);
        self.ways.retain(|w| w.from != twin.id && w.to != twin.id);
        for trip in &mut self.trips {
            if trip.from == Some(twin.id) {
                trip.from = Some(id);
            }
            if trip.to == twin.id {
                trip.to = id;
            }
        }
        if let Some(open) = &mut self.open
            && open.from == Some(twin.id)
        {
            open.from = Some(id);
        }
    }

    /// Lets go of what is old or too much.
    fn prune(&mut self) {
        // The earliest of the last ones: one wrong date in the future forgets nothing.
        let last = self.trips.iter().rev().filter_map(|t| t.left).take(3);
        let newest = last.min();
        if let Some(newest) = newest {
            self.trips
                .retain(|t| t.left.is_none_or(|left| newest - left <= TRIP_AGE_S));
        }
        let over = self.trips.len().saturating_sub(TRIPS);
        self.trips.drain(..over);

        let mut used: HashSet<u32> = self.trips.iter().map(|t| t.to).collect();
        used.extend(self.trips.iter().filter_map(|t| t.from));
        used.extend(self.open.as_ref().and_then(|o| o.from));
        self.places.retain(|p| p.is_his() || used.contains(&p.id));
        while self.places.len() > PLACES {
            // The least used goes, and the owner's own ones last.
            let last = |id: u32| self.trips.iter().rposition(|t| t.to == id);
            let least = self
                .places
                .iter()
                .min_by_key(|p| (p.is_his(), p.visits, last(p.id)))
                .map(|p| p.id);
            let Some(least) = least else { break };
            self.drop_place(least);
        }
        let places: HashSet<u32> = self.places.iter().map(|p| p.id).collect();
        self.ways
            .retain(|w| places.contains(&w.from) && places.contains(&w.to));
        let over = self.ways.len().saturating_sub(WAYS);
        self.ways.drain(..over);
    }

    fn drop_place(&mut self, id: u32) {
        self.places.retain(|p| p.id != id);
        self.trips.retain(|t| t.to != id);
        self.ways.retain(|w| w.from != id && w.to != id);
        for trip in &mut self.trips {
            if trip.from == Some(id) {
                trip.from = None;
            }
        }
        if let Some(open) = &mut self.open
            && open.from == Some(id)
        {
            open.from = None;
            open.cells.clear();
        }
    }
}

/// Everything that was learned, and the drive that goes on.
#[derive(Default)]
pub struct Routine {
    all: Learned,
    drive: drive::Drive,
}

impl std::fmt::Debug for Routine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Routine")
            .field("places", &self.all.places.len())
            .field("trips", &self.all.trips.len())
            .finish_non_exhaustive()
    }
}

impl Routine {
    /// What was kept; `None` when it is damaged or from another version.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let mut all: Learned = serde_json::from_slice(bytes).ok()?;
        if all.version != VERSION {
            return None;
        }
        all.places.retain(|p| p.at.is_valid());
        all.open = all.open.filter(|o| o.last.is_valid());
        all.rest = all.rest.filter(GeoPoint::is_valid);
        let known: HashSet<u32> = all.places.iter().map(|p| p.id).collect();
        all.trips.retain(|t| known.contains(&t.to));
        let most = known.iter().max().map_or(1, |id| id.saturating_add(1));
        all.next = all.next.max(most);
        Some(Self {
            all,
            drive: drive::Drive::default(),
        })
    }

    /// What the file holds.
    pub fn to_bytes(&self) -> Option<Vec<u8>> {
        serde_json::to_vec(&self.all).ok()
    }

    /// Nothing was learned.
    pub fn is_empty(&self) -> bool {
        self.all.places.is_empty() && self.all.open.is_none()
    }

    /// The places for the settings, those with the most drives first.
    pub fn places(&self) -> Vec<UsualPlace> {
        let guessed = self.all.guessed();
        let here = self.here();
        let mut rows: Vec<UsualPlace> = self
            .all
            .places
            .iter()
            .map(|p| UsualPlace {
                id: p.id,
                name: p.name().to_owned(),
                kind: p.kind,
                guess: guessed.of(p.id),
                visits: p.visits,
                far_m: here.map(|here| roughly(here.distance_m(&p.at))),
                hidden: p.hidden,
            })
            .collect();
        rows.sort_by_key(|p| (std::cmp::Reverse(p.visits), p.id));
        rows
    }

    /// Where a place is, and its name with what it looks like.
    pub fn destination(&self, id: u32) -> Option<(GeoPoint, String)> {
        let place = self.all.place(id)?;
        let guess = self.all.guessed().of(id);
        let name = match guess {
            Some(kind) if place.given.is_none() => kind.name(),
            _ => place.name(),
        };
        Some((place.at, name.to_owned()))
    }

    /// The place that the owner calls this.
    pub fn named(&self, name: &str) -> Option<u32> {
        let name = name.trim();
        if let Some(kind) = PlaceKind::from_word(name) {
            let mut places = self.all.places.iter();
            return places.find(|p| p.kind == Some(kind)).map(|p| p.id);
        }
        let same = |given: &String| given.to_lowercase() == name.to_lowercase();
        let mut places = self.all.places.iter();
        places
            .find(|p| p.given.as_ref().is_some_and(same))
            .map(|p| p.id)
    }

    /// Whether a place looks like this, and nobody has said so.
    pub fn has_guess(&self, kind: PlaceKind) -> bool {
        self.all.guessed().place(kind).is_some()
    }

    /// The owner says what a place is. There is one Home and one Work.
    pub fn set_kind(&mut self, id: u32, kind: Option<PlaceKind>) -> bool {
        if self.all.place(id).is_none() {
            return false;
        }
        for place in &mut self.all.places {
            if place.id == id {
                place.kind = kind;
                place.neither = kind.is_none();
            } else if kind.is_some() && place.kind == kind {
                place.kind = None;
            }
        }
        true
    }

    /// The owner's name for a place. "Home" and "Work" say what it is.
    pub fn rename(&mut self, id: u32, name: &str) -> bool {
        if let Some(kind) = PlaceKind::from_word(name) {
            return self.set_kind(id, Some(kind));
        }
        let Some(place) = self.all.place_mut(id) else {
            return false;
        };
        let name = clean(name);
        if name.is_empty() && place.kind.is_some() {
            // An empty field says nothing against Home or Work: that has a choice of its own.
            return true;
        }
        place.neither |= place.kind.take().is_some();
        place.given = (!name.is_empty()).then_some(name);
        true
    }

    /// A place is never suggested, or is again.
    pub fn hide(&mut self, id: u32, hidden: bool) -> bool {
        let place = self.all.place_mut(id);
        place.map(|p| p.hidden = hidden).is_some()
    }

    /// Forgets a place, the drives there and the ways from and to it.
    pub fn delete(&mut self, id: u32) -> bool {
        let Some(at) = self.all.place(id).map(|p| p.at) else {
            return false;
        };
        self.all.drop_place(id);
        // Nor does the drive that goes on say where it was.
        let there = |p: GeoPoint| p.distance_m(&at) <= SAME_PLACE_M * 2.0;
        if self.all.open.as_ref().is_some_and(|o| there(o.last)) {
            self.stop();
        }
        self.all.rest = self.all.rest.filter(|rest| !there(*rest));
        true
    }

    /// A place of the owner's own, such as an earlier destination, that may name a new one.
    pub fn find_names(&mut self, known: &[(GeoPoint, String)]) -> bool {
        let mut found = false;
        for place in &mut self.all.places {
            if place.found.is_some() || place.given.is_some() {
                continue;
            }
            let near = known
                .iter()
                .filter(|(at, name)| {
                    at.distance_m(&place.at) <= SAME_PLACE_M && !name.trim().is_empty()
                })
                .min_by(|a, b| {
                    let far = |x: &GeoPoint| x.distance_m(&place.at);
                    far(&a.0).total_cmp(&far(&b.0))
                });
            if let Some((_, name)) = near {
                place.found = Some(clean(name));
                found = true;
            }
        }
        found
    }

    /// A place whose street may be asked for, and where it is. Nothing that is Home or
    /// Work, could be, or is beside them: those are never told to anybody. One night there
    /// is enough for "could be".
    pub fn wants_street(&self) -> Option<(u32, GeoPoint)> {
        let guessed = self.all.guessed();
        let home = guessed.place(PlaceKind::Home);
        let known = home.is_some() || self.all.kind_of(PlaceKind::Home).is_some();
        let stays = known.then(|| self.all.stays())?;
        let is_home_or_work = |p: &&Place| p.kind.is_some() || guessed.of(p.id).is_some();
        let secret: Vec<GeoPoint> = self
            .all
            .places
            .iter()
            .filter(is_home_or_work)
            .map(|p| p.at)
            .collect();
        let place = self.all.places.iter().find(|p| {
            let short = guess::is_known(&stays, p.id) && !guess::stood_long(&stays, p.id);
            let apart = secret.iter().all(|s| s.distance_m(&p.at) > TELLS_M);
            let nameless = p.name().is_empty() && !p.looked_up && !p.is_his();
            p.visits >= 3 && nameless && short && apart
        })?;
        Some((place.id, place.at))
    }

    /// The answer to [`Routine::wants_street`]. Without a street it is not asked again.
    pub fn street_found(&mut self, id: u32, street: Option<&str>) {
        if let Some(place) = self.all.place_mut(id) {
            place.looked_up = true;
            let street = street.map(clean).filter(|s| !s.is_empty());
            place.found = place.found.take().or(street);
        }
    }

    /// The car is found, and what became of its last drive is decided.
    pub fn is_ready(&self) -> bool {
        self.here().is_some() && (self.all.open.is_none() || self.drive.runs)
    }

    /// Whether the card may still come in this drive.
    pub fn may_ask(&self) -> bool {
        let asked = self.asked();
        !asked.done && asked.shown < 2
    }

    /// The card came.
    pub fn note_shown(&mut self) {
        let asked = self.asked_mut();
        asked.shown = asked.shown.saturating_add(1);
    }

    /// It was answered or closed: no more until the next drive.
    pub fn note_done(&mut self) {
        self.asked_mut().done = true;
    }

    fn asked(&self) -> Asked {
        self.all.open.as_ref().map_or(self.drive.asked, |o| o.asked)
    }

    fn asked_mut(&mut self) -> &mut Asked {
        match &mut self.all.open {
            Some(open) => &mut open.asked,
            None => &mut self.drive.asked,
        }
    }
}

/// The local clock at a time of the world, as [`Look::local_s`] wants it.
pub fn local_seconds(unix_ms: u64) -> Option<i64> {
    let ms = i64::try_from(unix_ms).ok()?;
    let time = chrono::DateTime::from_timestamp_millis(ms)?;
    let local = time.with_timezone(&chrono::Local).naive_local();
    Some(local.and_utc().timestamp())
}

/// Metres in steps of 100.
fn roughly(metres: f64) -> u32 {
    (metres / 100.0).round() as u32 * 100
}

/// One line without control characters, of a length that fits.
fn clean(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    let line: String = words.join(" ");
    let line = line.chars().filter(|c| !c.is_control());
    line.take(MAX_PLACE_NAME).collect::<String>().trim().into()
}
