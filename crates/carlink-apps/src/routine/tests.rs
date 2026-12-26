//! Weeks of invented drives, in the sea west of Africa where nobody lives.

use carlink_core::nav::GeoPoint;
use carlink_core::routine::PlaceKind;

use super::{DAY_S, Guess, Look, Routine};

/// Metres north and east of a point in the water.
fn spot(north: f64, east: f64) -> GeoPoint {
    GeoPoint {
        lat: 0.5 + north / 111_195.0,
        lon: -20.0 + east / 111_195.0,
    }
}

const HOME: (f64, f64) = (0.0, 0.0);
const WORK: (f64, f64) = (9_000.0, 6_000.0);
const GYM: (f64, f64) = (-4_000.0, 5_000.0);
const SHOP: (f64, f64) = (2_000.0, -3_000.0);
const NEW_WORK: (f64, f64) = (-8_000.0, -7_000.0);

/// Monday, the first day of these stories.
const MONDAY: i64 = 19_723 * DAY_S;

const fn at(day: i64, hour: i64, minute: i64) -> i64 {
    MONDAY + day * DAY_S + hour * 3_600 + minute * 60
}

/// The car, and the power that goes with its key.
struct Car {
    routine: Routine,
    /// What is on the card.
    file: Option<Vec<u8>>,
    writes: usize,
    here: (f64, f64),
    now: i64,
    /// Seconds since the start of the Pi.
    up: u64,
    clock: bool,
    gear: bool,
    parkings: u32,
}

impl Car {
    fn new() -> Self {
        Self {
            routine: Routine::default(),
            file: None,
            writes: 0,
            here: HOME,
            now: at(0, 7, 0),
            up: 0,
            clock: true,
            gear: true,
            parkings: 0,
        }
    }

    fn tick(&mut self, seconds: u64, position: Option<GeoPoint>, park: bool) {
        self.up += seconds;
        self.now += seconds as i64;
        let step = self.routine.look(&Look {
            at_s: self.up,
            local_s: self.clock.then_some(self.now),
            position,
            in_park: self.gear.then_some(park),
        });
        if step.save {
            self.writes += 1;
            self.file = self.routine.to_bytes();
        }
    }

    /// GPS that drifts some metres.
    fn fix(&self) -> GeoPoint {
        let drift = |k: u64| ((self.up * k) % 17) as f64 - 8.0;
        spot(self.here.0 + drift(7), self.here.1 + drift(11))
    }

    fn stand(&mut self, seconds: u64, park: bool) {
        for _ in 0..seconds / 5 {
            let fix = self.fix();
            self.tick(5, Some(fix), park);
        }
    }

    /// The key is turned on at this time. Some seconds later the car knows where it is.
    fn start(&mut self, when: i64) {
        assert!(when >= self.now, "time goes forward");
        self.now = when;
        self.up = 0;
        self.routine = match &self.file {
            Some(bytes) => Routine::from_bytes(bytes).expect("a whole file"),
            None => Routine::default(),
        };
        self.stand(30, true);
    }

    /// Straight on with 20 m/s, a part of the way.
    fn go(&mut self, to: (f64, f64), part: f64) {
        let from = self.here;
        let (dn, de) = ((to.0 - from.0) * part, (to.1 - from.1) * part);
        let steps = ((dn.hypot(de) / 100.0).ceil() as u32).max(1);
        for i in 1..=steps {
            let share = f64::from(i) / f64::from(steps);
            self.here = (from.0 + dn * share, from.1 + de * share);
            let fix = self.fix();
            self.tick(5, Some(fix), false);
        }
    }

    /// Parks up to 60 m from where it parked last, and the power goes.
    fn park(&mut self) {
        self.parkings += 1;
        let off = f64::from(self.parkings % 5) * 25.0 - 50.0;
        self.here.0 += off;
        self.stand(20, true);
    }

    fn drive(&mut self, when: i64, to: (f64, f64)) {
        self.start(when);
        self.go(to, 1.0);
        self.park();
    }

    /// The guess when the key is turned at this time, without a drive.
    fn ask(&mut self, when: i64) -> Option<Guess> {
        let before = (self.now, self.file.clone());
        self.start(when);
        let guess = self.routine.guess(self.now);
        (self.now, self.file) = before;
        guess
    }

    fn id(&self, place: (f64, f64)) -> u32 {
        self.routine.all.at(spot(place.0, place.1)).expect("known")
    }

    fn goes_to(&mut self, when: i64, place: (f64, f64)) -> bool {
        let guess = self.ask(when);
        guess.is_some_and(|g| g.first.place == self.id(place))
    }

    /// Some minutes earlier or later, as people are.
    fn about(day: i64, hour: i64, minute: i64) -> i64 {
        at(day, hour, minute + (day * 7) % 19 - 9)
    }

    /// A week of work from Monday on, with the sports on Thursday and the shop on
    /// Saturday.
    fn week(&mut self, week: i64) {
        let first = week * 7;
        for day in first..first + 5 {
            self.drive(Self::about(day, 7, 40), WORK);
            if day - first == 3 {
                self.drive(Self::about(day, 17, 0), GYM);
                self.drive(Self::about(day, 19, 0), HOME);
            } else {
                self.drive(Self::about(day, 17, 0), HOME);
            }
        }
        self.drive(Self::about(first + 5, 11, 0), SHOP);
        self.drive(Self::about(first + 5, 12, 0), HOME);
    }

    fn weeks(count: i64) -> Self {
        let mut car = Self::new();
        for week in 0..count {
            car.week(week);
        }
        car
    }
}

#[test]
fn it_finds_the_places_of_a_usual_week() {
    let mut car = Car::weeks(3);
    car.start(at(21, 7, 30));
    let places = car.routine.places();
    assert_eq!(places.len(), 4, "one for each, however it was parked");
    assert_eq!(places[0].id, car.id(HOME));
    assert_eq!(places[1].id, car.id(WORK));
    assert_eq!(places[1].visits, 15);
}

#[test]
fn on_a_working_day_it_is_work_and_later_home() {
    let mut car = Car::weeks(2);
    assert!(car.goes_to(at(14, 7, 40), WORK));
    car.drive(at(14, 7, 40), WORK);
    assert!(car.goes_to(at(14, 17, 5), HOME));
}

#[test]
fn the_sports_on_thursday_win_over_home_after_three_weeks() {
    let mut car = Car::weeks(3);
    for day in 21..24 {
        car.drive(Car::about(day, 7, 40), WORK);
        assert!(day == 24 || car.goes_to(at(day, 17, 0), HOME));
        car.drive(Car::about(day, 17, 0), HOME);
    }
    car.drive(at(24, 7, 40), WORK);
    let guess = car.ask(at(24, 17, 0)).expect("a guess");
    assert_eq!(guess.first.place, car.id(GYM));
    assert_eq!(guess.others.len(), 1);
    assert_eq!(guess.others[0].place, car.id(HOME));
}

#[test]
fn at_the_weekend_nobody_is_sent_to_work() {
    let mut car = Car::weeks(4);
    for hour in 5..23 {
        assert!(!car.goes_to(at(33, hour, 0), WORK), "Saturday {hour}");
        assert!(!car.goes_to(at(34, hour, 0), WORK), "Sunday {hour}");
    }
    assert!(car.goes_to(at(33, 11, 0), SHOP));
}

#[test]
fn at_an_unusual_hour_there_is_no_guess() {
    let mut car = Car::weeks(4);
    assert!(car.ask(at(28, 2, 0)).is_none());
    assert!(car.ask(at(28, 12, 30)).is_none());
}

#[test]
fn a_few_drives_are_not_enough() {
    let mut car = Car::new();
    for day in 0..2 {
        car.drive(at(day, 7, 40), WORK);
        assert!(car.ask(at(day, 17, 0)).is_none(), "day {day}");
        car.drive(at(day, 17, 0), HOME);
    }
    assert!(car.ask(at(2, 7, 40)).is_none(), "two days are no habit");
    // Many drives in one day are none either.
    let mut car = Car::new();
    for hour in 7..12 {
        car.drive(at(0, hour, 0), SHOP);
        car.drive(at(0, hour, 30), HOME);
    }
    assert!(car.ask(at(0, 12, 0)).is_none());
}

#[test]
fn a_new_job_takes_over_and_the_old_one_is_silent_after_two_days() {
    let mut car = Car::weeks(8);
    let mut first = None;
    for day in 56..70 {
        if (day - 56) % 7 >= 5 {
            continue;
        }
        let when = at(day, 7, 40);
        if day >= 58 {
            assert!(!car.goes_to(when, WORK), "the old one on day {day}");
        }
        if day > 56 && car.goes_to(when, NEW_WORK) {
            first.get_or_insert(day);
        }
        car.drive(when, NEW_WORK);
        car.drive(at(day, 17, 0), HOME);
    }
    let first = first.expect("the new one is learned");
    assert!((59..=66).contains(&first), "on day {first}");
}

#[test]
fn after_a_holiday_far_away_all_is_as_before() {
    let mut car = Car::weeks(5);
    let beach = (250_000.0, 90_000.0);
    let town = (252_000.0, 94_000.0);
    car.drive(at(35, 9, 0), beach);
    for day in 36..45 {
        let guess = car.ask(at(day, 7, 40));
        let known = [car.id(WORK), car.id(HOME)];
        assert!(
            guess.is_none_or(|g| !known.contains(&g.first.place)),
            "nobody drives from the beach to work, day {day}"
        );
        car.drive(at(day, 10, 0), town);
        car.drive(at(day, 15, 0), beach);
    }
    car.drive(at(46, 9, 0), HOME);
    assert!(car.goes_to(at(49, 7, 40), WORK));
}

#[test]
fn two_homes_are_kept_apart_and_none_is_called_home() {
    let other = (-6_000.0, 9_000.0);
    let mut car = Car::new();
    for week in 0..6 {
        let home = if week % 2 == 0 { HOME } else { other };
        for day in week * 7..week * 7 + 5 {
            car.drive(Car::about(day, 7, 40), WORK);
            car.drive(Car::about(day, 17, 0), home);
        }
        let next = if week % 2 == 0 { other } else { HOME };
        car.drive(at(week * 7 + 6, 18, 0), next);
    }
    assert!(!car.routine.has_guess(PlaceKind::Home));
    assert!(!car.routine.has_guess(PlaceKind::Work));
    // From both of them it is work in the morning.
    assert!(car.goes_to(at(42, 7, 40), WORK));
    assert_ne!(car.id(HOME), car.id(other));
}

#[test]
fn a_night_shift_goes_over_midnight() {
    let mut car = Car::new();
    for day in 0..19 {
        if day % 7 >= 5 {
            continue;
        }
        // He leaves around midnight, sometimes before and sometimes after it.
        let late = if day % 2 == 0 { -10 } else { 12 };
        car.drive(at(day + 1, 0, late), WORK);
        car.drive(at(day + 1, 8, 30), HOME);
    }
    assert!(car.goes_to(at(21, 23, 55), WORK), "Monday night");
    assert!(
        car.goes_to(at(23, 0, 10), WORK),
        "the same shift a day later"
    );
    assert_eq!(car.routine.all.guessed().home, Some(car.id(HOME)));
    assert_eq!(car.routine.all.guessed().work, Some(car.id(WORK)));
}

#[test]
fn home_and_work_are_guessed_after_a_week_and_the_owner_decides() {
    let mut car = Car::weeks(1);
    assert!(!car.routine.has_guess(PlaceKind::Home), "too early");
    car.week(1);
    let guessed = car.routine.all.guessed();
    assert_eq!(guessed.home, Some(car.id(HOME)));
    assert_eq!(guessed.work, Some(car.id(WORK)));
    assert_eq!(car.routine.named("work"), None, "only guessed");
    let guess = car.ask(at(14, 7, 40)).expect("a guess");
    assert_eq!(guess.first.name, "Work");
    assert_eq!(guess.first.guess, Some(PlaceKind::Work));

    let work = car.id(WORK);
    assert!(car.routine.set_kind(work, Some(PlaceKind::Work)));
    assert_eq!(car.routine.named(" Work "), Some(work));
    assert!(!car.routine.has_guess(PlaceKind::Work));

    // It is neither: then nobody asks again.
    let home = car.id(HOME);
    assert!(car.routine.set_kind(home, None));
    assert!(!car.routine.has_guess(PlaceKind::Home));
}

#[test]
fn a_wrong_clock_teaches_nothing_and_one_that_gets_right_does() {
    let mut car = Car::weeks(2);
    let trips = car.routine.all.trips.len();
    // The Pi has no clock of its own. The time comes after a kilometre.
    car.clock = false;
    car.start(at(14, 7, 40));
    assert!(
        car.routine.guess(0).is_none(),
        "the last end is not decided"
    );
    car.go(WORK, 0.1);
    car.clock = true;
    car.go(WORK, 1.0);
    car.park();
    car.start(at(14, 17, 0));
    let all = &car.routine.all;
    assert_eq!(all.trips.len(), trips + 2, "the open one, and this");
    let left = all.trips.last().and_then(|t| t.left).expect("a time");
    assert!((left - at(14, 7, 40)).abs() < 200, "{left}");
}

#[test]
fn a_drive_without_any_clock_counts_for_the_place_only() {
    let mut car = Car::new();
    car.clock = false;
    car.start(at(0, 7, 40));
    car.stand(150, true);
    car.go(WORK, 1.0);
    car.park();
    car.start(at(0, 17, 0));
    car.stand(150, true);
    let trips = &car.routine.all.trips;
    assert_eq!(trips.len(), 1);
    assert_eq!((trips[0].left, trips[0].arrived), (None, None));
    assert_eq!(car.routine.places().len(), 2);
}

#[test]
fn a_stop_for_fuel_does_not_split_a_drive() {
    let mut car = Car::new();
    car.start(at(0, 7, 40));
    car.go(WORK, 0.4);
    // The engine is off for five minutes, and the Pi with it.
    car.stand(20, true);
    let when = car.now + 300;
    car.start(when);
    car.go(WORK, 1.0);
    car.park();
    // Once more with the engine on.
    car.start(at(0, 17, 0));
    car.go(HOME, 0.5);
    car.stand(400, true);
    car.go(HOME, 1.0);
    car.park();
    car.start(at(1, 7, 40));
    let trips = &car.routine.all.trips;
    assert_eq!(trips.len(), 2);
    assert_eq!(
        (trips[0].from, trips[0].to),
        (Some(car.id(HOME)), car.id(WORK))
    );
    assert_eq!(
        (trips[1].from, trips[1].to),
        (Some(car.id(WORK)), car.id(HOME))
    );
}

#[test]
fn a_long_stop_ends_a_drive_while_the_pi_stays_on() {
    let mut car = Car::new();
    car.start(at(0, 9, 0));
    car.go(SHOP, 1.0);
    let came = car.now;
    car.stand(900, true);
    let trip = car.routine.all.trips[0];
    assert!((trip.arrived.expect("a time") - came).abs() <= 10);
    // A traffic jam is no end: the gear is in D.
    car.go(WORK, 0.5);
    car.stand(3_000, false);
    assert!(car.routine.is_driving());
    assert_eq!(car.routine.all.trips.len(), 1);
    // Without a known gear a long stand is one.
    car.gear = false;
    car.stand(1_300, false);
    assert!(!car.routine.is_driving());
}

#[test]
fn a_power_cut_in_the_middle_ends_at_the_next_start() {
    // The power goes at speed. The car is found where it really came to stand.
    let mut car = Car::new();
    car.start(at(0, 7, 40));
    car.go(WORK, 0.9);
    car.here = WORK;
    car.start(at(0, 17, 0));
    assert_eq!(car.routine.all.trips[0].to, car.id(WORK));

    // When it was saved in P, it ended there, however near the car is found.
    let mut car = Car::new();
    car.start(at(0, 7, 40));
    car.go(WORK, 1.0);
    car.park();
    car.here = (WORK.0 + 2_000.0, WORK.1);
    car.start(at(1, 9, 0));
    assert_eq!(car.routine.all.trips[0].to, car.routine.all.places[1].id);
    let end = car.routine.all.places[1].at;
    assert!(end.distance_m(&spot(WORK.0, WORK.1)) < 100.0);

    // From much further away the last known point counts.
    let mut car = Car::new();
    car.start(at(0, 7, 40));
    car.go(WORK, 1.0);
    car.park();
    car.here = (60_000.0, 0.0);
    car.start(at(3, 9, 0));
    let trip = car.routine.all.trips[0];
    assert_eq!(trip.to, car.id(WORK));
}

#[test]
fn gps_that_jumps_or_is_gone_makes_no_places() {
    let mut car = Car::new();
    car.start(at(0, 7, 40));
    for round in 0..4 {
        car.go(WORK, 0.2);
        let far = spot(400_000.0, -90_000.0 * f64::from(round));
        car.tick(1, Some(far), false);
        car.tick(1, Some(far), false);
        // A tunnel.
        car.tick(90, None, false);
    }
    car.go(WORK, 1.0);
    car.park();
    // A jump while the car stands is no drive.
    car.start(at(0, 17, 0));
    for _ in 0..4 {
        car.tick(1, Some(spot(30_000.0, 30_000.0)), false);
    }
    car.stand(60, true);
    assert_eq!(car.routine.places().len(), 2);
    assert_eq!(car.routine.all.trips.len(), 1);
}

#[test]
fn a_driver_who_leaves_before_the_pi_is_up_left_from_home() {
    let mut car = Car::weeks(1);
    let places = car.routine.places().len();
    // The first point comes a kilometre away from home, at speed.
    car.now = at(7, 7, 40);
    car.up = 0;
    car.here = (900.0, 600.0);
    car.routine = Routine::from_bytes(car.file.as_ref().expect("a file")).expect("whole");
    car.go(WORK, 1.0);
    car.park();
    car.start(at(7, 17, 0));
    let trip = car.routine.all.trips.last().expect("a trip");
    assert_eq!((trip.from, trip.to), (Some(car.id(HOME)), car.id(WORK)));
    assert_eq!(car.routine.places().len(), places);
}

#[test]
fn a_drive_that_is_first_seen_on_the_road_has_no_start() {
    let mut car = Car::new();
    car.here = (3_000.0, 2_000.0);
    car.stand(30, false);
    car.go(WORK, 1.0);
    car.park();
    car.start(at(0, 17, 0));
    assert_eq!(car.routine.places().len(), 1);
    assert_eq!(car.routine.all.trips[0].from, None);
}

#[test]
fn moving_the_car_in_the_yard_is_no_drive() {
    let mut car = Car::new();
    car.start(at(0, 9, 0));
    car.go((120.0, 90.0), 1.0);
    car.stand(900, true);
    car.go((900.0, 0.0), 1.0);
    car.go((0.0, 0.0), 1.0);
    car.stand(900, true);
    assert!(car.routine.all.trips.is_empty());
}

#[test]
fn the_guess_goes_when_the_drive_goes_elsewhere() {
    let mut car = Car::weeks(4);
    car.start(at(28, 7, 40));
    let work = car.id(WORK);
    car.go(WORK, 0.45);
    let guess = car.routine.guess(car.now).expect("a guess");
    assert_eq!(guess.first.place, work);
    assert!(guess.on_the_way);
    assert!(!car.routine.goes_elsewhere(work));
    car.go(NEW_WORK, 0.5);
    assert!(car.routine.goes_elsewhere(work));
    assert!(
        car.routine
            .guess(car.now)
            .is_none_or(|g| g.first.place != work)
    );
}

#[test]
fn nothing_is_said_about_a_way_before_it_was_driven() {
    let mut car = Car::weeks(4);
    let guess = car.ask(at(28, 7, 40)).expect("a guess");
    assert!(!guess.on_the_way);
}

#[test]
fn a_hidden_place_is_silent_and_a_deleted_one_is_gone() {
    let mut car = Car::weeks(3);
    let work = car.id(WORK);
    car.routine.hide(work, true);
    car.file = car.routine.to_bytes();
    let guess = car.ask(at(21, 7, 40));
    assert!(guess.is_none(), "nor does another take its place");
    car.routine.hide(work, false);
    car.file = car.routine.to_bytes();
    assert!(car.goes_to(at(21, 7, 40), WORK));

    car.start(at(21, 7, 40));
    assert!(car.routine.delete(work));
    let kept = String::from_utf8(car.routine.to_bytes().expect("bytes")).expect("text");
    let far = |p: &super::Place| p.at.distance_m(&spot(WORK.0, WORK.1)) > 1_000.0;
    assert!(car.routine.all.places.iter().all(far));
    assert!(!kept.contains(&format!("\"to\":{work},")));
    assert!(car.routine.all.trips.iter().all(|t| t.from != Some(work)));
    assert!(
        car.routine
            .guess(car.now)
            .is_none_or(|g| g.first.place != work)
    );
}

#[test]
fn deleting_the_place_of_the_open_drive_forgets_that_too() {
    let mut car = Car::weeks(1);
    let home = car.id(HOME);
    assert!(car.routine.all.open.is_some(), "the last drive waits");
    assert!(car.routine.delete(home));
    assert!(car.routine.all.open.is_none());
}

#[test]
fn the_card_comes_twice_at_most_and_not_after_an_answer() {
    let mut car = Car::weeks(3);
    car.start(at(21, 7, 40));
    assert!(car.routine.may_ask());
    car.routine.note_shown();
    car.go(WORK, 0.3);
    assert!(car.routine.may_ask());
    car.routine.note_shown();
    assert!(!car.routine.may_ask());

    let mut car = Car::weeks(3);
    car.start(at(21, 7, 40));
    car.routine.note_shown();
    car.routine.note_done();
    car.go(WORK, 0.5);
    assert!(!car.routine.may_ask(), "closed before the car left");
    // A stop for fuel is the same drive.
    car.stand(20, true);
    let when = car.now + 200;
    car.start(when);
    assert!(!car.routine.may_ask());
    car.go(WORK, 1.0);
    car.park();
    car.start(at(21, 17, 0));
    assert!(car.routine.may_ask(), "a new drive");
}

#[test]
fn names_come_from_the_owner_first() {
    let mut car = Car::weeks(2);
    let gym = car.id(GYM);
    assert!(car.routine.find_names(&[
        (spot(GYM.0 + 80.0, GYM.1), "  Invented\nClub ".into()),
        (spot(30_000.0, 0.0), "Far Away".into()),
    ]));
    let name = |car: &Car, id| car.routine.destination(id).expect("a place").1;
    assert_eq!(name(&car, gym), "Invented Club");
    assert_eq!(car.routine.named("invented club"), None, "found, not given");
    car.routine.rename(gym, "Sports");
    assert_eq!(name(&car, gym), "Sports");
    assert_eq!(car.routine.named("sports"), Some(gym));
    car.routine.rename(gym, "");
    assert_eq!(name(&car, gym), "Invented Club");
    car.routine.rename(gym, "home");
    assert_eq!(car.routine.named("Home"), Some(gym));
    assert!(car.routine.rename(gym, " "));
    assert_eq!(car.routine.named("Home"), Some(gym), "still home");
    car.routine.rename(gym, "Sports");
    assert_eq!(car.routine.named("Home"), None);
}

#[test]
fn nobody_is_asked_about_a_street_of_home_or_work() {
    let mut car = Car::weeks(1);
    assert!(
        car.routine.wants_street().is_none(),
        "home is not known yet"
    );
    for week in 1..4 {
        car.week(week);
    }
    let asked = car.routine.wants_street().expect("the shop or the sports");
    assert!([car.id(GYM), car.id(SHOP)].contains(&asked.0));
    car.routine.street_found(asked.0, Some("Invented Street"));
    let next = car.routine.wants_street().expect("the other one");
    assert_ne!(next.0, asked.0);
    car.routine.street_found(next.0, None);
    assert!(car.routine.wants_street().is_none(), "not asked again");
}

#[test]
fn a_year_stays_small_and_is_written_seldom() {
    let mut car = Car::weeks(10);
    let per_drive = car.writes / car.routine.all.trips.len();
    assert!(per_drive <= 8, "{per_drive} writes for each drive");
    for week in 10..70 {
        car.week(week);
    }
    let all = &car.routine.all;
    assert!(all.trips.len() <= super::TRIPS);
    let bytes = car.routine.to_bytes().expect("bytes").len();
    assert!(bytes < 150_000, "{bytes}");
    assert!(car.goes_to(at(490, 7, 40), WORK));
}

#[test]
fn a_damaged_file_is_an_empty_one() {
    assert!(Routine::from_bytes(b"").is_none());
    assert!(Routine::from_bytes(b"{\"version\":99}").is_none());
    let whole = Car::weeks(1).routine.to_bytes().expect("bytes");
    assert!(Routine::from_bytes(&whole[..whole.len() / 2]).is_none());
    assert!(Routine::from_bytes(&whole).is_some());
}

#[test]
fn no_place_gets_into_a_log() {
    let mut car = Car::weeks(3);
    let guess = car.ask(at(21, 7, 40));
    let text = format!("{:?} {guess:?} {:?}", car.routine, Look::default());
    assert!(!text.contains("0.5") && !text.contains("Work"), "{text}");
}

#[test]
fn one_busy_saturday_is_no_habit_of_saturdays() {
    let mut car = Car::new();
    // A move: there and back again all the morning.
    for minute in [0, 40, 80] {
        car.drive(at(5, 10, minute), SHOP);
        car.drive(at(5, 10, minute + 20), HOME);
    }
    assert!(car.ask(at(12, 10, 40)).is_none());
}

#[test]
fn errands_without_a_pattern_are_seldom_guessed() {
    let ends = [WORK, GYM, SHOP, NEW_WORK];
    let mut car = Car::new();
    let (mut dice, mut asked, mut wrong) = (7_u64, 0, 0);
    for day in 0..150 {
        dice = dice
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let to = ends[(dice >> 40) as usize % ends.len()];
        let when = at(day, 9, (dice >> 50) as i64 % 180);
        if let Some(guess) = car.ask(when) {
            asked += 1;
            let right = car.routine.all.at(spot(to.0, to.1));
            wrong += usize::from(Some(guess.first.place) != right);
        }
        car.drive(when, to);
        car.drive(when + 2 * 3_600, HOME);
    }
    assert!(asked <= 15, "{asked} cards, {wrong} of them wrong");
}

#[test]
fn a_date_in_the_future_forgets_nothing() {
    let mut car = Car::weeks(3);
    let trips = car.routine.all.trips.len();
    let right = car.now;
    car.drive(right + 20 * 365 * DAY_S, WORK);
    car.now = right;
    car.drive(at(21, 17, 0), HOME);
    assert!(car.goes_to(at(22, 7, 40), WORK));
    assert!(car.routine.all.trips.len() > trips);
}

#[test]
fn no_street_is_asked_where_he_has_slept_or_beside_home() {
    let friend = (5_000.0, -5_000.0);
    let corner = (430.0, 0.0);
    let mut car = Car::weeks(4);
    for name in [GYM, SHOP] {
        let id = car.id(name);
        car.routine.street_found(id, None);
    }
    car.file = car.routine.to_bytes();
    for day in 28..33 {
        car.drive(at(day, 8, 0), friend);
        // One night of the five.
        let back = if day == 30 {
            at(day + 1, 5, 0)
        } else {
            at(day, 10, 0)
        };
        car.drive(back, corner);
        car.drive(back + 3_600, SHOP);
        car.drive(back + 7_200, HOME);
    }
    car.start(at(33, 9, 0));
    assert!(
        car.routine
            .places()
            .iter()
            .filter(|p| p.visits >= 5)
            .count()
            >= 5
    );
    assert!(car.routine.wants_street().is_none());
}
