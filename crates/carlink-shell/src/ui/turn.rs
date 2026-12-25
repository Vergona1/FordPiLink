//! The next turn while its map is not in front: a block in the side bar, also beside
//! another app, and a line above the icons of the home screen.
//!
//! The daemon counts the distance down and takes back what is too old. So nothing
//! is reckoned here: without a turn from the daemon no value is drawn, only the
//! place of the turn stays for [`GAP_MS`], so that a short gap does not flicker.

use egui::{Align2, Color32, Painter, Rect, Stroke, StrokeKind, Ui, Vec2, pos2, vec2};

use carlink_core::AppId;
use carlink_core::nav::{Guidance, GuidanceState, NavApp, TurnKind};

use crate::app::{ShellApp, UiAction};
use crate::format::{self, RoadDistance};
use crate::icons::{self, IconKind};
use crate::layout::Layout;
use crate::motion::{self, TurnPlace};
use crate::sizes::{self, bar, home};
use crate::theme::Palette;
use crate::tiles;
use crate::ui::home::paint_app;
use crate::ui::widgets;

/// How long the place of the turn stays without one, ms.
pub(crate) const GAP_MS: u64 = 3_000;

/// The sign in front of the words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sign {
    /// The direction is not known: no arrow.
    None,
    /// What to do at the turn.
    Way(TurnKind),
    /// The state of the route.
    Icon(IconKind),
}

/// What is shown of a [`Guidance`]. Two that are equal look the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnView {
    pub sign: Sign,
    /// To the turn, or to the destination when no turn is known.
    pub distance: Option<RoadDistance>,
    /// The same in the side bar, where a time has less room.
    pub brief: Option<RoadDistance>,
    /// In the side bar in place of what is missing.
    pub word: Option<&'static str>,
    /// Before the road: what a roundabout is about.
    pub lead: Option<String>,
    /// Beside the distance on the home screen: the road, or what goes on.
    pub road: Option<String>,
    /// The road after that one.
    pub then: Option<String>,
    /// What is left of the drive.
    pub rest: Option<String>,
    /// The drive is over: what comes after it is no gap.
    pub over: bool,
}

impl TurnView {
    /// What the side bar shows of it. The road and the rest of the drive are not there.
    pub(crate) fn in_bar(&self) -> (Sign, Option<&RoadDistance>, Option<&'static str>) {
        let distance = self.brief.as_ref().or(self.distance.as_ref());
        (self.sign, distance, self.word)
    }

    /// `None` when nothing in it can be shown.
    pub(crate) fn new(now: &Guidance, imperial: bool) -> Option<Self> {
        let state = |icon, word, words: &str| Self {
            sign: Sign::Icon(icon),
            distance: None,
            brief: None,
            word: Some(word),
            lead: None,
            road: Some(words.to_owned()),
            then: None,
            rest: None,
            over: false,
        };
        match now.state {
            GuidanceState::Active => {}
            GuidanceState::Rerouting => {
                return Some(state(IconKind::Refresh, "Route", "Finding a new route"));
            }
            GuidanceState::Loading => {
                return Some(state(IconKind::Refresh, "Route", "Loading the route"));
            }
            GuidanceState::Locating => {
                return Some(state(IconKind::Pin, "GPS", "Looking for GPS"));
            }
            GuidanceState::Arrived => {
                return Some(Self {
                    over: true,
                    ..state(IconKind::Flag, "Arrived", "You have arrived")
                });
            }
        }
        let named = |name: &Option<String>| {
            let name = name.as_deref().map(str::trim);
            name.filter(|n| !n.is_empty()).map(str::to_owned)
        };
        let far = |metres: Option<u32>| metres.map(|m| format::road_distance(m, imperial));
        let left = far(now.metres_left);
        let minutes = now.seconds_left.map(minutes);
        let clock = now
            .arrival
            .map(|s| format::clock_text(s.saturating_mul(1_000), imperial));
        let join = |parts: [Option<String>; 2]| {
            let parts: Vec<String> = parts.into_iter().flatten().collect();
            (!parts.is_empty()).then(|| parts.join(" · "))
        };

        let turn = now.turns.first().filter(|turn| {
            turn.kind != TurnKind::Unknown
                || now.metres_to_turn.is_some()
                || named(&turn.road).is_some()
        });
        if let Some(turn) = turn {
            let arrives = turn.kind == TurnKind::Arrive;
            let sign = match turn.kind {
                TurnKind::Unknown => Sign::None,
                kind => Sign::Way(kind),
            };
            let at_the_end = now.metres_left.filter(|_| arrives);
            let distance = far(now.metres_to_turn.or(at_the_end));
            let whole = sign != Sign::None && distance.is_some();
            let destination = named(&now.destination).filter(|_| arrives);
            return Some(Self {
                sign,
                distance,
                brief: None,
                word: (!whole).then_some("Next"),
                lead: match turn.kind {
                    TurnKind::Roundabout { exit: 0 } => Some("Roundabout".into()),
                    TurnKind::Roundabout { exit } => Some(format!("Exit {exit}")),
                    _ => None,
                },
                road: destination.or_else(|| named(&turn.road)),
                then: now.turns.get(1).and_then(|turn| named(&turn.road)),
                rest: join([minutes, clock.or(left.map(|d| d.to_string()))]),
                over: false,
            });
        }
        let (distance, brief, rest) = match (left, minutes, clock) {
            (Some(left), minutes, clock) => (left, None, join([minutes, clock])),
            (None, Some(minutes), clock) => {
                let brief = now.seconds_left.map(brief_time);
                (RoadDistance::words(minutes), brief, clock)
            }
            (None, None, Some(clock)) => {
                let figures = clock.split(' ').next().unwrap_or_default().to_owned();
                let brief = Some(RoadDistance::words(figures));
                (RoadDistance::words(clock), brief, None)
            }
            (None, None, None) => return None,
        };
        let to = named(&now.destination).map(|name| format!("to {name}"));
        // A time of day is no way to go.
        let only_clock = now.metres_left.is_none() && now.seconds_left.is_none();
        let to = if only_clock {
            Some("arrival".into())
        } else {
            to
        };
        Some(Self {
            sign: Sign::Icon(IconKind::Flag),
            distance: Some(distance),
            brief,
            word: None,
            lead: None,
            road: Some(to.unwrap_or_else(|| "to the destination".into())),
            then: None,
            rest,
            over: false,
        })
    }
}

fn whole_minutes(seconds: u64) -> u64 {
    (seconds.saturating_add(30) / 60).max(1)
}

/// The same as [`minutes`] for the side bar: "80 min", "2:05 h".
fn brief_time(seconds: u64) -> RoadDistance {
    let all = whole_minutes(seconds);
    let (value, unit) = if all < 100 {
        (all.to_string(), "min")
    } else {
        (format!("{}:{:02}", all / 60, all % 60), "h")
    };
    RoadDistance { value, unit }
}

/// Seconds that are left, as one says them.
fn minutes(seconds: u64) -> String {
    let all = whole_minutes(seconds);
    match (all / 60, all % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

/// What the shell remembers of the turn between two pictures.
#[derive(Debug, Default)]
pub(crate) struct TurnWatch {
    /// What the daemon says now.
    view: Option<TurnView>,
    /// The place of the turn is there, with or without a turn.
    held: bool,
    /// Since when there is no turn, ms.
    gone: Option<u64>,
    /// The app that said the turn, also while there is none for a moment.
    app: Option<NavApp>,
    /// The map of the turn is in front: it shows the turn itself.
    beside_map: bool,
}

impl TurnWatch {
    /// `app` is the one of the turn, and `front` the map in front.
    fn see(
        &mut self,
        view: Option<TurnView>,
        app: Option<NavApp>,
        front: Option<NavApp>,
        now: u64,
    ) {
        if view.is_some() {
            // A new route may be one of the other app.
            self.app = app.or(self.app.filter(|_| self.held));
        }
        // While nobody knows whose turn it is, it may be the one of this map.
        let beside_map = front.is_some_and(|front| self.app.is_none_or(|app| app == front));
        let unseen = std::mem::replace(&mut self.beside_map, beside_map) || beside_map;
        if view.is_some() {
            (self.held, self.gone) = (true, None);
        } else if unseen {
            // Nothing was there that could flicker, and the route may be long over.
            (self.held, self.gone) = (false, None);
        } else if self.held {
            let since = *self.gone.get_or_insert(now);
            let over = self.view.as_ref().is_some_and(|view| view.over);
            if over || now.saturating_sub(since) >= GAP_MS {
                (self.held, self.gone) = (false, None);
            }
        }
        self.view = view;
    }

    /// How long until the place goes when no turn comes, ms.
    pub(crate) fn wait(&self, now: u64) -> Option<u64> {
        let gone = self.gone?;
        Some((gone + GAP_MS).saturating_sub(now).max(1))
    }
}

/// Words for a type of road, long and short.
const TYPES: [(&str, &str); 13] = [
    ("street", "St"),
    ("avenue", "Ave"),
    ("boulevard", "Blvd"),
    ("road", "Rd"),
    ("drive", "Dr"),
    ("lane", "Ln"),
    ("court", "Ct"),
    ("place", "Pl"),
    ("highway", "Hwy"),
    ("freeway", "Fwy"),
    ("parkway", "Pkwy"),
    ("expressway", "Expy"),
    ("turnpike", "Tpke"),
];
const WINDS: [(&str, &str); 4] = [("north", "N"), ("south", "S"), ("east", "E"), ("west", "W")];

fn short(table: &[(&str, &'static str)], word: &str) -> Option<&'static str> {
    let same = table
        .iter()
        .find(|(long, _)| long.eq_ignore_ascii_case(word));
    same.map(|(_, short)| *short)
}

/// "North Demo Boulevard" as "N Demo Blvd". Only the last word is a type of road
/// ("Lane Avenue"), or the one before a direction ("Demo Road West").
fn abbreviated(name: &str) -> String {
    let mut words: Vec<&str> = name.split_whitespace().collect();
    // "toward" stays in front of the name.
    let first = usize::from(words.first().is_some_and(|w| *w == "toward"));
    let mut last = words.len();
    if last >= first + 3
        && let Some(wind) = short(&WINDS, words[last - 1])
    {
        last -= 1;
        words[last] = wind;
    }
    if last >= first + 2
        && let Some(kind) = short(&TYPES, words[last - 1])
    {
        words[last - 1] = kind;
        if last >= first + 3
            && let Some(wind) = short(&WINDS, words[first])
        {
            words[first] = wind;
        }
    }
    words.join(" ")
}

/// The first of several names of one road, without where it leads.
fn first_name(name: &str) -> &str {
    let ends = ["/", ";", ",", " toward ", " - "].iter();
    let end = ends.filter_map(|s| name.find(s)).filter(|at| *at > 0).min();
    name[..end.unwrap_or(name.len())].trim_end()
}

/// `name` as well as it fits: whole, abbreviated, or only its first part. What does
/// not fit then ends in an ellipsis.
fn fit_road(name: &str, fits: impl Fn(&str) -> bool) -> String {
    let tries = [
        name.to_owned(),
        abbreviated(name),
        first_name(name).to_owned(),
        abbreviated(first_name(name)),
    ];
    let found = tries.iter().find(|t| fits(t));
    found.unwrap_or(&tries[3]).clone()
}

/// Paints the sign of a turn or of the route. Without one nothing. `least` is the
/// smallest text size.
fn paint_sign(painter: &Painter, sign: Sign, place: Rect, least: f32, ink: Color32) {
    match sign {
        Sign::None => {}
        Sign::Icon(icon) => icons::paint(painter, icon, place, ink),
        Sign::Way(TurnKind::Arrive) => icons::paint(painter, IconKind::Flag, place, ink),
        Sign::Way(kind) => {
            icons::paint_turn(painter, kind, place, ink);
            // Two figures have no room in the ring at a size one can read.
            if let TurnKind::Roundabout { exit: exit @ 1..=9 } = kind {
                let (text, side) = (exit.to_string(), place.width());
                let middle = Align2::CENTER_CENTER;
                let size = (side * 0.5).max(least);
                let at = icons::roundabout_centre(place);
                widgets::bold(painter, at, middle, &text, size, ink, side);
            }
        }
    }
}

/// Text sizes of a distance: its number and its unit.
type Pair = (f32, f32);

/// Where the unit begins, and how wide the whole is.
fn distance_width(painter: &Painter, distance: &RoadDistance, (size, unit): Pair) -> (f32, f32) {
    let number = widgets::width_bold(painter, &distance.value, size);
    if distance.unit.is_empty() {
        return (number, number);
    }
    let at = number + unit * 0.25;
    (at, at + widgets::width_bold(painter, distance.unit, unit))
}

/// Paints a distance from `left` on, its number in the middle of `cy`. Its width.
fn paint_distance(
    painter: &Painter,
    distance: &RoadDistance,
    (left, cy): (f32, f32),
    size: Pair,
    ink: Color32,
) -> f32 {
    let (unit_at, width) = distance_width(painter, distance, size);
    let (align, at) = (Align2::LEFT_CENTER, pos2(left, cy));
    widgets::bold(
        painter,
        at,
        align,
        &distance.value,
        size.0,
        ink,
        width + 1.0,
    );
    if !distance.unit.is_empty() {
        // Both stand on one line: capitals are 0.73 of the text size high.
        let down = (size.0 - size.1) * 0.73 / 2.0;
        let at = pos2(left + unit_at, cy + down);
        widgets::bold(painter, at, align, distance.unit, size.1, ink, width + 1.0);
    }
    width
}

impl ShellApp {
    /// Follows what the daemon says of the turn.
    pub(crate) fn watch_turn(&mut self, now_ms: u64) {
        if !self.state.connected {
            self.turn = TurnWatch::default();
            return;
        }
        let imperial = self.imperial();
        let now = self.state.turns.as_ref();
        let view = now.and_then(|now| TurnView::new(now, imperial));
        // The app in use is only a guess for a turn that does not say whose it is, and
        // stays named after its route.
        let nav = &self.state.nav;
        let route = nav.app.filter(|_| nav.navigating);
        let app = now.and_then(|now| now.app).or(route);
        let front = self.state.foreground.as_ref().and_then(AppId::nav_app);
        self.turn.see(view, app, front, now_ms);
    }

    /// The app that leads the way.
    fn turn_app(&self) -> AppId {
        let settings = self.state.settings.as_ref();
        let app = self.turn.app.or(settings.map(|s| s.default_nav_app));
        match app.unwrap_or_default() {
            NavApp::Waze => AppId::Waze,
            NavApp::GoogleMaps => AppId::GoogleMaps,
        }
    }

    /// The turn below the apps, while there is no End and no map that shows it itself.
    pub(super) fn draw_dock_turn(
        &mut self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        let free = !self.call_in_dock() && self.home.arranging.is_none() && !self.turn.beside_map;
        let on = free && self.turn.held;
        // Beside an app a fade would cost several pictures of a map that moves.
        let at_once = !free || self.state.external_foreground();
        let share = self.motion.turn(TurnPlace::Bar, on, at_once);
        if share <= 0.0 {
            return;
        }
        let mark = motion::mark(ui);
        let pill = l.bar_place(bar::TURN_CY, bar::TURN);
        let radius = l.px(bar::TURN_RADIUS);
        let painter = ui.painter();
        painter.rect_filled(pill, radius, p.raised);
        self.paint_dock_turn(painter, l, p, pill);
        if on {
            let hit = l.bar_hit(bar::TURN_HIT.center().y, bar::TURN_HIT.height());
            let response = widgets::hit(ui, hit, "dock-turn");
            widgets::press(&response).paint(painter, pill, radius, p.pressed);
            if response.clicked() {
                a.push(UiAction::OpenApp(self.turn_app()));
            }
        }
        motion::shift(ui, mark, Vec2::ZERO, share);
    }

    fn paint_dock_turn(&self, painter: &Painter, l: &Layout, p: &Palette, pill: Rect) {
        let square = |cy, side: f32| l.bar_place(cy, vec2(side, side));
        let map_in = |place| {
            let app = self.turn_app();
            paint_app(painter, &app, tiles::icon_for(&app), place, 1.0);
        };
        let Some(view) = &self.turn.view else {
            return map_in(square(bar::TURN_CY, bar::TURN_APP));
        };
        let (room, small) = (pill.width() - l.px(10.0), l.text(sizes::MIN_TEXT));
        let word = |cy: f32| {
            let (at, word) = (
                pos2(pill.center().x, l.y(cy)),
                view.word.unwrap_or_default(),
            );
            let middle = Align2::CENTER_CENTER;
            widgets::bold(painter, at, middle, word, small, p.text, room);
        };
        let alone = view.sign == Sign::None && view.distance.is_some();
        match view.brief.as_ref().or(view.distance.as_ref()) {
            Some(distance) => {
                let mut size = (l.text(bar::TURN_TEXT), small);
                let wide = distance_width(painter, distance, size).1;
                // Only a very long way or time is ever wider.
                size.0 = (size.0 * (room / wide).min(1.0)).max(small);
                let wide = distance_width(painter, distance, size).1;
                let left = pill.center().x - wide / 2.0;
                let cy = if alone {
                    bar::TURN_ALONE_CY
                } else {
                    bar::TURN_TEXT_CY
                };
                if wide <= room {
                    paint_distance(painter, distance, (left, l.y(cy)), size, p.text);
                } else {
                    let at = pos2(pill.center().x, l.y(cy));
                    let (all, middle) = (distance.to_string(), Align2::CENTER_CENTER);
                    widgets::bold(painter, at, middle, &all, small, p.text, room);
                }
            }
            None => word(bar::TURN_TEXT_CY),
        }
        match view.sign {
            Sign::None if alone => word(bar::TURN_WORD_CY),
            Sign::None => map_in(square(bar::TURN_ARROW_CY, bar::TURN_APP)),
            sign => {
                let place = square(bar::TURN_ARROW_CY, bar::TURN_ARROW);
                paint_sign(painter, sign, place, small, p.text);
            }
        }
    }

    /// The turn above the icons of the home screen, unless a card lies there or apps
    /// are arranged.
    pub(super) fn draw_home_turn(
        &mut self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        free: impl Fn(Rect) -> bool,
    ) {
        let left = l.origin.x + l.px(sizes::frame::LEFT);
        let right = l.screen().right() - l.px(sizes::frame::RIGHT);
        let across = |top: f32, bottom: f32| {
            Rect::from_min_max(pos2(left, l.y(top)), pos2(right, l.y(bottom)))
        };
        let card = across(home::TURN_TOP, home::TURN_BOTTOM);
        let free = free(card);
        let on = free && self.turn.held;
        let share = self.motion.turn(TurnPlace::Home, on, !free);
        if share <= 0.0 {
            return;
        }
        let mark = motion::mark(ui);
        let radius = l.px(home::TURN_RADIUS);
        let painter = ui.painter();
        painter.rect_filled(card, radius, p.glass);
        let line = Stroke::new(1.0, p.edge);
        painter.rect_stroke(card, radius, line, StrokeKind::Inside);
        self.paint_home_turn(painter, l, p, card);
        if on {
            let hit = across(0.0, home::TURN_HIT_BOTTOM);
            let response = widgets::hit(ui, hit, "home-turn");
            widgets::press(&response).paint(painter, card, radius, p.pressed);
            if response.clicked() {
                a.push(UiAction::OpenApp(self.turn_app()));
            }
        }
        motion::shift(ui, mark, self.motion.below_top(share), share);
    }

    fn paint_home_turn(&self, painter: &Painter, l: &Layout, p: &Palette, card: Rect) {
        let (cy, gap) = (card.center().y, l.px(home::TURN_GAP));
        let side = l.px(home::TURN_ARROW);
        let mut x = card.left() + gap;
        let first = Rect::from_center_size(pos2(x + side / 2.0, cy), vec2(side, side));
        let Some(view) = &self.turn.view else {
            let app = self.turn_app();
            let icon = first.shrink(side * 0.06);
            return paint_app(painter, &app, tiles::icon_for(&app), icon, 1.0);
        };
        if view.sign != Sign::None {
            paint_sign(painter, view.sign, first, l.text(sizes::MIN_TEXT), p.text);
            x += side + gap * 0.75;
        }
        if let Some(distance) = &view.distance {
            let size = (l.text(sizes::TITLE), l.text(sizes::CONTROL));
            x += paint_distance(painter, distance, (x, cy), size, p.text) + gap * 1.25;
        }
        let mut end = card.right() - gap * 1.25;
        let (small, size) = (l.text(sizes::SMALL_TEXT), l.text(sizes::CONTROL));
        if let Some(rest) = &view.rest {
            let at = pos2(end, cy);
            widgets::text(painter, at, Align2::RIGHT_CENTER, rest, small, p.text);
            end -= widgets::width_of(painter, rest, small) + gap * 1.5;
        }
        if let Some(lead) = &view.lead {
            let at = pos2(x, cy);
            widgets::text(painter, at, Align2::LEFT_CENTER, lead, size, p.text);
            x += widgets::width_of(painter, lead, size) + gap;
        }
        let Some(road) = &view.road else { return };
        let room = (end - x).max(0.0);
        let road = fit_road(road, |t| widgets::width_of(painter, t, size) <= room);
        let road = widgets::fit_text(painter, &road, size, room);
        let left = Align2::LEFT_CENTER;
        widgets::text(painter, pos2(x, cy), left, &road, size, p.text);
        // The one after it only when both are whole.
        if let Some(then) = &view.then {
            let x = x + widgets::width_of(painter, &road, size) + gap;
            let then = format!("then {}", abbreviated(first_name(then)));
            if x + widgets::width_of(painter, &then, small) <= end {
                widgets::text(painter, pos2(x, cy), left, &then, small, p.text);
            }
        }
    }
}

#[cfg(test)]
mod tests;
