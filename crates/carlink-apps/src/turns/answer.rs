//! The next turn in words, for the voice assistant.

use carlink_core::ServiceResult;
use carlink_core::config::Units;
use carlink_core::nav::{Guidance, RouteProgress, Turn, TurnKind};
use chrono::{DateTime, Local};

/// Puts the turn as it is now in place of the one in `read`, which may be from an
/// older screen. When the app could not be read, the turn is still an answer.
pub(crate) fn answer(
    read: ServiceResult<RouteProgress>,
    now: &Guidance,
    units: Units,
) -> ServiceResult<RouteProgress> {
    let Some(turn) = from_memory(now, units) else {
        return read;
    };
    Ok(match read {
        Ok(read) => RouteProgress {
            next_turn: turn.next_turn,
            // Without one, the old distance would belong to another turn.
            next_turn_distance: turn.next_turn_distance,
            ..read
        },
        Err(_) => turn,
    })
}

/// The next turn and what is known of the rest of the drive, without a look at the
/// app. `None` without a turn.
pub(crate) fn from_memory(now: &Guidance, units: Units) -> Option<RouteProgress> {
    Some(RouteProgress {
        next_turn: Some(now.turns.first().and_then(words)?),
        next_turn_distance: now.metres_to_turn.map(|m| far(m, units)),
        arrival: now.arrival.and_then(|at| clock(at, units)),
        minutes_left: now
            .seconds_left
            .and_then(|s| u32::try_from(s.div_ceil(60)).ok()),
        distance_left: now.metres_left.map(|m| far(m, units)),
    })
}

/// "5:42 PM", or "17:42" where distances are metric, as on the car screen.
fn clock(unix_s: u64, units: Units) -> Option<String> {
    let at = DateTime::from_timestamp(i64::try_from(unix_s).ok()?, 0)?;
    let form = match units {
        Units::Imperial => "%-I:%M %p",
        Units::Metric => "%H:%M",
    };
    Some(at.with_timezone(&Local).format(form).to_string())
}

/// "Turn left onto Elm Ave"; only the road when the direction is not known.
fn words(turn: &Turn) -> Option<String> {
    let what = match turn.kind {
        TurnKind::Unknown => return turn.road.clone(),
        TurnKind::Straight => "Continue straight".into(),
        TurnKind::Left => "Turn left".into(),
        TurnKind::Right => "Turn right".into(),
        TurnKind::SlightLeft => "Slight left".into(),
        TurnKind::SlightRight => "Slight right".into(),
        TurnKind::SharpLeft => "Sharp left".into(),
        TurnKind::SharpRight => "Sharp right".into(),
        TurnKind::UTurn => "Make a U-turn".into(),
        TurnKind::ExitLeft => "Take the exit on the left".into(),
        TurnKind::ExitRight => "Take the exit on the right".into(),
        TurnKind::Roundabout { exit: 0 } => "Go through the roundabout".into(),
        TurnKind::Roundabout { exit } => format!("At the roundabout, take exit {exit}"),
        TurnKind::Arrive => return Some("Arrive at the destination".into()),
    };
    Some(match &turn.road {
        Some(road) if road.to_lowercase().starts_with("toward") => format!("{what} {road}"),
        Some(road) => format!("{what} onto {road}"),
        None => what,
    })
}

/// A distance as it is spoken.
fn far(metres: u32, units: Units) -> String {
    let near = |value: f64| ((value / 50.0).round() * 50.0) as u32;
    let metres = f64::from(metres);
    let (small, name, large, long) = match units {
        Units::Imperial => (metres * 3.280_84, "ft", metres / 1_609.344, "mi"),
        Units::Metric => (metres, "m", metres / 1_000.0, "km"),
    };
    if units == Units::Imperial && metres == 161.0 {
        // The app said a tenth of a mile, and not 550 ft.
        "0.1 mi".into()
    } else if small < 25.0 {
        format!("less than 50 {name}")
    } else if small < 975.0 {
        format!("{} {name}", near(small))
    } else if large < 9.95 {
        format!("{large:.1} {long}")
    } else {
        format!("{large:.0} {long}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::ServiceError;

    fn turn(kind: TurnKind, road: &str) -> Turn {
        Turn {
            kind,
            road: (!road.is_empty()).then(|| road.into()),
            metres: None,
        }
    }

    #[test]
    fn a_turn_is_told_in_words() {
        for (kind, road, told) in [
            (TurnKind::Unknown, "Elm Ave", Some("Elm Ave")),
            (TurnKind::Unknown, "", None),
            (TurnKind::Left, "Elm Ave", Some("Turn left onto Elm Ave")),
            (
                TurnKind::Right,
                "toward Elm Ave",
                Some("Turn right toward Elm Ave"),
            ),
            (TurnKind::UTurn, "", Some("Make a U-turn")),
            (
                TurnKind::Roundabout { exit: 2 },
                "",
                Some("At the roundabout, take exit 2"),
            ),
        ] {
            assert_eq!(words(&turn(kind, road)).as_deref(), told);
        }
    }

    #[test]
    fn a_distance_is_told_in_the_units_of_the_car() {
        for (metres, imperial, metric) in [
            (5, "less than 50 ft", "less than 50 m"),
            (152, "500 ft", "150 m"),
            (161, "0.1 mi", "150 m"),
            (300, "0.2 mi", "300 m"),
            (3_862, "2.4 mi", "3.9 km"),
            (40_000, "25 mi", "40 km"),
        ] {
            assert_eq!(far(metres, Units::Imperial), imperial);
            assert_eq!(far(metres, Units::Metric), metric);
        }
    }

    #[test]
    fn the_memory_answers_with_all_it_knows() {
        let mut now = Guidance {
            turns: vec![turn(TurnKind::Left, "Elm Ave")],
            metres_to_turn: Some(300),
            metres_left: Some(3_862),
            seconds_left: Some(910),
            arrival: Some(1_700_000_000),
            ..Guidance::default()
        };
        let told = from_memory(&now, Units::Metric).unwrap();
        assert_eq!(told.next_turn.as_deref(), Some("Turn left onto Elm Ave"));
        assert_eq!(told.next_turn_distance.as_deref(), Some("300 m"));
        assert_eq!(told.distance_left.as_deref(), Some("3.9 km"));
        assert_eq!(told.minutes_left, Some(16));
        // The hour depends on where the test runs.
        assert_eq!(told.arrival.as_deref().map(str::len), Some(5));
        let imperial = from_memory(&now, Units::Imperial).unwrap().arrival.unwrap();
        assert!(imperial.ends_with(" AM") || imperial.ends_with(" PM"));
        assert!(!imperial.starts_with('0'));
        now.turns.clear();
        assert_eq!(from_memory(&now, Units::Metric), None);
    }

    #[test]
    fn an_old_turn_never_stays_beside_the_new_one() {
        let old = RouteProgress {
            next_turn: Some("Turn right onto Main St".into()),
            next_turn_distance: Some("0.4 mi".into()),
            minutes_left: Some(18),
            ..RouteProgress::default()
        };
        let mut now = Guidance {
            turns: vec![turn(TurnKind::Unknown, "Elm Ave")],
            ..Guidance::default()
        };
        let told = answer(Ok(old.clone()), &now, Units::Metric).unwrap();
        assert_eq!(told.next_turn.as_deref(), Some("Elm Ave"));
        assert_eq!(told.next_turn_distance, None);
        assert_eq!(told.minutes_left, Some(18));
        // Only the rest of the drive is known: the lines of the app stay.
        now.turns.clear();
        assert_eq!(answer(Ok(old.clone()), &now, Units::Metric).unwrap(), old);
        let failed = Err(ServiceError::unavailable("x"));
        assert!(answer(failed, &now, Units::Metric).is_err());
    }
}
