//! The next turn out of a notification of Waze or Google Maps.
//!
//! Google Maps has been seen with a route: the distance as title, the road as text,
//! "15 min · 2.4 mi · 9:14 AM GMT+0 ETA" as third text and the direction only as
//! an arrow, see [`maps`]. Waze shows no turn there. For every other form a turn
//! needs a sign that it is one, and everything else is no guidance: a missing arrow
//! is better than a wrong one. A direction comes from words or from the table of
//! known icons and is never guessed. Words are read in English only.

use std::collections::HashMap;
use std::path::Path;

use carlink_core::fsutil;
use carlink_core::nav::{Guidance, GuidanceState, NavApp, RouteProgress, Turn, TurnKind};
use carlink_core::time::unix_ms;
use serde::Deserialize;
use serde_json::Value;

use super::Notice;
use super::grid::{CLEAR, Grid, SAME};
use crate::nav_control::{is_trip, plain, read_trip};

/// Longest name of a road, characters.
const MAX_ROAD: usize = 80;

/// Longest distance that is believed, metres.
const MAX_METRES: f64 = 5_000_000.0;

/// Why a notification holds no guidance. Shown in the diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nothing {
    /// It can be swiped away: guidance cannot.
    NotOngoing,
    /// The app itself says that it is something else.
    OtherCategory,
    /// It has a word of a report, a traffic alert or an ad.
    Alert,
    /// It has no turn.
    NoTurn,
}

impl Nothing {
    /// For the diagnostic.
    pub const fn text(self) -> &'static str {
        match self {
            Self::NotOngoing => "not ongoing",
            Self::OtherCategory => "other category",
            Self::Alert => "alert words",
            Self::NoTurn => "no turn",
        }
    }
}

/// What is known of an icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Icon {
    Shows(TurnKind),
    /// No arrow, like the sign of the app itself.
    Logo,
}

/// Known icons, by the hash or the shape our app in Android makes. A logo may also
/// be named by its place.
#[derive(Debug, Default)]
pub struct IconTable {
    exact: HashMap<String, Icon>,
    shapes: Vec<(Grid, Icon)>,
}

impl IconTable {
    /// Reads the table,
    /// `{"<hash>": "left", "<hash>": {"roundabout": {"exit": 2}}, "small": "logo",
    /// "shapes": [{"kind": "left", "cells": "<256 digits>"}]}`.
    /// Without the file it is empty; an entry with a mistake is left out.
    pub fn load(path: &Path) -> Self {
        let text = match fsutil::read_optional(path) {
            Ok(Some(text)) => text,
            Ok(None) => return Self::default(),
            Err(e) => {
                tracing::warn!(error = %e, "the table of turn icons cannot be read");
                return Self::default();
            }
        };
        match serde_json::from_slice(&text) {
            Ok(Value::Object(entries)) => Self::from_entries(entries),
            _ => {
                tracing::warn!("the table of turn icons is not a JSON object; no icon is known");
                Self::default()
            }
        }
    }

    pub(super) fn from_entries(mut entries: serde_json::Map<String, Value>) -> Self {
        #[derive(Deserialize)]
        struct Shape {
            kind: Value,
            cells: String,
        }
        let icon = |kind: Value| {
            if kind == "logo" {
                Some(Icon::Logo)
            } else {
                Some(Icon::Shows(serde_json::from_value(kind).ok()?))
            }
        };
        let listed = match entries.remove("shapes") {
            None => Vec::new(),
            Some(Value::Array(shapes)) => shapes,
            Some(other) => vec![other],
        };
        let all = entries.len() + listed.len();
        let shapes = listed.into_iter().filter_map(|entry| {
            let shape: Shape = serde_json::from_value(entry).ok()?;
            Some((Grid::parse(&shape.cells)?, icon(shape.kind)?))
        });
        let exact = entries
            .into_iter()
            .filter_map(|(hash, kind)| Some((hash.trim().to_ascii_lowercase(), icon(kind)?)));
        let table = Self {
            shapes: shapes.collect(),
            exact: exact.collect(),
        };
        let icons = table.exact.len() + table.shapes.len();
        if icons < all {
            tracing::warn!(bad = all - icons, "turn icons with a mistake");
        }
        tracing::info!(icons, "turn icons known");
        table
    }

    /// The icon with this shape. Only a near one counts, and only when none of
    /// another meaning is nearly as near.
    fn by_shape(&self, shape: &Grid) -> Option<Icon> {
        let mut all: Vec<(f32, Icon)> = self
            .shapes
            .iter()
            .map(|(known, icon)| (known.apart(shape), *icon))
            .collect();
        all.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (near, icon) = *all.first()?;
        let other = all.iter().find(|(_, other)| *other != icon);
        let clear = other.is_none_or(|(far, _)| far - near >= CLEAR);
        (near <= SAME && clear).then_some(icon)
    }

    fn icon(&self, notice: &Notice, place: &str, hash: &str) -> Option<Icon> {
        self.exact.get(hash).copied().or_else(|| {
            let mut shapes = notice.shapes.iter().filter(|(p, _)| p == place);
            let (_, shape) = shapes.next()?;
            // Two in one place: which one the hash belongs to is not known.
            shapes.next().is_none().then(|| self.by_shape(shape))?
        })
    }

    /// The direction of the arrow in one place.
    fn arrow(&self, notice: &Notice, place: &str) -> TurnKind {
        let mut icons = notice.icons.iter().filter(|(p, _)| p == place);
        let one = icons.next().filter(|_| icons.next().is_none());
        match one.and_then(|(_, hash)| self.icon(notice, place, hash)) {
            Some(Icon::Shows(kind)) => kind,
            _ => TurnKind::Unknown,
        }
    }

    /// What the table says of a shape, for the diagnostic.
    pub(super) fn kind_of(&self, shape: &Grid) -> Option<TurnKind> {
        match self.by_shape(shape)? {
            Icon::Shows(kind) => Some(kind),
            Icon::Logo => None,
        }
    }

    /// The one direction the icons show. Two that differ are no answer, and
    /// neither is one beside an icon that is not known: that may be the next
    /// turn, and the known one the turn after it.
    fn direction(&self, notice: &Notice) -> Option<TurnKind> {
        let logo = |name: &str| self.exact.get(&name.to_ascii_lowercase()) == Some(&Icon::Logo);
        // An icon that could not be drawn has no hash.
        let mut blank = notice.kinds.iter().filter(|(_, kind)| kind == "icon");
        if blank.any(|(place, _)| !logo(place)) {
            return None;
        }
        let arrows = notice
            .icons
            .iter()
            .filter(|(place, _)| !logo(place))
            .map(|(place, hash)| self.icon(notice, place, hash))
            .filter(|icon| *icon != Some(Icon::Logo));
        let mut kinds = arrows.map(|icon| match icon {
            Some(Icon::Shows(kind)) => kind,
            _ => TurnKind::Unknown,
        });
        let first = kinds.next()?;
        (first != TurnKind::Unknown && kinds.all(|k| k == first)).then_some(first)
    }
}

/// A piece of a line and what it says.
struct Part<'a> {
    /// Number of the field it is from.
    field: usize,
    text: &'a str,
    /// To the turn it tells, or alone.
    metres: Option<u32>,
    told: Option<Told>,
}

impl<'a> Part<'a> {
    fn new(field: usize, text: &'a str) -> Self {
        let after = strip_word(text, "in").unwrap_or(text);
        let (ahead, rest) = match distance(after) {
            Some((metres, rest)) => {
                let gap = |c: char| c.is_whitespace() || ",-:\u{2013}\u{2014}".contains(c);
                (Some(metres), rest.trim_start_matches(gap))
            }
            None => (None, text),
        };
        let (line, within) = cut_distance(&first_step(rest));
        // "12 mi left" and "12 mi left on I-10" are no turns.
        let mut words = rest.split(' ').map(bare);
        let bare_left = ahead.is_some()
            && words.next().is_some_and(|w| w == "left")
            && words
                .next()
                .is_none_or(|w| !["onto", "turn", "exit", "ramp"].contains(&w.as_str()));
        let told = instruction(&line)
            .filter(|told| !bare_left && (told.kind != TurnKind::Arrive || !has_time(text)));
        let metres = if told.is_some() || rest.is_empty() {
            ahead.or(within)
        } else {
            None
        };
        Self {
            field,
            text,
            metres,
            told,
        }
    }

    /// It has a distance and nothing else.
    fn is_distance(&self) -> bool {
        self.told.is_none() && self.metres.is_some()
    }
}

/// Reads one notification.
pub fn read(notice: &Notice, icons: &IconTable) -> Result<Guidance, Nothing> {
    read_at(notice, icons, unix_ms() / 1_000)
}

/// Google Maps with a route, as it has been seen; `None` for any other form.
///
/// ```text
/// title    "0.5 mi", "20 yd"; empty at the start
/// text     "Haymarket / A4", "toward Little Argyll St"
/// subText  "15 min · 2.4 mi · 9:14 AM GMT+0 ETA"
/// large    the arrow, small the sign of the app
/// ```
///
/// The third text is the sign that a route runs. There are no words for the
/// direction, so it is unknown until the table of icons has the arrow.
fn maps(notice: &Notice, icons: &IconTable, trip: &RouteProgress) -> Option<Read> {
    let field = |name: &str| {
        let mut texts = notice.texts.iter().filter(|(n, _)| n == name);
        plain(texts.next().map_or("", |(_, t)| t))
    };
    let drive = field("subText");
    let runs = trip.arrival.is_some() && trip.minutes_left.is_some();
    if notice.app != NavApp::GoogleMaps || !runs || !is_trip(&drive) {
        return None;
    }
    let (title, text) = (field("title"), field("text"));
    let metres = whole_distance(&title);
    if (metres.is_none() && !title.is_empty()) || instruction(&text).is_some() {
        // Words that are read below.
        return None;
    }
    let mut guidance = Guidance::default();
    if let Some(state) = state(&text, true) {
        guidance.state = state;
        return Some(Ok(guidance));
    }
    if is_alert(&text) || has_price(&text) {
        return Some(Err(Nothing::Alert));
    }
    let road = road(&text).filter(|_| !holds_distance(&text) && !has_time(&text));
    let kind = icons.arrow(notice, "large");
    let toward = strip_word(&text, "toward").is_some();
    let sure = metres.is_some() || kind != TurnKind::Unknown || toward || is_road(&text);
    if let Some(road) = road.filter(|_| sure) {
        guidance.metres_to_turn = metres;
        guidance.turns.push(Turn {
            kind,
            road: Some(road),
            metres: None,
        });
    }
    // Without a turn the rest of the drive is still known.
    Some(Ok(guidance))
}

/// The time of arrival, seconds since 1970, out of the clock in `lines` and the time
/// left. The clock counts whole minutes and does not jump about like the time left.
fn arrival(lines: &[String], trip: &RouteProgress, now_s: u64) -> Option<u64> {
    let clock = trip.arrival.as_deref()?;
    let about = i64::try_from(now_s).ok()? + i64::from(trip.minutes_left?) * 60;
    let (time, half) = clock.split_once(' ').unwrap_or((clock, ""));
    let (hour, minute) = time.split_once(':')?;
    let (hour, minute): (i64, i64) = (hour.parse().ok()?, minute.parse().ok()?);
    let hour = match half {
        "AM" => hour % 12,
        "PM" => hour % 12 + 12,
        _ => hour,
    };
    let zone = lines.iter().find_map(|l| zone(l));
    // Without a zone only this much of the clock is sure: zones differ by quarters
    // of an hour.
    let (at, every) = match zone {
        Some(zone) => ((hour * 60 + minute) * 60 - zone, 24 * 3_600),
        None => (minute % 15 * 60, 15 * 60),
    };
    let off = (at - about).rem_euclid(every);
    let off = if off * 2 > every { off - every } else { off };
    // Else the clock of the Pi is wrong, or this was misread.
    (off.abs() <= 150).then(|| u64::try_from(about + off).ok())?
}

/// Seconds east of Greenwich out of "9:14 AM GMT+5:30 ETA".
fn zone(line: &str) -> Option<i64> {
    let words = line.split(' ');
    let rest = words
        .filter_map(|w| w.strip_prefix("GMT").or_else(|| w.strip_prefix("UTC")))
        .next()?;
    let (sign, rest) = match rest.chars().next() {
        None => return Some(0),
        Some('+') => (1, &rest[1..]),
        Some('-') => (-1, &rest[1..]),
        Some('\u{2212}') => (-1, &rest['\u{2212}'.len_utf8()..]),
        Some(_) => return None,
    };
    let (hours, minutes) = rest.split_once(':').unwrap_or((rest, "0"));
    let (hours, minutes): (u8, u8) = (hours.parse().ok()?, minutes.parse().ok()?);
    let good = hours <= 14 && minutes < 60;
    good.then(|| sign * (i64::from(hours) * 60 + i64::from(minutes)) * 60)
}

type Read = Result<Guidance, Nothing>;

fn read_at(notice: &Notice, icons: &IconTable, now_s: u64) -> Read {
    if !notice.ongoing {
        return Err(Nothing::NotOngoing);
    }
    let category = notice.category.as_deref();
    let other = [
        "alarm",
        "call",
        "email",
        "err",
        "event",
        "msg",
        "promo",
        "recommendation",
        "reminder",
        "social",
        "transport",
    ];
    if category.is_some_and(|c| other.contains(&c)) {
        return Err(Nothing::OtherCategory);
    }
    let navigation = category == Some("navigation");

    let lines = lines(notice);
    let texts: Vec<String> = lines.iter().map(|(_, line)| line.clone()).collect();
    let trip = read_trip(&texts);
    let arrival = arrival(&texts, &trip, now_s);
    let seconds_left = trip.minutes_left.map(|m| u64::from(m) * 60);
    if let Some(read) = maps(notice, icons, &trip) {
        return read.map(|guidance| Guidance {
            metres_left: trip.distance_left.as_deref().and_then(whole_distance),
            seconds_left,
            arrival,
            ..guidance
        });
    }
    // What speaks of the whole drive says nothing about the next turn.
    let mut parts: Vec<Part<'_>> = lines
        .iter()
        .filter(|(_, l)| !is_trip(l))
        .flat_map(|(field, l)| {
            let pieces = l.split(['\u{b7}', '\u{2022}', '|']).map(str::trim);
            pieces.map(|p| (*field, p))
        })
        .filter(|(_, p)| !p.is_empty())
        .map(|(field, p)| Part::new(field, p))
        .collect();
    let alert = parts.iter().any(|part| {
        // A road may be named after anything, but it has no price.
        let told = part.told.as_ref();
        has_price(part.text) || is_alert(told.map_or(part.text, |t| t.before_road.as_str()))
    });
    if alert {
        return Err(Nothing::Alert);
    }

    let mut guidance = Guidance {
        metres_left: trip
            .distance_left
            .as_deref()
            .and_then(distance)
            .map(|(m, _)| m)
            .or_else(|| parts.iter().find_map(|p| distance_left(p.text))),
        seconds_left,
        arrival,
        ..Guidance::default()
    };
    if let Some(state) = parts.iter().find_map(|p| state(p.text, navigation)) {
        guidance.state = state;
        return Ok(guidance);
    }

    let timed = |p: &Part<'_>| p.told.is_none() && has_time(p.text);
    // A time without a distance: a distance elsewhere may belong to it.
    let time_alone = guidance.metres_left.is_none()
        && (trip.minutes_left.is_some() || trip.arrival.is_some() || parts.iter().any(timed));
    parts.retain(|p| distance_left(p.text).is_none() && !timed(p));

    // Two distances: which one is that of the turn is not known.
    let mut plain_distances = parts.iter().filter(|p| p.is_distance());
    let alone = plain_distances
        .next()
        .filter(|first| plain_distances.all(|other| other.metres == first.metres));
    let drawn = icons.direction(notice);
    let road_in = |from: usize| {
        let mut rest = parts[from..].iter();
        let found =
            rest.find(|p| p.told.is_none() && is_name(p.text) && (navigation || is_road(p.text)));
        found.and_then(|p| road(p.text))
    };

    let (turn, metres) = match parts.iter().position(|p| p.told.is_some()) {
        Some(at) => {
            let part = &parts[at];
            let words = part.told.as_ref().ok_or(Nothing::NoTurn)?;
            // One that comes later may be the rest of the whole drive, and one
            // in the instruction itself is not understood.
            let before = parts[..at].iter().any(Part::is_distance);
            let good = |p: &&Part<'_>| {
                (before || (p.field == part.field && !time_alone))
                    && !holds_distance(&first_step(part.text))
            };
            let metres = part.metres.or_else(|| alone.filter(good)?.metres);
            // "Continue" and "Take exit 4" are also said by things that are no
            // turn, so these need a distance.
            let certain = !matches!(words.kind, TurnKind::Unknown | TurnKind::Straight);
            if metres.is_none() && !certain {
                return Err(Nothing::NoTurn);
            }
            let kind = match words.kind {
                TurnKind::Unknown => drawn.unwrap_or_default(),
                kind => kind,
            };
            let road = words.road.clone().or_else(|| match kind {
                TurnKind::Arrive => None,
                _ => road_in(at + 1),
            });
            (
                Turn {
                    kind,
                    road,
                    metres: None,
                },
                metres,
            )
        }
        None => {
            let metres = alone.and_then(|p| p.metres).ok_or(Nothing::NoTurn)?;
            let road = road_in(0);
            if drawn.is_none() && !(navigation && road.is_some()) {
                return Err(Nothing::NoTurn);
            }
            let kind = drawn.unwrap_or_default();
            (
                Turn {
                    kind,
                    road,
                    metres: None,
                },
                Some(metres),
            )
        }
    };
    guidance.metres_to_turn = metres;
    guidance.turns.push(turn);
    Ok(guidance)
}

/// The visible texts with the number of their field, line by line, each once.
/// Other fields are not for the driver.
fn lines(notice: &Notice) -> Vec<(usize, String)> {
    const SHOWN: [&str; 9] = [
        "title",
        "title.big",
        "text",
        "bigText",
        "textLines",
        "subText",
        "infoText",
        "summaryText",
        "ticker",
    ];
    let mut lines: Vec<(usize, String)> = Vec::new();
    for (field, (name, text)) in notice.texts.iter().enumerate() {
        if !SHOWN.contains(&name.as_str()) && !name.starts_with("view.") {
            continue;
        }
        for line in text.split('\n').map(plain) {
            if !line.is_empty() && lines.iter().all(|(_, l)| *l != line) {
                lines.push((field, line));
            }
        }
    }
    lines
}

fn state(part: &str, navigation: bool) -> Option<GuidanceState> {
    let part = part.to_lowercase().replace('\u{2019}', "'");
    let begins = |with: &[&str]| with.iter().any(|w| part.starts_with(w));
    if begins(&["rerouting", "re-routing", "recalculating"]) {
        return Some(GuidanceState::Rerouting);
    }
    if begins(&["you have arrived", "you've arrived"]) {
        return Some(GuidanceState::Arrived);
    }
    // Said without a route too, so the app has to call it navigation.
    if !navigation {
        return None;
    }
    if begins(&[
        "searching for gps",
        "waiting for gps",
        "no gps",
        "gps signal lost",
    ]) {
        return Some(GuidanceState::Locating);
    }
    begins(&["calculating route", "loading route", "finding route"])
        .then_some(GuidanceState::Loading)
}

/// Metres and what follows them: "0.4 mi", "1,000 ft", "1 1/2 miles", "200m".
pub(super) fn distance(text: &str) -> Option<(u32, &str)> {
    let unit_at = text.find(char::is_alphabetic)?;
    let (number, rest) = text.split_at(unit_at);
    let unit_end = rest
        .find(|c: char| !c.is_alphabetic())
        .unwrap_or(rest.len());
    let (unit, rest) = rest.split_at(unit_end);
    let metres = match unit.to_lowercase().as_str() {
        "m" | "meter" | "meters" | "metre" | "metres" => 1.0,
        "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres" => 1_000.0,
        "ft" | "foot" | "feet" => 0.304_8,
        "yd" | "yds" | "yard" | "yards" => 0.914_4,
        "mi" | "mile" | "miles" => 1_609.344,
        _ => return None,
    };
    let metres = (amount(number.trim())? * metres).round();
    let rest = rest.strip_prefix('.').unwrap_or(rest).trim_start();
    (metres <= MAX_METRES).then_some((metres as u32, rest))
}

/// The metres of a text that is a distance and nothing else.
pub(super) fn whole_distance(text: &str) -> Option<u32> {
    let (metres, rest) = distance(text)?;
    rest.is_empty().then_some(metres)
}

/// A number with a decimal point or comma, thousands, or a fraction.
fn amount(text: &str) -> Option<f64> {
    let mut words = text.split(' ').filter(|w| !w.is_empty());
    let first = words.next()?;
    let second = words.next();
    if words.next().is_some() {
        return None;
    }
    match second {
        None => fraction(first).or_else(|| decimal(first)),
        Some(part) if first.bytes().all(|b| b.is_ascii_digit()) => {
            Some(decimal(first)? + fraction(part)?)
        }
        Some(_) => None,
    }
}

fn fraction(text: &str) -> Option<f64> {
    let last = text.chars().next_back()?;
    let sign = match last {
        '\u{bc}' => Some(0.25),
        '\u{bd}' => Some(0.5),
        '\u{be}' => Some(0.75),
        _ => None,
    };
    if let Some(part) = sign {
        let whole = &text[..text.len() - last.len_utf8()];
        return match whole {
            "" => Some(part),
            whole => Some(decimal(whole)? + part),
        };
    }
    let (above, below) = text.split_once('/')?;
    let (above, below): (u8, u8) = (above.parse().ok()?, below.parse().ok()?);
    (above < below).then(|| f64::from(above) / f64::from(below))
}

fn decimal(text: &str) -> Option<f64> {
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    let groups: Vec<&str> = text.split(',').collect();
    let thousands = groups.len() > 1
        && groups[0].len() <= 3
        && !groups[0].starts_with('0')
        && groups[1..].iter().all(|g| g.len() == 3);
    let text = if thousands {
        groups.concat()
    } else {
        text.replacen(',', ".", 1)
    };
    let good = match text.split_once('.') {
        // "1.200 m" may be 1200 in another language.
        Some((whole, part)) => digits(whole) && digits(part) && part.len() < 3,
        None => digits(&text),
    };
    good.then(|| text.parse().ok()).flatten()
}

/// "12 mi left" is the rest of the drive, not a turn to the left.
fn distance_left(part: &str) -> Option<u32> {
    let (metres, rest) = distance(part)?;
    let ends = ["left", "remaining", "to go", "left to go"];
    ends.contains(&rest.to_lowercase().as_str())
        .then_some(metres)
}

/// It has a distance in it that is not a part of a name like "8 Mile Rd".
fn holds_distance(text: &str) -> bool {
    let starts = text.match_indices(' ').map(|(at, _)| at + 1);
    let mut found = std::iter::once(0)
        .chain(starts)
        .filter_map(|at| distance(&text[at..]));
    found.any(|(_, rest)| !begins_road_type(rest))
}

fn begins_road_type(text: &str) -> bool {
    let first = text.split(' ').next().unwrap_or_default();
    ROAD_TYPES.contains(&bare(first).as_str())
}

/// It has a duration in it, like "18 min" or "1h 5min".
pub(super) fn has_time(text: &str) -> bool {
    const UNITS: [&str; 9] = [
        "h", "hr", "hrs", "hour", "hours", "min", "mins", "minute", "minutes",
    ];
    let words: Vec<String> = text.split(' ').map(bare).collect();
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    let glued = |w: &String| {
        let unit = w.trim_start_matches(|c: char| c.is_ascii_digit());
        unit.len() < w.len() && UNITS.contains(&unit)
    };
    let pair = |w: &[String]| digits(&w[0]) && UNITS.contains(&w[1].as_str());
    words.iter().any(glued) || words.windows(2).any(pair)
}

/// The line up to "then": the turn after the next one is not told.
fn first_step(line: &str) -> String {
    let mut words: Vec<&str> = line.split(' ').filter(|w| !w.is_empty()).collect();
    if let Some(end) = words.iter().position(|w| bare(w) == "then") {
        words.truncate(end);
        if words.last().is_some_and(|w| bare(w) == "and") {
            words.pop();
        }
    }
    words.join(" ")
}

/// Takes "in 500 ft" out of "Turn right in 500 ft onto Main St". "In 2 min" at
/// the end goes too.
fn cut_distance(line: &str) -> (String, Option<u32>) {
    let words: Vec<&str> = line.split(' ').collect();
    for at in (1..words.len()).filter(|i| bare(words[*i]) == "in") {
        let after = words[at + 1..].join(" ");
        let after = strip_word(&after, "about").unwrap_or(&after);
        let before = words[..at].join(" ");
        match distance(after) {
            Some((metres, rest)) if !begins_road_type(rest) => {
                let rest = rest.trim_start_matches([',', ' ']);
                let line = format!("{before} {rest}").trim_end().to_owned();
                return (line, Some(metres));
            }
            _ if is_trip(after) => return (before, None),
            _ => {}
        }
    }
    (line.to_owned(), None)
}

/// What a line tells the driver to do.
#[derive(Debug, PartialEq)]
pub(super) struct Told {
    pub(super) kind: TurnKind,
    road: Option<String>,
    /// The line up to the name of the road.
    before_road: String,
}

/// Reads "Turn right onto Main St". `None` for a line that is no instruction.
pub(super) fn instruction(line: &str) -> Option<Told> {
    let line = first_step(line);
    let mut words: Vec<&str> = line.split(' ').filter(|w| !w.is_empty()).collect();
    let mut low: Vec<String> = words.iter().map(|w| bare(w)).collect();
    // "At Main St, turn right"
    if low.first()? == "at"
        && !has_roundabout(&low)
        && let Some(comma) = words.iter().position(|w| w.ends_with(','))
    {
        words.drain(..=comma);
        low.drain(..=comma);
    }

    if low.first()? == "arrive" || low.starts_with(&["your".into(), "destination".into()]) {
        return arrives(&low).then(|| Told {
            kind: TurnKind::Arrive,
            road: None,
            before_road: words.join(" "),
        });
    }

    let side = |w: Option<&String>| w.is_some_and(|w| w == "left" || w == "right");
    let ends_head = |i: usize| match low[i].as_str() {
        "onto" | "toward" | "towards" | "for" | "via" | "at" => i > 0,
        "on" => {
            let next = low.get(i + 1);
            let after = next.is_some_and(|w| w == "the" || w == "your");
            i > 0 && !side(next) && !(after && side(low.get(i + 2)))
        }
        _ => false,
    };
    let head_end = (0..low.len()).find(|i| ends_head(*i)).unwrap_or(low.len());
    let onto = low.iter().position(|w| w == "onto").filter(|i| *i > 0);
    let road_at = onto.or_else(|| (0..low.len()).find(|i| ends_head(*i) && low[*i] != "at"));
    let found = road_at.and_then(|at| road(&words[at + 1..].join(" ")));

    let before = road_at.unwrap_or(low.len());
    let kind = if has_roundabout(&low[..before]) {
        roundabout(&low[..before])?
    } else {
        kind(&low[..head_end], found.is_some() || head_end < low.len())?
    };
    Some(Told {
        kind,
        road: found,
        before_road: words[..before].join(" "),
    })
}

/// A word in small letters without the signs around it.
fn bare(word: &str) -> String {
    let word = word.to_lowercase();
    word.trim_matches(|c: char| !c.is_alphanumeric()).to_owned()
}

/// "Arrive at Main St" or "Your destination is on the right". "Arrive in 18
/// min", "Arrive at 6 PM" and "Your destination is Main St" speak of the whole
/// drive.
fn arrives(words: &[String]) -> bool {
    let text = words.join(" ");
    if has_time(&text) || holds_distance(&text) {
        return false;
    }
    if words[0] == "your" {
        return ["left", "right", "ahead"].contains(&words[words.len() - 1].as_str());
    }
    let half = |w: &str| ["am", "pm", "a.m", "p.m"].contains(&w);
    // What follows the hour in "6", "5:42" or "6pm".
    let hour = |w: &str| {
        let end = w.trim_start_matches(|c: char| c.is_ascii_digit() || c == ':');
        (end.len() < w.len()).then(|| end.to_owned())
    };
    let is_time = match &words[1..] {
        [at, first, rest @ ..] if at == "at" => match hour(first).as_deref() {
            Some("") => rest.first().is_none_or(|w| half(w)),
            Some(end) => half(end),
            None => first == "noon" || first == "midnight",
        },
        _ => true,
    };
    !is_time
}

/// One is told, and not a road like "Rotary Dr".
fn has_roundabout(words: &[String]) -> bool {
    (0..words.len()).any(|i| {
        let named = words.get(i + 1).is_some_and(|w| begins_road_type(w));
        matches!(words[i].as_str(), "roundabout" | "rotary") && !named
    })
}

fn roundabout(words: &[String]) -> Option<TurnKind> {
    let first = words.first()?;
    if first == "exit" {
        // The way out of it; the exit was told before.
        return Some(TurnKind::Unknown);
    }
    // "Take a left at Rotary Park", and "at the roundabout, turn left".
    let ways: Vec<TurnKind> = (0..words.len()).filter_map(|i| way(words, i)).collect();
    let plain = [TurnKind::Left, TurnKind::Right]
        .into_iter()
        .find(|side| !ways.is_empty() && ways.iter().all(|w| w == side));
    let begins = ["at", "go", "make", "take", "turn"].contains(&first.as_str());
    if plain.is_some() && begins && !words.iter().any(|w| w == "exit") {
        return plain;
    }
    let starts = ["at", "enter", "take", "go", "continue", "in"];
    if !starts.contains(&first.as_str()) {
        return None;
    }
    let at = words.iter().position(|w| w == "exit");
    let number = |i: usize| words.get(i).and_then(|w| ordinal(w));
    let exit = at.and_then(|at| {
        at.checked_sub(1)
            .and_then(number)
            .or_else(|| number(at + 1))
    });
    Some(TurnKind::Roundabout {
        exit: exit.unwrap_or(0),
    })
}

fn ordinal(word: &str) -> Option<u8> {
    let names = [
        "first", "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth",
    ];
    if let Some(at) = names.iter().position(|n| *n == word) {
        return u8::try_from(at + 1).ok();
    }
    let digits = word.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    digits.parse().ok().filter(|n| (1..=12).contains(n))
}

/// The direction in the words before the road; `None` when they are no
/// instruction. `goes_on`: a road or a place follows.
fn kind(head: &[String], goes_on: bool) -> Option<TurnKind> {
    let has = |word: &str| head.iter().any(|w| w == word);
    let first = head.first()?.as_str();
    let commands = [
        "at", "bear", "continue", "exit", "fork", "go", "hard", "head", "keep", "left", "make",
        "merge", "right", "sharp", "slight", "slightly", "stay", "straight", "take", "turn", "u",
        "u-turn", "use", "uturn", "veer", "you",
    ];
    if !commands.contains(&first) {
        return None;
    }
    let u_turn = head.windows(2).any(|w| w[0] == "u" && w[1] == "turn");
    if u_turn || has("u-turn") || has("uturn") || head == ["turn", "around"] {
        return Some(TurnKind::UTurn);
    }

    let ways: Vec<TurnKind> = (0..head.len()).filter_map(|i| way(head, i)).collect();
    if let Some(last) = ways.last() {
        let left = |k: &TurnKind| {
            matches!(
                k,
                TurnKind::Left | TurnKind::SlightLeft | TurnKind::SharpLeft | TurnKind::ExitLeft
            )
        };
        let agree = ways.iter().all(|w| left(w) == left(last));
        return Some(if agree { *last } else { TurnKind::Unknown });
    }
    let numbered = |w: Option<&String>| w.is_some_and(|w| w.starts_with(|c: char| c.is_numeric()));
    let known = match first {
        "take" | "use" => has("exit") || has("ramp"),
        "exit" => numbered(head.get(1)),
        "merge" => goes_on,
        "head" => {
            let compass = ["north", "south", "east", "west"];
            head.len() == 2 && compass.iter().any(|c| head[1].starts_with(c))
        }
        // Not "Straight St".
        "straight" => {
            let after = head.get(1).map_or("", String::as_str);
            let goes = ["", "ahead", "on", "to", "through"].contains(&after);
            return goes.then_some(TurnKind::Straight);
        }
        "continue" | "go" | "stay" | "keep" => {
            let straight = has("straight") || (first == "continue" && head.len() == 1);
            return straight.then_some(TurnKind::Straight);
        }
        _ => false,
    };
    // An instruction, but its side is not told.
    known.then_some(TurnKind::Unknown)
}

/// The turn that the "left" or "right" at `i` belongs to.
fn way(head: &[String], i: usize) -> Option<TurnKind> {
    let left = match head[i].as_str() {
        "left" => true,
        "right" => false,
        _ => return None,
    };
    let word = |at: Option<usize>| at.and_then(|i| head.get(i)).map_or("", String::as_str);
    let next = word(Some(i + 1));
    // Which lane to use is not where to turn.
    let lanes = |w: &str| w.starts_with("lane");
    if lanes(next) || next == "most" || lanes(word(Some(i + 2))) {
        return None;
    }
    // "Turn right now into savings"
    if !["", "turn", "exit", "ramp", "at", "and", "in", "to", "on"].contains(&next) {
        return None;
    }
    let (mut slight, mut sharp) = (false, false);
    let mut before = i.checked_sub(1);
    loop {
        match word(before) {
            "slight" | "slightly" => slight = true,
            "sharp" | "sharply" | "hard" => sharp = true,
            "to" | "the" | "a" | "an" | "on" | "your" => {}
            _ => break,
        }
        before = before.and_then(|b| b.checked_sub(1));
    }
    let verb = word(before);
    // "exit 4B on the right"
    let exit_number = verb.starts_with(|c: char| c.is_numeric())
        && word(before.and_then(|b| b.checked_sub(1))) == "exit";
    let exits = |w: &str| w == "exit" || w == "ramp";
    let exit = exits(verb) || exits(next) || exit_number;
    let pick = |l, r| Some(if left { l } else { r });
    match verb {
        _ if exit => pick(TurnKind::ExitLeft, TurnKind::ExitRight),
        "keep" | "bear" | "stay" | "veer" | "merge" | "fork" => {
            pick(TurnKind::SlightLeft, TurnKind::SlightRight)
        }
        "turn" | "take" | "make" | "go" | "" => {
            if verb.is_empty() && !slight && !sharp && !matches!(next, "" | "turn") {
                return None;
            }
            match (slight, sharp) {
                (true, false) => pick(TurnKind::SlightLeft, TurnKind::SlightRight),
                (false, true) => pick(TurnKind::SharpLeft, TurnKind::SharpRight),
                (false, false) => pick(TurnKind::Left, TurnKind::Right),
                (true, true) => None,
            }
        }
        _ => None,
    }
}

/// The name of a road, if the text can be one.
pub(super) fn road(text: &str) -> Option<String> {
    let text = text.trim_matches(|c: char| c.is_whitespace() || ",;:.-".contains(c));
    let whole = matches!(distance(text), Some((_, "")));
    let good = !whole && text.chars().any(char::is_alphanumeric);
    (good && text.chars().count() <= MAX_ROAD).then(|| text.to_owned())
}

/// It may be a name, not a word of the app's own.
pub(super) fn is_name(part: &str) -> bool {
    const OWN: [&str; 24] = [
        "app",
        "arrival",
        "arrive",
        "arriving",
        "background",
        "close",
        "destination",
        "drive",
        "eta",
        "google",
        "gps",
        "location",
        "maps",
        "navigating",
        "navigation",
        "open",
        "route",
        "running",
        "start",
        "stop",
        "tap",
        "then",
        "waze",
        "your",
    ];
    !holds_distance(part) && !part.split(' ').any(|w| OWN.contains(&bare(w).as_str()))
}

/// How the name of a road ends.
const ROAD_TYPES: [&str; 40] = [
    "ave",
    "avenue",
    "blvd",
    "boulevard",
    "bridge",
    "cir",
    "circle",
    "court",
    "cove",
    "ct",
    "dr",
    "drive",
    "expressway",
    "expy",
    "freeway",
    "fwy",
    "highway",
    "hwy",
    "lane",
    "ln",
    "loop",
    "parkway",
    "pass",
    "pike",
    "pkwy",
    "pl",
    "place",
    "rd",
    "road",
    "row",
    "sq",
    "square",
    "st",
    "street",
    "ter",
    "terrace",
    "tpke",
    "trail",
    "trl",
    "way",
];

/// It looks like a road by itself: "Main St", "I-35", "FM 973".
pub(super) fn is_road(part: &str) -> bool {
    let words: Vec<String> = part.split(' ').map(bare).collect();
    let compass = |w: &String| {
        matches!(
            w.as_str(),
            "n" | "s" | "e" | "w" | "north" | "south" | "east" | "west"
        )
    };
    let numbered = |w: &String| {
        let digits = w.trim_start_matches(|c: char| c.is_ascii_alphabetic() || c == '-');
        !digits.is_empty()
            && digits.len() < w.len()
            && w.len() <= 7
            && digits.bytes().all(|b| b.is_ascii_digit())
    };
    let named = words.iter().rev().find(|w| !compass(w));
    let pairs = words.windows(2).any(|w| {
        let kinds = [
            "i", "us", "sr", "fm", "rm", "cr", "hwy", "highway", "route", "loop",
        ];
        kinds.contains(&w[0].as_str()) && w[1].bytes().all(|b| b.is_ascii_digit())
    });
    pairs
        || words.first().is_some_and(numbered)
        || (words.len() > 1 && named.is_some_and(|w| ROAD_TYPES.contains(&w.as_str())))
}

/// It has a word of a report, a traffic alert or an ad.
pub(super) fn is_alert(part: &str) -> bool {
    const WORDS: [&str; 37] = [
        "accident",
        "ad",
        "ads",
        "alert",
        "alerts",
        "camera",
        "cameras",
        "closed",
        "closure",
        "collision",
        "construction",
        "coupon",
        "crash",
        "deal",
        "deals",
        "flood",
        "fog",
        "fuel",
        "gas",
        "hazard",
        "ice",
        "jam",
        "nearby",
        "object",
        "offer",
        "offers",
        "parking",
        "police",
        "pothole",
        "report",
        "reported",
        "reports",
        "roadwork",
        "slowdown",
        "sponsored",
        "traffic",
        "vehicle",
    ];
    part.split([' ', '-', '/'])
        .any(|w| WORDS.contains(&bare(w).as_str()))
}

fn has_price(part: &str) -> bool {
    part.contains(['%', '$', '\u{20ac}'])
}

/// `text` after `word` at its start.
fn strip_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let (first, rest) = text.split_once(' ')?;
    first.eq_ignore_ascii_case(word).then(|| rest.trim_start())
}

#[cfg(test)]
mod tests {
    use super::super::grid::drawn;
    use super::*;

    fn notice(texts: &[(&str, &str)]) -> Notice {
        let pairs = texts.iter().map(|(n, t)| ((*n).into(), (*t).into()));
        Notice {
            app: NavApp::Waze,
            ongoing: true,
            category: None,
            channel: None,
            texts: pairs.collect(),
            kinds: Vec::new(),
            icons: Vec::new(),
            shapes: Vec::new(),
        }
    }

    fn navigation(texts: &[(&str, &str)]) -> Notice {
        Notice {
            category: Some("navigation".into()),
            ..notice(texts)
        }
    }

    fn table(json: &str) -> IconTable {
        IconTable::from_entries(serde_json::from_str(json).unwrap())
    }

    /// Kind, road and metres of what was read.
    fn turn(notice: &Notice) -> (TurnKind, Option<String>, Option<u32>) {
        let read = read(notice, &IconTable::default()).unwrap();
        assert_eq!(read.state, GuidanceState::Active);
        let [turn] = read.turns.as_slice() else {
            panic!("one turn");
        };
        (turn.kind, turn.road.clone(), read.metres_to_turn)
    }

    fn nothing(notice: &Notice) -> Nothing {
        read(notice, &IconTable::default()).unwrap_err()
    }

    #[test]
    fn distances_are_read_in_every_unit() {
        for (text, metres) in [
            ("0.4 mi", 644),
            ("1 mile", 1609),
            ("2 Miles", 3219),
            ("500 ft", 152),
            ("1,000 feet", 305),
            ("100 yd", 91),
            ("200 m", 200),
            ("200m", 200),
            ("1.2 km", 1200),
            ("0,4 km", 400),
            ("350 metres", 350),
            ("12 kilometers", 12_000),
            ("1/2 mi", 805),
            ("\u{bd} mi", 805),
            ("1 1/4 miles", 2012),
            ("1\u{bc} miles", 2012),
            ("0.3 mi.", 483),
        ] {
            assert_eq!(distance(text), Some((metres, "")), "{text}");
        }
        for bad in [
            "",
            "mi",
            "12 mice",
            "5th St",
            "1.2.3 mi",
            "1.200 m",
            "-4 mi",
            "3/2 mi",
            "1/0 mi",
            "4 min",
            "1 2 mi",
            ". mi",
            "99999999 km",
            "\u{bd}\u{bd} mi",
        ] {
            assert_eq!(distance(bad), None, "{bad}");
        }
        assert_eq!(distance("500 ft, turn"), Some((152, ", turn")));
    }

    #[test]
    fn the_words_give_the_direction() {
        use TurnKind::*;
        for (text, kind, road) in [
            ("Turn right onto Main St", Right, Some("Main St")),
            ("turn left", Left, None),
            ("Take a right", Right, None),
            ("Left", Left, None),
            ("Right turn", Right, None),
            ("Turn slightly left onto 5th St", SlightLeft, Some("5th St")),
            ("Slight right", SlightRight, None),
            ("Sharp left onto Main St", SharpLeft, Some("Main St")),
            ("Make a sharp right", SharpRight, None),
            ("Keep left at the fork", SlightLeft, None),
            ("Keep right to stay on I-10 W", SlightRight, Some("I-10 W")),
            ("Merge left onto I-10", SlightLeft, Some("I-10")),
            ("Make a U-turn", UTurn, None),
            ("Make a legal U turn at Main St", UTurn, None),
            ("Turn around", UTurn, None),
            ("Take exit 4B on the right", ExitRight, None),
            (
                "Take the ramp on the left onto US-1",
                ExitLeft,
                Some("US-1"),
            ),
            ("Exit right", ExitRight, None),
            (
                "Use the left 2 lanes to turn right onto Main St",
                Right,
                Some("Main St"),
            ),
            ("At Main St, turn left", Left, None),
            ("Turn left at Right Rd", Left, None),
            ("Turn right onto Left Hand Rd", Right, Some("Left Hand Rd")),
            (
                "Turn right onto Main St, then turn left",
                Right,
                Some("Main St"),
            ),
            (
                "At the roundabout, take the 2nd exit onto Main St",
                Roundabout { exit: 2 },
                Some("Main St"),
            ),
            (
                "Take the third exit at the roundabout",
                Roundabout { exit: 3 },
                None,
            ),
            ("Enter the roundabout", Roundabout { exit: 0 }, None),
            ("Your destination is on the right", Arrive, None),
            ("Arrive at Main St", Arrive, None),
            ("Arrive at 100 Main St", Arrive, None),
            ("At Rotary Dr, turn left", Left, None),
            ("Take a left at Rotary Dr", Left, None),
            ("Take a left at Rotary Park", Left, None),
            ("At Rotary Club Rd, turn right", Right, None),
            ("At the rotary, turn left", Left, None),
            (
                "At the rotary, take the 2nd exit",
                Roundabout { exit: 2 },
                None,
            ),
        ] {
            let told = instruction(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!((told.kind, told.road.as_deref()), (kind, road), "{text}");
            // These are clear without a distance.
            assert_eq!(turn(&notice(&[("text", text)])).0, kind, "{text}");
        }
    }

    #[test]
    fn a_direction_that_is_not_told_is_unknown() {
        for (text, kind, road) in [
            (
                "Take exit 45 toward Main St",
                TurnKind::Unknown,
                Some("Main St"),
            ),
            ("Exit 45B", TurnKind::Unknown, None),
            ("Merge onto I-10", TurnKind::Unknown, Some("I-10")),
            ("Head north on Main St", TurnKind::Unknown, Some("Main St")),
            ("Turn left to turn right", TurnKind::Unknown, None),
            (
                "Exit the roundabout onto Main St",
                TurnKind::Unknown,
                Some("Main St"),
            ),
            ("Continue onto Main St", TurnKind::Straight, Some("Main St")),
            ("Continue straight", TurnKind::Straight, None),
            ("Straight", TurnKind::Straight, None),
            ("Straight ahead", TurnKind::Straight, None),
            ("Straight onto Main St", TurnKind::Straight, Some("Main St")),
        ] {
            let told = instruction(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!((told.kind, told.road.as_deref()), (kind, road), "{text}");
            let with = notice(&[("title", "0.4 mi"), ("text", text)]);
            assert_eq!(turn(&with).2, Some(644), "{text}");
            // Such words alone are too little.
            assert_eq!(nothing(&notice(&[("text", text)])), Nothing::NoTurn);
        }
    }

    #[test]
    fn other_sentences_are_no_instructions() {
        for text in [
            "Turn on notifications",
            "Turn right now into savings",
            "Keep Waze running",
            "Take a break",
            "Use the left lane",
            "Exit navigation",
            "Then turn left",
            "Stay safe",
            "You are on the fastest route",
            "Your right to privacy",
            "Go Now",
            "Continue driving",
            "Right now",
            "Make it a good day",
            "Head home",
            "Turn right after 500 ft",
            "Straight St",
            "Straight Creek Rd",
            "Arrive",
            "Arrive in 18 min",
            "Arrive in 12 mi",
            "Arrive by 6",
            "Arrive at 6",
            "Arrive at 6 PM",
            "Arrive at 6pm",
            "Arrive at 5:42 p.m.",
            "Arrive at Main St in 18 min",
            "Your destination is 18 min away",
            "Your destination is Main St",
            "",
        ] {
            assert_eq!(instruction(text).map(|t| t.kind), None, "{text}");
        }
    }

    #[test]
    fn a_whole_notification_is_read() {
        let trip = ("subText", "1 hr 5 min \u{b7} 12 mi \u{b7} 5:42 PM");
        let full = notice(&[("title", "0.4 mi"), ("text", "Turn right"), trip]);
        let full = read(&full, &IconTable::default()).unwrap();
        assert_eq!(full.metres_to_turn, Some(644));
        assert_eq!(full.metres_left, Some(19_312));
        assert_eq!(full.seconds_left, Some(3_900));
        assert_eq!(full.turns[0].kind, TurnKind::Right);

        let one_line = notice(&[("title", "In 500 ft, turn left onto Main St")]);
        let main = Some("Main St".to_owned());
        assert_eq!(turn(&one_line), (TurnKind::Left, main.clone(), Some(152)));
        let dashed = notice(&[("title", "200 m \u{2013} Turn left"), ("text", "Main St")]);
        assert_eq!(turn(&dashed), (TurnKind::Left, main.clone(), Some(200)));
        let dotted = notice(&[("title", "200 m \u{b7} Turn left \u{b7} Main St")]);
        assert_eq!(turn(&dotted), (TurnKind::Left, main.clone(), Some(200)));
        // Drawn by the app itself, the names of its views in front.
        let drawn = notice(&[("view.dist", "200 m"), ("view.icon", "Turn left")]);
        assert_eq!(turn(&drawn), (TurnKind::Left, None, Some(200)));
        // The text a second time, and fields the driver does not see.
        let twice = notice(&[
            ("title", "Turn left"),
            ("ticker", "Turn left"),
            ("progress", "3 mi"),
            ("text", "Tap to open"),
        ]);
        assert_eq!(turn(&twice), (TurnKind::Left, None, None));
        // Which distance is meant is not known.
        let two = notice(&[
            ("title", "Turn left"),
            ("text", "1 mi"),
            ("infoText", "9 mi"),
        ]);
        assert_eq!(turn(&two), (TurnKind::Left, None, None));
    }

    #[test]
    fn the_rest_of_the_drive_is_no_turn() {
        for text in [
            "12 mi left",
            "12 mi left on I-10",
            "12 mi, left",
            "12 mi remaining",
            "12 mi to go",
            "18 min left",
            "Arrive in 18 min",
            "Arrive at Main St in 18 min",
            "Arriving in 1h 5min",
            "Arrive at 6 PM",
            "Your destination is 12 mi away",
        ] {
            assert_eq!(nothing(&notice(&[("text", text)])), Nothing::NoTurn);
            let alone = navigation(&[("title", "0.4 mi"), ("subText", text)]);
            assert_eq!(nothing(&alone), Nothing::NoTurn, "{text}");
            let texts = [("title", "0.4 mi"), ("text", "Main St"), ("subText", text)];
            let main = Some("Main St".to_owned());
            let unknown = (TurnKind::Unknown, main, Some(644));
            assert_eq!(turn(&navigation(&texts)), unknown, "{text}");
        }
        let left = navigation(&[
            ("title", "0.4 mi"),
            ("text", "Main St"),
            ("subText", "12 mi left"),
        ]);
        let left = read(&left, &IconTable::default()).unwrap();
        assert_eq!(left.metres_left, Some(19_312));
        // With more words it is a turn.
        let onto = notice(&[("title", "0.4 mi left onto Main St")]);
        assert_eq!(turn(&onto).0, TurnKind::Left);
        // An alert stays one with a time in it.
        let late = navigation(&[("title", "0.4 mi"), ("text", "Crash, 18 min delay")]);
        assert_eq!(nothing(&late), Nothing::Alert);
    }

    #[test]
    fn a_distance_in_the_instruction_counts_before_any_other() {
        let main = Some("Main St".to_owned());
        for (title, road, metres) in [
            ("Turn right in 500 ft", None, Some(152)),
            ("Turn right onto Main St in 500 ft", main.clone(), Some(152)),
            ("Turn right in 500 ft onto Main St", main.clone(), Some(152)),
            ("Turn right in about 500 ft", None, Some(152)),
            ("Turn right onto Main St in 2 min", main, None),
            ("Turn right", None, None),
            ("Turn right, then turn left in 500 ft", None, None),
        ] {
            for rest in [
                &[("text", "12 mi"), ("subText", "18 min")][..],
                &[("text", "12 mi")],
            ] {
                let texts = [&[("title", title)], rest].concat();
                let expected = (TurnKind::Right, road.clone(), metres);
                assert_eq!(turn(&notice(&texts)), expected, "{title}");
            }
        }
        // In front of the instruction, or beside it, it is that of the turn.
        let texts = [("title", "0.4 mi"), ("text", "Turn right onto 8 Mile Rd")];
        let mile = Some("8 Mile Rd".to_owned());
        assert_eq!(turn(&notice(&texts)), (TurnKind::Right, mile, Some(644)));
        let beside = [("title", "Turn right \u{b7} 0.4 mi")];
        assert_eq!(turn(&notice(&beside)).2, Some(644));
        let timed = [beside[0], ("subText", "18 min")];
        assert_eq!(turn(&notice(&timed)).2, None);
    }

    #[test]
    fn a_road_named_straight_does_not_overrule_the_arrow() {
        let icons = table(r#"{"aa": "left"}"#);
        let mut to = navigation(&[("title", "0.4 mi"), ("text", "Straight St")]);
        to.icons.push(("large".into(), "aa".into()));
        let read = read(&to, &icons).unwrap();
        assert_eq!(read.turns[0].kind, TurnKind::Left);
        assert_eq!(read.turns[0].road.as_deref(), Some("Straight St"));
    }

    #[test]
    fn a_turn_without_words_needs_a_sign_that_it_is_one() {
        let texts = [("title", "0.4 mi"), ("text", "Main St")];
        assert_eq!(nothing(&notice(&texts)), Nothing::NoTurn);
        let main = Some("Main St".to_owned());
        let unknown = (TurnKind::Unknown, main.clone(), Some(644));
        assert_eq!(turn(&navigation(&texts)), unknown);
        assert_eq!(nothing(&navigation(&texts[..1])), Nothing::NoTurn);
        let own = [("title", "0.4 mi"), ("text", "Waze is running")];
        assert_eq!(nothing(&navigation(&own)), Nothing::NoTurn);
    }

    #[test]
    fn a_known_icon_gives_the_direction_that_words_do_not() {
        let icons = table(
            r#"{"aa": "sharp_left", "BB": {"roundabout": {"exit": 2}}, "cc": "unknown",
                "FF": "logo", "small": "logo", "dd": "sideways", "ee": 4}"#,
        );
        assert_eq!(icons.exact.len(), 5);
        let with = |texts: &[(&str, &str)], hashes: &[&str]| {
            let icons = hashes.iter().map(|h| ("large".into(), (*h).into()));
            Notice {
                icons: icons.collect(),
                ..notice(texts)
            }
        };
        let kind = |n: &Notice| read(n, &icons).map(|g| g.turns[0].kind);
        let far = [("title", "0.4 mi")];
        assert_eq!(kind(&with(&far, &["aa"])), Ok(TurnKind::SharpLeft));
        assert_eq!(
            kind(&with(&far, &["aa", "ff", "aa"])),
            Ok(TurnKind::SharpLeft)
        );
        assert_eq!(
            kind(&with(&far, &["bb"])),
            Ok(TurnKind::Roundabout { exit: 2 })
        );
        for unsure in [
            &["aa", "bb"][..],
            &["cc"],
            &["zz"],
            &["ff"],
            &["aa", "cc"],
            // The next arrow is not known, the one after it is.
            &["zz", "aa"],
            &[],
        ] {
            assert_eq!(kind(&with(&far, unsure)), Err(Nothing::NoTurn));
        }
        // A place may be that of a logo, and then it may also be empty.
        let mut more = with(&far, &["aa"]);
        more.icons.push(("small".into(), "zz".into()));
        more.kinds.push(("small".into(), "icon".into()));
        assert_eq!(kind(&more), Ok(TurnKind::SharpLeft));
        more.kinds.push(("view.next".into(), "icon".into()));
        assert_eq!(kind(&more), Err(Nothing::NoTurn));
        // Words count more, and an icon alone is no turn.
        let words = [("title", "0.4 mi"), ("text", "Turn right")];
        assert_eq!(kind(&with(&words, &["aa"])), Ok(TurnKind::Right));
        let exit = [("title", "0.4 mi"), ("text", "Take exit 4")];
        assert_eq!(kind(&with(&exit, &["aa"])), Ok(TurnKind::SharpLeft));
        assert_eq!(kind(&with(&exit, &["zz"])), Ok(TurnKind::Unknown));
        let running = [("title", "Waze is running")];
        assert_eq!(kind(&with(&running, &["aa"])), Err(Nothing::NoTurn));
    }

    #[test]
    fn ads_reports_and_other_notices_are_no_turns() {
        for texts in [
            &[("title", "Waze is running"), ("text", "Tap to open")][..],
            &[("title", "Waze"), ("text", "Running in the background")],
            &[("title", "Police reported ahead"), ("text", "0.4 mi")],
            &[("title", "0.4 mi"), ("text", "Hazard on Main St")],
            &[("title", "Keep left: vehicle stopped"), ("text", "500 ft")],
            &[("title", "Heavy traffic on I-10"), ("text", "18 min")],
            &[("title", "Time to leave"), ("text", "18 min to work")],
            &[("title", "Turn right for 20% less"), ("text", "0.3 mi")],
            &[("title", "Some Burger"), ("text", "0.3 mi")],
            &[
                ("title", "Some Burger \u{b7} Sponsored"),
                ("text", "0.3 mi"),
            ],
            &[("title", "5:42 PM"), ("text", "12 mi")],
            &[("title", "12 mi")],
            &[],
        ] {
            read(&notice(texts), &IconTable::default()).unwrap_err();
        }
        let alert = navigation(&[("title", "0.4 mi"), ("text", "Speed camera")]);
        assert_eq!(nothing(&alert), Nothing::Alert);
        // The road may have such a name.
        let named = notice(&[("title", "Turn right onto Police Academy Rd")]);
        assert_eq!(turn(&named).0, TurnKind::Right);
        let good = [("title", "0.4 mi"), ("text", "Turn right")];
        let swiped = Notice {
            ongoing: false,
            ..notice(&good)
        };
        assert_eq!(nothing(&swiped), Nothing::NotOngoing);
        let promo = Notice {
            category: Some("promo".into()),
            ..notice(&good)
        };
        assert_eq!(nothing(&promo), Nothing::OtherCategory);
    }

    #[test]
    fn the_state_of_the_route_is_told_without_a_turn() {
        let state = |n: &Notice| {
            let read = read(n, &IconTable::default()).ok()?;
            assert_eq!((read.turns.len(), read.metres_to_turn), (0, None));
            Some(read.state)
        };
        let rerouting = notice(&[("title", "Rerouting\u{2026}"), ("text", "0.4 mi")]);
        assert_eq!(state(&rerouting), Some(GuidanceState::Rerouting));
        let there = notice(&[("title", "You\u{2019}ve arrived")]);
        assert_eq!(state(&there), Some(GuidanceState::Arrived));
        let gps = [("title", "Searching for GPS")];
        assert_eq!(state(&navigation(&gps)), Some(GuidanceState::Locating));
        // Waze says so without a route too.
        assert_eq!(state(&notice(&gps)), None);
    }

    #[test]
    fn no_text_makes_the_reader_fail() {
        let parts = [
            "at",
            "turn",
            "right",
            "left",
            "exit",
            ",",
            "0.4 mi",
            "in",
            "onto",
            "then",
            "the",
            "\u{bd}",
            "\u{b7}",
            "4",
            "roundabout",
            "arrive",
            "your destination",
            "straight",
            "18 min",
            "\u{e9}",
            "on",
        ];
        for a in parts {
            for b in parts {
                for c in parts {
                    let text = format!("{a} {b} {c}");
                    let _ = read(
                        &navigation(&[("title", &text), ("text", b)]),
                        &IconTable::default(),
                    );
                }
            }
        }
    }

    #[test]
    fn a_missing_or_damaged_table_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turn-icons.json");
        assert!(IconTable::load(&path).exact.is_empty());
        for bad in ["", "[]", "{\"a\": "] {
            std::fs::write(&path, bad).unwrap();
            assert!(IconTable::load(&path).exact.is_empty());
        }
        std::fs::write(&path, r#"{"0a": "left"}"#).unwrap();
        let left = Icon::Shows(TurnKind::Left);
        assert_eq!(IconTable::load(&path).exact["0a"], left);
    }

    /// Noon of 25 Dec 2026, UTC.
    const NOON: u64 = 1_798_200_000;

    fn maps_notice(title: &str, text: &str, sub: &str) -> Notice {
        let texts = [("title", title), ("text", text), ("subText", sub)];
        let there = texts.into_iter().filter(|(_, t)| !t.is_empty());
        Notice {
            app: NavApp::GoogleMaps,
            channel: Some("1_foreground_1".into()),
            icons: vec![("large".into(), "aa".into()), ("small".into(), "bb".into())],
            ..notice(&there.collect::<Vec<_>>())
        }
    }

    const DRIVE: &str = "15 min \u{b7} 2.4 mi \u{b7} 12:15\u{202f}PM GMT+0 ETA";

    fn read_maps(title: &str, text: &str, sub: &str) -> Read {
        read_at(&maps_notice(title, text, sub), &IconTable::default(), NOON)
    }

    #[test]
    fn google_maps_is_read_as_it_was_seen() {
        for (title, text, metres) in [
            ("0.5 mi", "Haymarket / A4", Some(805)),
            ("20 yd", "Regent St. / A4201", Some(18)),
            ("350 m", "Riverside Drive", Some(350)),
            ("1.2 km", "Haymarket", Some(1_200)),
            ("", "toward Little Argyll St", None),
            ("500 ft", "toward Little Argyll St", Some(152)),
        ] {
            let read = read_maps(title, text, DRIVE).unwrap();
            assert_eq!(read.metres_to_turn, metres, "{text}");
            assert_eq!(read.turns.len(), 1, "{text}");
            assert_eq!(read.turns[0].road.as_deref(), Some(text));
            assert_eq!(read.turns[0].kind, TurnKind::Unknown);
            assert_eq!(read.seconds_left, Some(900));
            assert_eq!(read.metres_left, Some(3_862));
            assert_eq!(read.arrival, Some(NOON + 900));
        }
        let long = "1 hr 5 min \u{b7} 104 km \u{b7} 13:05 ETA";
        let read = read_maps("0.5 mi", "Haymarket", long).unwrap();
        assert_eq!(read.seconds_left, Some(3_900));
        assert_eq!(read.metres_left, Some(104_000));
        assert_eq!(read.arrival, Some(NOON + 3_900));
        // No distance yet, and a text that need not be a road.
        let start = read_maps("", "Haymarket", DRIVE).unwrap();
        assert!(start.turns.is_empty() && start.metres_left.is_some());
        let state = read_maps("", "Rerouting\u{2026}", DRIVE).unwrap().state;
        assert_eq!(state, GuidanceState::Rerouting);
    }

    #[test]
    fn google_maps_without_the_signs_of_a_route_gives_no_turn() {
        for (title, text, sub) in [
            ("0.5 mi", "Haymarket", ""),
            ("0.5 mi", "Haymarket", "15 min"),
            ("0.5 mi", "Haymarket", "Google Maps"),
            ("0.5 mi", "Crash ahead", DRIVE),
            ("Haymarket", "Open now", DRIVE),
        ] {
            let read = read_maps(title, text, sub);
            assert!(read.is_err(), "{title} {text} {sub}: {read:?}");
        }
        // Words count where there are some.
        let told = read_maps("0.5 mi", "Turn left onto Haymarket", DRIVE).unwrap();
        assert_eq!(told.turns[0].kind, TurnKind::Left);
        // The same form in Waze is not known.
        let mut other = maps_notice("0.5 mi", "Haymarket", DRIVE);
        other.app = NavApp::Waze;
        assert_eq!(nothing(&other), Nothing::NoTurn);
    }

    #[test]
    fn the_arrow_of_google_maps_comes_from_its_shape() {
        let entry =
            |kind: &str, shape: &Grid| serde_json::json!({"kind": kind, "cells": shape.digits()});
        let (left, slight) = (drawn::arrow(-90.0, 0.12, 96), drawn::arrow(-45.0, 0.12, 96));
        let shapes = [
            entry("left", &left),
            entry("slight_left", &slight),
            serde_json::json!({"kind": "right", "cells": "012"}),
        ];
        let icons = table(&serde_json::json!({ "shapes": shapes }).to_string());
        assert_eq!(icons.shapes.len(), 2);
        let kind = |icons: &IconTable, shape: &Grid| {
            let mut to = maps_notice("0.5 mi", "Haymarket", DRIVE);
            // The sign of the app is not known and does not matter.
            to.shapes = vec![
                ("small".into(), drawn::fork(81)),
                ("large".into(), shape.clone()),
            ];
            read_at(&to, icons, NOON).unwrap().turns[0].kind
        };
        assert_eq!(kind(&icons, &drawn::arrow(-90.0, 0.12, 81)), TurnKind::Left);
        assert_eq!(
            kind(&icons, &drawn::arrow(-45.0, 0.12, 54)),
            TurnKind::SlightLeft
        );
        for other in [
            drawn::arrow(90.0, 0.12, 81),
            drawn::arrow(0.0, 0.12, 81),
            // Between the two.
            drawn::arrow(-67.0, 0.12, 81),
            drawn::roundabout(-90.0, 81),
        ] {
            assert_eq!(kind(&icons, &other), TurnKind::Unknown);
        }
        // One shape with two meanings has none.
        let twice = [entry("left", &left), entry("exit_left", &left)];
        let twice = table(&serde_json::json!({ "shapes": twice }).to_string());
        assert_eq!(kind(&twice, &left), TurnKind::Unknown);
        // The hash of the very picture goes first.
        let exact = table(r#"{"aa": "u_turn"}"#);
        assert_eq!(kind(&exact, &left), TurnKind::UTurn);
    }

    #[test]
    fn the_arrival_is_taken_from_the_clock_and_checked() {
        let at = |line: &str, minutes: u32| {
            let line = format!("{minutes} min \u{b7} {line}");
            let lines = [line];
            arrival(&lines, &read_trip(&lines), NOON).map(|s| s as i64 - NOON as i64)
        };
        assert_eq!(at("12:15 PM GMT+0 ETA", 14), Some(900));
        assert_eq!(at("5:45 PM GMT+5:30 ETA", 15), Some(900));
        assert_eq!(at("7:15 AM GMT-5 ETA", 15), Some(900));
        assert_eq!(at("12:15 PM UTC", 15), Some(900));
        // After midnight there.
        assert_eq!(at("1:15 AM GMT+13", 15), Some(900));
        // The clock does not fit: that of the Pi may be wrong.
        assert_eq!(at("9:14 AM GMT+0 ETA", 15), None);
        // The zone is not told: any whole quarter of an hour can be right.
        assert_eq!(at("6:15 AM", 15), Some(900));
        assert_eq!(at("06:16", 15), Some(960));
        assert_eq!(at("6:15 AM CST", 15), Some(900));
        assert_eq!(at("6:20 AM", 15), None);
        assert_eq!(at("12:15 PM GMT+99", 15), Some(900));
    }
}
