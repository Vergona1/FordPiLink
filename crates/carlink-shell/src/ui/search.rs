//! Destination search (our keyboard and autocomplete) and fuel stops.

use egui::{Align2, Ui};

use carlink_core::ipc::DestinationInput;
use carlink_core::{Destination, Place, ShellCommand, ToastLevel};

use crate::app::{ShellApp, UiAction};
use crate::dictation::Target;
use crate::format;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::screen::Screen;
use crate::screen::grid::{EDGE, Pen, area, letters};
use crate::sizes::phone::ROW as PLACE_ROW;
use crate::sizes::settings::RIGHT;
use crate::sizes::{BODY, CONTROL, MAIN_TOUCH, SMALL_TEXT, phone};
use crate::theme::Palette;
use crate::ui::widgets::{self, Look};

/// Recent destinations shown as chips next to the fixed chips.
pub const RECENT_CHIPS: usize = 5;
/// Narrowest and widest chip.
const CHIP_WIDTH: [f32; 2] = [200.0, 440.0];
/// The icon of a chip and the room around its words.
const CHIP_ROOM: f32 = 130.0;

/// The line shown at the top of the results while there is no internet (spec 09
/// section 4.3 step 6: recents and favourites only).
pub const OFFLINE_NOTICE: &str = "No internet: recents only, Go uses the text as typed";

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
    /// A recent destination.
    Recent(Destination),
}

impl ShellApp {
    /// The chips in the order they are drawn: fixed chips first, then recents.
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
        chips.extend(
            self.state
                .recents
                .iter()
                .take(RECENT_CHIPS)
                .cloned()
                .map(Chip::Recent),
        );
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
        let mut geometry = l.search(l.content_rect());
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
            }
        }

        // Chips: Fuel, Home, Work, then recent destinations. A chip that
        // does not fit the row is left out, and so is the whole row when the layout
        // had to drop it to keep a result row.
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
                Chip::Recent(destination) => (destination.label.as_str(), IconKind::Clock),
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
                    Chip::Recent(destination) => {
                        self.go(DestinationInput::Known { destination });
                    }
                }
            }
        }

        // Rows: the choices of an ambiguous navigation first, then autocomplete for
        // typed text, and recents when the field is empty.
        let mut place = geometry.suggestions;
        let offline = self.state.settings.as_ref().is_some_and(|s| !s.online);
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
        let rows_fit = geometry.rows_in(place);
        let words = pen.g.back(place);
        let row_h = pen
            .g
            .back(place.with_max_y(place.top() + geometry.row_h))
            .height();
        let row = |i: usize, title: &str, detail: Option<&str>| {
            let r = area(
                words.left(),
                words.top() + row_h * i as f32,
                words.width(),
                row_h,
            );
            pen.row(r, title, detail, p.text, ("row", i, title))
        };
        if shows == ResultRows::Choices {
            let choices: Vec<Place> = self.nav_choices.iter().take(rows_fit).cloned().collect();
            for (i, place) in choices.iter().enumerate() {
                if row(i, &place.name, place.address.as_deref()) {
                    self.nav_choices.clear();
                    self.go(DestinationInput::Place {
                        place: place.clone(),
                    });
                    break;
                }
            }
        } else if shows == ResultRows::Recents {
            if self.state.recents.is_empty() && !offline && rows_fit > 0 {
                let text = "Type a place, or pick a recent one. Go uses the text as typed.";
                pen.paragraph(words, text, BODY, p.text_dim);
            }
            let recent_rows: Vec<Destination> =
                self.state.recents.iter().take(rows_fit).cloned().collect();
            for (i, dest) in recent_rows.iter().enumerate() {
                if row(i, &dest.label, None) {
                    self.go(DestinationInput::Known {
                        destination: dest.clone(),
                    });
                }
            }
        } else if shows == ResultRows::Hint {
            if rows_fit > 0 {
                let text = "Keep typing, or press Go to use the text as typed.";
                pen.paragraph(words, text, BODY, p.text_dim);
            }
        } else if shows == ResultRows::Suggestions {
            let rows: Vec<(String, Option<String>, Option<f64>)> = self
                .search
                .rows()
                .iter()
                .take(rows_fit)
                .map(|r| (r.title.clone(), r.subtitle.clone(), r.distance_m))
                .collect();
            for (i, (title, subtitle, distance)) in rows.iter().enumerate() {
                let detail = place_detail(subtitle.as_deref(), *distance, self.imperial());
                if row(i, title, detail.as_deref())
                    && let Some(input) = self.search.pick(i)
                {
                    self.go(input);
                }
            }
        }

        // Keyboard (or the notice while the motion gate is closed).
        let mut value = text.clone();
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
            self.search.set_text(value, now_ms);
        }
        if out.submit
            && let Some(input) = self.search.submit()
        {
            self.go(input);
        }
    }

    /// Fuel stops: the list from the daemon, tap to navigate there.
    pub(crate) fn draw_fuel(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        self.watch_go();
        let pen = &Pen::new(ui, l, p);
        if pen.back_circle() {
            a.push(UiAction::Back);
        }
        let refresh = area(pen.g.width - EDGE - 270.0, 14.0, 270.0, MAIN_TOUCH);
        pen.title("Fuel stops", true, refresh.left() - 20.0);
        let icon = Some(IconKind::Refresh);
        if pen.button(refresh, "Refresh", icon, Look::Normal, true) {
            let request_id = self.request_id();
            a.push(UiAction::Send(ShellCommand::FindFuel { request_id }));
        }

        let (left, top) = (phone::LEFT, 140.0);
        let capacity = (((pen.g.height - top) / PLACE_ROW).floor().max(1.0)) as usize;
        let places = self.state.places.clone();
        let width = pen.list_right(places.len() <= capacity) - left;
        if places.is_empty() {
            let text = "No fuel stops yet. Refresh to search near the car.";
            let r = area(left + 40.0, top + 10.0, width - RIGHT, 200.0);
            return pen.paragraph(r, text, BODY, p.text_dim);
        }
        let range = widgets::window(self.list_offset, places.len(), capacity);
        let imperial = self.imperial();
        for (slot, index) in range.clone().enumerate() {
            let place = &places[index];
            let r = area(left, top + PLACE_ROW * slot as f32, width, PLACE_ROW);
            let detail = place_detail(place.address.as_deref(), place.distance_m, imperial);
            let salt = ("row", index, &place.name);
            if pen.row(r, &place.name, detail.as_deref(), p.text, salt) {
                self.go(DestinationInput::Place {
                    place: place.clone(),
                });
            }
        }
        match pen.arrows(range.start > 0, range.end < places.len()) {
            0 => {}
            1 => self.list_offset = range.end,
            _ => self.list_offset = range.start.saturating_sub(capacity),
        }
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

    #[test]
    fn a_place_tapped_twice_is_sent_once_until_the_driver_was_told_something() {
        let mut app = crate::ui::testing::demo();
        let l = app.layout(1334, 882);
        let palette = app.palette();
        app.open(Screen::Fuel);
        app.pump(0);
        let tap = |app: &mut ShellApp| {
            let row = egui::pos2(600.0, 190.0);
            crate::ui::testing::tap(&l, row, |ui, a| app.draw_fuel(ui, &l, &palette, a));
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
