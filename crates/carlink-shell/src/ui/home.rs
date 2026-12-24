//! The launcher: pages of app icons over the moving landscape, the cards beside
//! them on a wide screen, and arranging.

use egui::{Align2, Color32, CornerRadius, Painter, Pos2, Rect, Sense, Stroke, Ui, pos2, vec2};

use carlink_core::ipc::{MusicCommand, VideoCommand};
use carlink_core::{AppId, HomeLayout, MediaSource, ShellCommand, ToastLevel};

use crate::app::{ShellApp, UiAction};
use crate::arrange::{self, Arranging, Finger, Gestures, Outcome, Under};
use crate::background::Ridgeline;
use crate::format;
use crate::icons::{self, IconKind};
use crate::layout::{HOME_CELLS, HomeGeometry, Layout};
use crate::power::Power;
use crate::screen::Screen;
use crate::theme::{self, Palette};
use crate::tiles::{self, Tile};
use crate::ui::widgets::{self, Look, hit};

/// How fast a page settles after a swipe, ms.
const SETTLE_MS: f32 = 70.0;
/// Icons moving aside, s.
const REORDER_S: f32 = 0.18;
/// An app that is not there after this long gets its name on the screen, ms.
const OPENING_LABEL_MS: u64 = 400;
/// Growing from the icon, ms.
const OPENING_GROW_MS: u64 = 240;
/// After this long the user is offered a way out, ms.
const OPENING_SLOW_MS: u64 = 10_000;

/// What the launcher remembers between frames.
#[derive(Debug, Default)]
pub struct HomeView {
    gestures: Gestures,
    /// Set while apps are being arranged.
    pub(crate) arranging: Option<Arranging>,
    pub(super) page: usize,
    /// The page shown, with the part of a swipe.
    pub(super) scroll: f32,
    last_ms: u64,
    ridge: Ridgeline,
    power: Power,
    /// The dock's places for pinned apps, as drawn last.
    pub(crate) pin_slots: Vec<Rect>,
    /// The landscape moved in the last frame.
    pub(crate) drifting: bool,
}

impl HomeView {
    /// Forgets a finger on the icons: lifting it opens and drops nothing.
    pub(crate) fn let_go(&mut self) {
        self.gestures.cancel();
    }
}

/// An external app that was started and is not in front yet.
#[derive(Debug, Clone, PartialEq)]
pub struct Opening {
    /// The app.
    pub app: AppId,
    /// Its icon, from which it grows.
    pub from: Option<Rect>,
    /// When it was tapped, ms.
    pub since: u64,
    /// The screen it was started from.
    pub screen: Screen,
    /// `ShellState::launch_failures` at that time.
    pub failures: u64,
}

/// Draws an app's icon: its own one, or its glyph on a rounded square in the
/// app's colour.
pub(crate) fn paint_app(
    painter: &Painter,
    app: &AppId,
    icon: IconKind,
    rect: Rect,
    opacity: f32,
    p: &Palette,
) {
    let (tile, glyph) = theme::app_colours(app);
    let side = rect.width();
    let radius = CornerRadius::same((side * 0.237).clamp(4.0, 90.0) as u8);
    let own = crate::app_icons::get(painter.ctx(), app);
    let tile = own.as_ref().map_or(tile, |own| own.edge);
    painter.rect_filled(rect, radius, tile.gamma_multiply(opacity));
    if tile == Color32::WHITE {
        let edge = Stroke::new(1.0, p.surface_hi.gamma_multiply(opacity));
        painter.rect_stroke(rect, radius, edge, egui::StrokeKind::Inside);
    }
    if let Some(own) = own {
        let whole = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        let white = Color32::WHITE.gamma_multiply(opacity);
        painter.image(own.picture.id(), rect, whole, white);
        return;
    }
    let inner = Rect::from_center_size(rect.center(), vec2(side, side) * 0.74);
    if *app == AppId::GoogleMaps {
        icons::paint_colour_map(painter, inner, opacity);
    } else {
        icons::paint(painter, icon, inner, glyph.gamma_multiply(opacity));
    }
}

/// The badge at the top left corner of an icon.
pub(crate) fn paint_badge(painter: &Painter, icon: Rect, kind: IconKind, l: &Layout, p: &Palette) {
    let centre = icon.left_top() + vec2(1.0, 1.0) * (l.touch_px * 0.05);
    let radius = l.touch_px * 0.2;
    painter.circle(centre, radius, p.surface_hi, Stroke::new(2.0, p.surface));
    icons::paint(
        painter,
        kind,
        Rect::from_center_size(centre, vec2(radius, radius) * 1.5),
        p.text,
    );
}

/// The part of the screen beside the dock, up to its edges.
fn beside_dock(l: &Layout) -> Rect {
    let mut rect = l.screen();
    rect.min.x += l.dock_w;
    rect
}

impl ShellApp {
    /// The icons, their pages and the landscape behind them.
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
        let pages = shown.len().div_ceil(HOME_CELLS).max(1);
        home.page = home.page.min(pages - 1);
        let g = l.home(l.content_rect(), editing, pages);

        // The landscape. A still picture where movement is not wanted.
        home.drifting =
            look.moving_background && !look.reduce_motion && !home.power.strained(now_ms);
        home.ridge.paint(
            ui.painter(),
            beside_dock(l),
            g.grid.center().x,
            p,
            now_ms,
            home.drifting,
        );

        // The finger.
        let response = ui.interact(
            g.grid,
            ui.scope_id().with("home-grid"),
            Sense::click_and_drag(),
        );
        let (at, touching) = ui.input(|i| {
            let touching = i.pointer.primary_down() && i.pointer.has_pointer();
            (i.pointer.interact_pos().unwrap_or(Pos2::ZERO), touching)
        });
        // egui lets go of a finger that rests too long for a click; here it still
        // holds the icon.
        let down = response.is_pointer_button_down_on() || (home.gestures.active() && touching);
        let margin = l.touch_px * 0.5;
        let edge = if at.x >= g.grid.left() && at.x < g.grid.left() + margin {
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
            let along = at.x - g.grid.left() + scrolled;
            let page = (along / g.grid.width().max(1.0)).floor();
            let shift = vec2(page * g.grid.width() - scrolled, 0.0);
            let index = g.cells.iter().position(|c| c.contains(at - shift))?;
            let app = shown.get(page.max(0.0) as usize * HOME_CELLS + index)?;
            let icon = g.icon_rect(index).translate(shift);
            let corner = Rect::from_center_size(icon.left_top(), vec2(l.touch_px, l.touch_px));
            Some(Under {
                app: app.clone(),
                badge: editing && HomeLayout::can_hide(app) && corner.contains(at),
                centre: icon.center(),
            })
        };
        if !down && !home.gestures.active() && response.clicked() {
            // The whole tap fell between two frames.
            let touch = Finger {
                down: true,
                ..finger
            };
            home.gestures.frame(touch, now_ms, editing, under);
        }
        let outcome = home.gestures.frame(finger, now_ms, editing, under);
        if let Some(arranging) = &mut home.arranging
            && ui.input(|i| i.pointer.any_down())
        {
            arranging.touched_ms = now_ms;
        }
        match outcome {
            Some(Outcome::Tap(app)) if !editing => {
                if let Some(tile) = tiles.iter().find(|t| t.id == app) {
                    if tile.available {
                        let cell = shown.iter().position(|s| *s == app).unwrap_or(0) % HOME_CELLS;
                        a.push(UiAction::OpenApp {
                            app,
                            from: Some(g.icon_rect(cell)),
                        });
                    } else {
                        let text = format!("{} isn't available yet", tile.title);
                        self.state.push_toast(ToastLevel::Info, text, now_ms);
                    }
                }
            }
            // A hidden app comes back wherever it is tapped.
            Some(Outcome::Tap(app)) if layout.hidden.contains(&app) => {
                if let Some(arranging) = &mut home.arranging {
                    arranging.change(|l| arrange::toggle(l, &ids, &app));
                }
            }
            Some(Outcome::Badge(app)) => {
                if let Some(arranging) = &mut home.arranging {
                    arranging.change(|l| arrange::toggle(l, &ids, &app));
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
                let slot = home.pin_slots.iter().position(|s| s.contains(centre));
                let index = home.page * HOME_CELLS + g.nearest(centre);
                if let Some(arranging) = &mut home.arranging {
                    arranging.change(|l| match slot {
                        Some(slot) => arrange::pin(l, &app, slot),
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
        let held = home.gestures.drag.clone();
        if let Some(drag) = &held
            && beside(drag.centre, &g)
        {
            layout.hidden.retain(|h| *h != drag.app);
            let index = home.page * HOME_CELLS + g.nearest(drag.centre);
            layout.move_to(&ids, &drag.app, index);
        }
        shown = entries(&layout);

        // The page follows the finger, and settles when it is let go.
        let dt = now_ms.saturating_sub(home.last_ms) as f32;
        home.last_ms = now_ms;
        let swiped = home.gestures.swiped() / g.grid.width().max(1.0);
        if swiped != 0.0 {
            // No page there: the grid gives way a little and comes back.
            let wanted = home.page as f32 - swiped;
            let kept = wanted.clamp(0.0, pages as f32 - 1.0);
            home.scroll = kept + (wanted - kept) * 0.25;
        } else {
            let left = home.page as f32 - home.scroll;
            if look.reduce_motion || left.abs() < 0.002 {
                home.scroll = home.page as f32;
            } else {
                home.scroll += left * (1.0 - (-dt.min(100.0) / SETTLE_MS).exp());
                ui.ctx().request_repaint();
            }
        }
        if home.gestures.active() {
            ui.ctx().request_repaint();
        }

        let painter = ui.painter().with_clip_rect(
            Rect::from_x_y_ranges(g.grid.x_range(), l.screen().y_range()).intersect(ui.clip_rect()),
        );
        let slide_s = if editing && !look.reduce_motion {
            REORDER_S
        } else {
            0.0
        };
        for (index, app) in shown.iter().enumerate() {
            let Some(tile) = tiles.iter().find(|t| t.id == *app) else {
                continue;
            };
            let (page, cell) = (index / HOME_CELLS, index % HOME_CELLS);
            let place = g.icon_rect(cell).center() + vec2(page as f32 * g.grid.width(), 0.0);
            let id = ui.scope_id().with(("home-icon", app));
            let slide =
                |axis: &str, to: f32| ui.ctx().animate_value_with_time(id.with(axis), to, slide_s);
            let centre = pos2(
                slide("x", place.x) - home.scroll * g.grid.width(),
                slide("y", place.y),
            );
            if held.as_ref().is_some_and(|d| d.app == *app)
                || (centre.x - g.grid.center().x).abs() > g.grid.width()
            {
                continue;
            }
            let pressed = home.gestures.pressed() == Some(app);
            let hidden = layout.hidden.contains(app);
            paint_entry(&painter, &g, tile, centre, pressed, editing, hidden, l, p);
        }

        if let Some(drag) = &held
            && let Some(tile) = tiles.iter().find(|t| t.id == drag.app)
        {
            let size = vec2(g.icon, g.icon) * 1.08;
            let rect = Rect::from_center_size(drag.centre, size);
            // Over everything, the dock included.
            let top = ui.ctx().layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("held-icon"),
            ));
            paint_app(&top, &drag.app, tile.icon, rect, 0.92, p);
        }

        if pages > 1 {
            draw_dots(home, ui, &g, pages, l, p);
        }
        if editing {
            self.draw_arrange_bar(home, ui, g.bar, l, p, a);
        }
        if let Some(side) = g.side {
            let playing = self.state.now_playing.as_ref();
            let url = playing.and_then(|t| t.image_url.clone());
            let cover = url.and_then(|url| self.covers.get(&url, now_ms));
            self.draw_side(ui, side, l, p, a, cover.as_ref());
        }
    }

    fn draw_arrange_bar(
        &self,
        home: &mut HomeView,
        ui: &mut Ui,
        bar: Rect,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        let painter = ui.painter().clone();
        let _ = hit(ui, bar, "arrange-bar");
        widgets::card(&painter, bar, p.surface);
        let w = l.touch_px * 1.9;
        let place = |n: f32| {
            Rect::from_min_size(
                pos2(bar.right() - (w + l.gap) * n, bar.top()),
                vec2(w, bar.height()),
            )
        };
        let text_x = bar.left() + l.gap * 2.0;
        let text = "Drag apps to arrange";
        let room = place(2.0).left() - l.gap - text_x;
        widgets::text(
            &painter,
            pos2(text_x, bar.center().y),
            Align2::LEFT_CENTER,
            text,
            widgets::fit_size(&painter, text, l.body_text, room),
            p.text,
        );
        let size = l.body_text;
        let can_undo = home.arranging.as_ref().is_some_and(Arranging::can_undo);
        if widgets::button(
            ui,
            place(2.0),
            "Undo",
            None,
            Look::Normal,
            can_undo,
            p,
            size,
        ) && let Some(arranging) = &mut home.arranging
        {
            arranging.undo();
        }
        if widgets::button(ui, place(1.0), "Done", None, Look::Primary, true, p, size) {
            a.push(UiAction::Home);
        }
    }

    /// Guidance, what is playing and the range, each only when there is something
    /// to say.
    fn draw_side(
        &self,
        ui: &mut Ui,
        side: Rect,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        cover: Option<&crate::covers::Cover>,
    ) {
        let navigating = self.state.nav.navigating;
        let playing = self.state.now_playing.as_ref();
        let imperial = self.imperial();
        let vehicle = &self.state.vehicle;
        let mut car: Vec<(IconKind, &str, String)> = Vec::new();
        if let Some(range) = &vehicle.range_km {
            let text = format::range(range.value, imperial);
            car.push((IconKind::Gauge, "Range", text));
        }
        if let Some(fuel) = &vehicle.fuel_level_pct {
            car.push((IconKind::Fuel, "Fuel", format::percent(fuel.value)));
        }
        if let Some(temp) = &vehicle.outside_temp_c {
            let text = format::temperature(temp.value, imperial);
            car.push((IconKind::Thermometer, "Outside", text));
        }
        let count =
            usize::from(navigating) + usize::from(playing.is_some()) + usize::from(!car.is_empty());
        if count == 0 {
            return;
        }
        let height = ((side.height() - l.gap * 2.0) / 3.0).min(l.touch_px * 2.6);
        let total = height * count as f32 + l.gap * (count as f32 - 1.0);
        let mut top = side.center().y - total / 2.0;
        let mut next = || {
            let card = Rect::from_min_size(pos2(side.left(), top), vec2(side.width(), height));
            top += height + l.gap;
            card
        };
        let painter = ui.painter().clone();
        let pad = l.gap * 2.0;
        let button = vec2(l.touch_px, l.touch_px);
        let lines = |card: Rect, app: Option<AppId>, title: &str, below: &str| {
            // Whose card it is, at a glance.
            let mut left = card.left() + pad;
            if let Some(app) = app {
                let side = l.touch_px * 0.8;
                let at = pos2(left, card.top() + l.touch_px * 0.22);
                let icon = Rect::from_min_size(at, vec2(side, side));
                paint_app(&painter, &app, tiles::icon_for(&app), icon, 1.0, p);
                left = icon.right() + pad * 0.75;
            }
            let room = card.right() - pad - left;
            for (dy, text, size, colour) in [
                (0.38, title, l.body_text, p.text),
                (0.86, below, l.body_text * 0.86, p.text_dim),
            ] {
                let at = pos2(left, card.top() + l.touch_px * dy);
                let text = widgets::fit_text(&painter, text, size, room);
                widgets::text(&painter, at, Align2::LEFT_CENTER, &text, size, colour);
            }
        };

        if navigating {
            let card = next();
            let open = hit(ui, card, "side-nav");
            widgets::card(&painter, card, p.surface);
            let app = self.state.nav.app;
            let to = self.state.nav.destination.as_ref();
            lines(
                card,
                app.map(AppId::from_nav_app),
                to.map_or("On your way", |d| d.label.as_str()),
                app.map_or("Navigating", |a| a.display_name()),
            );
            let stop = Rect::from_min_max(
                card.right_bottom() - vec2(l.touch_px * 2.0 + l.gap, l.touch_px + l.gap),
                card.right_bottom() - vec2(l.gap, l.gap),
            );
            if widgets::button(ui, stop, "Stop", None, Look::Normal, true, p, l.body_text) {
                a.push(UiAction::Send(ShellCommand::CancelNavigation));
            } else if open.clicked()
                && let Some(app) = app
            {
                a.push(UiAction::OpenApp {
                    app: AppId::from_nav_app(app),
                    from: Some(card),
                });
            }
        }
        if let Some(track) = playing {
            let card = next();
            let open = hit(ui, card, "side-music");
            widgets::card(&painter, card, p.surface);
            let youtube = track.source == MediaSource::YouTube;
            let app = if youtube {
                AppId::YouTube
            } else {
                AppId::Spotify
            };
            let artist = track.artist.as_deref().unwrap_or("");
            let from_here = track.source != MediaSource::Phone;
            lines(card, from_here.then_some(app), &track.title, artist);
            if let Some(cover) = cover {
                let side = l.touch_px * 0.8;
                let at = pos2(card.left() + pad, card.top() + l.touch_px * 0.22);
                let place = Rect::from_min_size(at, vec2(side, side));
                crate::covers::paint(&painter, &cover.sharp, place, side * 0.12);
            }
            let command = |music: MusicCommand, video: VideoCommand| {
                UiAction::Send(if youtube {
                    ShellCommand::Video(video)
                } else {
                    ShellCommand::Music(music)
                })
            };
            let (icon, toggle) = if track.playing {
                (
                    IconKind::Pause,
                    command(MusicCommand::Pause, VideoCommand::Pause),
                )
            } else {
                (
                    IconKind::Play,
                    command(MusicCommand::Resume, VideoCommand::Resume),
                )
            };
            let buttons = [
                (
                    IconKind::Next,
                    command(MusicCommand::Next, VideoCommand::Next),
                ),
                (icon, toggle),
            ];
            let mut used = false;
            for (i, (icon, action)) in buttons.into_iter().enumerate() {
                let right = card.right() - l.gap - (button.x + l.gap) * i as f32;
                let rect = Rect::from_min_size(
                    pos2(right - button.x, card.bottom() - l.gap - button.y),
                    button,
                );
                if widgets::button(ui, rect, "", Some(icon), Look::Ghost, true, p, l.body_text) {
                    a.push(action);
                    used = true;
                }
            }
            if open.clicked() && !used {
                a.push(UiAction::OpenApp {
                    app: if youtube {
                        AppId::YouTube
                    } else {
                        AppId::Spotify
                    },
                    from: Some(card),
                });
            }
        }
        if !car.is_empty() {
            let card = next();
            widgets::card(&painter, card, p.surface);
            let pitch = card.height() / car.len() as f32;
            let icon = (l.touch_px * 0.4).min(pitch * 0.8);
            for (i, (kind, name, text)) in car.iter().enumerate() {
                let y = card.top() + pitch * (i as f32 + 0.5);
                let at = pos2(card.left() + pad + icon / 2.0, y);
                let rect = Rect::from_center_size(at, vec2(icon, icon));
                icons::paint(&painter, *kind, rect, p.text_dim);
                widgets::text(
                    &painter,
                    pos2(rect.right() + pad, y),
                    Align2::LEFT_CENTER,
                    name,
                    (l.body_text * 0.86).min(pitch * 0.8),
                    p.text_dim,
                );
                widgets::text(
                    &painter,
                    pos2(card.right() - pad, y),
                    Align2::RIGHT_CENTER,
                    text,
                    l.body_text.min(pitch * 0.8),
                    p.text,
                );
            }
        }
    }

    /// The picture between a tap on an app and the app itself: its colour grows
    /// from the icon, then says what is opening.
    pub(crate) fn draw_opening(
        &self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let Some(opening) = &self.opening else { return };
        let area = beside_dock(l);
        let _ = hit(ui, area, "opening");
        let age = now_ms.saturating_sub(opening.since);
        let t = if self.look().reduce_motion {
            1.0
        } else {
            let t = (age as f32 / OPENING_GROW_MS as f32).min(1.0);
            1.0 - (1.0 - t).powi(3)
        };
        if t < 1.0 {
            ui.ctx().request_repaint();
        }
        let from = opening.from.unwrap_or(area);
        let mix = |a: f32, b: f32| a + (b - a) * t;
        let rect = Rect::from_min_max(
            pos2(mix(from.left(), area.left()), mix(from.top(), area.top())),
            pos2(
                mix(from.right(), area.right()),
                mix(from.bottom(), area.bottom()),
            ),
        );
        let painter = ui.painter().clone();
        let radius = CornerRadius::same((l.touch_px * 0.32 * (1.0 - t)) as u8);
        painter.rect_filled(rect, radius, p.background);
        let side = l.touch_px * 1.35;
        let middle = rect.center() - vec2(0.0, l.touch_px * 0.7 * t);
        let icon = Rect::from_center_size(middle, vec2(side, side));
        let tiles = tiles::launcher_tiles(&self.state.apps);
        let tile = tiles.iter().find(|tile| tile.id == opening.app);
        let kind = tile.map_or(IconKind::App, |tile| tile.icon);
        paint_app(&painter, &opening.app, kind, icon, 1.0, p);
        if age < OPENING_LABEL_MS {
            return;
        }
        let title = tile.map_or("the app", |tile| tile.title.as_str());
        let slow = age >= OPENING_SLOW_MS;
        let text = if slow {
            format!("{title} is taking a while")
        } else {
            format!("Opening {title}")
        };
        widgets::text(
            &painter,
            pos2(rect.center().x, icon.bottom() + l.touch_px * 0.55),
            Align2::CENTER_CENTER,
            &text,
            l.title_text * 0.8,
            p.text,
        );
        if slow {
            let close = Rect::from_center_size(
                pos2(rect.center().x, icon.bottom() + l.touch_px * 1.6),
                vec2(l.touch_px * 2.6, l.touch_px),
            );
            if widgets::button(ui, close, "Close", None, Look::Normal, true, p, l.body_text) {
                a.push(UiAction::Home);
            }
        }
    }
}

/// `true` for a point over the grid rather than the dock or the cards.
fn beside(at: Pos2, g: &HomeGeometry) -> bool {
    g.grid.x_range().contains(at.x)
}

#[allow(clippy::too_many_arguments)]
fn paint_entry(
    painter: &Painter,
    g: &HomeGeometry,
    tile: &Tile,
    centre: Pos2,
    pressed: bool,
    editing: bool,
    hidden: bool,
    l: &Layout,
    p: &Palette,
) {
    let side = if pressed { g.icon * 0.94 } else { g.icon };
    let rect = Rect::from_center_size(centre, vec2(side, side));
    let opacity = if !tile.available || hidden {
        0.45
    } else if pressed {
        0.8
    } else {
        1.0
    };
    paint_app(painter, &tile.id, tile.icon, rect, opacity, p);
    if editing {
        let radius = CornerRadius::same((side * 0.25).clamp(4.0, 90.0) as u8);
        let line = Stroke::new(2.0, p.text.gamma_multiply(0.6));
        painter.rect_stroke(rect.expand(3.0), radius, line, egui::StrokeKind::Outside);
        if hidden {
            paint_badge(painter, rect, IconKind::Plus, l, p);
        } else if HomeLayout::can_hide(&tile.id) {
            paint_badge(painter, rect, IconKind::Minus, l, p);
        }
    }
    let size = (l.touch_px * 0.30).max(15.0);
    let y = centre.y + g.icon / 2.0 + l.touch_px * 0.25;
    let room = g.cells.first().map_or(g.icon, Rect::width) - l.gap;
    let title = widgets::truncate(&tile.title, 18);
    widgets::text(
        painter,
        pos2(centre.x, y),
        Align2::CENTER_CENTER,
        &title,
        widgets::fit_size(painter, &title, size, room),
        p.text,
    );
    if tile.running {
        let bar = Rect::from_center_size(
            pos2(centre.x, y + size * 0.8),
            vec2(l.touch_px * 0.3, (l.touch_px * 0.05).max(3.0)),
        );
        painter.rect_filled(bar, CornerRadius::same(2), p.accent);
    }
}

fn draw_dots(
    home: &mut HomeView,
    ui: &mut Ui,
    g: &HomeGeometry,
    pages: usize,
    l: &Layout,
    p: &Palette,
) {
    let pitch = l.touch_px;
    let left = g.dots.center().x - pitch * (pages as f32 - 1.0) / 2.0;
    for page in 0..pages {
        let centre = pos2(left + pitch * page as f32, g.dots.center().y);
        let rect = Rect::from_center_size(centre, vec2(pitch, g.dots.height()));
        if hit(ui, rect, ("home-dot", page)).clicked() {
            home.page = page;
        }
        let here = page == home.page;
        let radius = l.touch_px * if here { 0.11 } else { 0.08 };
        let colour = if here {
            p.text
        } else {
            p.text.gamma_multiply(0.45)
        };
        ui.painter().circle_filled(centre, radius, colour);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::testing::demo;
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
        let waze = l.home(l.content_rect(), false, 1).icon_rect(1).center();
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
            // Beside the card the icons still work.
            app.pump(1_700);
            play(&mut app, &ctx, &l, 1_700, vec![button(waze, true)]);
            app.pump(1_800);
            play(&mut app, &ctx, &l, 1_800, vec![button(waze, false)]);
            assert!(launched(&app));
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
        let first = l.home(l.content_rect(), true, 1).icon_rect(0).center();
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
        let at = l.home(l.content_rect(), true, 1).icon_rect(7).center();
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
        let g = l.home(l.content_rect(), false, 1);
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
        let g = l.home(l.content_rect(), true, 1);
        let waze = g.icon_rect(0).center();
        frame(&mut app, &ctx, &l, 1_900, waze, true);
        frame(&mut app, &ctx, &l, 2_500, waze, true);
        let pin = app.home.pin_slots[0].center();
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
