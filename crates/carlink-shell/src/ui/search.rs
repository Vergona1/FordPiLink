//! Destination search (our keyboard and autocomplete) and fuel stops.

pub(crate) mod rows;

use egui::{Align2, Ui};

use carlink_core::ipc::DestinationInput;
use carlink_core::{Place, ShellCommand, ToastLevel};

use crate::app::{ShellApp, UiAction};
use crate::dictation::Target;
use crate::format;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::screen::Screen;
use crate::screen::grid::{EDGE, Pen, area, letters};
use crate::sizes::phone::ROW as PLACE_ROW;
use crate::sizes::{BODY, CONTROL, SMALL_TEXT, frame};
use crate::theme::Palette;
use crate::ui::roll::{Frame, List, TOP_BAR};
use crate::ui::widgets::{self, Look};

use rows::{Columns, Row, Wait};

/// Narrowest and widest chip.
const CHIP_WIDTH: [f32; 2] = [200.0, 440.0];
/// The icon of a chip and the room around its words.
const CHIP_ROOM: f32 = 130.0;

/// The line shown at the top of the results while there is no internet (spec 09
/// section 4.3 step 6: recents and favourites only).
pub const OFFLINE_NOTICE: &str = "No internet: recents only, Go uses the text as typed";

/// Fuel stops older than this are asked for again, ms.
const FUEL_OLD_MS: u64 = 5 * 60_000;
/// A page that was not drawn for this long was closed, ms. A still one is drawn
/// once a second.
const CLOSED_MS: u64 = 2_500;

/// The fuel page's memory, from picture to picture.
#[derive(Debug, Clone, Default)]
struct FuelPage {
    /// The newest request, and when it was seen.
    asked: Option<u64>,
    asked_ms: u64,
    /// When it was drawn last.
    drawn_ms: Option<u64>,
    /// The last list that came.
    places: Vec<Place>,
    /// When it came; `None` when nobody looked.
    came_ms: Option<u64>,
    /// The last answer was empty.
    none: bool,
}

impl FuelPage {
    /// Takes in a list that came and a request that was sent since the last picture.
    /// `true` when the list has to be asked for: when the page opens, and while it is
    /// open unless a finger is down (`touched`), so that no row changes under it.
    fn watch(
        &mut self,
        came: Option<Vec<Place>>,
        asked: Option<u64>,
        touched: bool,
        now_ms: u64,
    ) -> bool {
        let drawn = self.drawn_ms.replace(now_ms);
        let opened = drawn.is_none_or(|at| now_ms.saturating_sub(at) > CLOSED_MS);
        let sent = asked.is_some() && asked != self.asked;
        if sent {
            (self.asked, self.asked_ms) = (asked, now_ms);
        }
        let arrived = came.is_some();
        if let Some(mut came) = came {
            // What is closed helps nobody now.
            came.sort_by_key(|place| place.open_now == Some(false));
            self.none = came.is_empty();
            self.places = came;
            self.came_ms = (!opened).then_some(now_ms);
        }
        let old = self
            .came_ms
            .is_none_or(|at| now_ms.saturating_sub(at) > FUEL_OLD_MS);
        if opened {
            return old && (arrived || !sent);
        }
        // The last question may still be on its way.
        let quiet = now_ms.saturating_sub(self.asked_ms) > FUEL_OLD_MS;
        old && quiet && !touched
    }
}

/// What the result area of the search screen shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultRows {
    /// The places of an ambiguous navigation, to pick from.
    Choices,
    /// Recent destinations (empty field).
    Recents,
    /// Nothing below the offline notice: text is typed, there is no internet, so
    /// there are no suggestions to offer.
    OfflineOnly,
    /// The "keep typing" hint (text typed, no suggestion yet).
    Hint,
    /// Autocomplete suggestions.
    Suggestions,
}

/// Decides what the result area shows. Offline, suggestion rows are never offered:
/// whatever is cached could not be resolved to a place anyway.
pub fn result_rows(
    has_choices: bool,
    text_empty: bool,
    offline: bool,
    has_rows: bool,
) -> ResultRows {
    if has_choices {
        ResultRows::Choices
    } else if text_empty {
        ResultRows::Recents
    } else if offline {
        ResultRows::OfflineOnly
    } else if has_rows {
        ResultRows::Suggestions
    } else {
        ResultRows::Hint
    }
}

/// One chip in the row above the results.
#[derive(Debug, Clone, PartialEq)]
enum Chip {
    /// Fuel stops.
    Fuel,
    /// The configured home address, sent as typed text.
    Home(String),
    /// The configured work address, sent as typed text.
    Work(String),
}

impl ShellApp {
    /// The chips in the order they are drawn. Recent destinations are rows.
    fn search_chips(&self) -> Vec<Chip> {
        let mut chips = vec![Chip::Fuel];
        if let Some(home) = self
            .config
            .nav
            .home
            .as_ref()
            .filter(|s| !s.trim().is_empty())
        {
            chips.push(Chip::Home(home.clone()));
        }
        if let Some(work) = self
            .config
            .nav
            .work
            .as_ref()
            .filter(|s| !s.trim().is_empty())
        {
            chips.push(Chip::Work(work.clone()));
        }
        chips
    }

    /// Sends a destination to the navigation app and says so at once: an app that has
    /// to start first takes a while. More taps on it do not send it again.
    fn go(&mut self, input: DestinationInput) {
        let now_ms = self.now_ms();
        if self.search.ask(&input, now_ms) {
            self.navigate_input(input, None);
            let text = "Starting the navigation…".to_owned();
            self.state.push_toast(ToastLevel::Info, text, now_ms);
        }
    }

    /// An answer, or a failure, ends the wait for it.
    fn watch_go(&mut self) {
        if let Some(toast) = self.state.toasts.back() {
            self.search.told(toast.at_ms);
        }
    }

    /// The destination search screen.
    pub(crate) fn draw_search(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        self.watch_go();
        let pen = &Pen::new(ui, l, p);
        let mut geometry = rows::field_screen(l);
        let text = self.search.text().to_owned();
        self.draw_mic(ui, l, p, &mut geometry.field, Target::Search, &text, now_ms);

        // Field, with a clear button at its right end.
        let size = pen.g.text(CONTROL);
        let place = geometry.field;
        widgets::text_field(&pen.painter, place, &text, "Where to?", p, size, true);
        if !text.is_empty() {
            let field = pen.g.back(geometry.field);
            let side = field.height();
            let clear = area(field.right() - side, field.top(), side, side);
            if pen.button(clear, "", Some(IconKind::Close), Look::Ghost, true) {
                self.search.clear(now_ms);
                self.list = List::default();
            }
        }

        // Chips: Fuel, Home, Work. A chip that does not fit the row is left out, and
        // so is the whole row when the layout had to drop it to keep a result row.
        let chips = if geometry.has_chips() {
            self.search_chips()
        } else {
            Vec::new()
        };
        let row = pen.g.back(geometry.chips);
        let mut left = row.left();
        for chip in chips {
            let (label, icon) = match &chip {
                Chip::Fuel => ("Fuel", IconKind::Fuel),
                Chip::Home(_) => ("Home", IconKind::Home),
                Chip::Work(_) => ("Work", IconKind::Pin),
            };
            let width = pen.width(label, CONTROL) + CHIP_ROOM;
            let width = width.clamp(CHIP_WIDTH[0], CHIP_WIDTH[1]);
            let r = area(left, row.top(), width, row.height());
            if r.right() > row.right() + 0.5 {
                break;
            }
            left = r.right() + EDGE;
            if pen.button(r, label, Some(icon), Look::Normal, true) {
                match chip {
                    Chip::Fuel => a.push(UiAction::Open(Screen::Fuel)),
                    Chip::Home(address) | Chip::Work(address) => {
                        self.go(DestinationInput::Text { text: address })
                    }
                }
            }
        }

        // Rows: the choices of an ambiguous navigation first, then autocomplete for
        // typed text, and recents when the field is empty.
        let mut place = geometry.suggestions;
        let offline = self.state.offline();
        let shows = result_rows(
            !self.nav_choices.is_empty(),
            text.trim().is_empty(),
            offline,
            !self.search.rows().is_empty(),
        );
        // No internet: one notice line at the top of the results, recents under it.
        if offline && shows != ResultRows::Choices {
            let notice_h = pen.g.text(SMALL_TEXT) * 1.5;
            if place.height() >= notice_h {
                let r = pen.g.back(place);
                let cy = r.top()
                    + pen
                        .g
                        .back(place.with_max_y(place.top() + notice_h))
                        .height()
                        / 2.0;
                let (x, left) = (r.left() + 28.0, Align2::LEFT_CENTER);
                let room = r.width() - 56.0;
                pen.text(x, cy, left, OFFLINE_NOTICE, SMALL_TEXT, p.warning, room);
                place.min.y += notice_h;
            }
        }
        let words = pen.g.back(place);
        let row_h = pen
            .g
            .back(place.with_max_y(place.top() + geometry.row_h))
            .height();
        let sign = (shows == ResultRows::Recents).then_some(IconKind::Clock);
        let count = match shows {
            ResultRows::Choices => self.nav_choices.len(),
            ResultRows::Recents => self.state.recents.len(),
            ResultRows::Suggestions => self.search.rows().len(),
            ResultRows::OfflineOnly | ResultRows::Hint => 0,
        };
        let (room, arrows) = rows::beside_arrows(pen, words, row_h, count);
        let list = self.roll_list(pen, Frame::within(room).of(row_h, count), arrows);
        let ink = &pen.clipped(list.seen);
        let height = row_h * count as f32;
        let card = rows::card(ink, room.left(), list.first(), room.width(), height);
        let row = |i: usize, title: &str, detail: Option<&str>| {
            let row = Row::of(card, row_h, i, count).lying(&list);
            row.draw(ink, title, detail, p.text, sign, ("row", i, title))
        };
        if shows == ResultRows::Choices {
            let mut chosen = None;
            for i in list.shown() {
                let place = &self.nav_choices[i];
                if row(i, &place.name, place.address.as_deref()) {
                    chosen = Some(place.clone());
                }
            }
            if let Some(place) = chosen {
                self.nav_choices.clear();
                self.go(DestinationInput::Place { place });
            }
        } else if shows == ResultRows::Recents {
            if count == 0 && !offline && words.height() >= row_h {
                let text = "Type a place, or pick a recent one. Go uses the text as typed.";
                pen.paragraph(words, text, BODY, p.text_dim);
            }
            let mut chosen = None;
            for i in list.shown() {
                let destination = &self.state.recents[i];
                if row(i, &destination.label, None) {
                    chosen = Some(destination.clone());
                }
            }
            if let Some(destination) = chosen {
                self.go(DestinationInput::Known { destination });
            }
        } else if shows == ResultRows::Hint {
            if words.height() >= row_h {
                let text = "Keep typing, or press Go to use the text as typed.";
                pen.paragraph(words, text, BODY, p.text_dim);
            }
        } else if shows == ResultRows::Suggestions {
            let imperial = self.imperial();
            let mut chosen = None;
            for i in list.shown() {
                let found = &self.search.rows()[i];
                let detail = place_detail(found.subtitle.as_deref(), found.distance_m, imperial);
                if row(i, &found.title, detail.as_deref()) {
                    chosen = self.search.pick(i);
                }
            }
            if let Some(input) = chosen {
                self.go(input);
            }
        }

        // Keyboard (or the notice while the motion gate is closed).
        let mut value = text.clone();
        self.keyboard.confirm = "Go";
        let out = widgets::gated_keyboard(
            ui,
            geometry.keyboard,
            &letters(l),
            p,
            self.state.gates.keyboard_allowed,
            &mut self.keyboard,
            &mut self.repeat,
            &mut value,
            now_ms,
        );
        if out.edited {
            self.list = List::default();
            self.search.set_text(value, now_ms);
        }
        if out.submit
            && let Some(input) = self.search.submit()
        {
            self.go(input);
        }
    }

    /// Fuel stops: name and distance, tap to navigate there. The list is asked for
    /// when the page opens and when it has grown old; the last one stays until the
    /// next is there.
    pub(crate) fn draw_fuel(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        self.watch_go();
        let pen = &Pen::new(ui, l, p);
        let now_ms = self.now_ms();
        let memory = egui::Id::unique("fuel-page");
        let known = ui.ctx().data(|d| d.get_temp::<FuelPage>(memory));
        let mut page = known.unwrap_or_default();
        let came = self.state.places.take();
        let touched = ui.input(|i| i.pointer.any_down());
        if page.watch(came, self.state.expected.places, touched, now_ms) {
            page.asked = Some(self.ask_fuel());
            page.asked_ms = now_ms;
        }

        if pen.back_circle() {
            a.push(UiAction::Back);
        }
        let offline = self.state.offline();
        let mut about = Vec::new();
        if offline && !page.places.is_empty() {
            about.push("No internet".to_owned());
        }
        if let Some(at) = page.came_ms {
            about.push(format::updated_ago(now_ms.saturating_sub(at)));
        }
        let about = about.join(" · ");
        let end = rows::right(&pen.g);
        let (cy, align) = (frame::TITLE_CY, Align2::RIGHT_CENTER);
        pen.text(end, cy, align, &about, SMALL_TEXT, p.text_dim, 560.0);
        let left = end - pen.width(&about, SMALL_TEXT);
        pen.title("Fuel stops", true, left - frame::GROUP_GAP);

        if page.places.is_empty() {
            self.draw_no_fuel(pen, &mut page, offline, now_ms);
        }
        let count = page.places.len();
        let frame = Frame::down(pen, frame::LEFT, TOP_BAR, frame::TOP);
        let frame = frame.of(PLACE_ROW, count.div_ceil(2));
        let list = self.roll_list(pen, frame, None);
        let ink = &pen.clipped(list.seen);
        let columns = Columns::new(ink, list.first(), PLACE_ROW, count, frame.is_long());
        let imperial = self.imperial();
        let mut chosen = None;
        for index in list.shown_pairs(count) {
            let place = &page.places[index];
            let detail = fuel_detail(place, imperial);
            let salt = ("row", index, &place.name);
            let row = columns.row(index).lying(&list);
            let row = row.warning(place.open_now == Some(false));
            if row.draw(ink, &place.name, detail.as_deref(), p.text, None, salt) {
                chosen = Some(place.clone());
            }
        }
        ui.ctx().data_mut(|d| d.insert_temp(memory, page));
        if let Some(place) = chosen {
            self.go(DestinationInput::Place { place });
        }
    }

    /// The fuel page without a list.
    fn draw_no_fuel(&mut self, pen: &Pen<'_>, page: &mut FuelPage, offline: bool, now_ms: u64) {
        let waited = now_ms.saturating_sub(page.asked_ms);
        let none = page.none && self.state.expected.places.is_none();
        let wait = if none {
            Wait::Button
        } else {
            Wait::follow(pen.ui.ctx(), waited)
        };
        let (sentence, button) = match wait {
            _ if offline => ("No internet, so no fuel stops yet.", Some("Try again")),
            Wait::Nothing => return,
            Wait::Shapes => return rows::row_shapes(pen, frame::TOP),
            Wait::Words => ("Looking for fuel stops near you.", None),
            Wait::Button if none => ("No fuel stops found near you.", Some("Try again")),
            Wait::Button => ("The fuel stops have not come yet.", Some("Try again")),
        };
        let width = rows::right(&pen.g) - frame::LEFT;
        if rows::notice(pen, frame::LEFT, frame::TOP, width, sentence, button) {
            page.asked = Some(self.ask_fuel());
            page.asked_ms = now_ms;
        }
    }

    fn ask_fuel(&mut self) -> u64 {
        let request_id = self.request_id();
        self.send(ShellCommand::FindFuel { request_id });
        request_id
    }
}

/// The second line of a fuel stop: how far it is, and whether it is known to be
/// closed.
fn fuel_detail(place: &Place, imperial: bool) -> Option<String> {
    let far = place.distance_m.map(|d| format::distance(d, imperial));
    // Where it is helps only while nobody knows how far.
    let at = far.or_else(|| place.address.clone());
    let closed = (place.open_now == Some(false)).then(|| "Closed".to_owned());
    match (at, closed) {
        // The address may be cut, this word may not.
        (Some(at), Some(closed)) if place.distance_m.is_none() => Some(format!("{closed} · {at}")),
        (Some(at), Some(closed)) => Some(format!("{at} · {closed}")),
        (at, closed) => at.or(closed),
    }
}

/// The second line of a place: how far it is, then its address, which may be cut.
fn place_detail(address: Option<&str>, distance: Option<f64>, imperial: bool) -> Option<String> {
    let far = distance.map(|d| format::distance(d, imperial));
    let address = address.filter(|a| !a.trim().is_empty());
    match (far, address) {
        (Some(far), Some(address)) => Some(format!("{far} · {address}")),
        (far, address) => far.or_else(|| address.map(str::to_owned)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_shows_recents_and_never_suggestions() {
        // Empty field: recents, online or not (the notice is drawn above them).
        assert_eq!(result_rows(false, true, false, false), ResultRows::Recents);
        assert_eq!(result_rows(false, true, true, true), ResultRows::Recents);
        // Typed text without internet: no suggestion rows, even cached ones.
        assert_eq!(
            result_rows(false, false, true, true),
            ResultRows::OfflineOnly
        );
        assert_eq!(
            result_rows(false, false, true, false),
            ResultRows::OfflineOnly
        );
        // Online.
        assert_eq!(
            result_rows(false, false, false, true),
            ResultRows::Suggestions
        );
        assert_eq!(result_rows(false, false, false, false), ResultRows::Hint);
        // The choices of an ambiguous navigation come first in every case.
        assert_eq!(result_rows(true, false, true, true), ResultRows::Choices);
        assert_eq!(result_rows(true, true, false, false), ResultRows::Choices);
    }

    #[test]
    fn the_distance_of_a_place_is_never_cut_with_its_address() {
        let both = place_detail(Some("100 Main St"), Some(1_000.0), false);
        let far = format::distance(1_000.0, false);
        assert_eq!(both, Some(format!("{far} · 100 Main St")));
        assert_eq!(place_detail(None, Some(1_000.0), false), Some(far));
        assert_eq!(place_detail(Some(" "), None, false), None);
    }

    fn place(name: &str) -> Place {
        serde_json::from_value(serde_json::json!({
            "name": name, "location": {"lat": 0.0, "lon": 0.0}, "distance_m": 1000.0,
        }))
        .expect("a place")
    }

    #[test]
    fn a_closed_fuel_stop_says_so_and_comes_last() {
        let known = |name: &str, open_now| Place {
            open_now,
            ..place(name)
        };
        let far = format::distance(1_000.0, true);
        let detail = |open| fuel_detail(&known("A", open), true);
        assert_eq!(detail(Some(false)), Some(format!("{far} · Closed")));
        assert_eq!(detail(Some(true)), Some(far.clone()));
        assert_eq!(detail(None), Some(far));
        let nowhere = Place {
            distance_m: None,
            address: Some("88 River Rd".into()),
            ..known("A", Some(false))
        };
        let words = fuel_detail(&nowhere, true);
        assert_eq!(words.as_deref(), Some("Closed · 88 River Rd"));

        let mut page = FuelPage::default();
        let list = [("A", Some(false)), ("B", None), ("C", Some(true))];
        let list = list.map(|(name, open)| known(name, open));
        page.watch(Some(list.to_vec()), None, false, 0);
        let names: Vec<&str> = page.places.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["B", "C", "A"], "the others keep their order");

        // On the page the words stand in the colour of a warning.
        let mut app = crate::ui::testing::demo();
        app.open(Screen::Fuel);
        let (l, palette) = (app.layout(1334, 882), app.palette());
        let ctx = egui::Context::default();
        let draw = |app: &mut ShellApp| {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                app.draw_fuel(ui, &l, &palette, &mut Vec::new());
            });
            out.textures_delta.clear();
            out.shapes
        };
        draw(&mut app);
        app.pump(0);
        let shapes = draw(&mut app);
        let colour = shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text().ends_with("Closed") => {
                Some(t.galley.job.sections[0].format.color)
            }
            _ => None,
        });
        assert_eq!(colour, Some(palette.warning));
    }

    #[test]
    fn fuel_is_asked_for_when_the_list_is_old() {
        const MIN: u64 = 60_000;
        let mut page = FuelPage::default();
        assert!(page.watch(None, None, false, 0), "nobody asked yet");
        page.asked = Some(1);
        assert!(!page.watch(Some(vec![place("A")]), Some(1), false, 400));
        assert_eq!(page.came_ms, Some(400));
        // It stays open: every five minutes once, but not under a finger.
        let mut asked = Vec::new();
        for s in 1..=650 {
            let (now, touched) = (400 + s * 1_000, s < 320);
            if page.watch(None, Some(1), touched, now) {
                assert_eq!(page.places, [place("A")], "the last list stays");
                (page.asked, page.asked_ms) = (Some(1), now);
                asked.push(s);
            }
        }
        assert_eq!(asked, [320, 621]);
        // Closed for four minutes after a new list, and for six.
        let at = 650_800;
        assert!(!page.watch(Some(vec![place("B")]), Some(1), false, at));
        assert!(!page.watch(None, Some(1), false, at + 4 * MIN));
        assert!(page.watch(None, Some(1), false, at + 10 * MIN));
        assert_eq!(page.places, [place("B")], "the last list stays");
        // Somebody asked already.
        assert!(!page.watch(None, Some(2), false, at + 20 * MIN));
        // A list that came while nobody looked has no age, and is asked for again.
        assert!(page.watch(Some(vec![place("C")]), Some(3), false, at + 30 * MIN));
        assert_eq!((page.came_ms, &page.places), (None, &vec![place("C")]));
        // An empty answer is one too: it is known that there is nothing.
        let at = at + 40 * MIN;
        page.watch(None, Some(4), false, at);
        assert!(!page.watch(Some(vec![]), None, false, at + 400));
        assert!(page.none && page.places.is_empty());
        assert_eq!(page.came_ms, Some(at + 400));
    }

    #[test]
    fn a_place_tapped_twice_is_sent_once_until_the_driver_was_told_something() {
        let mut app = crate::ui::testing::demo();
        let l = app.layout(1334, 882);
        let palette = app.palette();
        app.open(Screen::Fuel);
        let mut finger = crate::ui::music::frame_tests::Finger::default();
        // The page asks for its list when it is drawn first.
        finger.tap(&l, egui::Pos2::ZERO, |ui, a| {
            app.draw_fuel(ui, &l, &palette, a);
        });
        let asked = |c: &&ShellCommand| matches!(c, ShellCommand::FindFuel { .. });
        assert_eq!(app.sent.iter().filter(asked).count(), 1);
        app.pump(0);
        let mut tap = |app: &mut ShellApp| {
            let row = egui::pos2(400.0, 190.0);
            finger.tap(&l, row, |ui, a| app.draw_fuel(ui, &l, &palette, a));
            let sent = app.sent.iter();
            sent.filter(|c| matches!(c, ShellCommand::Navigate { .. }))
                .count()
        };
        assert_eq!(tap(&mut app), 1);
        assert_eq!(app.state.toasts.len(), 1, "it is told at once");
        assert_eq!(tap(&mut app), 1);
        let later = app.now_ms() + 1;
        let text = "No route".to_owned();
        app.state.push_toast(ToastLevel::Error, text, later);
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(tap(&mut app), 2);
    }

    #[test]
    fn the_offline_notice_is_one_short_line() {
        assert!(OFFLINE_NOTICE.starts_with("No internet"));
        assert!(OFFLINE_NOTICE.chars().count() <= 60);
    }
}
