//! Settings, Display, Side bar: the four places as they are in the bar, and beside
//! them the apps to choose from. The way for whoever does not want to drag.

use egui::{Align2, Color32, Rect, Ui};

use carlink_core::AppId;

use crate::app::{ShellApp, UiAction};
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::pins;
use crate::screen::grid::{Pen, area, around};
use crate::sizes::settings::{GROUP_RADIUS, LEFT, RIGHT, ROW};
use crate::sizes::{CONTROL, frame, lists};
use crate::theme::Palette;
use crate::tiles;
use crate::ui::home::paint_app;
use crate::ui::roll::{Frame, TOP_BAR};

/// Width of the four places.
const PLACES: f32 = 330.0;
/// Edge of an icon in a row.
const ICON: f32 = 64.0;
/// Free space at both ends of a row.
const INSET: f32 = 16.0;
/// Room for the sign of what is chosen.
const SIGN: f32 = 40.0;

/// An app's icon and name in a row, or only words. What is chosen has a ground and,
/// if `sign`, a check mark.
fn row(pen: &Pen<'_>, r: Rect, app: Option<&AppId>, name: &str, chosen: bool, sign: bool) {
    let cy = r.center().y;
    if chosen {
        pen.fill(r.shrink(6.0), GROUP_RADIUS - 6.0, pen.p.surface_hi);
    }
    let mut x = r.left() + INSET;
    if let Some(app) = app {
        let icon = pen.g.rect(around(x + ICON / 2.0, cy, ICON, ICON));
        paint_app(&pen.painter, app, tiles::icon_for(app), icon, 1.0);
        x += ICON + INSET;
    }
    let mut right = r.right() - INSET;
    if chosen && sign {
        pen.icon(IconKind::Check, right - SIGN / 2.0, cy, SIGN, pen.p.text);
        right -= SIGN + 4.0;
    }
    let ink: Color32 = if app.is_some() {
        pen.p.text
    } else if chosen {
        // Dim words need the plain ground.
        pen.p.text
    } else {
        pen.p.text_dim
    };
    let left = Align2::LEFT_CENTER;
    pen.text(x, cy, left, name, CONTROL, ink, right - x);
}

/// The line between two rows of a card.
fn line_above(pen: &Pen<'_>, r: Rect, index: usize) {
    if index > 0 {
        let x = r.left() + INSET;
        let line = area(x, r.top(), r.width() - INSET * 2.0, frame::LINE);
        pen.fill(line, 0.0, pen.p.edge);
    }
}

impl ShellApp {
    /// Which app is in which place of the side bar.
    pub(crate) fn draw_side_bar_settings(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        let pen = &Pen::new(ui, l, p);
        if pen.back_circle() {
            a.push(UiAction::Back);
        }
        let end = pen.g.width - RIGHT;
        pen.title("Side bar", true, end);

        let mut home = self.look().home;
        let places = self.places(&home);
        let tiles = tiles::launcher_tiles(&self.state.apps);
        let name = |app: &AppId| {
            let tile = tiles.iter().find(|tile| tile.id == *app);
            tile.map_or("", |tile| tile.title.as_str())
        };
        let top = frame::TOP;
        let count = places.len();
        pen.fill(
            area(LEFT, top, PLACES, ROW * count as f32),
            GROUP_RADIUS,
            p.raised,
        );
        self.bar_place = self.bar_place.min(count - 1);
        for (i, app) in places.iter().enumerate() {
            let r = area(LEFT, top + ROW * i as f32, PLACES, ROW);
            let response = pen.hit(r, ("choice", "place", i));
            let words = app.as_ref().map_or("Empty", name);
            line_above(pen, r, i);
            row(pen, r, app.as_ref(), words, self.bar_place == i, false);
            pen.press(r, GROUP_RADIUS, &response);
            if response.clicked() {
                self.bar_place = i;
            }
        }
        let place = self.bar_place;
        let now = places[place].as_ref();

        // Every app in the order of the home screen, and none.
        let ids: Vec<AppId> = tiles.iter().map(|tile| tile.id.clone()).collect();
        let (shown, hidden) = home.arrange(&ids);
        let none = std::iter::once(None);
        let choices: Vec<Option<AppId>> = shown.into_iter().chain(hidden).map(Some).collect();
        let choices: Vec<Option<AppId>> = choices.into_iter().chain(none).collect();
        let first = LEFT + PLACES + frame::TILE_GAP;
        let frame = Frame::down(pen, first, TOP_BAR, top).of(ROW, choices.len().div_ceil(2));
        let list = self.roll_list(pen, frame, None);
        let ink = &pen.clipped(list.seen);
        let end = if frame.is_long() {
            pen.g.width - lists::ARROW_HIT
        } else {
            end
        };
        let width = (end - first - frame::TILE_GAP) / 2.0;
        let column = |side: usize| first + (width + frame::TILE_GAP) * side as f32;
        for side in 0..2 {
            let rows = (choices.len() + 1 - side) / 2;
            if rows > 0 {
                let ground = area(column(side), list.first(), width, ROW * rows as f32);
                ink.fill(ground, GROUP_RADIUS, p.raised);
            }
        }
        let mut chosen = None;
        for slot in list.shown_pairs(choices.len()) {
            let choice = &choices[slot];
            let y = list.first() + ROW * (slot / 2) as f32;
            let r = area(column(slot % 2), y, width, ROW);
            let holds = choice.as_ref() == now;
            let response = list.reach(r).map(|part| {
                if holds {
                    ink.hit(part, ("choice", "holds"))
                } else {
                    ink.hit(part, ("bar-choice", choice))
                }
            });
            let words = choice.as_ref().map_or("Empty", name);
            line_above(ink, r, slot / 2);
            row(ink, r, choice.as_ref(), words, holds, true);
            if let Some(response) = response.filter(|_| !holds) {
                ink.press(r, GROUP_RADIUS, &response);
                if response.clicked() {
                    chosen = Some(choice.clone());
                }
            }
        }
        match chosen {
            Some(Some(app)) => {
                pins::choose(&mut home, &app, place);
                // An empty bar fills from the top.
                let at = home.pins.iter().position(|pin| *pin == app);
                self.bar_place = at.unwrap_or(place);
                self.save_home(home.tidy());
            }
            Some(None) => {
                if let Some(app) = now {
                    pins::take_off(&mut home, app);
                    // The apps below moved up. The next choice goes to the free place
                    // and not over one of them.
                    self.bar_place = home.pins.len();
                    self.save_home(home);
                }
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::Screen;
    use crate::ui::testing::{demo, take_targets, tap};
    use AppId::{Assistant, GoogleMaps, Phone, Spotify, Waze};

    /// Taps the row that `what` names.
    fn choose(app: &mut ShellApp, size: (u32, u32), what: &str) {
        let (l, p) = (app.layout(size.0, size.1), app.palette());
        let mut draw = |at| {
            take_targets();
            tap(&l, at, |ui, a| app.draw_side_bar_settings(ui, &l, &p, a))
        };
        draw(egui::pos2(-9.0, -9.0));
        let all = take_targets();
        let found = all.iter().find(|(_, name)| name.contains(what));
        let at = found.unwrap_or_else(|| panic!("no {what} in {all:?}")).0;
        draw(at.center());
    }

    #[test]
    fn a_place_and_then_an_app_is_all_it_takes() {
        for size in [(1334, 882), (1920, 882), (800, 480)] {
            let mut app = demo();
            app.open(Screen::SideBar);
            app.pump(0);
            choose(&mut app, size, "\"place\", 1");
            choose(&mut app, size, "GoogleMaps");
            let pins = app.look().home.pins;
            assert_eq!(pins, [Waze, GoogleMaps, Phone, Assistant]);
            // One that is in the bar changes places.
            choose(&mut app, size, "Assistant");
            let pins = app.look().home.pins;
            assert_eq!(pins, [Waze, Assistant, Phone, GoogleMaps]);
            choose(&mut app, size, "\"bar-choice\", None");
            assert_eq!(app.look().home.pins, [Waze, Phone, GoogleMaps]);
            // The last place is empty now.
            choose(&mut app, size, "\"place\", 3");
            choose(&mut app, size, "Spotify");
            let home = app.look().home;
            assert_eq!(home.pins, [Waze, Phone, GoogleMaps, Spotify]);
            let saved = carlink_core::ShellCommand::SetSetting {
                key: "shell.home".into(),
                value: serde_json::json!(home),
            };
            assert_eq!(app.sent.last(), Some(&saved));
        }
    }

    #[test]
    fn an_emptied_place_costs_no_other_app() {
        let size = (1334, 882);
        let mut app = demo();
        app.open(Screen::SideBar);
        app.pump(0);
        choose(&mut app, size, "\"place\", 1");
        choose(&mut app, size, "\"bar-choice\", None");
        let three = [Waze, Phone, Assistant];
        assert_eq!(app.look().home.pins, three);
        assert_eq!(app.bar_place, 3, "the free place is chosen");
        // "Empty" once more: it is what the place holds.
        choose(&mut app, size, "\"holds\"");
        assert_eq!(app.look().home.pins, three);
        choose(&mut app, size, "GoogleMaps");
        let pins = app.look().home.pins;
        assert_eq!(pins, [Waze, Phone, Assistant, GoogleMaps]);
    }
}
