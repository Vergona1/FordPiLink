//! Usual places: the card "Going to Work?" over a map, and their pages in the settings.
//!
//! The daemon learns them on the Pi and decides when it asks. The shell gets names and
//! rough distances only.

use egui::{Rect, Ui, vec2};
use serde_json::json;

use carlink_core::ShellCommand;
use carlink_core::routine::{
    MAX_PLACE_NAME, PlaceCard, PlaceKind, RoutineCommand, Suggested, UsualPlace,
};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::keyboard::Keyboard;
use crate::layout::Layout;
use crate::screen::grid::{Pen, area, letters};
use crate::screen::{Screen, SettingsPage};
use crate::sizes::settings::{LEFT, ROW};
use crate::sizes::{self, BODY, frame, playing};
use crate::theme::Palette;
use crate::ui::overlay::Question;
use crate::ui::roll::{Frame, List, TOP_BAR};
use crate::ui::search::rows;
use crate::ui::settings::{Button, End, FIRST, Group, INSET, column, set};
use crate::ui::widgets::{self, Look};
use crate::ui::wifi::{FIELD_HIGH, field};

/// A finger that was on its way to the map does not answer a card that has just come, ms.
const FRESH_MS: u64 = 400;

/// Asks for a second tap before everything that was learned is deleted.
const ALL_PLACES: &str = "all places";
/// The same for one place.
const ONE_PLACE: &str = "this place";

const NOTHING_YET: &str = "Nothing learned yet. After about a week of drives your places are here.";

/// The pages of the usual places.
#[derive(Debug, Default)]
pub(crate) struct PlacesView {
    /// The place whose page is open.
    chosen: u32,
    /// Its new name, while it is typed.
    name: String,
}

/// The card, and when it came.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ShownCard {
    pub card: PlaceCard,
    pub at_ms: u64,
}

impl ShownCard {
    /// How long it still stays, ms.
    pub(crate) fn left(&self, now_ms: u64) -> u64 {
        let end = self.at_ms + u64::from(self.card.timeout_s) * 1_000;
        end.saturating_sub(now_ms)
    }

    fn is_over(&self, now_ms: u64) -> bool {
        self.left(now_ms) == 0
    }
}

/// What the card asks.
fn question(place: &Suggested) -> String {
    match place.name.as_str() {
        "" => "Going to your usual place?".to_owned(),
        "Home" => "Going home?".to_owned(),
        name => format!("Going to {name}?"),
    }
}

/// Why it asks.
fn reason(card: &PlaceCard, imperial: bool) -> String {
    let first = &card.first;
    if let Some(kind) = first.guess {
        // One tap says both.
        return format!("A guess. Go saves it as {}", kind.name());
    }
    // Without "away": the line has to fit on the card with any distance.
    let far = first
        .far_m
        .map(|m| format::distance(f64::from(m), imperial));
    let why = if card.on_the_way {
        "On your usual way"
    } else {
        "As usual at this time"
    };
    match far {
        Some(far) => format!("{why} · {far}"),
        None => why.to_owned(),
    }
}

fn away(metres: u32, imperial: bool) -> String {
    format!("{} away", format::distance(f64::from(metres), imperial))
}

/// The name of a place in a list or on a button.
fn title(name: &str, far: Option<u32>, imperial: bool) -> String {
    match far {
        _ if !name.is_empty() => name.to_owned(),
        Some(far) => format!("Place {}", away(far, imperial)),
        None => "Unnamed place".to_owned(),
    }
}

/// The name on one of the smaller buttons of the card.
fn short_title(place: &Suggested, imperial: bool) -> String {
    match (place.guess, place.far_m) {
        // A tap says that it is this.
        (Some(kind), _) => format!("{}?", kind.name()),
        (None, Some(far)) if place.name.is_empty() => away(far, imperial),
        (None, far) => title(&place.name, far, imperial),
    }
}

fn drives(count: u32) -> String {
    match count {
        0 => "Only left from here so far".to_owned(),
        1 => "1 drive".to_owned(),
        n => format!("{n} drives"),
    }
}

fn ask(command: RoutineCommand) -> UiAction {
    UiAction::Send(ShellCommand::Routine(command))
}

impl ShellApp {
    /// The card, unless something more important is there.
    fn shown_place_card(&self) -> Option<&ShownCard> {
        let state = &self.state;
        let map = state.foreground.as_ref().and_then(|app| app.nav_app());
        let free = map.is_some()
            && !self.centre_is_ours()
            && self.opening.is_none()
            && !self.assistant_open
            && self.type_sheet.is_none()
            && self.setup.is_none()
            && state.arrival.is_none()
            && state.call.status == carlink_core::CallStatus::Idle;
        state.place_card.as_ref().filter(|_| free)
    }

    /// The window has to be over the map for it.
    pub(crate) fn asks_about_a_place(&self) -> bool {
        self.shown_place_card().is_some()
    }

    /// A card whose time is over goes without an answer.
    pub(crate) fn watch_place_card(&mut self, now_ms: u64) {
        let card = self.state.place_card.as_ref();
        if card.is_some_and(|card| card.is_over(now_ms)) {
            self.state.place_card = None;
        }
    }

    fn place_question(l: &Layout, card: &PlaceCard) -> Question {
        Question::new(l, if card.others.is_empty() { 2 } else { 3 })
    }

    /// Where the card is.
    pub(crate) fn place_card_rect(&self, l: &Layout) -> Option<Rect> {
        let shown = self.shown_place_card()?;
        Some(Self::place_question(l, &shown.card).rect)
    }

    /// Go on top, up to two other places beside each other, and the way out.
    pub(crate) fn draw_place_card(
        &mut self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let Some(ShownCard { card, at_ms }) = self.shown_place_card().cloned() else {
            return;
        };
        let imperial = self.imperial();
        let place = Self::place_question(l, &card);
        place.paint(ui, l, p, &question(&card.first), &reason(&card, imperial));
        let go = |place: u32| RoutineCommand::Go {
            card: card.id,
            place,
        };
        let size = l.text(sizes::CONTROL);
        let gap = l.px(16.0);
        let [first, second] = place.stacked(l);
        let mut answer = None;
        if widgets::pill(ui, first, "Go", None, Look::Primary, p, size) {
            answer = Some(go(card.first.place));
        }
        let mut last = second;
        if !card.others.is_empty() {
            let count = card.others.len().min(2) as f32;
            let width = (second.width() - gap * (count - 1.0)) / count;
            for (i, other) in card.others.iter().take(2).enumerate() {
                let left = second.left_top() + vec2((width + gap) * i as f32, 0.0);
                let rect = Rect::from_min_size(left, vec2(width, second.height()));
                let words = short_title(other, imperial);
                // Half as wide: smaller letters, so that most names are whole.
                let small = l.text(sizes::SMALL_TEXT);
                let words = widgets::fit_text(ui.painter(), &words, small, width - l.px(32.0));
                if widgets::pill(ui, rect, &words, None, Look::Normal, p, small) {
                    answer = Some(go(other.place));
                }
            }
            last = second.translate(vec2(0.0, second.height() + gap));
        }
        if widgets::pill(ui, last, "Not now", None, Look::Ghost, p, size) {
            answer = Some(RoutineCommand::Close { card: card.id });
        }
        if let Some(command) = answer.filter(|_| now_ms.saturating_sub(at_ms) >= FRESH_MS) {
            self.state.place_card = None;
            a.push(ask(command));
        }
    }

    /// The two switches, the way to delete everything, and what was learned.
    pub(crate) fn draw_places(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        let settings = self.state.settings.as_ref();
        let on = settings.is_none_or(|s| s.suggest_places);
        let streets = settings.is_some_and(|s| s.look_up_streets);
        let places = self.state.usual_places.clone().unwrap_or_default();
        let gap = frame::GROUP_GAP;
        let tops = 2 + usize::from(!places.is_empty());
        let frame = Frame {
            head: ROW * tops as f32 + gap,
            ..Frame::down(pen, LEFT, TOP_BAR, FIRST).of(ROW, places.len())
        };
        let list = self.roll_page(pen, frame, true);
        let ink = &pen.clipped(list.seen);

        let mut group = Group::lying(ink, list, list.top, tops);
        let hint = Some("Learned on this device from your drives");
        if group.row(ink, "Suggest places", hint, End::Switch(on), true) {
            a.push(set("nav.suggest_places", json!(!on)));
        }
        let hint = Some("Sends rounded positions to OpenStreetMap");
        if group.row(ink, "Look up street names", hint, End::Switch(streets), on) {
            a.push(set("nav.look_up_streets", json!(!streets)));
        }
        if places.is_empty() {
            // Empty and still loading look the same for a moment; then the answer is there.
            if self.state.usual_places.is_some() {
                let r = column(pen);
                let top = list.first();
                let words = area(r.left() + INSET, top, r.width() - INSET * 2.0, 110.0);
                ink.paragraph(words, NOTHING_YET, BODY, ink.p.text_dim);
            }
            return;
        }
        let button = if self.is_asked(ALL_PLACES) {
            Button::Asks
        } else {
            Button::Does("Delete")
        };
        let hint = Some("All of them, and the drives");
        if group.button(ink, None, "Delete learned places", hint, button)
            && self.second_tap(ALL_PLACES)
        {
            a.push(ask(RoutineCommand::DeleteAll));
        }

        let imperial = self.imperial();
        let mut group = Group::lying(ink, list, list.first(), places.len());
        let shown = list.shown();
        let mut chosen = None;
        for (i, place) in places.iter().enumerate() {
            if !shown.contains(&i) {
                // What nobody sees costs nothing.
                group.place();
                continue;
            }
            let name = row_name(place, imperial);
            let far = place
                .far_m
                .filter(|_| !place.name.is_empty() || place.guess.is_some());
            let hint = match far {
                Some(far) => format!("{} · {}", drives(place.visits), away(far, imperial)),
                None => drives(place.visits),
            };
            let end = match () {
                () if place.hidden => "Hidden",
                () if place.guess.is_some() => "Confirm",
                () => "",
            };
            // Two places can have one name.
            let salt = ("place", place.id);
            if group.row_of(ink, salt, &name, Some(&hint), End::Leads(end), true) {
                chosen = Some(place.id);
            }
        }
        if let Some(id) = chosen {
            self.places.chosen = id;
            self.open_place_page(SettingsPage::Place);
        }
    }

    /// Opens one of these pages at its top.
    pub(crate) fn open_place_page(&mut self, page: SettingsPage) {
        self.list = List::default();
        self.forgets = None;
        self.guard.note_page(self.motion.now());
        self.stack.open_page(page);
        if page == SettingsPage::Places {
            // They may have changed since the last look.
            self.send(ShellCommand::Routine(RoutineCommand::List));
        }
    }

    fn chosen_place(&self) -> Option<UsualPlace> {
        let places = self.state.usual_places.as_ref()?;
        let place = places.iter().find(|p| p.id == self.places.chosen);
        place.cloned()
    }

    /// The name of the chosen place, for the title of its page.
    pub(crate) fn chosen_place_title(&self) -> String {
        let place = self.chosen_place();
        place.map_or_else(String::new, |p| row_name(&p, self.imperial()))
    }

    /// One place: what it is, its name, whether it is suggested, and the way to delete it.
    pub(crate) fn draw_place(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        let Some(place) = self.chosen_place() else {
            return;
        };
        let id = place.id;
        let mut group = Group::new(pen, FIRST, 5);
        let kinds = [Some(PlaceKind::Home), Some(PlaceKind::Work), None];
        let chosen = kinds.iter().position(|kind| *kind == place.kind);
        let chosen = chosen.filter(|_| place.guess.is_none());
        let hint = place.guess.map(|kind| match kind {
            PlaceKind::Home => "Looks like your home",
            PlaceKind::Work => "Looks like your work",
        });
        let words = ["Home", "Work", "Other"];
        if let Some(i) = group.choices(pen, "This place is", hint, &words, chosen) {
            a.push(ask(RoutineCommand::SetKind {
                place: id,
                kind: kinds[i],
            }));
        }
        let keys = self.state.gates.keyboard_allowed;
        let name = if place.name.is_empty() {
            "None"
        } else {
            &place.name
        };
        let hint = (!keys).then_some("The keyboard is off while the truck moves");
        if group.row(pen, "Name", hint, End::Leads(name), keys) {
            self.places.name = if place.kind.is_some() {
                String::new()
            } else {
                place.name.clone()
            };
            self.keyboard = Keyboard::new();
            self.repeat.release();
            self.open_place_page(SettingsPage::PlaceName);
        }
        let shown = !place.hidden;
        if group.row(pen, "Suggest this place", None, End::Switch(shown), true) {
            a.push(ask(RoutineCommand::Hide {
                place: id,
                hidden: shown,
            }));
        }
        let imperial = self.imperial();
        let far = place.far_m.map(|m| away(m, imperial));
        let known = match far {
            Some(far) => format!("{} · {far}", drives(place.visits)),
            None => drives(place.visits),
        };
        group.row(pen, "Learned from", None, End::Value(&known), false);
        let button = if self.is_asked(ONE_PLACE) {
            Button::Asks
        } else {
            Button::Does("Delete")
        };
        let hint = Some("With the drives there");
        if group.button(pen, None, "Delete this place", hint, button) && self.second_tap(ONE_PLACE)
        {
            a.push(ask(RoutineCommand::Delete { place: id }));
            a.push(UiAction::Back);
        }
    }

    /// The new name of the place, with our keyboard.
    pub(crate) fn draw_place_name(
        &mut self,
        pen: &Pen<'_>,
        l: &Layout,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let geometry = rows::field_screen(l);
        let bar = pen.g.back(geometry.field);
        let left = playing::BACK_C.x + playing::BACK / 2.0 + 24.0;
        let (top, width) = (playing::BACK_C.y - FIELD_HIGH / 2.0, bar.right() - left);
        let shown = area(left, top, width, FIELD_HIGH);
        field(pen, shown, &self.places.name, "Name of this place", true);
        let keyboard = pen.g.back(geometry.keyboard);
        let words = area(bar.left(), frame::TOP, bar.width(), 60.0);
        if keyboard.top() - words.top() >= 50.0 {
            let hint = "Say it to the assistant too: \"take me to\" and this name.";
            pen.paragraph(words, hint, BODY, pen.p.text_dim);
        }
        self.keyboard.confirm = "Save";
        // Home and Work stay what they are until there is another name.
        let named = self.chosen_place().is_some_and(|p| p.kind.is_some());
        self.keyboard.ready = !(named && self.places.name.trim().is_empty());
        let had = self.places.name.clone();
        let keys = self.state.gates.keyboard_allowed;
        let out = widgets::gated_keyboard(
            pen.ui,
            geometry.keyboard,
            &letters(l),
            &pen.p,
            keys,
            &mut self.keyboard,
            &mut self.repeat,
            &mut self.places.name,
            now_ms,
        );
        if self.places.name.chars().count() > MAX_PLACE_NAME {
            self.places.name = had;
        }
        if out.submit {
            a.push(ask(RoutineCommand::Rename {
                place: self.places.chosen,
                name: self.places.name.trim().to_owned(),
            }));
            a.push(UiAction::Back);
        }
    }

    /// Leaves the page of a place that is gone, and the keyboard when it may not be used.
    pub(crate) fn watch_places(&mut self) {
        if self.stack.current() != Screen::Settings {
            return;
        }
        let gone = self.state.usual_places.is_some() && self.chosen_place().is_none();
        match self.stack.page() {
            SettingsPage::Place | SettingsPage::PlaceName if gone => {
                self.stack.open_page(SettingsPage::Places);
            }
            SettingsPage::PlaceName if !self.state.gates.keyboard_allowed => {
                self.stack.open_page(SettingsPage::Place);
            }
            _ => {}
        }
    }

    /// One of the pages for the tests and pictures of the demo.
    pub(crate) fn show_places_page(&mut self, name: &str) -> bool {
        let Some(name) = name.strip_prefix("places") else {
            return false;
        };
        self.open(Screen::Settings);
        self.state.usual_places = Some(crate::demo::places());
        self.stack.open_page(SettingsPage::Places);
        match name {
            "" => {}
            "-none" => self.state.usual_places = Some(Vec::new()),
            "-off" => {
                self.send(ShellCommand::SetSetting {
                    key: "nav.suggest_places".to_owned(),
                    value: json!(false),
                });
            }
            "-asks" => self.forgets = Some((ALL_PLACES.to_owned(), self.now_ms())),
            "-one" | "-guess" | "-name" => {
                self.places.chosen = if name == "-guess" { 2 } else { 3 };
                self.stack.open_page(SettingsPage::Place);
                if name == "-name" {
                    self.places.name = "Climbing".to_owned();
                    self.stack.open_page(SettingsPage::PlaceName);
                }
            }
            _ => return false,
        }
        true
    }
}

fn row_name(place: &UsualPlace, imperial: bool) -> String {
    match place.guess {
        Some(kind) if place.name.is_empty() => format!("{}?", kind.name()),
        _ => title(&place.name, place.far_m, imperial),
    }
}

/// The name of a page, or `None` for one of another file.
pub(crate) fn page_title(app: &ShellApp, page: SettingsPage) -> Option<String> {
    match page {
        SettingsPage::Places => Some("Places".to_owned()),
        SettingsPage::Place => Some(app.chosen_place_title()),
        // Its field is there instead.
        SettingsPage::PlaceName => Some(String::new()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::testing::{demo, take_targets, tap};
    use carlink_core::{AppId, CallStatus, ShellEvent};

    fn card() -> PlaceCard {
        crate::demo::place_card()
    }

    fn over_a_map(card: PlaceCard) -> ShellApp {
        let mut app = demo();
        app.set_clock(10_000);
        app.show_event(ShellEvent::Foreground { app: AppId::Waze });
        app.show_event(ShellEvent::PlaceCard { card: Some(card) });
        app.set_clock(11_000);
        app
    }

    fn tapped(app: &mut ShellApp, size: (u32, u32), at: fn(Rect) -> egui::Pos2) -> Vec<UiAction> {
        let l = app.layout(size.0, size.1);
        let palette = app.palette();
        let rect = app.place_card_rect(&l).expect("a card");
        let now = app.now_ms();
        tap(&l, at(rect), |ui, a| {
            app.draw_overlays(ui, &l, &palette, a, now);
        })
    }

    #[test]
    fn go_is_one_tap_and_not_now_closes() {
        for size in [(1334, 882), (1920, 882)] {
            let bottom = |r: Rect| r.center_bottom() - vec2(0.0, 40.0);
            let mut app = over_a_map(card());
            let actions = tapped(&mut app, size, bottom);
            assert!(
                matches!(
                    &actions[..],
                    [UiAction::Send(ShellCommand::Routine(
                        RoutineCommand::Close { card: 1 }
                    ))]
                ),
                "{actions:?}"
            );
            assert!(app.state.place_card.is_none());

            let first = |r: Rect| r.center_top() + vec2(0.0, 185.0);
            let mut app = over_a_map(card());
            let actions = tapped(&mut app, size, first);
            assert!(
                matches!(
                    &actions[..],
                    [UiAction::Send(ShellCommand::Routine(RoutineCommand::Go {
                        card: 1,
                        place: 2
                    }))]
                ),
                "{actions:?}"
            );
        }
    }

    #[test]
    fn a_card_that_has_just_come_takes_no_tap_for_the_map() {
        let mut app = over_a_map(card());
        app.set_clock(10_100);
        let actions = tapped(&mut app, (1334, 882), |r| r.center_top() + vec2(0.0, 185.0));
        assert!(actions.is_empty(), "{actions:?}");
        assert!(app.state.place_card.is_some());
    }

    #[test]
    fn it_is_only_over_a_map_and_never_over_a_call_or_another_card() {
        let l = demo().layout(1334, 882);
        assert!(over_a_map(card()).place_card_rect(&l).is_some());
        assert!(over_a_map(card()).window_needs_full());

        let mut app = over_a_map(card());
        app.show_event(ShellEvent::Foreground { app: AppId::Home });
        assert!(app.place_card_rect(&l).is_none());
        let mut app = over_a_map(card());
        app.state.call.status = CallStatus::Incoming;
        assert!(app.place_card_rect(&l).is_none());
        let mut app = over_a_map(card());
        app.assistant_open = true;
        assert!(app.place_card_rect(&l).is_none());

        let mut app = over_a_map(card());
        app.watch_place_card(10_000 + 20_000);
        assert!(app.state.place_card.is_none(), "it goes by itself");
    }

    #[test]
    fn the_card_says_that_a_guess_is_one() {
        let mut card = card();
        assert_eq!(question(&card.first), "Going to Work?");
        assert_eq!(reason(&card, true), "A guess. Go saves it as Work");
        card.first.guess = None;
        assert!(reason(&card, true).starts_with("As usual at this time · "));
        card.on_the_way = true;
        assert!(reason(&card, true).starts_with("On your usual way · "));
        card.first.name = "Home".into();
        assert_eq!(question(&card.first), "Going home?");
        card.first.name.clear();
        assert_eq!(question(&card.first), "Going to your usual place?");
    }

    #[test]
    fn what_the_card_says_is_never_cut() {
        for size in [(1334, 882), (1920, 882)] {
            let app = demo();
            let l = app.layout(size.0, size.1);
            let nowhere = egui::pos2(-50.0, -50.0);
            tap(&l, nowhere, |ui, _| {
                let size = l.text(sizes::SMALL_TEXT);
                let whole = |words: &str, room: f32| {
                    let shown = widgets::fit_text(ui.painter(), words, size, room);
                    assert_eq!(shown, words);
                };
                let mut card = card();
                let place = ShellApp::place_question(&l, &card);
                let button = (place.stacked(&l)[1].width() - l.px(16.0)) / 2.0;
                card.first.guess = None;
                for far_m in [40, 850, 6_400, 21_700, 213_000, 1_990_000] {
                    card.first.far_m = Some(far_m);
                    for (imperial, on_the_way) in [(true, false), (false, false), (true, true)] {
                        card.on_the_way = on_the_way;
                        whole(&reason(&card, imperial), place.rect.width() - l.px(64.0));
                        let mut other = card.others[0].clone();
                        other.name.clear();
                        other.far_m = Some(far_m);
                        whole(&short_title(&other, imperial), button - l.px(32.0));
                    }
                }
            });
        }
    }

    #[test]
    fn home_is_not_lost_with_an_empty_name() {
        let mut app = demo();
        app.show_places_page("places-name");
        let l = app.layout(1334, 882);
        let palette = app.palette();
        let mut ready = |kind, name: &str| {
            let places = app.state.usual_places.as_mut().expect("places");
            for place in places.iter_mut().filter(|p| p.id == 3) {
                place.kind = kind;
            }
            app.places.name = name.to_owned();
            tap(&l, egui::pos2(-50.0, -50.0), |ui, a| {
                app.draw_settings(ui, &l, &palette, a);
            });
            app.keyboard.ready
        };
        assert!(!ready(Some(PlaceKind::Home), " "));
        assert!(ready(Some(PlaceKind::Home), "Cabin"));
        assert!(ready(None, ""), "the found name comes back");
    }

    #[test]
    fn back_goes_one_page_at_a_time() {
        let mut app = demo();
        assert!(app.show_places_page("places-name"));
        for page in [
            SettingsPage::Place,
            SettingsPage::Places,
            SettingsPage::Main,
        ] {
            app.apply(UiAction::Back);
            assert_eq!(app.stack.page(), page);
        }
    }

    #[test]
    fn everything_is_deleted_only_with_a_second_tap() {
        let mut app = demo();
        app.set_clock(10_000);
        app.show_places_page("places");
        let l = app.layout(1334, 882);
        let palette = app.palette();
        let press = |app: &mut ShellApp| {
            take_targets();
            let nowhere = egui::pos2(-50.0, -50.0);
            tap(&l, nowhere, |ui, a| app.draw_settings(ui, &l, &palette, a));
            let wanted = "(\"button\", \"Delete learned places\")";
            let targets = take_targets();
            let found = targets.iter().find(|(_, id)| id.contains(wanted));
            let at = found.expect("the button").0.center();
            tap(&l, at, |ui, a| app.draw_settings(ui, &l, &palette, a))
        };
        assert!(press(&mut app).is_empty(), "the first one asks");
        app.set_clock(11_000);
        let actions = press(&mut app);
        assert!(
            matches!(
                &actions[..],
                [UiAction::Send(ShellCommand::Routine(
                    RoutineCommand::DeleteAll
                ))]
            ),
            "{actions:?}"
        );
    }

    #[test]
    fn the_page_of_a_deleted_place_closes() {
        let mut app = demo();
        app.show_places_page("places-one");
        app.state.usual_places = Some(Vec::new());
        app.watch_places();
        assert_eq!(app.stack.page(), SettingsPage::Places);
    }
}
