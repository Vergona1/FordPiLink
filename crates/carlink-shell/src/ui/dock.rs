//! The side bar: the arrows for the other size of the picture, the clock (which is
//! the assistant's button too), signal and Wi-Fi, the apps used last, the end of a
//! call or Back, and Home.
//!
//! Everything is placed from the usable area ([`Layout`]), so a safe area that does
//! not start at the top left of the window moves the whole bar with it.

use egui::{Color32, Rect, Stroke, StrokeKind, Ui, pos2, vec2};

use carlink_core::ipc::CallCommand;
use carlink_core::{AppId, CallStatus, HomeLayout, LinkPhase, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::icons::{self, IconKind};
use crate::layout::Layout;
use crate::screen::Screen;
use crate::sizes::{self, bar};
use crate::theme::Palette;
use crate::tiles;
use crate::ui::home::{paint_app, paint_badge};
use crate::ui::overlay::assistant_active;
use crate::ui::widgets;

/// What the place above Home is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// Ends the call.
    End,
    /// Away from the app in front, or back on its page.
    Back,
}

/// A finger on Home.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) enum HomePress {
    /// None.
    #[default]
    Up,
    /// Since this time, s.
    Down(f64),
    /// It was held, and that is done: lifting it does nothing more.
    Used,
}

/// How long Home is held to type into an app, s. Longer than on an icon: a slow tap
/// on a rough road has to go home.
const TYPE_HOLD_S: f64 = 0.9;

/// Bars to light for a signal of 0 to 5.
fn signal_bars(signal: u8) -> u8 {
    (signal.min(5) * 4).div_ceil(5)
}

impl ShellApp {
    /// Draws the side bar inside the left panel.
    pub(crate) fn draw_dock(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        let area = l.dock_rect();
        let painter = ui.painter().with_clip_rect(area);
        // The picture of home or of the song goes on behind the bar; elsewhere it
        // stands on a strip.
        let ours = self.centre_is_ours() && self.opening.is_none();
        if self.launcher_visible() {
            self.home.wallpaper.paint(&painter, l.screen(), p);
        } else if self.stack.current() == Screen::NowPlaying && ours {
            self.draw_backdrop(&painter, l, self.now_ms());
        } else {
            painter.rect_filled(area, 0.0, p.dock);
        }
        let panel = bar::PANEL;
        let panel = Rect::from_min_max(
            pos2(area.left() + l.px(panel.left()), l.y(panel.top())),
            pos2(area.left() + l.px(panel.right()), l.y(panel.bottom())),
        );
        let radius = l.px(bar::PANEL_RADIUS);
        painter.rect_filled(panel, radius, p.glass);
        let edge = Stroke::new(1.0, p.glass_edge);
        painter.rect_stroke(panel, radius, edge, StrokeKind::Inside);

        self.draw_resize(ui, l, p, a);
        self.draw_clock(ui, l, p, a);
        self.draw_signal(&painter, l, p);
        self.draw_recents(ui, l, p, a);
        self.draw_slot(ui, l, p, a);
        self.draw_home_button(ui, l, p, a);
    }

    /// The home screen is what one sees.
    fn launcher_visible(&self) -> bool {
        self.stack.current() == Screen::Home && self.centre_is_ours() && self.opening.is_none()
    }

    /// The arrows, only while the car offers another size.
    fn draw_resize(&self, ui: &Ui, l: &Layout, p: &Palette, a: &mut Vec<UiAction>) {
        let Some(display) = self.state.display.filter(|d| d.other_area.is_some()) else {
            return;
        };
        let hit = l.bar_hit(bar::RESIZE_HIT.center().y, bar::RESIZE_HIT.height());
        let response = widgets::hit(ui, hit, "dock-resize");
        let pill = l.bar_place(bar::RESIZE_CY, bar::RESIZE);
        let radius = pill.height() / 2.0;
        ui.painter().rect_filled(pill, radius, p.raised);
        let small = display
            .largest
            .is_some_and(|(width, _)| display.width_px < width);
        let icon = if small {
            IconKind::Expand
        } else {
            IconKind::Shrink
        };
        let side = pill.height() * 0.86;
        let place = Rect::from_center_size(pill.center(), vec2(side, side));
        icons::paint(ui.painter(), icon, place, p.text);
        if response.is_pointer_button_down_on() {
            ui.painter().rect_filled(pill, radius, p.pressed);
        }
        if response.clicked() {
            a.push(UiAction::SwitchSize);
        }
    }

    /// The clock, or the microphone while the assistant is at work. A tap starts or
    /// ends it.
    fn draw_clock(&self, ui: &Ui, l: &Layout, p: &Palette, a: &mut Vec<UiAction>) {
        let hit = l.bar_hit(bar::CLOCK_HIT.center().y, bar::CLOCK_HIT.height());
        let response = widgets::hit(ui, hit, "dock-clock");
        let painter = ui.painter();
        let pill = l.bar_place(bar::CLOCK_CY, bar::CLOCK);
        let radius = pill.height() / 2.0;
        let active = assistant_active(self.state.assistant.phase);
        if active {
            painter.rect_filled(pill, radius, p.amber);
            let side = pill.height() * 0.9;
            let place = Rect::from_center_size(pill.center(), vec2(side, side));
            icons::paint(painter, IconKind::Mic, place, Color32::BLACK);
        } else {
            painter.rect_filled(pill, radius, p.raised);
            let clock = format::dock_clock(crate::app::unix_ms(), self.imperial());
            widgets::bold(
                painter,
                pill.center(),
                egui::Align2::CENTER_CENTER,
                &clock,
                l.text(sizes::BODY),
                p.text,
                l.dock_w,
            );
        }
        if response.is_pointer_button_down_on() {
            painter.rect_filled(pill, radius, p.pressed);
        }
        if response.clicked() {
            a.push(UiAction::Assistant(!active));
        }
    }

    /// Signal of the phone and Wi-Fi, crossed out where they are missing, and the
    /// dot of a picture that is on its way to the car.
    fn draw_signal(&self, painter: &egui::Painter, l: &Layout, p: &Palette) {
        let row = l.bar_place(bar::SIGNAL_CY, vec2(bar::SIGNAL_WIDTH, 34.0));
        let half = vec2(row.width() * 0.46, row.height());
        let call = &self.state.call;
        let signal = call.signal.filter(|_| call.phone_connected);
        let bars = Rect::from_min_size(row.min, half).shrink2(vec2(0.0, half.y * 0.12));
        let dim = p.text.gamma_multiply(0.35);
        icons::paint_signal(painter, bars, signal.map_or(0, signal_bars), p.text, dim);
        let online = self.state.settings.as_ref().is_some_and(|s| s.online);
        let wifi = Rect::from_center_size(
            pos2(row.right() - half.x / 2.0, row.center().y - half.y * 0.1),
            vec2(half.x, half.x) * 1.15,
        );
        icons::paint(
            painter,
            IconKind::Wifi,
            wifi,
            if online { p.text } else { dim },
        );
        // The shape says that it is not there, not only a colour.
        let line = Stroke::new(l.px(4.0).max(2.0), p.warning);
        for (missing, centre) in [
            (signal.is_none(), bars.center()),
            (!online, pos2(wifi.center().x, row.center().y)),
        ] {
            if missing {
                let away = vec2(half.x, half.y) * 0.42;
                painter.line_segment([centre - away, centre + away], line);
            }
        }
        if self.state.link.phase == LinkPhase::Streaming {
            let dot = l.bar_place(bar::STATUS_CY, vec2(bar::STATUS_DOT, bar::STATUS_DOT));
            painter.circle_filled(dot.center(), dot.width() / 2.0, p.ok);
        }
    }

    /// The apps used last. While arranging, the pinned ones and their free places.
    fn draw_recents(&mut self, ui: &Ui, l: &Layout, p: &Palette, a: &mut Vec<UiAction>) {
        let arranging = self.home.arranging.is_some();
        let apps = self.dock_apps();
        self.home.pin_slots.clear();
        for (i, cy) in bar::RECENT_CY.into_iter().enumerate() {
            let hit = l.bar_hit(cy, bar::RECENT_HIT_HEIGHT);
            let icon = l.bar_place(cy, vec2(bar::RECENT_ICON, bar::RECENT_ICON));
            if arranging {
                self.home.pin_slots.push(hit);
            }
            let Some(app) = apps.get(i) else {
                if arranging {
                    let line = Stroke::new(2.0, p.text_dim);
                    let radius = l.px(bar::RECENT_RADIUS);
                    ui.painter()
                        .rect_stroke(icon, radius, line, StrokeKind::Inside);
                }
                continue;
            };
            let response = widgets::hit(ui, hit, ("dock-app", app));
            let painter = ui.painter();
            paint_app(painter, app, tiles::icon_for(app), icon, 1.0, p);
            if arranging {
                paint_badge(painter, icon, IconKind::Minus, l, p);
            } else if self.news(app) > 0 {
                let size = l.px(bar::NEWS_DOT);
                painter.circle_filled(icon.right_top(), size / 2.0, p.badge);
            }
            if response.is_pointer_button_down_on() {
                painter.rect_filled(icon, l.px(bar::RECENT_RADIUS), p.pressed);
            }
            if response.clicked() {
                a.push(if arranging {
                    UiAction::Unpin(app.clone())
                } else {
                    UiAction::OpenApp(app.clone())
                });
            }
        }
    }

    /// The apps in the bar, from top to bottom.
    pub(crate) fn dock_apps(&self) -> Vec<AppId> {
        match &self.home.arranging {
            Some(arranging) => {
                let pins = &arranging.layout.pins;
                pins.iter().take(HomeLayout::MAX_PINS).cloned().collect()
            }
            None => self.recents.shown(&self.look().home.pins).to_vec(),
        }
    }

    /// How much is new in an app.
    pub(crate) fn news(&self, app: &AppId) -> u32 {
        if *app == AppId::Phone {
            self.state.missed_calls
        } else {
            0
        }
    }

    /// Whether the bar shows the call: on every screen but the phone's own, and not
    /// for one that only rings, which has its card.
    pub(crate) fn call_in_dock(&self) -> bool {
        let phone_screen = self.stack.current() == Screen::Phone && self.centre_is_ours();
        self.state.in_call() && self.state.call.status != CallStatus::Incoming && !phone_screen
    }

    /// What the place above Home is for now.
    pub(crate) fn dock_slot(&self) -> Option<Slot> {
        if self.call_in_dock() {
            Some(Slot::End)
        } else {
            self.state.external_foreground().then_some(Slot::Back)
        }
    }

    fn draw_slot(&self, ui: &Ui, l: &Layout, p: &Palette, a: &mut Vec<UiAction>) {
        let Some(slot) = self.dock_slot() else { return };
        let hit = l.bar_hit(bar::SLOT_CY, bar::SLOT.y);
        let place = l.bar_place(bar::SLOT_CY, bar::SLOT);
        let (salt, icon, fill, ink, action) = match slot {
            Slot::End => (
                "dock-end",
                IconKind::HangUp,
                p.danger,
                Color32::WHITE,
                UiAction::Send(ShellCommand::Call(CallCommand::HangUp)),
            ),
            Slot::Back => (
                "dock-back",
                IconKind::Back,
                Color32::TRANSPARENT,
                p.text,
                UiAction::Back,
            ),
        };
        let response = widgets::hit(ui, hit, salt);
        let painter = ui.painter();
        let radius = place.height() * 0.3;
        painter.rect_filled(place, radius, fill);
        let side = place.height() * if slot == Slot::End { 0.8 } else { 0.62 };
        let sign = Rect::from_center_size(place.center(), vec2(side, side));
        icons::paint(painter, icon, sign, ink);
        if response.is_pointer_button_down_on() {
            painter.rect_filled(place, radius, p.pressed);
        }
        if response.clicked() {
            a.push(action);
        }
    }

    /// Home. Held over an app it opens the sheet that types into that app.
    fn draw_home_button(&mut self, ui: &Ui, l: &Layout, p: &Palette, a: &mut Vec<UiAction>) {
        let hit = l.bar_hit(bar::HOME_HIT.center().y, bar::HOME_HIT.height());
        let response = widgets::hit(ui, hit, "dock-home");
        let sign = l.bar_place(bar::HOME_CY, vec2(bar::HOME_ICON, bar::HOME_ICON));
        let painter = ui.painter();
        let line = Stroke::new(l.px(bar::HOME_LINE).max(2.0), p.text);
        painter.rect_stroke(sign, sign.width() * 0.24, line, StrokeKind::Inside);

        let down = response.is_pointer_button_down_on();
        if down {
            let around = Rect::from_center_size(sign.center(), sign.size() * 1.9);
            painter.rect_filled(around, around.width() * 0.3, p.pressed);
        }
        let types = self.state.external_foreground()
            && self.state.gates.keyboard_allowed
            && self.type_sheet.is_none();
        let now = ui.input(|i| i.time);
        match self.home_press {
            HomePress::Up if down => {
                self.home_press = HomePress::Down(now);
                let wait = std::time::Duration::from_secs_f64(TYPE_HOLD_S);
                ui.ctx().request_repaint_after(wait);
            }
            HomePress::Down(since) if down && types => {
                if now - since >= TYPE_HOLD_S {
                    self.home_press = HomePress::Used;
                    a.push(UiAction::TypeSheet(true));
                } else {
                    let left = std::time::Duration::from_secs_f64(TYPE_HOLD_S - (now - since));
                    ui.ctx().request_repaint_after(left);
                }
            }
            _ if down => {}
            was => {
                self.home_press = HomePress::Up;
                if response.clicked() && was != HomePress::Used {
                    a.push(UiAction::Home);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_signal_of_a_phone_lights_four_bars() {
        let bars: Vec<u8> = (0..=6).map(signal_bars).collect();
        assert_eq!(bars, [0, 1, 2, 3, 4, 4, 4]);
    }
}
