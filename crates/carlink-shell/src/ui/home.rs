//! The launcher: pages of app icons over a still picture, and arranging them.

use egui::{Align2, Color32, Painter, Pos2, Rect, Sense, Stroke, Ui, Vec2, pos2, vec2};

use carlink_core::{AppId, HomeLayout, ToastLevel};

use crate::app::{OPENING_HOLD_MS, ShellApp, UiAction};
use crate::arrange::{self, Arranging, Finger, Gestures, Outcome, Under};
use crate::background::Wallpaper;
use crate::icons::{self, IconKind};
use crate::layout::{HomeGeometry, Layout};
use crate::motion::{self, Motion, Spring, Trail};
use crate::pins;
use crate::screen::Screen;
use crate::sizes::{self, home as size};
use crate::theme::{self, Palette};
use crate::tiles::{self, Tile};
use crate::ui::bar_apps::BarView;
use crate::ui::widgets::{self, Look, Press, hit};

/// A swipe that ends this fast turns the page, however short it was, px/s in a
/// picture 882 px high.
const FLICK: f32 = 700.0;
/// How often a finger that rests is looked at.
const GESTURE_WAIT: std::time::Duration = std::time::Duration::from_millis(40);
/// An app that is not there after this long gets its name on the screen, ms.
const OPENING_LABEL_MS: u64 = 2_000;
/// After this long the user is offered a way out, ms.
const OPENING_SLOW_MS: u64 = 8_000;
/// How much of the ground of an app that opens is the colour of the night; the rest
/// is the colour of the app.
const OPENING_DARK: f32 = 0.85;

/// What the launcher remembers between frames.
#[derive(Debug, Default)]
pub struct HomeView {
    pub(super) gestures: Gestures,
    /// Set while apps are being arranged.
    pub(crate) arranging: Option<Arranging>,
    pub(super) page: usize,
    /// The page shown, with the part of a swipe.
    pub(super) scroll: f32,
    /// Where the page was held when a swipe began.
    grip: Option<f32>,
    trail: Trail,
    /// The page on its way after a swipe, px.
    settling: Option<Spring>,
    /// Since when a page is there that turned without a finger, ms.
    turned: Option<u64>,
    /// Icons on a page, as drawn last.
    per_page: usize,
    pub(super) wallpaper: Wallpaper,
    /// The side bar while arranging.
    pub(super) bar: BarView,
}

impl HomeView {
    /// Forgets a finger on the icons: lifting it opens and drops nothing.
    pub(crate) fn let_go(&mut self) {
        self.gestures.cancel();
        // Its speed turns no page either: the page goes back to its place.
        self.trail = Trail::default();
    }

    /// The page follows the finger from where it was taken. Let go, it goes on with
    /// the speed of the finger to its place. A page that turns by itself is there at
    /// once and fades in.
    fn move_page(&mut self, width: f32, pages: usize, l: &Layout, motion: &mut Motion) {
        let (now, last) = (motion.now(), pages as f32 - 1.0);
        let swiped = self.gestures.swiped();
        if swiped != 0.0 || (self.grip.is_some() && self.gestures.active()) {
            let scroll = self.scroll;
            if self.grip.is_none() {
                self.trail = Trail::default();
            }
            let grip = *self.grip.get_or_insert_with(|| {
                // What it took to tell a swipe from a tap does not move the page.
                let slop = l.tap_slop();
                scroll + swiped.clamp(-slop, slop) / width
            });
            self.settling = None;
            // Where there is no other page nothing moves.
            self.scroll = (grip - swiped / width).clamp(0.0, last);
            self.trail.add(now, -swiped);
            return;
        }
        if self.grip.take().is_some() && !motion.reduced() {
            let speed = self.trail.speed(now);
            let since = self.trail.last().unwrap_or(now);
            let (from, to) = (self.scroll * width, self.page as f32 * width);
            self.settling = Some(Spring::new(from, to, speed, since));
        }
        let place = self.page as f32;
        match self.settling.filter(|s| s.to() == place * width) {
            Some(spring) if !spring.rests(now) => {
                self.scroll = (spring.at(now) / width).clamp(0.0, last);
                motion.moves();
            }
            Some(_) => (self.scroll, self.settling) = (place, None),
            None => {
                if self.scroll != place {
                    self.turned = Some(now);
                }
                (self.scroll, self.settling) = (place, None);
            }
        }
    }

    /// The pages to turn after a fast swipe, however short: to the next one from
    /// what is seen, the way the finger went last. So a swipe that is taken back
    /// ends where it began.
    fn flicked(&self, now: u64, l: &Layout) -> Option<i32> {
        let speed = self.trail.speed(now);
        if self.grip.is_none() || self.gestures.active() || speed.abs() < l.px(FLICK) {
            return None;
        }
        let to = if speed > 0.0 {
            self.scroll.ceil()
        } else {
            self.scroll.floor()
        };
        Some((to as i32 - self.page as i32).clamp(-1, 1))
    }

    /// Another size of screen has other pages: stays with the icons that were shown.
    fn keep_page(&mut self, per_page: usize) {
        let was = std::mem::replace(&mut self.per_page, per_page);
        if was != 0 && was != per_page {
            self.page = self.page * was / per_page;
            self.scroll = self.page as f32;
            // A finger that is down holds a place among the old pages.
            self.let_go();
            (self.grip, self.settling) = (None, None);
        }
    }
}

/// An external app that was started and is not in front yet.
#[derive(Debug, Clone, PartialEq)]
pub struct Opening {
    /// The app.
    pub app: AppId,
    /// When it was asked for last, ms.
    pub since: u64,
    /// When its picture appears, if the app is not in front before, ms.
    pub from: u64,
    /// The screen it was started from.
    pub screen: Screen,
    /// `ShellState::launch_failures` at that time.
    pub failures: u64,
    /// When it came to the front, ms. The picture stays for a moment longer.
    pub there: Option<u64>,
}

impl Opening {
    /// How much one sees of its picture. An app that was fast gets none.
    pub(crate) fn share(&self, now_ms: u64) -> f32 {
        if self.there.is_some_and(|there| there <= self.from) {
            0.0
        } else {
            motion::opening(self.from, now_ms)
        }
    }

    /// How long until something changes on it, ms.
    pub(crate) fn next_ms(&self, now_ms: u64) -> Option<u64> {
        let share = self.share(now_ms);
        let fades = (share > 0.0 && share < 1.0).then_some(motion::STEP.as_millis() as u64);
        let times = match self.there {
            Some(there) => [self.from, there + OPENING_HOLD_MS, 0],
            None => [
                self.from,
                self.since + OPENING_LABEL_MS,
                self.since + OPENING_SLOW_MS,
            ],
        };
        let next = times.into_iter().filter(|at| *at > now_ms).min();
        let next = next.map(|at| at - now_ms);
        // It is due when it is over.
        let over = self.there.is_some_and(|t| t + OPENING_HOLD_MS <= now_ms);
        fades.into_iter().chain(next).chain(over.then_some(0)).min()
    }
}

/// Draws an app's icon: its own one on a plain tile, or our tile with its glyph. The
/// shadow of the tile lies outside of `rect`.
pub(crate) fn paint_app(painter: &Painter, app: &AppId, icon: IconKind, rect: Rect, opacity: f32) {
    let own = crate::app_icons::get(painter.ctx(), app);
    let look = tiles::look_for(app, icon, own.as_ref().map(|own| own.edge));
    icons::paint_tile(painter, rect, look, opacity);
    if let Some(own) = own {
        let whole = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        let white = Color32::WHITE.gamma_multiply(opacity);
        painter.image(own.picture.id(), rect, whole, white);
    }
}

/// The badge at the top left corner of an icon, to take the app away or bring it back.
pub(crate) fn paint_badge(painter: &Painter, icon: Rect, kind: IconKind, l: &Layout, p: &Palette) {
    let centre = icon.left_top() + vec2(1.0, 1.0) * l.px(5.0);
    let radius = l.px(20.0);
    painter.circle(centre, radius, p.surface_hi, Stroke::new(2.0, p.surface));
    icons::paint(
        painter,
        kind,
        Rect::from_center_size(centre, vec2(radius, radius) * 1.5),
        p.text,
    );
}

/// The number of news on the top right corner of an icon.
fn paint_news(painter: &Painter, icon: Rect, count: u32, l: &Layout, p: &Palette) {
    let text = if count > size::BADGE_MAX {
        format!("{}+", size::BADGE_MAX)
    } else {
        count.to_string()
    };
    let text_size = l.text(sizes::BODY);
    let height = l.px(size::BADGE_HEIGHT);
    let width = (widgets::width_bold(painter, &text, text_size) + height * 0.6).max(height);
    let pill = Rect::from_center_size(icon.right_top(), vec2(width, height));
    painter.rect_filled(pill, height / 2.0, p.badge);
    let middle = Align2::CENTER_CENTER;
    let white = Color32::WHITE;
    widgets::bold(
        painter,
        pill.center(),
        middle,
        &text,
        text_size,
        white,
        width,
    );
}

impl ShellApp {
    /// The icons, their pages and the picture behind them.
    pub(crate) fn draw_home(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let mut home = std::mem::take(&mut self.home);
        self.draw_launcher(&mut home, ui, l, p, a, now_ms);
        self.home = home;
    }

    fn draw_launcher(
        &mut self,
        home: &mut HomeView,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let look = self.look();
        let tiles = tiles::launcher_tiles(&self.state.apps);
        let ids: Vec<AppId> = tiles.iter().map(|t| t.id.clone()).collect();
        let editing = home.arranging.is_some();
        let mut layout = match &home.arranging {
            Some(arranging) => arranging.layout.clone(),
            None => look.home,
        };
        // The hidden apps are only there to be brought back.
        let entries = |layout: &HomeLayout| {
            let (mut shown, hidden) = layout.arrange(&ids);
            if editing {
                shown.extend(hidden);
            }
            shown
        };
        let mut shown = entries(&layout);
        let g = l.home();
        let per_page = g.per_page();
        let pages = shown.len().div_ceil(per_page).max(1);
        home.keep_page(per_page);
        home.page = home.page.min(pages - 1);
        let behind = ui.painter().with_clip_rect(l.beside_dock());
        home.wallpaper.paint(&behind, l.screen(), p);
        // The picture stays while the icons come in.
        let page = motion::mark(ui);
        // What the cards cover is left out: half an icon or a name says nothing.
        let questions = [
            self.call_card(l).map(|card| card.rect),
            self.arrival_card(l),
        ];
        let measure = ui.painter().clone();
        let covered = |app: &AppId, centre: Pos2| {
            let title = tiles.iter().find(|t| t.id == *app).map(|t| &t.title);
            let title = title.map_or("", String::as_str);
            let icon = Rect::from_center_size(centre, vec2(g.icon, g.icon));
            let name = name_pill(&measure, &g, l, title, centre).1;
            questions
                .iter()
                .any(|r| covers(*r, icon) || covers(*r, name))
        };
        let assistant = self.assistant_card(ui.painter(), l, p);
        let assistant = assistant.map(|card| card.rect);

        // The finger, here or on the side bar.
        let bar_apps = self.places(&layout);
        let response = ui.interact(
            g.grid,
            ui.scope_id().with("home-grid"),
            Sense::click_and_drag(),
        );
        // After the grid, so that its taps are not the grid's.
        let free = |line: Rect| !editing && !questions.iter().any(|card| covers(*card, line));
        self.draw_home_turn(ui, l, p, a, free);
        let (at, touching) = ui.input(|i| {
            let touching = i.pointer.primary_down() && i.pointer.has_pointer();
            (i.pointer.interact_pos().unwrap_or(Pos2::ZERO), touching)
        });
        // egui lets go of a finger that rests too long for a click; here it still
        // holds the icon.
        let down = response.is_pointer_button_down_on()
            || home.bar.down
            || (home.gestures.active() && touching);
        if !home.gestures.active() {
            home.bar.finger_down(ui.input(|i| i.time));
        }
        let grabbed = home.bar.grabbed;
        let margin = l.touch_px * 0.5;
        let edge = if grabbed {
            0
        } else if at.x >= g.grid.left() && at.x < g.grid.left() + margin {
            -1
        } else {
            i32::from(at.x > g.grid.right() - margin)
        };
        let finger = Finger {
            down,
            at,
            slop: l.tap_slop(),
            page_w: g.grid.width(),
            edge,
        };
        // What is seen under the finger, also while a page still slides in.
        let scrolled = home.scroll * g.grid.width();
        let under = |at: Pos2| {
            if grabbed {
                return home.bar.under(at, &bar_apps);
            }
            let along = at.x - g.grid.left() + scrolled;
            let page = (along / g.grid.width().max(1.0)).floor();
            let shift = vec2(page * g.grid.width() - scrolled, 0.0);
            let index = g.cells.iter().position(|c| c.contains(at - shift))?;
            let app = shown.get(page.max(0.0) as usize * per_page + index)?;
            let icon = g.icon_rect(index).translate(shift);
            if covered(app, icon.center()) {
                return None;
            }
            let side = l.touch(sizes::MIN_TOUCH);
            let corner = Rect::from_center_size(icon.left_top(), vec2(side, side));
            Some(Under {
                app: app.clone(),
                badge: editing && HomeLayout::can_hide(app) && corner.contains(at),
                centre: icon.center(),
            })
        };
        if !down && !home.gestures.active() && (response.clicked() || home.bar.tapped) {
            // The whole tap fell between two frames.
            let touch = Finger {
                down: true,
                ..finger
            };
            home.gestures.frame(touch, now_ms, editing, under);
        }
        let mut outcome = home.gestures.frame(finger, now_ms, editing, under);
        // The speed says more than how far the finger went.
        if let Some(by) = home.flicked(self.motion.now(), l) {
            outcome = Some(Outcome::Page(by));
        }
        let tapped = match &outcome {
            Some(Outcome::Tap(app)) => Some(app.clone()),
            _ => None,
        };
        if let Some(arranging) = &mut home.arranging
            && ui.input(|i| i.pointer.any_down())
        {
            arranging.touched_ms = now_ms;
        }
        let badge = matches!(outcome, Some(Outcome::Badge(_)));
        if outcome.is_some() {
            // The side bar of this frame is drawn already.
            ui.ctx().request_repaint();
        }
        match outcome {
            // Its badge is small, so the whole icon takes it off.
            Some(Outcome::Tap(app)) if grabbed => {
                if let Some(arranging) = &mut home.arranging
                    && !home.bar.again
                {
                    arranging.change(|l| pins::take_off(l, &app));
                    home.bar.tap_changed(ui.input(|i| i.time));
                }
            }
            Some(Outcome::Tap(app)) if !editing => {
                if let Some(tile) = tiles.iter().find(|t| t.id == app) {
                    if tile.available {
                        a.push(UiAction::OpenApp(app));
                    } else {
                        let text = format!("{} isn't available yet", tile.title);
                        self.state.push_toast(ToastLevel::Info, text, now_ms);
                    }
                }
            }
            // A tap on a badge hides an app or brings it back. A hidden one comes
            // back wherever it is tapped.
            Some(Outcome::Tap(app) | Outcome::Badge(app))
                if badge || layout.hidden.contains(&app) =>
            {
                if let Some(arranging) = &mut home.arranging
                    && !home.bar.again
                {
                    arranging.change(|l| arrange::toggle(l, &ids, &app));
                    home.bar.tap_changed(ui.input(|i| i.time));
                }
            }
            Some(Outcome::Pick(_)) if !editing => {
                home.arranging = Some(Arranging::new(layout.clone(), now_ms));
            }
            Some(Outcome::Page(by)) => {
                let to = home.page as i32 + by;
                home.page = to.clamp(0, pages as i32 - 1) as usize;
            }
            Some(Outcome::Drop(app, centre)) => {
                let slot = home.bar.slot(at).filter(|_| grabbed || ids.contains(&app));
                let there = |app: &AppId| pins::is_there(&self.state.apps, app);
                let index = home.page * per_page + g.nearest(centre);
                if let Some(arranging) = &mut home.arranging {
                    arranging.change(|l| match slot {
                        Some(slot) => pins::drop_on(l, &app, slot, there),
                        None if grabbed => pins::take_off(l, &app),
                        None if beside(centre, &g) => {
                            l.hidden.retain(|h| *h != app);
                            l.move_to(&ids, &app, index);
                        }
                        None => {}
                    });
                }
            }
            _ => {}
        }
        if let Some(arranging) = &home.arranging {
            layout = arranging.layout.clone();
        }
        // While an icon is in the hand, the others make room where it would go.
        // One that is over the side bar, or comes from there, leaves the grid alone.
        let held = home.gestures.drag.clone();
        let on_bar = held.is_some() && home.bar.slot(at).is_some();
        let from_grid = held.as_ref().filter(|_| !grabbed && !on_bar);
        if let Some(drag) = from_grid
            && beside(drag.centre, &g)
        {
            layout.hidden.retain(|h| *h != drag.app);
            let index = home.page * per_page + g.nearest(drag.centre);
            layout.move_to(&ids, &drag.app, index);
        }
        shown = entries(&layout);

        home.move_page(g.grid.width().max(1.0), pages, l, &mut self.motion);
        if home.gestures.active() {
            // A finger that rests picks an icon up, or turns the page at the edge.
            ui.ctx().request_repaint_after(GESTURE_WAIT);
        }

        let painter = ui.painter().with_clip_rect(
            Rect::from_x_y_ranges(g.grid.x_range(), l.screen().y_range()).intersect(ui.clip_rect()),
        );
        let icons = motion::mark(ui);
        let scrolled = (home.scroll * g.grid.width()).round();
        for (index, app) in shown.iter().enumerate() {
            let Some(tile) = tiles.iter().find(|t| t.id == *app) else {
                continue;
            };
            let (page, cell) = (index / per_page, index % per_page);
            let place = g.icon_rect(cell).center() + vec2(page as f32 * g.grid.width(), 0.0);
            let id = ui.scope_id().with(("home-icon", app));
            let (off, share) = self.motion.icon(app, place, editing);
            let centre = place - vec2(scrolled, 0.0);
            if from_grid.is_some_and(|d| d.app == *app)
                || (centre.x - g.grid.center().x).abs() > g.grid.width()
            {
                continue;
            }
            if covered(app, centre) {
                continue;
            }
            // What is in the hand is not pressed here: its copy stays as it is.
            let down = held.is_none() && !grabbed && home.gestures.pressed() == Some(app);
            let press = widgets::press_state(ui.ctx(), id, down, tapped.as_ref() == Some(app));
            let hidden = layout.hidden.contains(app);
            let entry = Entry {
                tile,
                centre,
                press,
                editing,
                hidden,
                news: self.news(app),
                card: assistant,
            };
            let mark = motion::mark(ui);
            paint_entry(&painter, &g, &entry, l, p);
            motion::shift(ui, mark, off, share);
        }
        if let Some(since) = home.turned {
            let share = self.motion.turned(since);
            motion::shift(ui, icons, Vec2::ZERO, share);
            home.turned = home.turned.filter(|_| share < 1.0);
        }

        // In the side bar the held icon has the size of the bar.
        let small = grabbed || on_bar;
        let bar_side = l.px(sizes::bar::APP_ICON);
        let full = if small { bar_side } else { g.icon };
        let share = self.motion.held(small, held.is_none() || grabbed);
        let side = egui::lerp(g.icon..=bar_side, share);
        if let Some(drag) = &held
            && let Some(tile) = tiles.iter().find(|t| t.id == drag.app)
        {
            let grip = drag.centre - at;
            let grip = if grabbed {
                grip
            } else {
                grip * (side / g.icon)
            };
            // Over everything, the side bar included.
            let top = ui.ctx().layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("held-icon"),
            ));
            let mark = motion::mark_on(&top);
            let rect = Rect::from_center_size(at + grip, vec2(full, full) * 1.08);
            paint_app(&top, &drag.app, tile.icon, rect, 0.92);
            if grabbed && !on_bar {
                paint_badge(&top, rect, IconKind::Minus, l, p);
            }
            // On its way it is stretched: a new picture for each size takes time.
            motion::scale(&top, mark, rect.center(), side / full);
        }

        if pages > 1 {
            draw_dots(home, ui, &g, pages, l, p, assistant);
        }
        if editing {
            let hint = match (&held, on_bar, grabbed) {
                (Some(_), true, _) => "Let go to put it here",
                (Some(_), false, true) => "Let go to take it off the bar",
                _ => "Drag apps, also to the side bar",
            };
            self.draw_arrange_bar(home, ui, (g.bar, hint), l, p, a);
        }
        self.motion.enter(ui, page);
    }

    fn draw_arrange_bar(
        &self,
        home: &mut HomeView,
        ui: &mut Ui,
        (bar, hint): (Rect, &str),
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        let painter = ui.painter().clone();
        let _ = hit(ui, bar, "arrange-bar");
        widgets::card(&painter, bar, p.surface);
        let w = l.px(200.0);
        // Both take taps over the whole height of the bar.
        let place = |n: f32| {
            Rect::from_min_size(
                pos2(bar.right() - (w + l.gap) * n, bar.top()),
                vec2(w, bar.height()),
            )
        };
        let inset = vec2(0.0, l.px(size::ARRANGE_INSET));
        let text_x = bar.left() + l.gap * 2.0;
        let text_size = l.text(sizes::CONTROL);
        let room = place(2.0).left() - l.gap - text_x;
        widgets::text(
            &painter,
            pos2(text_x, bar.center().y),
            Align2::LEFT_CENTER,
            &widgets::fit_text(&painter, hint, text_size, room),
            text_size,
            p.text,
        );
        let can_undo = home.arranging.as_ref().is_some_and(Arranging::can_undo);
        let (at, look) = (place(2.0), Look::Normal);
        let undo = at.shrink2(inset);
        if widgets::pill_in(ui, undo, at, "Undo", None, look, can_undo, p, text_size)
            && let Some(arranging) = &mut home.arranging
        {
            arranging.undo();
        }
        let (at, look) = (place(1.0), Look::Primary);
        let done = at.shrink2(inset);
        if widgets::pill_in(ui, done, at, "Done", None, look, true, p, text_size) {
            a.push(UiAction::Home);
        }
    }

    /// The picture between a tap on an app and the app itself, in the colour of the
    /// app: always a dark one, like the strip beside it. It says what is opening when
    /// that takes long. Until it is there our screen shows, and takes no taps.
    pub(crate) fn draw_opening(&self, ui: &mut Ui, l: &Layout, a: &mut Vec<UiAction>, now_ms: u64) {
        let Some(opening) = &self.opening else { return };
        let area = l.beside_dock();
        let _ = hit(ui, area, "opening");
        let share = opening.share(self.motion.now());
        if share <= 0.0 {
            return;
        }
        let (p, painter) = (&Palette::DARK, ui.painter().clone());
        let mark = motion::mark(ui);
        painter.rect_filled(area, 0.0, opening_ground(&painter, &opening.app));
        let side = l.px(size::ICON);
        let icon = Rect::from_center_size(area.center(), vec2(side, side));
        let tiles = tiles::launcher_tiles(&self.state.apps);
        let tile = tiles.iter().find(|tile| tile.id == opening.app);
        let kind = tile.map_or(IconKind::App, |tile| tile.icon);
        paint_app(&painter, &opening.app, kind, icon, 1.0);
        motion::shift(ui, mark, Vec2::ZERO, share);
        let age = now_ms.saturating_sub(opening.since);
        if age < OPENING_LABEL_MS || opening.there.is_some() {
            return;
        }
        let title = tile.map(|tile| tile.title.as_str());
        let slow = age >= OPENING_SLOW_MS;
        let text = if slow {
            format!("{} is taking longer than usual", title.unwrap_or("The app"))
        } else {
            format!("Opening {}", title.unwrap_or("the app"))
        };
        let text_size = l.text(sizes::HEADING);
        let room = area.width() - l.px(80.0);
        widgets::text(
            &painter,
            pos2(area.center().x, icon.bottom() + l.px(70.0)),
            Align2::CENTER_CENTER,
            &widgets::fit_text(&painter, &text, text_size, room),
            text_size,
            p.text,
        );
        if slow {
            let each = vec2(l.px(260.0), l.touch(sizes::MAIN_TOUCH));
            let aside = vec2((each.x + l.px(sizes::TOUCH_GAP)) / 2.0, 0.0);
            let middle = pos2(area.center().x, icon.bottom() + l.px(180.0));
            let size = l.text(sizes::CONTROL);
            let again = Rect::from_center_size(middle - aside, each);
            if widgets::pill(ui, again, "Try again", None, Look::Primary, p, size) {
                a.push(UiAction::OpenApp(opening.app.clone()));
            }
            let home = Rect::from_center_size(middle + aside, each);
            if widgets::pill(ui, home, "Home", None, Look::Normal, p, size) {
                a.push(UiAction::Home);
            }
        }
    }
}

/// The ground of the picture of an app that opens.
fn opening_ground(painter: &Painter, app: &AppId) -> Color32 {
    let own = crate::app_icons::get(painter.ctx(), app);
    let tile = own.map_or(theme::app_colours(app).0, |own| own.edge);
    tile.lerp_to_gamma(Palette::DARK.background, OPENING_DARK)
}

/// A card lies on `r`.
fn covers(card: Option<Rect>, r: Rect) -> bool {
    card.is_some_and(|card| card.intersects(r))
}

/// `true` for a point over the grid rather than the side bar.
fn beside(at: Pos2, g: &HomeGeometry) -> bool {
    g.grid.x_range().contains(at.x)
}

/// An icon as it looks now.
struct Entry<'a> {
    tile: &'a Tile,
    centre: Pos2,
    press: Press,
    editing: bool,
    hidden: bool,
    news: u32,
    /// The card of the assistant: a name below it is not drawn.
    card: Option<Rect>,
}

fn paint_entry(painter: &Painter, g: &HomeGeometry, entry: &Entry<'_>, l: &Layout, p: &Palette) {
    let (tile, centre) = (entry.tile, entry.centre);
    let rect = Rect::from_center_size(centre, vec2(g.icon, g.icon));
    let rect = entry.press.shrink(rect);
    let opacity = if !tile.available || entry.hidden {
        0.45
    } else {
        1.0
    };
    paint_app(painter, &tile.id, tile.icon, rect, opacity);
    entry.press.paint_app(painter, &tile.id, rect);
    if entry.editing {
        let line = Stroke::new(2.0, p.text.gamma_multiply(0.6));
        icons::paint_tile_line(painter, rect.expand(4.0), line);
        if entry.hidden {
            paint_badge(painter, rect, IconKind::Plus, l, p);
        } else if HomeLayout::can_hide(&tile.id) {
            paint_badge(painter, rect, IconKind::Minus, l, p);
        }
    } else if entry.news > 0 {
        paint_news(painter, rect, entry.news, l, p);
    }
    let (title, pill) = name_pill(painter, g, l, &tile.title, centre);
    if covers(entry.card, pill) {
        return;
    }
    painter.rect_filled(pill, l.px(size::NAME_RADIUS), p.name_pill);
    let (middle, text_size) = (Align2::CENTER_CENTER, l.text(sizes::SMALL_TEXT));
    widgets::text(painter, pill.center(), middle, &title, text_size, p.text);
}

/// The name of an icon as it fits below it, and its ground.
fn name_pill(
    painter: &Painter,
    g: &HomeGeometry,
    l: &Layout,
    title: &str,
    centre: Pos2,
) -> (String, Rect) {
    let text_size = l.text(sizes::SMALL_TEXT);
    let padding = l.px(size::NAME_PADDING);
    let title = widgets::fit_text(painter, title, text_size, g.name_width - padding * 2.0);
    let width = widgets::width_of(painter, &title, text_size) + padding * 2.0;
    let pill = Rect::from_center_size(
        centre + vec2(0.0, l.px(size::NAME_BELOW)),
        vec2(width, l.px(size::NAME_HEIGHT)),
    );
    (title, pill)
}

/// The dots of the pages. A tap left or right of their middle turns the page.
fn draw_dots(
    home: &mut HomeView,
    ui: &mut Ui,
    g: &HomeGeometry,
    pages: usize,
    l: &Layout,
    p: &Palette,
    card: Option<Rect>,
) {
    let pitch = l.px(size::DOT_PITCH);
    let half = (pitch * pages as f32 / 2.0)
        .max(l.px(180.0))
        .min(g.dots.width() / 2.0);
    let strip = |from: f32, to: f32| {
        Rect::from_x_y_ranges(g.dots_c.x + from..=g.dots_c.x + to, g.dots.y_range())
    };
    if hit(ui, strip(-half, 0.0), "page-before").clicked() {
        home.page = home.page.saturating_sub(1);
    }
    if hit(ui, strip(0.0, half), "page-after").clicked() {
        home.page = (home.page + 1).min(pages - 1);
    }
    let left = g.dots_c.x - pitch * (pages as f32 - 1.0) / 2.0;
    for page in 0..pages {
        let colour = if page == home.page {
            p.text
        } else {
            p.text.gamma_multiply(0.45)
        };
        let centre = pos2(left + pitch * page as f32, g.dots_c.y);
        let radius = l.px(size::DOT) / 2.0;
        if covers(
            card,
            Rect::from_center_size(centre, vec2(radius, radius) * 2.0),
        ) {
            continue;
        }
        ui.painter().circle_filled(centre, radius, colour);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::testing::demo;
    use carlink_core::ShellCommand;
    use egui::Event;

    /// One frame of the dock and the launcher, with the finger at `at`.
    fn frame(app: &mut ShellApp, ctx: &egui::Context, l: &Layout, ms: u64, at: Pos2, down: bool) {
        let events = vec![Event::PointerMoved(at), button(at, down)];
        play(app, ctx, l, ms, events);
    }

    fn button(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// One frame with these events. The screen is drawn while it is ours.
    fn play(app: &mut ShellApp, ctx: &egui::Context, l: &Layout, ms: u64, events: Vec<Event>) {
        let mut actions = Vec::new();
        let input = egui::RawInput {
            screen_rect: Some(l.screen()),
            time: Some(ms as f64 / 1000.0),
            events,
            ..egui::RawInput::default()
        };
        let mut full = ctx.run_ui(input, |ui| {
            let mut dock = ui.new_child(egui::UiBuilder::new().max_rect(l.dock_rect()));
            app.draw_dock(&mut dock, l, &Palette::DARK, &mut actions);
            if app.centre_is_ours() {
                app.draw_screen(ui, l, &Palette::DARK, &mut actions, ms);
            }
        });
        full.textures_delta.clear();
        for action in actions {
            app.apply(action);
        }
    }

    fn launched(app: &ShellApp) -> bool {
        let launch = |c: &ShellCommand| matches!(c, ShellCommand::Launch { .. });
        app.sent.iter().any(launch)
    }

    /// The demo after its first frame, and the middle of the Waze icon.
    fn at_home() -> (ShellApp, egui::Context, Layout, Pos2) {
        let mut app = demo();
        let ctx = egui::Context::default();
        let l = app.layout(1920, 720);
        app.apply_tap_options(&ctx, &l);
        let waze = l.home().icon_rect(1).center();
        play(&mut app, &ctx, &l, 0, vec![Event::PointerMoved(waze)]);
        (app, ctx, l, waze)
    }

    #[test]
    fn a_press_that_lost_its_screen_opens_nothing_later() {
        let (mut app, ctx, l, waze) = at_home();
        play(&mut app, &ctx, &l, 50, vec![button(waze, true)]);
        // Another app comes to the front before the finger is lifted.
        app.state.foreground = Some(AppId::GoogleMaps);
        app.pump(100);
        play(&mut app, &ctx, &l, 100, vec![]);
        play(&mut app, &ctx, &l, 150, vec![button(waze, false)]);
        app.state.foreground = None;
        for ms in [5_000, 5_050] {
            app.pump(ms);
            play(&mut app, &ctx, &l, ms, vec![]);
        }
        assert!(!launched(&app));
    }

    #[test]
    fn a_call_that_rings_takes_the_finger_off_the_icons() {
        for hold in [false, true] {
            let (mut app, ctx, l, waze) = at_home();
            play(&mut app, &ctx, &l, 50, vec![button(waze, true)]);
            if hold {
                play(&mut app, &ctx, &l, 700, vec![]);
                assert!(app.home.arranging.is_some());
            }
            app.state.call.status = carlink_core::CallStatus::Incoming;
            for ms in [750, 1_500] {
                app.pump(ms);
                play(&mut app, &ctx, &l, ms, vec![]);
                assert!(app.home.arranging.is_none() && app.home.gestures.drag.is_none());
            }
            app.pump(1_600);
            play(&mut app, &ctx, &l, 1_600, vec![button(waze, false)]);
            assert!(!launched(&app));
            // Below the card the icons still work.
            let settings = l.home().icon_rect(7).center();
            app.pump(1_700);
            play(&mut app, &ctx, &l, 1_700, vec![button(settings, true)]);
            app.pump(1_800);
            play(&mut app, &ctx, &l, 1_800, vec![button(settings, false)]);
            assert_eq!(app.stack.current(), Screen::Settings);
        }
    }

    #[test]
    fn a_tap_between_two_frames_opens_the_app() {
        let (mut app, ctx, l, waze) = at_home();
        let tap = vec![button(waze, true), button(waze, false), Event::PointerGone];
        play(&mut app, &ctx, &l, 50, tap);
        assert!(launched(&app));
    }

    #[test]
    fn an_icon_stays_in_a_hand_that_rests() {
        let (mut app, ctx, l, waze) = at_home();
        let touch = |phase, pos| Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(0),
            phase,
            pos,
            force: None,
        };
        let down = vec![touch(egui::TouchPhase::Start, waze), button(waze, true)];
        play(&mut app, &ctx, &l, 100, down);
        for ms in (200..8_000).step_by(100) {
            play(&mut app, &ctx, &l, ms, vec![]);
        }
        assert!(app.home.gestures.drag.is_some(), "still held after 8 s");
        let first = l.home().icon_rect(0).center();
        let up = vec![
            Event::PointerMoved(first),
            touch(egui::TouchPhase::End, first),
            button(first, false),
            Event::PointerGone,
        ];
        play(&mut app, &ctx, &l, 8_000, up);
        assert!(app.home.gestures.drag.is_none());
        app.apply(UiAction::Home);
        let order = saved_home(&app).map(|home| home.order);
        assert_eq!(order.as_ref().and_then(|o| o.first()), Some(&AppId::Waze));
    }

    #[test]
    fn a_hidden_app_comes_back_wherever_it_is_tapped() {
        let (mut app, ctx, l, _) = at_home();
        let mut arranging = Arranging::new(HomeLayout::default(), 0);
        arranging.change(|l| l.hidden.push(AppId::Waze));
        app.home.arranging = Some(arranging);
        // The hidden app is the last of eight.
        let at = l.home().icon_rect(7).center();
        play(&mut app, &ctx, &l, 50, vec![]);
        play(&mut app, &ctx, &l, 100, vec![button(at, true)]);
        play(&mut app, &ctx, &l, 150, vec![button(at, false)]);
        let hidden = app.home.arranging.as_ref().map(|a| a.layout.hidden.len());
        assert_eq!(hidden, Some(0));
        assert!(!launched(&app));
    }

    #[test]
    fn arranging_waits_for_a_daemon_that_is_away() {
        use crate::state::ShellInput;
        let mut app = demo();
        let mut arranging = Arranging::new(HomeLayout::default(), 0);
        arranging.change(|l| l.pins.clear());
        app.home.arranging = Some(arranging);
        app.state.apply(ShellInput::Disconnected("eof".into()), 0);
        app.pump(arrange::IDLE_MS * 2);
        assert!(app.home.arranging.is_some());
        assert_eq!(saved_home(&app), None, "it would be lost");
        app.state.apply(ShellInput::Connected, 0);
        let hello = carlink_core::ShellEvent::Hello { version: 1 };
        app.state.apply(ShellInput::Event(Box::new(hello)), 0);
        app.pump(arrange::IDLE_MS * 3);
        assert_eq!(saved_home(&app).map(|h| h.pins.len()), Some(0));
    }

    fn saved_home(app: &ShellApp) -> Option<HomeLayout> {
        app.sent.iter().rev().find_map(|c| match c {
            ShellCommand::SetSetting { key, value } if key == "shell.home" => {
                serde_json::from_value(value.clone()).ok()
            }
            _ => None,
        })
    }

    #[test]
    fn a_tap_opens_and_a_hold_arranges() {
        let mut app = demo();
        let ctx = egui::Context::default();
        let l = app.layout(1920, 720);
        let g = l.home();
        let waze = g.icon_rect(1).center();
        frame(&mut app, &ctx, &l, 0, waze, false);
        frame(&mut app, &ctx, &l, 50, waze, true);
        frame(&mut app, &ctx, &l, 150, waze, false);
        assert!(
            app.sent
                .contains(&ShellCommand::Launch { app: AppId::Waze })
        );
        assert_eq!(app.opening.as_ref().map(|o| &o.app), Some(&AppId::Waze));
        app.apply(UiAction::Home);
        assert_eq!(app.opening, None);

        // Hold Waze, carry it to the first place, then to the lowest pin.
        let launches = app.sent.len();
        frame(&mut app, &ctx, &l, 1_000, waze, true);
        frame(&mut app, &ctx, &l, 1_600, waze, true);
        assert!(app.home.arranging.is_some());
        let first = g.icon_rect(0).center();
        frame(&mut app, &ctx, &l, 1_700, first, true);
        frame(&mut app, &ctx, &l, 1_800, first, false);
        let g = l.home();
        let waze = g.icon_rect(0).center();
        frame(&mut app, &ctx, &l, 1_900, waze, true);
        frame(&mut app, &ctx, &l, 2_500, waze, true);
        let pin = app.home.bar.slots[0].center();
        frame(&mut app, &ctx, &l, 2_600, pin, true);
        frame(&mut app, &ctx, &l, 2_700, pin, false);
        // YouTube's badge hides it.
        let badge = g.icon_rect(4).left_top();
        frame(&mut app, &ctx, &l, 2_800, badge, true);
        frame(&mut app, &ctx, &l, 2_900, badge, false);
        app.apply(UiAction::Home);
        assert!(app.home.arranging.is_none());
        let home = saved_home(&app).expect("saved");
        assert_eq!(home.order.first(), Some(&AppId::Waze));
        assert_eq!(home.pins.first(), Some(&AppId::Waze));
        assert_eq!(home.hidden, [AppId::YouTube]);
        assert_eq!(app.look().home, home, "shown before the daemon answers");
        assert!(
            !app.sent[launches..]
                .iter()
                .any(|c| matches!(c, ShellCommand::Launch { .. })),
            "arranging opens nothing"
        );
    }

    #[test]
    fn arranging_ends_by_itself_and_for_a_call() {
        let mut app = demo();
        app.home.arranging = Some(Arranging::new(HomeLayout::default(), 0));
        app.pump(arrange::IDLE_MS - 1);
        assert!(app.home.arranging.is_some());
        app.pump(arrange::IDLE_MS);
        assert!(app.home.arranging.is_none());
        assert_eq!(saved_home(&app), None, "nothing changed");

        let mut arranging = Arranging::new(HomeLayout::default(), arrange::IDLE_MS);
        arranging.change(|l| l.pins.clear());
        app.home.arranging = Some(arranging);
        app.state.call.status = carlink_core::CallStatus::Incoming;
        app.pump(arrange::IDLE_MS);
        assert!(app.home.arranging.is_none());
        assert_eq!(saved_home(&app).map(|h| h.pins.len()), Some(0));
    }
}
