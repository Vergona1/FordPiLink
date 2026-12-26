//! The Starlink page: how the dish is, and the way to the account. It only shows; nothing
//! here changes the dish.

use carlink_core::{AppId, DishAlert, DishContact, DishState, StarlinkStatus};
use egui::{Align2, Color32, Rect, Ui};

use crate::app::{ShellApp, UiAction};
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::screen::grid::{Pen, area, around};
use crate::sizes::{BODY, CONTROL, MAIN_TOUCH, TITLE, frame};
use crate::theme::Palette;
use crate::ui::pages::Blank;
use crate::ui::search::rows;
use crate::ui::widgets::Look;

/// Corners and inner edge of a card.
const RADIUS: f32 = 28.0;
const PAD: f32 = 32.0;
/// The card that says how it is.
const STATE_HIGH: f32 = 164.0;
/// The cards with a number.
const NUMBER_HIGH: f32 = 168.0;
/// The two cards below.
const MORE_HIGH: f32 = 188.0;
/// Between two lines of these.
const LINE: f32 = 62.0;
/// The round sign of the state.
const SIGN: f32 = 100.0;
/// The button at the bottom.
const BUTTON: f32 = 400.0;
/// What stands for a number that the dish did not tell.
const NOTHING: &str = "–";
/// So many warnings have a line of their own.
const WARNINGS: usize = 2;

/// How good a state is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mood {
    Good,
    /// It takes its time.
    Waits,
    Bad,
}

/// What stands in the first card: a name for the state and a sentence.
fn state_words(status: &StarlinkStatus) -> (&'static str, &'static str, Mood) {
    if status.contact != DishContact::Reached {
        return ("Looking for the dish", "One moment.", Mood::Waits);
    }
    match status.state {
        DishState::Online if status.obstructed == Some(true) => (
            "Online",
            "Something is in the way of the dish right now.",
            Mood::Waits,
        ),
        DishState::Online => ("Online", "The dish is connected.", Mood::Good),
        DishState::Searching => (
            "Searching",
            "The dish is looking for satellites.",
            Mood::Waits,
        ),
        DishState::Starting => ("Starting", "This can take a few minutes.", Mood::Waits),
        DishState::Obstructed => (
            "Blocked",
            "Something is between the dish and the sky.",
            Mood::Bad,
        ),
        DishState::Stowed => ("Folded", "The dish is folded for transport.", Mood::Bad),
        DishState::TooHot => (
            "Too hot",
            "The dish is off until it has cooled down.",
            Mood::Bad,
        ),
        DishState::Asleep => ("Asleep", "The dish sleeps to save power.", Mood::Waits),
        DishState::NoInternet => (
            "No internet",
            "The dish is on, but has no internet.",
            Mood::Bad,
        ),
        DishState::Unknown => (
            "Dish found",
            "It did not say whether it is online.",
            Mood::Waits,
        ),
    }
}

/// One of its warnings, short enough for half a page.
fn warning_words(alert: DishAlert) -> &'static str {
    match alert {
        DishAlert::MotorsStuck => "The dish can't turn",
        DishAlert::Hot => "Hot, so it is slower",
        DishAlert::TooHot => "Too hot, turned itself off",
        DishAlert::NotUpright => "The dish is not upright",
        DishAlert::WrongPlace => "Not allowed at this place",
        DishAlert::SlowCable => "The cable is slow",
        DishAlert::Roaming => "Away from home",
        DishAlert::UpdateWaiting => "Update after a restart",
        DishAlert::Heating => "Melting snow",
        DishAlert::PowerSupplyHot => "The power supply is hot",
        DishAlert::Other => "The dish has a warning",
    }
}

/// These only tell something. The others say what is wrong.
fn is_mere_news(alert: DishAlert) -> bool {
    matches!(
        alert,
        DishAlert::Roaming | DishAlert::UpdateWaiting | DishAlert::Heating
    )
}

/// A speed and its unit.
fn speed(bps: f32) -> (String, &'static str) {
    let mega = bps.max(0.0) / 1e6;
    if mega >= 9.95 {
        (format!("{mega:.0}"), "Mbps")
    } else if mega >= 0.95 {
        (format!("{mega:.1}"), "Mbps")
    } else {
        (format!("{:.0}", mega * 1000.0), "kbps")
    }
}

/// For how long it runs.
fn runs_for(seconds: u64) -> String {
    let minutes = seconds / 60;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours) {
        (0, 0) => format!("{} min", minutes.max(1)),
        (0, _) => format!("{hours} h {minutes} min"),
        (1, _) => format!("1 day {hours} h"),
        _ => format!("{days} days {hours} h"),
    }
}

/// How well it sees the sky.
fn sky(status: &StarlinkStatus) -> String {
    match (status.obstructed, status.obstructed_pct) {
        (Some(true), _) => "Blocked now".into(),
        (_, Some(share)) if share >= 0.5 => format!("{share:.0}% blocked"),
        (_, Some(share)) if share > 0.05 => "Almost clear".into(),
        (None, None) => NOTHING.into(),
        _ => "Clear".into(),
    }
}

impl ShellApp {
    pub(crate) fn draw_starlink(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        let pen = &Pen::new(ui, l, p);
        let end = rows::right(&pen.g);
        let status = &self.state.starlink;
        pen.title("Starlink", false, end);
        let blank = |title, sentence| Blank {
            sign: IconKind::Dish,
            title,
            sentence,
            button: Some("Open account"),
        };
        let account = match status.contact {
            DishContact::Unreachable => blank(
                "Can't reach the dish",
                "It may be off, or this screen is on another Wi-Fi. \
                 Some routers also hide the dish. Your account still works.",
            )
            .draw(pen),
            DishContact::Unreadable => blank(
                "Can't read the dish",
                "It answered in a way that is new here. Your account still works.",
            )
            .draw(pen),
            DishContact::Asking | DishContact::Reached => page(pen, status, end),
        };
        if account {
            a.push(UiAction::OpenApp(AppId::StarlinkAccount));
        }
    }
}

/// The page with its numbers. `true` when the button is tapped.
fn page(pen: &Pen<'_>, status: &StarlinkStatus, end: f32) -> bool {
    let p = &pen.p;
    let (left, gap) = (frame::LEFT, frame::TILE_GAP);
    let wide = end - left;
    let card = |r: Rect| {
        pen.fill(r, RADIUS, p.surface);
        pen.edge(r, RADIUS);
    };
    let middle = Align2::LEFT_CENTER;

    let mut y = frame::TOP;
    let r = area(left, y, wide, STATE_HIGH);
    card(r);
    let (name, sentence, mood) = state_words(status);
    let (ground, sign, ink) = match mood {
        Mood::Good => (p.ok, IconKind::Check, p.surface),
        Mood::Waits => (p.surface_hi, IconKind::Dish, p.text),
        Mood::Bad => (p.warning, IconKind::Warning, p.surface),
    };
    let (cx, cy) = (r.left() + PAD + SIGN / 2.0, r.center().y);
    pen.fill(around(cx, cy, SIGN, SIGN), SIGN / 2.0, ground);
    pen.icon(sign, cx, cy, SIGN * 0.56, ink);
    let x = r.left() + PAD + SIGN + PAD;
    let room = r.right() - PAD - x;
    pen.bold(x, cy - 25.0, middle, name, CONTROL, p.text, room);
    pen.text(x, cy + 27.0, middle, sentence, BODY, p.text_dim, room);
    y += STATE_HIGH + gap;

    let known = |value: Option<f32>, words: fn(f32) -> (String, &'static str)| {
        value.map_or((NOTHING.to_owned(), ""), words)
    };
    let numbers = [
        ("Download now", known(status.down_bps, speed)),
        ("Upload now", known(status.up_bps, speed)),
        (
            "Delay",
            known(status.latency_ms, |ms| (format!("{ms:.0}"), "ms")),
        ),
    ];
    let each = (wide - gap * 2.0) / 3.0;
    for (n, (name, (value, unit))) in numbers.into_iter().enumerate() {
        let r = area(left + (each + gap) * n as f32, y, each, NUMBER_HIGH);
        card(r);
        let (x, room) = (r.left() + PAD, each - PAD * 2.0);
        pen.text(x, r.top() + 50.0, middle, name, BODY, p.text_dim, room);
        let line = r.top() + 114.0;
        pen.bold(x, line, middle, &value, TITLE, p.text, room);
        // The unit stands on the same line as the larger number.
        let x = x + pen.width_bold(&value, TITLE) + 12.0;
        let room = r.right() - PAD - x;
        pen.text(x, line + 6.0, middle, unit, BODY, p.text_dim, room);
    }
    y += NUMBER_HIGH + gap;

    let half = (wide - gap) / 2.0;
    let lines = |r: Rect| [r.center().y - LINE / 2.0, r.center().y + LINE / 2.0];
    let r = area(left, y, half, MORE_HIGH);
    card(r);
    let runs = status.uptime_s.map_or(NOTHING.to_owned(), runs_for);
    let pairs = [("Sky view", sky(status)), ("Running", runs)];
    for ((name, value), cy) in pairs.into_iter().zip(lines(r)) {
        let (x, right) = (r.left() + PAD, r.right() - PAD);
        let said = pen.width(name, BODY) + 2.0;
        pen.text(x, cy, middle, name, BODY, p.text_dim, said);
        let room = right - x - said - 20.0;
        let align = Align2::RIGHT_CENTER;
        pen.text(right, cy, align, &value, BODY, p.text, room);
    }

    let r = area(left + half + gap, y, half, MORE_HIGH);
    card(r);
    warnings(pen, r, lines(r), status);
    y += MORE_HIGH + gap;

    // The button keeps its place, whatever is above it.
    let button = area(left, y.max(746.0), BUTTON, MAIN_TOUCH);
    let tapped = pen.button(button, "Open account", None, Look::Primary, true);
    let x = button.right() + 28.0;
    let (cy, room) = (button.center().y, end - x);
    let hint = "Your plan, bills and Wi-Fi";
    pen.text(x, cy, middle, hint, BODY, p.text_dim, room);
    tapped
}

/// What the rest of the alerts are, and whether a warning is among them.
fn more_words(rest: &[DishAlert]) -> (String, bool) {
    let news = rest.iter().filter(|alert| is_mere_news(**alert)).count();
    let what = match news {
        0 => "more warnings",
        n if n == rest.len() => "more notes",
        _ => "more warnings and notes",
    };
    (format!("{} {what}", rest.len()), news < rest.len())
}

/// The card with what the dish complains about.
fn warnings(pen: &Pen<'_>, r: Rect, lines: [f32; 2], status: &StarlinkStatus) {
    let p = &pen.p;
    let mut all = status.alerts.clone();
    all.sort_by_key(|alert| is_mere_news(*alert));
    let row = |cy: f32, sign: IconKind, ink: Color32, words: &str, text: Color32| {
        const SIDE: f32 = 44.0;
        let x = r.left() + PAD;
        pen.icon(sign, x + SIDE / 2.0, cy, SIDE, ink);
        let x = x + SIDE + 18.0;
        let room = r.right() - PAD - x;
        pen.text(x, cy, Align2::LEFT_CENTER, words, BODY, text, room);
    };
    let cy = r.center().y;
    if status.contact != DishContact::Reached {
        let (left, right) = (r.left() + PAD, r.right() - PAD);
        let (from, to) = (Align2::LEFT_CENTER, Align2::RIGHT_CENTER);
        pen.text(left, cy, from, "Warnings", BODY, p.text_dim, right - left);
        pen.text(right, cy, to, NOTHING, BODY, p.text, 100.0);
        return;
    }
    let line = |alert: DishAlert, cy: f32| {
        let news = is_mere_news(alert);
        let ink = if news { p.text_dim } else { p.warning };
        let sign = if news {
            IconKind::Dish
        } else {
            IconKind::Warning
        };
        row(cy, sign, ink, warning_words(alert), p.text);
    };
    match all.as_slice() {
        [] => row(cy, IconKind::Check, p.ok, "No warnings", p.text),
        [one] => line(*one, cy),
        [one, two] if all.len() == WARNINGS => {
            line(*one, lines[0]);
            line(*two, lines[1]);
        }
        [one, rest @ ..] => {
            line(*one, lines[0]);
            let (more, bad) = more_words(rest);
            let (sign, ink) = if bad {
                (IconKind::Warning, p.warning)
            } else {
                (IconKind::Dish, p.text_dim)
            };
            row(lines[1], sign, ink, &more, p.text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::testing::demo;

    #[test]
    fn numbers_are_short_and_have_a_unit() {
        let said = |bps| {
            let (value, unit) = speed(bps);
            format!("{value} {unit}")
        };
        assert_eq!(said(124_300_000.0), "124 Mbps");
        assert_eq!(said(9_960_000.0), "10 Mbps");
        assert_eq!(said(4_260_000.0), "4.3 Mbps");
        assert_eq!(said(940_000.0), "940 kbps");
        assert_eq!(said(-1.0), "0 kbps");
        assert_eq!(runs_for(20), "1 min");
        assert_eq!(runs_for(3 * 3600 + 12 * 60), "3 h 12 min");
        assert_eq!(runs_for(26 * 3600), "1 day 2 h");
        assert_eq!(runs_for(49 * 3600), "2 days 1 h");
    }

    #[test]
    fn mere_news_is_not_counted_as_a_warning() {
        let (news, bad) = (DishAlert::UpdateWaiting, DishAlert::Hot);
        assert!(is_mere_news(news) && !is_mere_news(bad));
        assert_eq!(more_words(&[news, news]), ("2 more notes".into(), false));
        assert_eq!(more_words(&[bad, bad]), ("2 more warnings".into(), true));
        let both = "2 more warnings and notes".to_owned();
        assert_eq!(more_words(&[bad, news]), (both, true));
    }

    #[test]
    fn a_dish_that_tells_little_is_not_praised() {
        let mut status = StarlinkStatus::without_answer(DishContact::Reached);
        assert_eq!(state_words(&status).2, Mood::Waits);
        assert_eq!(sky(&status), NOTHING);
        status.obstructed_pct = Some(4.2);
        assert_eq!(sky(&status), "4% blocked");
        status.obstructed_pct = Some(0.2);
        assert_eq!(sky(&status), "Almost clear");
        status.obstructed = Some(true);
        assert_eq!(sky(&status), "Blocked now");
        status.state = DishState::Online;
        assert_eq!(state_words(&status).2, Mood::Waits, "it is not all well");
    }

    #[test]
    fn the_account_can_be_opened_whatever_the_dish_says() {
        for size in ["1334x882", "1920x882"] {
            let (w, h) = size.split_once('x').unwrap();
            let (w, h) = (w.parse().unwrap(), h.parse().unwrap());
            for contact in [
                DishContact::Asking,
                DishContact::Reached,
                DishContact::Unreachable,
                DishContact::Unreadable,
            ] {
                let mut app = demo();
                app.state.starlink = StarlinkStatus::without_answer(contact);
                let (layout, palette) = (app.layout(w, h), app.palette());
                let mut found = false;
                let screen = layout.screen();
                'search: for y in (0..h).step_by(40) {
                    for x in (0..w).step_by(80) {
                        let at = screen.min + egui::vec2(x as f32, y as f32);
                        let actions = crate::ui::testing::tap(&layout, at, |ui, a| {
                            app.draw_starlink(ui, &layout, &palette, a);
                        });
                        if actions == [UiAction::OpenApp(AppId::StarlinkAccount)] {
                            found = true;
                            break 'search;
                        }
                    }
                }
                assert!(found, "{size} {contact:?}");
            }
        }
    }
}
