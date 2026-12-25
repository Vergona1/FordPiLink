//! The four fixed apps of the side bar, the app in front, and arranging the bar.
//!
//! The finger itself is followed by the launcher ([`crate::arrange::Gestures`]),
//! because an icon goes from one to the other. This module tells it what lies in the
//! bar and draws the bar as it will be when the finger is lifted.

use egui::{Pos2, Rect, Sense, Stroke, StrokeKind, Ui, pos2, vec2};

use carlink_core::{AppId, HomeLayout};

use crate::app::{ShellApp, UiAction};
use crate::arrange::Under;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::pins;
use crate::screen::Screen;
use crate::sizes::bar;
use crate::theme::Palette;
use crate::tiles;
use crate::ui::home::{REORDER_S, paint_app, paint_badge};
use crate::ui::widgets;

/// How strong the picture of an app is in the place where it will land.
const LANDING_OPACITY: f32 = 0.45;
/// After a tap took an app off, how long another tap takes nothing off, s: until the
/// icons are still, and the time in which a second tap belongs to the first.
const TAP_AGAIN_S: f64 = REORDER_S as f64 + 0.3;

/// The side bar as the launcher sees it while apps are arranged.
#[derive(Debug, Default)]
pub(crate) struct BarView {
    /// The whole bar; `None` while nothing is arranged.
    area: Option<Rect>,
    /// The hit areas of the four places.
    pub(super) slots: Vec<Rect>,
    /// A finger that began on an app of the bar is down.
    pub(super) down: bool,
    /// The whole tap on one fell between two frames.
    pub(super) tapped: bool,
    /// The app in the hand, or under the finger, is one of the bar.
    pub(super) grabbed: bool,
    /// The finger on it came too soon after a tap that took an app off. It can drag,
    /// but its tap was meant for an app that is not there any more.
    pub(super) again: bool,
    /// When a tap took an app off, in egui's time.
    taken_off: Option<f64>,
    /// The apps in the picture before. Only they slide to another place.
    shown: Vec<AppId>,
}

impl BarView {
    /// A finger may have come down: what it can do is settled now, until it is lifted.
    pub(super) fn finger_down(&mut self, time: f64) {
        self.grabbed = self.down || self.tapped;
        self.again = self.taken_off.is_some_and(|t| time - t < TAP_AGAIN_S);
    }

    /// A tap took an app off.
    pub(super) fn tap_took_off(&mut self, time: f64) {
        self.taken_off = Some(time);
    }

    /// The place that belongs to a finger in the bar: the nearest one, so that a way
    /// over the clock or Home does not count as leaving it. `None` beside the bar.
    pub(super) fn slot(&self, at: Pos2) -> Option<usize> {
        self.area.filter(|area| area.contains(at))?;
        let away = |r: &Rect| (r.center().y - at.y).abs();
        let slots = self.slots.iter().enumerate();
        let nearest = slots.min_by(|a, b| away(a.1).total_cmp(&away(b.1)));
        nearest.map(|(i, _)| i)
    }

    /// What a finger that goes down here picks up.
    pub(super) fn under(&self, at: Pos2, apps: &[Option<AppId>]) -> Option<Under> {
        let slot = self.slots.iter().position(|r| r.contains(at))?;
        Some(Under {
            app: apps.get(slot)?.clone()?,
            badge: false,
            centre: self.slots[slot].center(),
        })
    }
}

impl ShellApp {
    /// The apps in the four places of `layout`, from top to bottom.
    pub(crate) fn places(&self, layout: &HomeLayout) -> [Option<AppId>; HomeLayout::MAX_PINS] {
        let there = |app: &&AppId| pins::is_there(&self.state.apps, app);
        std::array::from_fn(|i| layout.pins.get(i).filter(there).cloned())
    }

    /// The app in front, if it is one that can have an icon: the one that is opening,
    /// an external one, or the one our screen belongs to.
    pub(crate) fn front_app(&self) -> Option<AppId> {
        let app = if let Some(opening) = &self.opening {
            Some(opening.app.clone())
        } else if self.state.external_foreground() {
            self.state.foreground.clone()
        } else {
            match self.stack.current() {
                Screen::NowPlaying => Some(AppId::Spotify),
                Screen::Video => Some(AppId::YouTube),
                screen => screen.app_id(),
            }
        };
        app.filter(HomeLayout::can_place)
    }

    /// The app in front when it has no place in the bar.
    pub(super) fn front_elsewhere(&self) -> Option<AppId> {
        let front = self.front_app()?;
        let mut shown = self.places(&self.look().home).into_iter().flatten();
        (!shown.any(|app| app == front)).then_some(front)
    }

    /// The apps of the bar. While arranging, as they will be when the finger is
    /// lifted, with the free places.
    pub(super) fn draw_bar_apps(
        &mut self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        let slots = bar::APP_CY.map(|cy| l.bar_hit(cy, bar::APP_HIT_HEIGHT));
        let look = self.look();
        let arranged = self.home.arranging.as_ref().map(|a| a.layout.clone());
        let editing = arranged.is_some();
        let mut layout = arranged.unwrap_or(look.home);
        let mut landing = None;
        if editing {
            self.touch_bar(ui, l, slots, &layout);
            if let Some(drag) = &self.home.gestures.drag {
                let at = ui.input(|i| i.pointer.interact_pos());
                match at.and_then(|at| self.home.bar.slot(at)) {
                    Some(slot) => {
                        let there = |app: &AppId| pins::is_there(&self.state.apps, app);
                        pins::drop_on(&mut layout, &drag.app, slot, there);
                        landing = Some(drag.app.clone());
                    }
                    None if self.home.bar.grabbed => pins::take_off(&mut layout, &drag.app),
                    None => {}
                }
            }
        } else {
            self.home.bar = BarView::default();
        }
        let front = if editing { None } else { self.front_app() };
        let slide_s = if editing && !look.reduce_motion {
            REORDER_S
        } else {
            0.0
        };
        let places = self.places(&layout);
        let now_shown = places.iter().flatten().cloned().collect();
        let before = std::mem::replace(&mut self.home.bar.shown, now_shown);
        let painter = ui.painter();
        let radius = l.px(bar::APP_RADIUS);
        let size = vec2(l.px(bar::APP_ICON), l.px(bar::APP_ICON));
        for (slot, app) in slots.into_iter().zip(places) {
            let place = Rect::from_center_size(slot.center(), size);
            let Some(app) = app else {
                if editing {
                    let line = Stroke::new(2.0, p.text_dim);
                    painter.rect_stroke(place, radius, line, StrokeKind::Inside);
                }
                continue;
            };
            let kind = tiles::icon_for(&app);
            let lands = landing.as_ref() == Some(&app);
            // One that lands or was not there is in its place at once.
            let time = if lands || !before.contains(&app) {
                0.0
            } else {
                slide_s
            };
            let id = ui.scope_id().with(("bar-app-y", &app));
            let ctx = ui.ctx();
            let y = ctx.animate_value_with_time(id, place.center().y, time);
            if lands {
                paint_app(painter, &app, kind, place, LANDING_OPACITY, p);
                let width = l.px(bar::LANDING);
                let line = Stroke::new(width, p.accent);
                let ring = place.expand(width);
                painter.rect_stroke(ring, radius + width, line, StrokeKind::Inside);
                continue;
            }
            let icon = Rect::from_center_size(pos2(place.center().x, y), size);
            if editing {
                paint_app(painter, &app, kind, icon, 1.0, p);
                // A little further in, clear of the signal above the first one.
                let corner = icon.shrink(l.px(6.0));
                paint_badge(painter, corner, IconKind::Minus, l, p);
                continue;
            }
            let response = widgets::hit(ui, slot, ("dock-app", &app));
            let press = widgets::press(&response);
            let icon = press.shrink(icon);
            paint_app(painter, &app, kind, icon, 1.0, p);
            press.paint_app(painter, &app, icon, radius);
            if front.as_ref() == Some(&app) {
                let across = vec2(l.px(bar::FRONT_CX - bar::CX), 0.0);
                let size = vec2(l.px(bar::FRONT.x), l.px(bar::FRONT.y));
                let mark = Rect::from_center_size(place.center() + across, size);
                painter.rect_filled(mark, size.x / 2.0, p.text);
            }
            if self.news(&app) > 0 {
                let dot = l.px(bar::NEWS_DOT);
                painter.circle_filled(icon.right_top(), dot / 2.0, p.badge);
            }
            if response.clicked() {
                a.push(UiAction::OpenApp(app));
            }
        }
    }

    /// Notes the finger on the bar for the launcher.
    fn touch_bar(&mut self, ui: &Ui, l: &Layout, slots: [Rect; 4], layout: &HomeLayout) {
        let all = slots[0].union(slots[3]);
        let id = ui.scope_id().with("bar-arrange");
        let response = ui.interact(all, id, Sense::click_and_drag());
        let from = ui.input(|i| i.pointer.press_origin().or(i.pointer.interact_pos()));
        let apps = self.places(layout);
        let bar = &mut self.home.bar;
        bar.area = Some(l.dock_rect());
        bar.slots = slots.to_vec();
        let on_app = from.is_some_and(|at| bar.under(at, &apps).is_some());
        bar.down = on_app && response.is_pointer_button_down_on();
        bar.tapped = on_app && response.clicked();
    }
}
