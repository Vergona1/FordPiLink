//! The side bar: the arrows for the other size of the picture, the clock (which is
//! the assistant's button too), signal and Wi-Fi, the four fixed apps (see
//! `bar_apps`), the next turn (see `turn`), the end of a call or Back, and Home.
//! Each has a place of its own, so nothing moves when another comes or goes.
//!
//! Everything is placed from the usable area ([`Layout`]), so a safe area that does
//! not start at the top left of the window moves the whole bar with it.

use egui::{Color32, Rect, Stroke, StrokeKind, Ui, pos2, vec2};

use carlink_core::ipc::CallCommand;
use carlink_core::{AppId, CallStatus, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::icons::{self, IconKind};
use crate::layout::Layout;
use crate::screen::Screen;
use crate::sizes::bar;
use crate::theme::Palette;
use crate::tiles;
use crate::ui::home::paint_app;
use crate::ui::overlay::assistant_active;
use crate::ui::widgets;

/// What the place above Home is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// Ends the call.
    End,
    /// Opens the page of a call whose phone is out of reach.
    LostCall,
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

/// What the bar says of the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PhoneSign {
    /// No phone is connected.
    Missing,
    /// There is one, and it does not tell its signal.
    Unknown,
    /// So many of four bars.
    Bars(u8),
}

/// The last signal that was told, and when, ms.
#[derive(Debug, Clone, Copy, Default)]
struct KeptSignal(Option<(u8, u64)>);

impl KeptSignal {
    /// A signal that drops out stays for a while; that of a phone that is gone does
    /// not. Also says after how many ms it has to be looked at again.
    fn sign(
        &mut self,
        connected: bool,
        signal: Option<u8>,
        now_ms: u64,
    ) -> (PhoneSign, Option<u64>) {
        if !connected {
            self.0 = None;
            return (PhoneSign::Missing, None);
        }
        if let Some(signal) = signal {
            self.0 = Some((signal, now_ms));
            return (PhoneSign::Bars(signal_bars(signal)), None);
        }
        let kept = self.0.and_then(|(signal, told)| {
            let left = (told + bar::SIGNAL_KEPT_MS).checked_sub(now_ms)?;
            (left > 0).then_some((signal, left))
        });
        match kept {
            Some((signal, left)) => (PhoneSign::Bars(signal_bars(signal)), Some(left)),
            None => {
                self.0 = None;
                (PhoneSign::Unknown, None)
            }
        }
    }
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
        // stands on a strip, as beside the picture of an app that opens.
        let (ours, screen) = (self.ours_drawn(), self.stack.current());
        if screen == Screen::Home && ours {
            self.home.wallpaper.paint(&painter, l.screen(), p);
        } else if screen == Screen::NowPlaying && ours {
            self.draw_backdrop(&painter, l, p);
        } else {
            painter.rect_filled(area, 0.0, p.dock);
        }
        let covered = self.opening_share();
        if ours && covered > 0.0 {
            let strip = Palette::DARK.dock.gamma_multiply(covered);
            painter.rect_filled(area, 0.0, strip);
        }
        let panel = bar::PANEL;
        let panel = Rect::from_min_max(
            pos2(area.left() + l.px(panel.left()), l.y(panel.top())),
            pos2(area.left() + l.px(panel.right()), l.y(panel.bottom())),
        );
        let radius = l.px(bar::PANEL_RADIUS);
        painter.rect_filled(panel, radius, p.glass);
        let edge = Stroke::new(1.0, p.edge);
        painter.rect_stroke(panel, radius, edge, StrokeKind::Inside);

        self.draw_resize(ui, l, p, a);
        self.draw_clock(ui, l, p, a);
        self.draw_signal(&painter, l, p);
        self.draw_bar_apps(ui, l, p, a);
        self.draw_slot(ui, l, p, a);
        self.draw_dock_turn(ui, l, p, a);
        self.draw_home_button(ui, l, p, a);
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
        widgets::press(&response).paint(ui.painter(), pill, radius, p.pressed);
        if response.clicked() {
            a.push(UiAction::SwitchSize);
        }
    }

    /// The clock, or the microphone while the assistant is at work. A tap starts or
    /// ends it.
    fn draw_clock(&mut self, ui: &Ui, l: &Layout, p: &Palette, a: &mut Vec<UiAction>) {
        let hit = l.bar_hit(bar::CLOCK_HIT.center().y, bar::CLOCK_HIT.height());
        let response = widgets::hit(ui, hit, "dock-clock");
        let painter = ui.painter();
        let pill = l.bar_place(bar::CLOCK_CY, bar::CLOCK);
        let radius = pill.height() / 2.0;
        let active = assistant_active(self.state.assistant.phase);
        // Only its colour moves, also beside a map.
        let share = self.motion.pill(active);
        painter.rect_filled(pill, radius, p.raised.lerp_to_gamma(p.amber, share));
        if active {
            let side = pill.height() * 0.9;
            let place = Rect::from_center_size(pill.center(), vec2(side, side));
            icons::paint(painter, IconKind::Mic, place, Color32::BLACK);
        } else {
            // After a start without a battery the clock is wrong until it is set.
            let clock = if self.state.clock_known() {
                format::dock_clock(crate::app::unix_ms(), self.imperial())
            } else {
                "--:--".to_owned()
            };
            let mut font = widgets::bold_font(painter, l.text(bar::CLOCK_TEXT));
            let wide = widgets::figures_width(painter, &clock, &font) / l.px(bar::CLOCK_ROOM);
            font.size /= wide.max(1.0);
            let middle = egui::Align2::CENTER_CENTER;
            widgets::figures(painter, pill.center(), middle, &clock, &font, p.text);
        }
        let ground = if active { p.amber } else { p.raised };
        widgets::press(&response).paint(painter, pill, radius, p.pressed_on(ground));
        if response.clicked() {
            a.push(UiAction::Assistant(!active));
        }
    }

    /// Signal of the phone and Wi-Fi. What is not known is not drawn, and what is
    /// missing is crossed out.
    fn draw_signal(&self, painter: &egui::Painter, l: &Layout, p: &Palette) {
        let row = l.bar_place(bar::SIGNAL_CY, vec2(bar::SIGNAL_WIDTH, 34.0));
        let (call, ctx) = (&self.state.call, painter.ctx());
        let (phone, again) = ctx.data_mut(|d| {
            let kept = d.get_temp_mut_or_default::<KeptSignal>(egui::Id::unique("signal"));
            kept.sign(call.phone_connected, call.signal, self.now_ms())
        });
        if let Some(ms) = again {
            ctx.request_repaint_after(std::time::Duration::from_millis(ms));
        }
        let online = self.state.settings.as_ref().and_then(|s| s.online);

        let half = vec2(row.width() * 0.46, row.height());
        let places = if phone == PhoneSign::Unknown || online.is_none() {
            [row.center(); 2]
        } else {
            let y = row.center().y;
            let (left, right) = (row.left() + half.x / 2.0, row.right() - half.x / 2.0);
            [pos2(left, y), pos2(right, y)]
        };
        let dim = p.text.gamma_multiply(0.35);
        let place = Rect::from_center_size(places[0], half);
        match phone {
            PhoneSign::Unknown => {}
            PhoneSign::Bars(lit) => {
                let bars = place.shrink2(vec2(0.0, half.y * 0.12));
                icons::paint_signal(painter, bars, lit, p.text, dim);
            }
            PhoneSign::Missing => {
                let sign = Rect::from_center_size(places[0], vec2(half.y, half.y) * 1.2);
                icons::paint(painter, IconKind::Smartphone, sign, p.text);
                icons::paint_missing(painter, sign, p.warning);
            }
        }
        if let Some(online) = online {
            let up = vec2(0.0, half.y * 0.1);
            let side = vec2(half.x, half.x) * 1.15;
            let wifi = Rect::from_center_size(places[1] - up, side);
            let ink = if online { p.text } else { dim };
            icons::paint(painter, IconKind::Wifi, wifi, ink);
            if !online {
                let across = Rect::from_center_size(places[1], vec2(half.y, half.y) * 1.2);
                icons::paint_missing(painter, across, p.warning);
            }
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
    /// for one that only rings, which has its card. While somebody is looked for to call
    /// as well, the phone's screen has no End of its own; once that number is dialled,
    /// End waits until it is clear which call it ends.
    pub(crate) fn call_in_dock(&self) -> bool {
        let rings = self.state.call.status == CallStatus::Incoming;
        let own = self.phone_screen_visible() && !self.adding_call;
        self.state.in_call() && !rings && !own && self.guard.dialled().is_none()
    }

    /// What the place above Home is for now.
    pub(crate) fn dock_slot(&self) -> Option<Slot> {
        if self.call_in_dock() {
            // Out of reach there is nothing to end. Its page says so, and closes it.
            let lost = self.state.call.link_lost;
            Some(if lost { Slot::LostCall } else { Slot::End })
        } else {
            self.state.external_foreground().then_some(Slot::Back)
        }
    }

    fn draw_slot(&self, ui: &Ui, l: &Layout, p: &Palette, a: &mut Vec<UiAction>) {
        let Some(slot) = self.dock_slot() else { return };
        let hit = l.bar_hit(bar::SLOT_CY, bar::SLOT.y);
        let place = l.bar_place(bar::SLOT_CY, bar::END);
        let (salt, icon, fill, ink, action) = match slot {
            Slot::LostCall => (
                "dock-call",
                IconKind::Phone,
                Color32::TRANSPARENT,
                p.text,
                UiAction::Open(Screen::Phone),
            ),
            Slot::End => (
                "dock-end",
                IconKind::HangUp,
                p.danger_fill,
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
        // A tap beside a button counts for the nearest one. This room takes it instead,
        // so that one for Home that lands too high does not end a call.
        let clear = Rect::from_min_max(
            pos2(hit.left(), hit.bottom()),
            pos2(hit.right(), l.y(bar::HOME_HIT.top())),
        );
        let id = ui.scope_id().with("dock-clear");
        ui.interact(clear, id, egui::Sense::click_and_drag());
        let painter = ui.painter();
        let radius = place.height() * 0.3;
        painter.rect_filled(place, radius, fill);
        let press = widgets::press(&response);
        if slot == Slot::End {
            press.paint(painter, place, radius, p.pressed_on(fill));
        } else {
            press.paint_sign(painter, place.center(), l.px(bar::PRESSED), p);
        }
        let side = place.height() * if slot == Slot::End { 0.86 } else { 0.7 };
        let sign = Rect::from_center_size(place.center(), vec2(side, side));
        icons::paint(painter, icon, sign, ink);
        // It was the other one a moment ago: this tap was meant for that.
        let now = self.motion.now();
        let meant = !self.guard.slot_is_new(now) && (slot != Slot::End || self.guard.may_end(now));
        if response.clicked() && meant {
            a.push(action);
        }
    }

    /// Home. Held over an app it opens the sheet that types into that app.
    fn draw_home_button(&mut self, ui: &Ui, l: &Layout, p: &Palette, a: &mut Vec<UiAction>) {
        let hit = l.bar_hit(bar::HOME_HIT.center().y, bar::HOME_HIT.height());
        let response = widgets::hit(ui, hit, "dock-home");
        let sign = l.bar_place(bar::HOME_CY, vec2(bar::HOME_ICON, bar::HOME_ICON));
        let painter = ui.painter();
        let press = widgets::press(&response);
        press.paint_sign(painter, sign.center(), l.px(bar::PRESSED), p);
        let line = Stroke::new(l.px(bar::HOME_LINE).max(2.0), p.text);
        painter.rect_stroke(sign, sign.width() * 0.24, line, StrokeKind::Inside);
        if let Some(app) = self.front_elsewhere() {
            // It was opened from here.
            let icon = l.bar_place(bar::HOME_CY, vec2(bar::HOME_APP, bar::HOME_APP));
            paint_app(painter, &app, tiles::icon_for(&app), icon, 1.0);
        }

        let down = response.is_pointer_button_down_on();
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
    use crate::ui::testing::demo_sized;

    #[test]
    fn the_signal_of_a_phone_lights_four_bars() {
        let bars: Vec<u8> = (0..=6).map(signal_bars).collect();
        assert_eq!(bars, [0, 1, 2, 3, 4, 4, 4]);
    }

    #[test]
    fn a_signal_that_drops_out_stays_for_half_a_minute() {
        let mut kept = KeptSignal::default();
        assert_eq!(kept.sign(true, None, 0), (PhoneSign::Unknown, None));
        assert_eq!(kept.sign(true, Some(5), 1_000).0, PhoneSign::Bars(4));
        let sign = kept.sign(true, None, 21_000);
        assert_eq!(sign, (PhoneSign::Bars(4), Some(10_000)));
        assert_eq!(kept.sign(true, None, 31_000), (PhoneSign::Unknown, None));
        // The next phone does not get the signal of the last one.
        kept.sign(true, Some(3), 40_000);
        assert_eq!(kept.sign(false, None, 41_000), (PhoneSign::Missing, None));
        assert_eq!(kept.sign(true, None, 42_000), (PhoneSign::Unknown, None));
    }

    /// What the bar draws between the clock and the apps, and the middle of it.
    fn signs(phone: bool, signal: Option<u8>, online: Option<bool>) -> (usize, usize, f32) {
        let mut app = demo_sized("1334x882");
        app.state.call.phone_connected = phone;
        app.state.call.signal = signal;
        match online {
            Some(_) => app.state.settings.as_mut().expect("settings").online = online,
            None => app.state.settings = None,
        }
        let l = app.layout(1334, 882);
        let ctx = egui::Context::default();
        let p = Palette::DARK;
        let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
            app.draw_signal(ui.painter(), &l, &p);
        });
        full.textures_delta.clear();
        let (mut bars, mut crosses, mut all) = (0, 0, Rect::NOTHING);
        for shape in full.shapes.iter().map(|s| &s.shape) {
            match shape {
                egui::Shape::Rect(r) if r.stroke.width == 0.0 => bars += 1,
                egui::Shape::LineSegment { stroke, .. } if stroke.color == p.warning => {
                    crosses += 1;
                }
                _ => {}
            }
            all = all.union(shape.visual_bounding_rect());
        }
        (bars, crosses, all.center().x)
    }

    #[test]
    fn the_bar_shows_only_what_it_knows() {
        let (bars, crosses, _) = signs(true, Some(4), Some(true));
        assert_eq!((bars, crosses), (4, 0), "known");
        let (bars, crosses, middle) = signs(true, None, Some(true));
        assert_eq!((bars, crosses), (0, 0), "unknown is no fault");
        assert!(
            (middle - bar::CX).abs() < 2.0,
            "Wi-Fi in the middle: {middle}"
        );
        assert_eq!(signs(false, Some(4), Some(true)).1, 1, "no phone");
        assert_eq!(signs(true, Some(4), Some(false)).1, 1, "no internet");
        assert_eq!(signs(true, Some(4), None).1, 0, "nothing told yet");
    }

    #[test]
    fn a_clock_that_nobody_has_set_shows_no_time() {
        let mut app = demo_sized("1334x882");
        let clock = |app: &mut ShellApp| {
            let l = app.layout(1334, 882);
            let ctx = egui::Context::default();
            let p = Palette::DARK;
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                app.draw_dock(ui, &l, &p, &mut Vec::new());
            });
            full.textures_delta.clear();
            let digits = full.shapes.iter().filter_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.pos.y < 110.0 => Some(t.galley.text().to_owned()),
                _ => None,
            });
            digits.collect::<String>()
        };
        assert!(clock(&mut app).contains(|c: char| c.is_ascii_digit()));
        app.state.settings.as_mut().expect("settings").clock_unsure = true;
        assert_eq!(clock(&mut app), "--:--");
    }

    #[test]
    fn a_quick_tap_on_the_bar_is_seen_and_acts_once() {
        for (what, cy) in [
            ("arrows", 45.0),
            ("clock", bar::CLOCK_CY),
            ("app", bar::APP_CY[0]),
            ("end", bar::SLOT_CY),
            ("home", bar::HOME_CY),
        ] {
            let mut app = demo_sized("1334x882");
            app.state.display.as_mut().expect("a display").other_area = Some(1);
            app.state.call.status = CallStatus::Active;
            let l = app.layout(1334, 882);
            let (ctx, at) = (egui::Context::default(), pos2(bar::CX, cy));
            let button = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let tap = vec![
                egui::Event::PointerMoved(at),
                button(true),
                button(false),
                egui::Event::PointerGone,
            ];
            let mut drawn = Vec::new();
            let mut actions = Vec::new();
            for (t, events) in [
                (0.0, vec![]),
                (0.1, vec![]),
                (1.0, tap),
                (1.09, vec![]),
                (1.3, vec![]),
            ] {
                let input = egui::RawInput {
                    screen_rect: Some(l.screen()),
                    time: Some(t),
                    events,
                    ..egui::RawInput::default()
                };
                let p = Palette::DARK;
                let mut full = ctx.run_ui(input, |ui| app.draw_dock(ui, &l, &p, &mut actions));
                full.textures_delta.clear();
                drawn.push(full.shapes.len());
            }
            let still = drawn[1];
            assert_eq!(drawn[2..], [still + 1, still + 1, still], "{what}");
            assert_eq!(actions.len(), 1, "{what}: {actions:?}");
        }
    }
}
