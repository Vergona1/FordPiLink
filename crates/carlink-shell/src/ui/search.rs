//! Destination search (our keyboard and autocomplete) and fuel stops.

use egui::{Align2, Rect, Ui, pos2, vec2};

use carlink_core::ipc::DestinationInput;
use carlink_core::{Destination, Place, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::dictation::Target;
use crate::format;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::screen::Screen;
use crate::theme::Palette;
use crate::ui::widgets::{self, Look};

/// Recent destinations shown as chips next to the fixed chips.
pub const RECENT_CHIPS: usize = 5;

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
    /// The on-screen microphone (assistant).
    Mic,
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
        chips.push(Chip::Mic);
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

    /// The destination search screen.
    pub(crate) fn draw_search(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let mut geometry = l.search(l.content_rect());
        let text = self.search.text().to_owned();
        let painter = ui.painter().clone();
        self.draw_mic(ui, l, p, &mut geometry.field, Target::Search, &text, now_ms);

        // Field, with a clear button at its right end.
        widgets::text_field(
            &painter,
            geometry.field,
            &text,
            "Where to?",
            p,
            l.body_text * 1.2,
            true,
        );
        if !text.is_empty() {
            let clear = Rect::from_min_size(
                pos2(
                    geometry.field.right() - geometry.field.height(),
                    geometry.field.top(),
                ),
                vec2(geometry.field.height(), geometry.field.height()),
            );
            if widgets::button(
                ui,
                clear,
                "",
                Some(IconKind::Close),
                Look::Ghost,
                true,
                p,
                l.body_text,
            ) {
                self.search.clear(now_ms);
            }
        }

        // Chips: Fuel, Home, Work, microphone, then recent destinations. A chip that
        // does not fit the row is left out, and so is the whole row when the layout
        // had to drop it to keep a result row.
        let chip_h = geometry.chips.height();
        let chip_w = (geometry.chips.width() / 4.0).min(l.touch_px * 3.0);
        let chips = if geometry.has_chips() {
            self.search_chips()
        } else {
            Vec::new()
        };
        for (i, chip) in chips.into_iter().enumerate() {
            let x = geometry.chips.left() + (chip_w + l.gap) * i as f32;
            if x + chip_w > geometry.chips.right() {
                break;
            }
            let rect = Rect::from_min_size(pos2(x, geometry.chips.top()), vec2(chip_w, chip_h));
            let (label, icon, size) = match &chip {
                Chip::Fuel => ("Fuel".to_owned(), IconKind::Fuel, l.body_text),
                Chip::Home(_) => ("Home".to_owned(), IconKind::Home, l.body_text),
                Chip::Work(_) => ("Work".to_owned(), IconKind::Pin, l.body_text),
                Chip::Mic => (String::new(), IconKind::Mic, l.body_text),
                Chip::Recent(dest) => (
                    widgets::truncate(&dest.label, 12),
                    IconKind::Clock,
                    l.body_text * 0.9,
                ),
            };
            if widgets::button(ui, rect, &label, Some(icon), Look::Normal, true, p, size) {
                match chip {
                    Chip::Fuel => a.push(UiAction::Open(Screen::Fuel)),
                    Chip::Home(address) | Chip::Work(address) => {
                        self.navigate_input(DestinationInput::Text { text: address }, None)
                    }
                    Chip::Mic => a.push(UiAction::Assistant(true)),
                    Chip::Recent(destination) => {
                        self.navigate_input(DestinationInput::Known { destination }, None);
                    }
                }
            }
        }

        // Rows: the choices of an ambiguous navigation first, then autocomplete for
        // typed text, and recents when the field is empty.
        let mut area = geometry.suggestions;
        let offline = self.state.settings.as_ref().is_some_and(|s| !s.online);
        let shows = result_rows(
            !self.nav_choices.is_empty(),
            text.trim().is_empty(),
            offline,
            !self.search.rows().is_empty(),
        );
        // No internet: one notice line at the top of the results, recents under it.
        if offline && shows != ResultRows::Choices {
            let notice_h = l.body_text * 1.5;
            if area.height() >= notice_h {
                let chars = (area.width() / (l.body_text * 0.9 * 0.55)).max(8.0) as usize;
                widgets::text(
                    &painter,
                    pos2(area.left() + l.gap, area.top() + notice_h / 2.0),
                    Align2::LEFT_CENTER,
                    &widgets::truncate(OFFLINE_NOTICE, chars),
                    l.body_text * 0.9,
                    p.warning,
                );
                area.min.y += notice_h;
            }
        }
        let rows_fit = geometry.rows_in(area);
        let row_rect = |i: usize| geometry.row_rect(area, i, l.gap);
        if shows == ResultRows::Choices {
            let choices: Vec<Place> = self.nav_choices.iter().take(rows_fit).cloned().collect();
            for (i, place) in choices.iter().enumerate() {
                let rect = row_rect(i);
                let detail = place.address.clone();
                if row(ui, &painter, p, l, rect, &place.name, detail.as_deref(), i) {
                    self.nav_choices.clear();
                    self.navigate_input(
                        DestinationInput::Place {
                            place: place.clone(),
                        },
                        None,
                    );
                    break;
                }
            }
        } else if shows == ResultRows::Recents {
            if self.state.recents.is_empty() && !offline && rows_fit > 0 {
                widgets::paragraph(
                    &painter,
                    area,
                    "Type a place, or pick a recent one. Go uses the text as typed.",
                    l.body_text,
                    p.text_dim,
                );
            }
            let recent_rows: Vec<Destination> =
                self.state.recents.iter().take(rows_fit).cloned().collect();
            for (i, dest) in recent_rows.iter().enumerate() {
                let rect = row_rect(i);
                if row(ui, &painter, p, l, rect, &dest.label, Some("recent"), i) {
                    self.navigate_input(
                        DestinationInput::Known {
                            destination: dest.clone(),
                        },
                        None,
                    );
                }
            }
        } else if shows == ResultRows::Hint {
            if rows_fit > 0 {
                widgets::paragraph(
                    &painter,
                    area,
                    "Keep typing, or press Go to use the text as typed.",
                    l.body_text,
                    p.text_dim,
                );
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
                let rect = row_rect(i);
                let detail = match (subtitle, distance) {
                    (Some(s), Some(d)) => {
                        Some(format!("{s} · {}", format::distance(*d, self.imperial())))
                    }
                    (Some(s), None) => Some(s.clone()),
                    (None, Some(d)) => Some(format::distance(*d, self.imperial())),
                    (None, None) => None,
                };
                if row(ui, &painter, p, l, rect, title, detail.as_deref(), i)
                    && let Some(input) = self.search.pick(i)
                {
                    self.navigate_input(input, None);
                }
            }
        }

        // Keyboard (or the notice while the motion gate is closed).
        let mut value = text.clone();
        let out = widgets::gated_keyboard(
            ui,
            geometry.keyboard,
            l,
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
            self.navigate_input(input, None);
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
        let content = l.content_rect();
        let painter = ui.painter().clone();
        let header = Rect::from_min_size(content.left_top(), vec2(content.width(), l.touch_px));
        let refresh = Rect::from_min_size(
            pos2(header.right() - l.touch_px * 2.6, header.top()),
            vec2(l.touch_px * 2.6, l.touch_px),
        );
        widgets::text(
            &painter,
            pos2(header.left() + l.gap, header.center().y),
            Align2::LEFT_CENTER,
            "Fuel stops",
            l.title_text,
            p.text,
        );
        if widgets::button(
            ui,
            refresh,
            "Refresh",
            Some(IconKind::Fuel),
            Look::Normal,
            true,
            p,
            l.body_text,
        ) {
            let request_id = self.request_id();
            a.push(UiAction::Send(ShellCommand::FindFuel { request_id }));
        }

        let list_top = header.bottom() + l.gap;
        let row_h = l.touch_px * 1.05;
        let capacity = (((content.bottom() - list_top) / row_h).floor().max(1.0)) as usize;
        let places = self.state.places.clone();
        if places.is_empty() {
            widgets::paragraph(
                &painter,
                Rect::from_min_size(pos2(content.left(), list_top), vec2(content.width(), row_h)),
                "No fuel stops yet. Refresh to search near the car.",
                l.body_text,
                p.text_dim,
            );
            return;
        }
        let range = widgets::window(
            self.list_offset,
            places.len(),
            capacity.saturating_sub(1).max(1),
        );
        let imperial = self.imperial();
        for (slot, index) in range.clone().enumerate() {
            let place = &places[index];
            let rect = Rect::from_min_size(
                pos2(content.left(), list_top + row_h * slot as f32),
                vec2(content.width(), row_h - l.gap),
            );
            let detail = match place.distance_m {
                Some(d) => format!(
                    "{} · {}",
                    place.address.clone().unwrap_or_default(),
                    format::distance(d, imperial)
                ),
                None => place.address.clone().unwrap_or_default(),
            };
            if row(ui, &painter, p, l, rect, &place.name, Some(&detail), index) {
                let request_id = self.request_id();
                a.push(UiAction::Send(ShellCommand::Navigate {
                    request_id,
                    input: DestinationInput::Place {
                        place: place.clone(),
                    },
                    app: None,
                    action: carlink_core::NavAction::Navigate,
                }));
            }
        }
        let pager_rect = Rect::from_min_size(
            pos2(
                content.right() - l.touch_px * 3.0,
                content.bottom() - l.touch_px,
            ),
            vec2(l.touch_px * 3.0, l.touch_px),
        );
        widgets::pager(
            ui,
            pager_rect,
            &mut self.list_offset,
            places.len(),
            capacity.saturating_sub(1).max(1),
            p,
            l.body_text,
        );
    }
}

/// One tappable row with a title and an optional detail line. Returns `true` when tapped.
#[allow(clippy::too_many_arguments)]
pub(crate) fn row(
    ui: &Ui,
    painter: &egui::Painter,
    p: &Palette,
    l: &Layout,
    rect: Rect,
    title: &str,
    detail: Option<&str>,
    index: usize,
) -> bool {
    // The gap to the next row belongs to the target.
    let target = rect.expand2(vec2(0.0, l.gap / 2.0));
    let response = widgets::hit(ui, target, ("row", index, title));
    let fill = if response.is_pointer_button_down_on() {
        p.surface_hi
    } else {
        p.surface
    };
    painter.rect_filled(
        rect,
        egui::CornerRadius::same((l.touch_px * 0.2) as u8),
        fill,
    );
    let x = rect.left() + l.gap * 1.5;
    let room = rect.right() - l.gap - x;
    match detail {
        Some(d) => {
            widgets::text(
                painter,
                pos2(x, rect.top() + rect.height() * 0.35),
                Align2::LEFT_CENTER,
                &widgets::fit_text(painter, title, l.body_text, room),
                l.body_text,
                p.text,
            );
            widgets::text(
                painter,
                pos2(x, rect.top() + rect.height() * 0.75),
                Align2::LEFT_CENTER,
                &widgets::fit_text(painter, d, l.body_text * 0.8, room),
                l.body_text * 0.8,
                p.text_dim,
            );
        }
        None => {
            widgets::text(
                painter,
                pos2(x, rect.center().y),
                Align2::LEFT_CENTER,
                &widgets::fit_text(painter, title, l.body_text, room),
                l.body_text,
                p.text,
            );
        }
    }
    response.clicked()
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
    fn the_offline_notice_is_one_short_line() {
        assert!(OFFLINE_NOTICE.starts_with("No internet"));
        assert!(OFFLINE_NOTICE.chars().count() <= 60);
    }
}
