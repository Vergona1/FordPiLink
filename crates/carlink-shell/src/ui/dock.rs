//! The side dock: clock, status, vehicle readouts (outside temperature, range,
//! fuel, speed), the live bar (navigation, video) and the persistent buttons
//! (assistant, phone, home, back; over an external app the keyboard fallback; with
//! a navigation app in front or guidance running, destination search).
//!
//! Everything is placed from the dock's own rectangle, so a safe area that does
//! not start at the top-left of the window moves the whole dock with it.

use egui::{Align2, Rect, Ui, pos2, vec2};

use carlink_core::{CallStatus, LinkPhase, MotionState};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::icons::{self, IconKind};
use crate::layout::Layout;
use crate::screen::Screen;
use crate::theme::Palette;
use crate::ui::widgets::{self, Look};

/// Colour of the link indicator for a phase.
pub fn link_colour(phase: LinkPhase, p: &Palette) -> egui::Color32 {
    match phase {
        LinkPhase::Streaming => p.ok,
        LinkPhase::Negotiated
        | LinkPhase::HostAttached
        | LinkPhase::Iap2Ready
        | LinkPhase::NetworkUp => p.warning,
        LinkPhase::Idle | LinkPhase::Backoff => p.danger,
        _ => p.text_dim,
    }
}

impl ShellApp {
    /// Draws the dock inside the left panel.
    pub(crate) fn draw_dock(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        let area = ui.max_rect();
        let painter = ui.painter().clone();
        let gap = l.gap;
        let cx = area.center().x;
        let imperial = self.imperial();
        let unix = crate::app::unix_ms();

        // The buttons are placed first (stacked from the bottom); the readouts above
        // them are only drawn where they do not run into the top button.
        let size = l.dock_button();
        let buttons = self.dock_buttons();
        let mut bottom = area.bottom() - gap;
        let mut rects = Vec::new();
        for _ in &buttons {
            let top = bottom - size.y;
            rects.push(Rect::from_min_size(pos2(area.left() + gap, top), size));
            bottom = top - gap;
        }
        let button_top = bottom + gap;
        let line = l.touch_px * 0.45;
        let fits = |y: f32| y + line / 2.0 <= button_top;

        // Clock.
        let clock = format::clock_text(unix, imperial);
        let mut y = l.dock_header_y(area);
        widgets::text(
            &painter,
            pos2(cx, y),
            Align2::CENTER_CENTER,
            &clock,
            l.title_text,
            p.text,
        );
        y += l.touch_px * 0.6;

        // Status row: link, internet, phone.
        let icon = l.touch_px * 0.36;
        let slots = [
            (IconKind::Link, link_colour(self.state.link.phase, p)),
            (
                IconKind::Wifi,
                if self.state.settings.as_ref().is_some_and(|s| s.online) {
                    p.text
                } else {
                    p.text_dim
                },
            ),
            (
                IconKind::Phone,
                if self.state.in_call() {
                    p.accent
                } else if self.state.call.phone_connected {
                    p.text
                } else {
                    p.text_dim
                },
            ),
        ];
        let spacing = icon * 1.3;
        let start = cx - spacing * (slots.len() as f32 - 1.0) / 2.0;
        for (i, (kind, colour)) in slots.iter().enumerate() {
            let c = pos2(start + spacing * i as f32, y);
            icons::paint(
                &painter,
                *kind,
                Rect::from_center_size(c, vec2(icon, icon)),
                *colour,
            );
        }
        y += l.touch_px * 0.55;

        // Vehicle readouts (only what is known): outside temperature, range (the
        // value the car is most likely to report itself), fuel level.
        let vehicle = &self.state.vehicle;
        let mut readouts: Vec<(IconKind, String)> = Vec::new();
        if let Some(temp) = vehicle.outside_temp_c.as_ref() {
            readouts.push((
                IconKind::Thermometer,
                format::temperature(temp.value, imperial),
            ));
        }
        if let Some(range) = vehicle.range_km.as_ref() {
            readouts.push((IconKind::Gauge, format::range(range.value, imperial)));
        }
        if let Some(fuel) = vehicle.fuel_level_pct.as_ref() {
            readouts.push((IconKind::Fuel, format::percent(fuel.value)));
        }
        for (kind, text) in &readouts {
            if !fits(y) {
                break;
            }
            self.dock_readout(&painter, area, l, p, *kind, text, y);
            y += line;
        }
        if self.state.motion == MotionState::Moving
            && fits(y + 4.0)
            && let Some(speed) = vehicle.speed_mps.as_ref()
        {
            let text = format::speed(speed.value, imperial);
            widgets::text(
                &painter,
                pos2(cx, y + 4.0),
                Align2::CENTER_CENTER,
                &text,
                l.body_text,
                p.text,
            );
            y += l.touch_px * 0.5;
        }

        // Live bar: navigation or video, when there is room above the buttons.
        let mut bar_y = y;
        if self.state.nav.navigating && bar_y + l.touch_px < button_top {
            let app = self
                .state
                .nav
                .app
                .map_or("Navigation", |app| app.display_name());
            let label = widgets::truncate(app, 10);
            widgets::text(
                &painter,
                pos2(cx, bar_y),
                Align2::CENTER_CENTER,
                &label,
                l.body_text * 0.85,
                p.accent,
            );
            bar_y += l.body_text;
            let cancel = Rect::from_min_size(
                pos2(area.left() + gap, bar_y),
                vec2(size.x, l.touch_px * 0.8),
            );
            if widgets::button(
                ui,
                cancel,
                "",
                Some(IconKind::Close),
                Look::Normal,
                true,
                p,
                l.body_text,
            ) {
                a.push(UiAction::Send(carlink_core::ShellCommand::CancelNavigation));
            }
            bar_y += l.touch_px;
        }
        if self.state.external_foreground()
            && self.state.video.open
            && bar_y + l.touch_px < button_top
        {
            let playing = self.state.video.playing;
            let play_rect = Rect::from_min_size(
                pos2(area.left() + gap, bar_y),
                vec2(size.x, l.touch_px * 0.8),
            );
            let play_icon = if playing {
                IconKind::Pause
            } else {
                IconKind::Play
            };
            if widgets::button(
                ui,
                play_rect,
                "",
                Some(play_icon),
                Look::Normal,
                true,
                p,
                l.body_text,
            ) {
                let command = if playing {
                    carlink_core::ipc::VideoCommand::Pause
                } else {
                    carlink_core::ipc::VideoCommand::Resume
                };
                a.push(UiAction::Send(carlink_core::ShellCommand::Video(command)));
            }
            bar_y += l.touch_px;
            let muted = self.state.video.muted;
            let mute_rect = Rect::from_min_size(
                pos2(area.left() + gap, bar_y),
                vec2(size.x, l.touch_px * 0.8),
            );
            let mute_icon = if muted {
                IconKind::Mute
            } else {
                IconKind::Volume
            };
            if widgets::button(
                ui,
                mute_rect,
                "",
                Some(mute_icon),
                Look::Normal,
                true,
                p,
                l.body_text,
            ) {
                a.push(UiAction::Send(carlink_core::ShellCommand::Video(
                    carlink_core::ipc::VideoCommand::SetMuted { muted: !muted },
                )));
            }
        }
        let _ = bar_y;

        // The buttons themselves (rects[0] is the bottom one).
        for ((icon, screen), rect) in buttons.iter().zip(rects.iter()) {
            let label = "";
            let (look, enabled) = match (icon, screen) {
                (IconKind::Assistant, _) => (
                    if self.assistant_open {
                        Look::Selected
                    } else {
                        Look::Normal
                    },
                    true,
                ),
                (IconKind::Phone, _) if self.state.in_call() => (Look::Ok, true),
                (IconKind::Keyboard, _) if self.type_sheet.is_some() => (Look::Selected, true),
                _ => (Look::Normal, true),
            };
            let pressed =
                widgets::button(ui, *rect, label, Some(*icon), look, enabled, p, l.body_text);
            if !pressed {
                continue;
            }
            match (icon, screen) {
                (IconKind::Assistant, _) => a.push(UiAction::Assistant(!self.assistant_open)),
                (IconKind::Home, _) => a.push(UiAction::Home),
                (IconKind::Back, _) => a.push(UiAction::Back),
                (IconKind::Keyboard, _) => a.push(UiAction::TypeSheet(self.type_sheet.is_none())),
                // Opening a screen over an external app brings the launcher back first.
                (_, Some(screen))
                    if self.stack.current() != *screen || self.state.external_foreground() =>
                {
                    a.push(UiAction::Open(*screen));
                }
                _ => {}
            }
        }

        // Call indicator and motion hint above the buttons.
        if self.state.call.status != CallStatus::Idle && self.state.call.status != CallStatus::Held
        {
            let number = self
                .state
                .call
                .name
                .clone()
                .or_else(|| self.state.call.number.clone());
            if let Some(text) = number {
                let short = widgets::truncate(&text, 10);
                let y = button_top - l.body_text;
                if y > area.top() {
                    widgets::text(
                        &painter,
                        pos2(cx, y),
                        Align2::CENTER_CENTER,
                        &short,
                        l.body_text * 0.8,
                        p.accent,
                    );
                }
            }
        }
    }

    /// The dock buttons, bottom one first: assistant, phone, home, then back (when
    /// there is a screen to go back to), the keyboard fallback (over an external
    /// app, for its text fields) and destination search (while a navigation app is
    /// in front or guidance is running: spec 09 section 4.3 wants Search one tap
    /// away from the map).
    pub(crate) fn dock_buttons(&self) -> Vec<(IconKind, Option<Screen>)> {
        let mut buttons = vec![
            (IconKind::Assistant, None),
            (IconKind::Phone, Some(Screen::Phone)),
            (IconKind::Home, None),
        ];
        if self.stack.depth() > 1 {
            buttons.push((IconKind::Back, None));
        }
        if self.state.external_foreground() && self.state.gates.keyboard_allowed {
            buttons.push((IconKind::Keyboard, None));
        }
        let nav_in_front = self
            .state
            .foreground
            .as_ref()
            .is_some_and(|app| app.nav_app().is_some());
        if nav_in_front || self.state.nav.navigating {
            buttons.push((IconKind::Search, Some(Screen::Search)));
        }
        buttons
    }

    #[allow(clippy::too_many_arguments)]
    fn dock_readout(
        &self,
        painter: &egui::Painter,
        area: Rect,
        l: &Layout,
        p: &Palette,
        kind: IconKind,
        text: &str,
        y: f32,
    ) {
        let icon = l.touch_px * 0.3;
        let left = area.left() + l.gap;
        icons::paint(
            painter,
            kind,
            Rect::from_center_size(pos2(left + icon / 2.0, y), vec2(icon, icon)),
            p.text_dim,
        );
        widgets::text(
            painter,
            pos2(left + icon * 1.4, y),
            Align2::LEFT_CENTER,
            text,
            l.body_text * 0.85,
            p.text,
        );
    }
}
