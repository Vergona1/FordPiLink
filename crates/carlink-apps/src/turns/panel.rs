//! The next turn out of Waze's own turn panel. Our app in Android reads the panel
//! while Waze is in front (`PanelWatch.java`), because Waze's notification has no
//! turn.
//!
//! The panel has been seen as a picture only: a distance, the road, and the road
//! after it. The names of its elements are not proven. So what cannot be told apart
//! is no guidance, and the diagnostic shows what was there.

use std::time::Duration;

use carlink_core::nav::{Guidance, Turn, TurnKind};

use super::read::{
    Nothing, distance, has_time, instruction, is_alert, is_name, is_road, road, whole_distance,
};
use crate::nav_control::{is_trip, plain};
use crate::waze::TurnLabels;

/// One visible element of Waze.
#[derive(Clone, PartialEq, Eq)]
pub struct Piece {
    /// Resource name without the package.
    pub res: String,
    /// Class name without the package.
    pub class: String,
    /// Visible text.
    pub text: String,
    /// Text for screen readers.
    pub desc: String,
}

/// How far a panel can be trusted that Waze shows no more.
///
/// The way is counted by the wheels, and nobody tells when Waze changes its route
/// meanwhile. So the last reading counts for a short way and a short time only, and
/// only before the turn: never past it, and not when the car has turned already.
pub struct Away;

impl Away {
    /// Longest time since the reading.
    const TIME: Duration = Duration::from_secs(120);
    /// Longest way since the reading, metres.
    const WAY_M: f64 = 1_500.0;
    /// The car has left the road of the reading when it points this much elsewhere,
    /// degrees.
    const TURNED_DEG: f32 = 50.0;

    /// What may still be shown of a reading of this `age`. `driven_m` is `None` when
    /// the speed was not known all the time, `turned_deg` when the heading is not.
    pub fn left(
        read: &Guidance,
        age: Duration,
        driven_m: Option<f64>,
        turned_deg: Option<f32>,
    ) -> Option<Guidance> {
        if age <= Guidance::FRESH {
            return read.counted_down(age, driven_m);
        }
        let driven = driven_m?;
        let turn = f64::from(read.metres_to_turn?);
        // The panel shows tenths of a mile, or steps of some feet when it is near.
        let rounded = if turn > 160.0 { 80.0 } else { 15.0 };
        let good = age <= Self::TIME
            && driven <= Self::WAY_M
            && turn - driven > rounded
            && turned_deg.is_none_or(|t| t.abs() < Self::TURNED_DEG);
        good.then(|| Guidance {
            metres_to_turn: Some((turn - driven) as u32),
            ..read.clone()
        })
    }
}

/// Reads the panel.
pub fn read_panel(pieces: &[Piece], labels: &TurnLabels) -> Result<Guidance, Nothing> {
    let named = |piece: &Piece, names: &[String]| names.contains(&piece.res);
    let texts: Vec<(&Piece, String)> = pieces
        .iter()
        .map(|p| (p, plain(&p.text)))
        .filter(|(_, t)| !t.is_empty())
        .collect();
    let street = |p: &Piece| named(p, &labels.street);
    if texts.iter().any(|(p, t)| !street(p) && is_alert(t)) {
        return Err(Nothing::Alert);
    }
    // The bar of the whole drive has times, the panel has none.
    if texts.iter().any(|(_, t)| has_time(t) || is_trip(t)) {
        return Err(Nothing::NoTurn);
    }

    let own: Vec<&String> = texts
        .iter()
        .filter(|(p, _)| named(p, &labels.distance))
        .map(|(_, t)| t)
        .collect();
    // The number and its unit may be two elements.
    let all: Vec<&String> = if own.is_empty() {
        texts.iter().map(|(_, t)| t).collect()
    } else {
        own
    };
    let mut found: Vec<u32> = all.iter().filter_map(|t| whole_distance(t)).collect();
    if found.is_empty() {
        let pairs = texts
            .windows(2)
            .map(|w| format!("{} {}", w[0].1, w[1].1))
            .filter_map(|t| whole_distance(&t));
        found = pairs.collect();
    }
    found.dedup();
    let [metres] = found[..] else {
        return Err(Nothing::NoTurn);
    };

    let is_then = |t: &str| {
        let t = t.to_lowercase();
        ["then", "and then"].contains(&t.trim_matches(|c: char| !c.is_alphabetic()))
    };
    let is_road_name = |p: &Piece, t: &str| {
        let words = t.chars().any(char::is_alphabetic) && (is_name(t) || is_road(t));
        let unit = distance(&format!("1 {t}")).is_some_and(|(_, rest)| rest.is_empty());
        let other = named(p, &labels.toward) || named(p, &labels.direction);
        street(p) || (words && !unit && !other && !is_then(t) && instruction(t).is_none())
    };
    let mut names = texts
        .iter()
        .filter(|(p, t)| is_road_name(p, t))
        .filter_map(|(_, t)| road(t));
    let first = names.next().ok_or(Nothing::NoTurn)?;
    // What comes after the first road may be the turn after the next one.
    let first_at = texts.iter().position(|(p, t)| is_road_name(p, t));
    let limit = first_at
        .and_then(|at| texts.get(at))
        .and_then(|(p, _)| pieces.iter().position(|q| std::ptr::eq(q, *p)))
        .unwrap_or(0);
    let mut kinds = pieces
        .iter()
        .enumerate()
        .filter(|(i, p)| *i < limit || named(p, &labels.direction))
        .flat_map(|(_, p)| [plain(&p.desc), plain(&p.text)])
        .filter_map(|t| instruction(&t))
        .map(|told| told.kind);
    let kind = kinds.next().unwrap_or_default();
    let sure = kinds.all(|other| other == kind);

    let turn = |kind, road| Turn {
        kind,
        road: Some(road),
        metres: None,
    };
    let kind = if sure { kind } else { TurnKind::Unknown };
    let mut turns = vec![turn(kind, first)];
    // Only its road is known, not where to turn there.
    turns.extend(names.next().map(|next| turn(TurnKind::Unknown, next)));
    Ok(Guidance {
        turns,
        metres_to_turn: Some(metres),
        ..Guidance::default()
    })
}

/// Whether a panel that was only found by its look may be believed: a place in a
/// list also has a name and a distance, but its distance does not fall. The trust
/// is in one find, and in the roads that followed each other there.
#[derive(Default)]
pub struct Trust {
    /// The number of the find.
    found: u64,
    last: Option<(Option<String>, u32)>,
    earned: bool,
}

impl Trust {
    /// Another road before the turn was this near is no next turn, metres.
    const PASSED_M: u32 = 200;

    /// Takes the next reading of the find `found`; `true` once a distance to the same
    /// road has fallen.
    pub fn earns(&mut self, found: u64, read: &Guidance) -> bool {
        let road = read.turns.first().and_then(|t| t.road.clone());
        let metres = read.metres_to_turn.unwrap_or(0);
        if found != self.found {
            self.found = found;
            self.earned = false;
        }
        if let Some((before, far)) = &self.last {
            if *before == road {
                self.earned |= metres < *far;
            } else {
                self.earned &= *far <= Self::PASSED_M;
            }
        }
        self.last = Some((road, metres));
        self.earned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(res: &str, text: &str, desc: &str) -> Piece {
        Piece {
            res: res.into(),
            class: "TextView".into(),
            text: text.into(),
            desc: desc.into(),
        }
    }

    fn unnamed(texts: &[&str]) -> Result<Guidance, Nothing> {
        let pieces: Vec<Piece> = texts.iter().map(|t| piece("", t, "")).collect();
        read_panel(&pieces, &TurnLabels::default())
    }

    fn roads(read: &Guidance) -> Vec<&str> {
        let turns = read.turns.iter();
        turns.map(|t| t.road.as_deref().unwrap()).collect()
    }

    #[test]
    fn the_panel_as_it_was_seen_is_read_without_names() {
        let read = unnamed(&["0.2 miles", "Coventry St", "Haymarket"]).unwrap();
        assert_eq!(read.metres_to_turn, Some(322));
        assert_eq!(roads(&read), ["Coventry St", "Haymarket"]);
        assert!(read.turns.iter().all(|t| t.kind == TurnKind::Unknown));
        assert_eq!((read.metres_left, read.arrival), (None, None));

        for texts in [
            &["500", "ft", "Coventry St", "then", "Haymarket"][..],
            &["500 ft", "Coventry St", "Then", "Haymarket"],
        ] {
            let read = unnamed(texts).unwrap();
            assert_eq!(read.metres_to_turn, Some(152), "{texts:?}");
            assert_eq!(roads(&read), ["Coventry St", "Haymarket"]);
        }
        let metric = unnamed(&["1,2 km", "Riverside Drive"]).unwrap();
        assert_eq!(metric.metres_to_turn, Some(1_200));
        assert_eq!(roads(&metric), ["Riverside Drive"]);
    }

    #[test]
    fn what_is_not_surely_the_panel_gives_nothing() {
        for texts in [
            &[][..],
            &["0.2 miles"],
            &["Coventry St"],
            &["Proceed to highlighted route"],
            // Which one is meant is not known.
            &["0.2 miles", "Coventry St", "300 ft", "Haymarket"],
            &["0.2 miles", "Coventry St", "18 min"],
            &["3.3 mi", "Coventry St", "3:52 AM"],
            &["0.2 miles", "25"],
        ] {
            assert_eq!(unnamed(texts), Err(Nothing::NoTurn), "{texts:?}");
        }
        assert_eq!(
            unnamed(&["0.2 miles", "Police reported ahead"]),
            Err(Nothing::Alert)
        );
    }

    #[test]
    fn names_and_descriptions_tell_more() {
        let pieces = [
            piece("navBarDirection", "", "Turn left"),
            piece("navBarDistance", "0.2 miles", ""),
            piece("navBarStreetLine", "Police Academy Rd", ""),
            piece("navBarTowardStreetLine", "Haymarket", ""),
            piece("other", "300 ft", "Turn right"),
        ];
        let read = read_panel(&pieces, &TurnLabels::default()).unwrap();
        assert_eq!(read.metres_to_turn, Some(322));
        assert_eq!(roads(&read), ["Police Academy Rd"]);
        assert_eq!(read.turns[0].kind, TurnKind::Left);
        // Without the name of the arrow, only what stands before the road counts.
        let mut pieces = pieces.map(|p| Piece {
            res: String::new(),
            ..p
        });
        pieces[2].text = "Coventry St".into();
        pieces[4].text = String::new();
        let labels = TurnLabels::default();
        let kind = |pieces: &[Piece]| read_panel(pieces, &labels).unwrap().turns[0].kind;
        assert_eq!(kind(&pieces), TurnKind::Left);
        assert_eq!(kind(&pieces[1..]), TurnKind::Unknown);
        pieces[1].desc = "Turn right".into();
        assert_eq!(kind(&pieces), TurnKind::Unknown);
    }

    #[test]
    fn a_reading_counts_on_only_while_that_is_honest() {
        let read = unnamed(&["0.5 miles", "Coventry St", "Haymarket"]).unwrap();
        let at = |s, driven, turned| {
            let left = Away::left(&read, Duration::from_secs(s), driven, turned);
            left.map(|g| g.metres_to_turn.unwrap())
        };
        assert_eq!(at(2, None, None), Some(805));
        assert_eq!(at(60, Some(400.0), Some(10.0)), Some(405));
        // A light on the way costs time only.
        assert_eq!(at(120, Some(400.0), None), Some(405));
        assert_eq!(at(121, Some(400.0), None), None);
        // The turn is nearer than the reading was exact.
        assert_eq!(at(60, Some(724.0), None), Some(81));
        assert_eq!(at(60, Some(725.0), None), None);
        assert_eq!(at(60, Some(2_000.0), None), None);
        // No speed, or the car has turned.
        assert_eq!(at(4, None, None), None);
        assert_eq!(at(60, Some(400.0), Some(-60.0)), None);
        let far = unnamed(&["12 miles", "Coventry St"]).unwrap();
        let far = |driven| Away::left(&far, Duration::from_secs(60), Some(driven), None);
        assert!(far(1_500.0).is_some() && far(1_501.0).is_none());
        let near = unnamed(&["100 ft", "Coventry St"]).unwrap();
        let near = |driven| Away::left(&near, Duration::from_secs(4), Some(driven), None);
        assert!(near(14.0).is_some() && near(16.0).is_none());
    }

    #[test]
    fn a_panel_found_by_its_look_has_to_count_down_first() {
        let read = |far: &str, road: &str| unnamed(&[far, road]).unwrap();
        let mut trust = Trust::default();
        assert!(!trust.earns(1, &read("0.3 mi", "Some Burger")));
        assert!(!trust.earns(1, &read("0.3 mi", "Some Burger")));
        assert!(!trust.earns(1, &read("0.2 mi", "Coventry St")));
        assert!(!trust.earns(1, &read("0.4 mi", "Coventry St")));
        assert!(trust.earns(1, &read("0.3 mi", "Coventry St")));
        assert!(trust.earns(1, &read("300 ft", "Coventry St")));
        // The next turn.
        assert!(trust.earns(1, &read("0.9 mi", "Haymarket")));
        // The turn was not near yet: a place, or another route.
        assert!(!trust.earns(1, &read("0.3 mi", "Some Burger")));
        assert!(!trust.earns(1, &read("0.8 mi", "Haymarket")));
        assert!(trust.earns(1, &read("0.7 mi", "Haymarket")));
        assert!(trust.earns(1, &read("300 ft", "Haymarket")));
        // Something else was found.
        assert!(!trust.earns(2, &read("0.3 mi", "Some Burger")));
        assert!(!trust.earns(3, &read("0.7 mi", "Haymarket")));
        assert!(trust.earns(4, &read("0.6 mi", "Haymarket")));
    }
}
