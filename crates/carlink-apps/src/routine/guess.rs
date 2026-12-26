//! Where a drive may go, and which place looks like Home and Work.
//!
//! Every earlier drive speaks for the place where it ended, the more the more it was like
//! this one: the hour, the weekday and the start. Later drives of that kind take the
//! weight of earlier ones, so a new job replaces the old one within a week or two.
//!
//! The first place is named only when all of this holds:
//! - it has the clear majority of that weight, and there is enough of it;
//! - three drives that were much like this one went there, on three different days;
//! - two of the last three such drives did, or on this weekday all of the last three;
//! - the car is not there already, and does not drive away from it.

use std::collections::{BTreeMap, HashSet};

use carlink_core::routine::{PlaceKind, Suggested};

use super::{Cell, DAY_S, Learned, Place, Routine, Trip, Way, cell, middle, near, roughly};

/// A drive an hour earlier or later is still much like this one, s.
const HOUR_WIDTH: f64 = 75.0 * 60.0;
/// The day of a habit begins at four in the morning, s.
const DAY_STARTS_S: i64 = 4 * 3_600;
/// Another day of the working week, or the other day of the weekend.
const SAME_CLASS: f64 = 0.4;
const OTHER_CLASS: f64 = 0.1;
/// The start is no place that one knows well, or it is another one.
const VAGUE_START: f64 = 0.35;
const OTHER_START: f64 = 0.1;
/// Drives to a place that make its start well known.
const KNOWN_WELL: u32 = 3;
/// How much one drive of the same kind takes from those before it.
const FADES: f64 = 0.7;
/// ... and time alone: after so many days half is left.
const HALF_DAYS: f64 = 45.0;

/// What the first place needs.
const ENOUGH: f64 = 1.0;
const MAJORITY: f64 = 0.6;
/// Weight that speaks for a place that nobody knows.
const UNKNOWN: f64 = 0.3;
/// A drive much like this one.
const ALIKE: f64 = 0.3;
/// What another place needs.
const ALSO: f64 = 0.25;
const ALSO_SHARE: f64 = 0.12;

/// The car is there.
const THERE_M: f64 = 400.0;

/// A stay at work, s.
const WORK_STAY_S: (i64, i64) = (4 * 3_600, 14 * 3_600);

/// Where this drive may go.
#[derive(Clone, PartialEq)]
pub struct Guess {
    /// The likeliest place.
    pub first: Suggested,
    /// Others, two at most.
    pub others: Vec<Suggested>,
    /// The car is on the way it usually takes to the first.
    pub on_the_way: bool,
}

impl std::fmt::Debug for Guess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Guess").finish_non_exhaustive()
    }
}

fn day(local_s: i64) -> i64 {
    (local_s - DAY_STARTS_S).div_euclid(DAY_S)
}

/// 0 is Monday. The first of January 1970 was a Thursday.
fn weekday(local_s: i64) -> i64 {
    (day(local_s) + 3).rem_euclid(7)
}

fn is_workday(local_s: i64) -> bool {
    weekday(local_s) < 5
}

/// How much the hours of two times are alike, 0 to 1.
fn hour_alike(a: i64, b: i64) -> f64 {
    let apart = (a - b).rem_euclid(DAY_S);
    let apart = apart.min(DAY_S - apart) as f64 / HOUR_WIDTH;
    (-apart * apart).exp()
}

/// A stay between two drives.
#[derive(Clone, Copy)]
pub(super) struct Stay {
    place: u32,
    came: i64,
    long: i64,
}

/// Whether one stay there was seen from its first to its last minute.
pub(super) fn is_known(stays: &[Stay], place: u32) -> bool {
    stays.iter().any(|s| s.place == place)
}

/// Whether the car ever stood there as long as at home or at work.
pub(super) fn stood_long(stays: &[Stay], place: u32) -> bool {
    let mut there = stays.iter().filter(|s| s.place == place);
    there.any(|s| s.long >= WORK_STAY_S.0)
}

fn median_stay(stays: &[Stay], place: u32) -> Option<i64> {
    let mut long: Vec<i64> = stays
        .iter()
        .filter(|s| s.place == place)
        .map(|s| s.long)
        .collect();
    long.sort_unstable();
    long.get(long.len() / 2).copied()
}

/// The places that look like Home and Work while the owner has not said it.
#[derive(Default)]
pub(super) struct Guessed {
    pub(super) home: Option<u32>,
    pub(super) work: Option<u32>,
}

impl Guessed {
    pub(super) fn place(&self, kind: PlaceKind) -> Option<u32> {
        match kind {
            PlaceKind::Home => self.home,
            PlaceKind::Work => self.work,
        }
    }

    pub(super) fn of(&self, id: u32) -> Option<PlaceKind> {
        [PlaceKind::Home, PlaceKind::Work]
            .into_iter()
            .find(|kind| self.place(*kind) == Some(id))
    }
}

impl Way {
    /// How much of `driven` lies on this way.
    fn share(&self, driven: &[Cell]) -> f64 {
        let usual = |c: &&(Cell, u32)| c.1 * 3 >= self.trips;
        let on = |d: &&Cell| self.cells.iter().filter(usual).any(|(c, _)| near(*c, **d));
        driven.iter().filter(on).count() as f64 / driven.len().max(1) as f64
    }
}

impl Learned {
    pub(super) fn kind_of(&self, kind: PlaceKind) -> Option<u32> {
        let mut places = self.places.iter();
        places.find(|p| p.kind == Some(kind)).map(|p| p.id)
    }

    /// The stays that are known from their first to their last minute.
    pub(super) fn stays(&self) -> Vec<Stay> {
        let pairs = self.trips.windows(2);
        pairs
            .filter_map(|pair| {
                let (came, left) = (pair[0].arrived?, pair[1].left?);
                let same = pair[1].from == Some(pair[0].to) && left > came;
                same.then_some(Stay {
                    place: pair[0].to,
                    came,
                    // A week at one place is no more of a home than a night.
                    long: (left - came).min(DAY_S),
                })
            })
            .collect()
    }

    pub(super) fn guessed(&self) -> Guessed {
        let stays = self.stays();
        let free = |id: u32| {
            let place = self.place(id);
            place.is_some_and(|p| p.kind.is_none() && !p.neither && p.given.is_none())
        };
        let confirmed = self.kind_of(PlaceKind::Home);
        let home = if confirmed.is_some() {
            None
        } else {
            home(&stays).filter(|id| free(*id))
        };
        // Without a home a place with long stays could be just that.
        let work = match (confirmed.or(home), self.kind_of(PlaceKind::Work)) {
            (Some(home), None) => work(&stays, home).filter(|id| free(*id)),
            _ => None,
        };
        Guessed { home, work }
    }

    fn start_alike(&self, from: Option<u32>, start: Option<u32>) -> f64 {
        let well = |id: Option<u32>| {
            let place = id.and_then(|id| self.place(id));
            place.is_some_and(|p| p.visits >= KNOWN_WELL)
        };
        if from.is_some() && from == start {
            1.0
        } else if well(from) && well(start) {
            OTHER_START
        } else {
            VAGUE_START
        }
    }
}

/// The place where the car stands most. With two homes nobody can say which one it is.
fn home(stays: &[Stay]) -> Option<u32> {
    let (first, last) = (stays.first()?, stays.last()?);
    if last.came - first.came < 7 * DAY_S {
        return None;
    }
    let mut sums: BTreeMap<u32, (i64, u32)> = BTreeMap::new();
    for stay in stays {
        let sum = sums.entry(stay.place).or_default();
        sum.0 += stay.long;
        sum.1 += 1;
    }
    let all: i64 = sums.values().map(|s| s.0).sum();
    let mut order: Vec<(u32, (i64, u32))> = sums.into_iter().collect();
    order.sort_by_key(|(_, (long, _))| std::cmp::Reverse(*long));
    let (id, (long, count)) = *order.first()?;
    let next = order.get(1).map_or(0, |(_, (long, _))| *long);
    (count >= 5 && long * 100 >= all * 45 && next * 10 <= long * 6).then_some(id)
}

/// The place of long stays on many working days of the last four weeks.
fn work(stays: &[Stay], home: u32) -> Option<u32> {
    let last = stays.last()?.came;
    let mut days: BTreeMap<u32, HashSet<i64>> = BTreeMap::new();
    for stay in stays {
        if stay.place != home && last - stay.came <= 28 * DAY_S && is_workday(stay.came) {
            days.entry(stay.place).or_default().insert(day(stay.came));
        }
    }
    days.retain(|id, _| {
        let long = median_stay(stays, *id);
        long.is_some_and(|long| (WORK_STAY_S.0..=WORK_STAY_S.1).contains(&long))
    });
    let mut order: Vec<(u32, usize)> = days.into_iter().map(|(id, d)| (id, d.len())).collect();
    order.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    let (id, count) = *order.first()?;
    let next = order.get(1).map_or(0, |(_, count)| *count);
    (count >= 5 && next * 3 <= count * 2).then_some(id)
}

/// What speaks for one place.
#[derive(Default)]
struct Weight {
    sum: f64,
    days: HashSet<i64>,
}

impl Routine {
    /// Where a drive at this time goes from here, or the one that goes on. Nothing when
    /// that is not clear.
    pub fn guess(&self, now_local_s: i64) -> Option<Guess> {
        let here = self.here()?;
        let start = self.start();
        let open = self.all.open.as_ref().filter(|_| self.is_driving());
        let driven = open.map_or(&[][..], |o| &o.cells);
        // The hour of the drive is the one when it began.
        let when = open.and_then(|o| o.left).unwrap_or(now_local_s);

        // The newest first: what was before them counts less.
        let mut mass = 0.0;
        let mut weights: BTreeMap<u32, Weight> = BTreeMap::new();
        let (mut alike, mut this_weekday) = (Vec::new(), Vec::new());
        let gone: HashSet<u32> = self
            .all
            .places
            .iter()
            .filter(|p| self.is_out(p, here, driven))
            .map(|p| p.id)
            .collect();
        for trip in self.all.trips.iter().rev() {
            let Some(left) = trip.left.filter(|left| *left <= when + DAY_S) else {
                continue;
            };
            let hour = hour_alike(left, when);
            let from = self.all.start_alike(trip.from, start);
            let same_weekday = weekday(left) == weekday(when);
            let likeness = hour * from * day_alike(left, when);
            if likeness < 0.01 {
                continue;
            }
            if likeness >= ALIKE {
                alike.push(trip.to);
            }
            if same_weekday && hour >= 0.5 && from >= 1.0 {
                this_weekday.push((day(left), trip.to));
            }
            let age = (when - left).max(0) as f64 / DAY_S as f64;
            if !gone.contains(&trip.to) {
                let weight = weights.entry(trip.to).or_default();
                weight.sum += likeness * f64::powf(FADES, mass) * f64::powf(0.5, age / HALF_DAYS);
                if likeness >= ALIKE {
                    weight.days.insert(day(left));
                }
            }
            mass += likeness;
        }

        let all: f64 = weights.values().map(|w| w.sum).sum::<f64>() + UNKNOWN;
        let mut order: Vec<(u32, Weight)> = weights.into_iter().collect();
        order.sort_by(|a, b| b.1.sum.total_cmp(&a.1.sum));

        let habit = self.weekday_habit(&this_weekday, when);
        let habit = habit.filter(|id| !gone.contains(id));
        let first = habit.or_else(|| {
            let (id, weight) = order.first()?;
            let recent = alike.iter().take(3).filter(|to| *to == id).count();
            let clear = weight.sum >= ENOUGH && weight.sum / all >= MAJORITY;
            (clear && weight.days.len() >= 3 && recent >= 2).then_some(*id)
        })?;
        let shown = |id: u32| self.all.place(id).is_some_and(|p| !p.hidden);
        if !shown(first) {
            return None;
        }
        let others = order
            .iter()
            .filter(|(id, w)| *id != first && w.sum >= ALSO && w.sum / all >= ALSO_SHARE)
            .map(|(id, _)| *id)
            .filter(|id| shown(*id) && self.visits(*id) >= 2)
            .take(2);
        let guessed = self.all.guessed();
        let suggest = |id: u32| self.suggested(id, here, &guessed);
        Some(Guess {
            first: suggest(first)?,
            others: others.filter_map(suggest).collect(),
            on_the_way: self.is_on_the_way(first, driven),
        })
    }

    /// A habit of this weekday, such as the sports on Thursdays, wins over what is usual
    /// on the other days. It is one only when that place belongs to this weekday: else the
    /// old work would come back once on each day of a new one.
    ///
    /// `this_weekday` holds the day and the end of such drives. Several on one day, such
    /// as those of a move, are one witness.
    fn weekday_habit(&self, this_weekday: &[(i64, u32)], when: i64) -> Option<u32> {
        let id = this_weekday.first()?.1;
        let same = this_weekday.iter().take_while(|(_, to)| *to == id);
        let mut agree: HashSet<i64> = same.map(|(day, _)| *day).collect();
        if let Some((other, _)) = this_weekday.iter().find(|(_, to)| *to != id) {
            agree.remove(other);
        }
        if agree.len() < 3 {
            return None;
        }
        let there = self.all.trips.iter().filter(|t| t.to == id);
        let days: Vec<i64> = there.filter_map(|t| t.left).collect();
        let own = days.iter().filter(|d| weekday(**d) == weekday(when));
        let still = days.iter().any(|d| when - d <= 21 * DAY_S);
        (still && own.count() * 10 >= days.len() * 6).then_some(id)
    }

    fn visits(&self, id: u32) -> u32 {
        self.all.place(id).map_or(0, |p| p.visits)
    }

    fn suggested(
        &self,
        id: u32,
        here: carlink_core::nav::GeoPoint,
        guessed: &Guessed,
    ) -> Option<Suggested> {
        let place = self.all.place(id)?;
        let guess = guessed.of(id);
        let name = guess.map_or_else(|| place.name(), |kind| kind.name());
        Some(Suggested {
            place: id,
            name: name.to_owned(),
            guess,
            far_m: Some(roughly(here.distance_m(&place.at))),
        })
    }

    /// The drive clearly does not go to `id` any more.
    pub fn goes_elsewhere(&self, id: u32) -> bool {
        let open = self.all.open.as_ref().filter(|_| self.is_driving());
        let driven = open.map_or(&[][..], |o| &o.cells);
        match (self.here(), self.all.place(id)) {
            (Some(here), Some(place)) => self.is_out(place, here, driven),
            _ => true,
        }
    }

    /// The car is at this place, drives away from it, or is too far for it.
    fn is_out(&self, place: &Place, here: carlink_core::nav::GeoPoint, driven: &[Cell]) -> bool {
        let far = here.distance_m(&place.at);
        if far <= THERE_M {
            return true;
        }
        let length = |t: &Trip| {
            let from = self.all.place(t.from?)?;
            Some(from.at.distance_m(&place.at))
        };
        let there = self.all.trips.iter().filter(|t| t.to == place.id);
        let longest = there.filter_map(length).fold(0.0, f64::max);
        if far > longest * 1.5 + 5_000.0 {
            return true;
        }
        // Squares are coarse: that is the slack.
        let nearest = driven
            .iter()
            .map(|c| middle(*c).distance_m(&place.at))
            .fold(f64::INFINITY, f64::min);
        if far > nearest + 2_200.0 && far > nearest * 1.3 {
            return true;
        }
        let way = self.way_to(place.id);
        driven.len() >= 5 && way.is_some_and(|way| way.share(driven) < 0.34)
    }

    fn way_to(&self, to: u32) -> Option<&Way> {
        let from = self.start()?;
        let mut ways = self.all.ways.iter();
        ways.find(|w| (w.from, w.to) == (from, to) && w.trips >= 3)
    }

    /// The car is on the way that it usually takes there. Before it has gone some
    /// kilometres nobody can say that.
    fn is_on_the_way(&self, to: u32, driven: &[Cell]) -> bool {
        let here = self.here().map(cell);
        driven.len() >= 3
            && self.way_to(to).is_some_and(|way| {
                way.share(driven) >= 0.8 && here.is_some_and(|here| way.share(&[here]) > 0.0)
            })
    }
}

fn day_alike(a: i64, b: i64) -> f64 {
    if weekday(a) == weekday(b) {
        1.0
    } else if is_workday(a) == is_workday(b) {
        SAME_CLASS
    } else {
        OTHER_CLASS
    }
}
