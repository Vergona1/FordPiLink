//! What [`crate::navigation`] needs to operate the navigation apps: the driver
//! for Waze, the ways to stop it, and the reading of a guidance notification.

use std::sync::Arc;

use carlink_core::error::{ServiceError, ServiceResult};
use carlink_core::nav::{NavApp, RouteProgress};

use crate::app_screen::{AppScreen, Screen};
use crate::waze::{Waze, WazeOptions};

/// Reads and presses the navigation apps.
#[derive(Debug, Clone)]
pub struct NavControl {
    screen: Arc<dyn AppScreen>,
    /// One for everything: it does one task at a time and counts the minute
    /// between two reports.
    waze: Waze,
}

impl NavControl {
    /// Control through `screen`.
    pub fn new(screen: Arc<dyn AppScreen>, options: WazeOptions) -> Self {
        Self {
            waze: Waze::new(screen.clone(), options),
            screen,
        }
    }

    /// The app in Android is linked.
    pub fn is_ready(&self) -> bool {
        self.screen.is_ready()
    }

    /// The screens themselves.
    pub fn screen(&self) -> &dyn AppScreen {
        self.screen.as_ref()
    }

    /// The same for a task of its own.
    pub fn shared_screen(&self) -> Arc<dyn AppScreen> {
        self.screen.clone()
    }

    /// The driver for one operation. What ends the operations before it does
    /// not end this one.
    pub fn waze(&self) -> Waze {
        self.waze.renewed()
    }

    /// See [`Waze::wind_down`].
    pub fn wind_down(&self) {
        self.waze.wind_down();
    }

    /// See [`Waze::leave`].
    pub fn leave(&self) {
        self.waze.leave();
    }

    /// See [`Waze::shut_out`].
    pub fn shut_out(&self) {
        self.waze.shut_out();
    }

    /// The app is the one in front in Android.
    pub async fn in_front(&self, app: NavApp) -> ServiceResult<bool> {
        match self.screen.look(app).await {
            Ok(_) => Ok(true),
            Err(ServiceError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// The drive out of the lines of a guidance notification: "0.4 mi", "Turn
/// right onto Main St", "18 min · 12 mi · 5:42 PM". `None` when nothing in
/// them can be told for sure.
pub fn read_notification(lines: &[String]) -> Option<RouteProgress> {
    let lines: Vec<String> = lines.iter().map(|l| plain(l)).collect();
    let mut drive = read_trip(&lines);
    let mut rest = lines.iter().filter(|l| !is_trip(l));
    while let Some(line) = rest.next() {
        let short = line.strip_prefix("In ").unwrap_or(line);
        if let Some((distance, after)) = leading_distance(short) {
            drive.next_turn_distance = Some(distance);
            let after = after.trim_start_matches([',', '-', ':', '\u{2013}', '\u{b7}', ' ']);
            let turn = Some(after).filter(|t| !t.is_empty());
            drive.next_turn = turn.or(rest.next().map(String::as_str)).map(str::to_owned);
            break;
        }
        let first = line.split(' ').next().unwrap_or_default().to_lowercase();
        let turns = [
            "turn", "keep", "take", "merge", "head", "continue", "exit", "at", "make", "use",
        ];
        if turns.contains(&first.as_str()) {
            drive.next_turn = Some(line.clone());
            break;
        }
    }
    (drive != RouteProgress::default()).then_some(drive)
}

/// Arrival, time and distance left out of all texts of a screen. `None`
/// without an arrival time: then it does not show a drive.
pub fn read_screen(screen: &Screen) -> Option<RouteProgress> {
    let texts = screen.nodes.iter().flat_map(|n| [&n.text, &n.desc]);
    let lines: Vec<String> = texts.map(|t| plain(t)).collect();
    let trip = read_trip(&lines);
    let sure = trip.minutes_left.is_some() || trip.distance_left.is_some();
    (trip.arrival.is_some() && sure).then_some(trip)
}

/// The search box that Google Maps has on its map only while no route runs.
/// UNCONFIRMED on the Pi. In another language it is not found, and the map counts as
/// one with a route.
const GMAPS_SEARCH: &str = "search here";

/// Google Maps shows its map without a route.
pub fn shows_gmaps_start(screen: &Screen) -> bool {
    let mut texts = screen.nodes.iter().flat_map(|n| [&n.text, &n.desc]);
    let search = texts.any(|t| plain(t).eq_ignore_ascii_case(GMAPS_SEARCH));
    search && read_screen(screen).is_none()
}

pub(crate) fn read_trip(lines: &[String]) -> RouteProgress {
    let trip: Vec<&str> = lines
        .iter()
        .filter(|l| is_trip(l))
        .flat_map(|l| pieces(l))
        .collect();
    let distance = |p: &&str| match leading_distance(p) {
        Some((distance, "")) => Some(distance),
        _ => None,
    };
    RouteProgress {
        arrival: trip.iter().find_map(|p| clock(p)),
        minutes_left: trip.iter().find_map(|p| minutes(p)),
        distance_left: trip.iter().find_map(distance),
        ..RouteProgress::default()
    }
}

/// Android puts narrow and fixed spaces into times.
pub(crate) fn plain(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn pieces(line: &str) -> impl Iterator<Item = &str> {
    let parts = line.split(['\u{b7}', '\u{2022}', '|', '(', ')', ',']);
    parts.map(str::trim).filter(|p| !p.is_empty())
}

/// It speaks of the whole drive, not of the next turn.
pub(crate) fn is_trip(line: &str) -> bool {
    pieces(line).any(|p| clock(p).is_some() || minutes(p).is_some())
}

/// "5:42 PM" out of "5:42 PM ETA", "Arrive 17:42".
fn clock(text: &str) -> Option<String> {
    let mut words = text.split(' ');
    while let Some(word) = words.next() {
        let end = word.find(|c: char| c.is_alphabetic()).unwrap_or(word.len());
        let (time, half) = word.split_at(end);
        let Some((h, m)) = time.split_once(':') else {
            continue;
        };
        let digits = |t: &str| t.bytes().all(|b| b.is_ascii_digit());
        let good = digits(h) && digits(m) && m.len() == 2 && !h.is_empty();
        if !good || !h.parse::<u8>().is_ok_and(|h| h < 24) || !m.parse::<u8>().is_ok_and(|m| m < 60)
        {
            continue;
        }
        let half = if half.is_empty() {
            words.next().unwrap_or_default()
        } else {
            half
        };
        let half = half.replace('.', "").to_uppercase();
        return Some(match half.as_str() {
            "AM" | "PM" => format!("{time} {half}"),
            _ => time.to_owned(),
        });
    }
    None
}

/// "18 min", "1 hr 5 min" and nothing else.
fn minutes(text: &str) -> Option<u32> {
    let words: Vec<&str> = text.split(' ').collect();
    if !words.len().is_multiple_of(2) || words.len() > 4 {
        return None;
    }
    let mut total = 0;
    for pair in words.chunks(2) {
        let number: u32 = pair[0].parse().ok().filter(|n| *n < 6000)?;
        total += match pair[1].to_lowercase().trim_end_matches('.') {
            "h" | "hr" | "hrs" | "hour" | "hours" => number * 60,
            "min" | "mins" | "minute" | "minutes" => number,
            _ => return None,
        };
    }
    Some(total)
}

/// "0.4 mi" and what follows it.
fn leading_distance(text: &str) -> Option<(String, &str)> {
    let digits = text.find(|c: char| !(c.is_ascii_digit() || ".,".contains(c)))?;
    let (number, rest) = text.split_at(digits);
    let rest = rest.trim_start();
    let end = rest
        .find(|c: char| !c.is_alphabetic())
        .unwrap_or(rest.len());
    let (unit, after) = rest.split_at(end);
    let units = ["mi", "mile", "miles", "ft", "feet", "yd", "km", "m"];
    let good = number.starts_with(|c: char| c.is_ascii_digit()) && units.contains(&unit);
    good.then(|| (format!("{number} {unit}"), after.trim_start()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_screen::Node;

    fn read(lines: &[&str]) -> Option<RouteProgress> {
        let lines: Vec<String> = lines.iter().map(|l| (*l).to_owned()).collect();
        read_notification(&lines)
    }

    #[test]
    fn a_notification_gives_turn_and_arrival() {
        let all = RouteProgress {
            arrival: Some("5:42 PM".into()),
            minutes_left: Some(65),
            distance_left: Some("12 mi".into()),
            next_turn: Some("Turn right onto Main St".into()),
            next_turn_distance: Some("0.4 mi".into()),
        };
        let trip = "1 hr 5 min \u{b7} 12 mi \u{b7} 5:42\u{202f}p.m. ETA";
        assert_eq!(
            read(&["0.4 mi", "Turn right onto Main St", trip]).as_ref(),
            Some(&all)
        );
        assert_eq!(
            read(&[trip, "0.4 mi - Turn right onto Main St"]).as_ref(),
            Some(&all)
        );
        let turn = read(&["In 500 ft, keep left"]).unwrap();
        assert_eq!(turn.next_turn.as_deref(), Some("keep left"));
        assert_eq!(turn.arrival, None);
        let turn = read(&["Turn left onto 5th St"]).unwrap();
        assert_eq!(turn.next_turn_distance, None);
        assert_eq!(turn.next_turn.as_deref(), Some("Turn left onto 5th St"));
    }

    #[test]
    fn what_is_not_a_drive_stays_unknown() {
        assert_eq!(read(&[]), None);
        assert_eq!(read(&["Searching for GPS", "Tap to open", "12 mice"]), None);
    }

    #[test]
    fn a_screen_counts_only_with_an_arrival_time() {
        let screen = |texts: &[&str]| Screen {
            look: 1,
            nodes: texts
                .iter()
                .map(|t| Node {
                    text: (*t).into(),
                    ..Node::default()
                })
                .collect(),
        };
        let drive = read_screen(&screen(&["0.4 mi", "18 min", "12 mi \u{2022} 5:42 PM"])).unwrap();
        assert_eq!(drive.minutes_left, Some(18));
        assert_eq!(drive.distance_left.as_deref(), Some("12 mi"));
        assert_eq!(drive.next_turn, None);
        assert_eq!(read_screen(&screen(&["18 min", "12 mi"])), None);
        assert_eq!(read_screen(&screen(&["Opens at 9:00"])), None);
    }
}
