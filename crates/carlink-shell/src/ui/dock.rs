//! The side dock: clock, status, vehicle readouts (outside temperature, range,
//! fuel, speed), the live bar (navigation, video), and at the bottom Home, the
//! pinned apps and what the moment needs (see [`ShellApp::dock_items`]).
//!
//! Everything is placed from the dock's own rectangle, so a safe area that does
//! not start at the top-left of the window moves the whole dock with it.

use egui::{Align2, Rect, Stroke, Ui, pos2, vec2};

use carlink_core::ipc::CallCommand;
use carlink_core::{AppId, CallStatus, HomeLayout, LinkPhase, MotionState, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::dictation::Target;
use crate::format;
use crate::icons::{self, IconKind};
use crate::layout::Layout;
use crate::screen::Screen;
use crate::theme::Palette;
use crate::tiles;
use crate::ui::home::{paint_app, paint_badge};
use crate::ui::phone;
use crate::ui::widgets::{self, Look};

/// One place of the dock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockItem {
    /// Back to the launcher.
    Home,
    /// One screen or page back.
    Back,
    /// Type into the app in front.
    Keyboard,
    /// Speak into the app in front.
    Mic,
    /// Put the dock away.
    FullScreen,
    /// Makes the app in front draw larger or smaller.
    Zoom,
    /// An app to open.
    App(AppId),
    /// A pinned app while arranging.
    Pin(AppId),
    /// A free place while arranging.
    Empty,
}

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

/// What names a caller in the narrow dock: the first name, or the end of a number.
fn short_party(party: &str) -> String {
    if party.chars().any(char::is_alphabetic) {
        return party.split_whitespace().next().unwrap_or(party).to_owned();
    }
    let digits: Vec<char> = party.chars().filter(char::is_ascii_digit).collect();
    let last = digits.len().saturating_sub(4);
    format!("…{}", digits[last..].iter().collect::<String>())
}

/// The call in the dock: a target of words, the button, and the gaps below them.
fn dock_call_height(l: &Layout) -> f32 {
    (l.touch_px + l.gap) * 2.0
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

        // Clock.
        let clock = format::dock_clock(unix, imperial);
        let mut y = l.dock_header_y(area);
        widgets::text(
            &painter,
            pos2(cx, y),
            Align2::CENTER_CENTER,
            &clock,
            widgets::fit_size(&painter, &clock, l.title_text, area.width() - gap * 2.0),
            p.text,
        );
        y += l.touch_px * 0.6;

        // Status row: link, internet, phone.
        let icon = l.touch_px * 0.36;
        let slots = [
            (
                IconKind::Link,
                link_colour(self.state.link.phase, p),
                matches!(self.state.link.phase, LinkPhase::Idle | LinkPhase::Backoff),
            ),
            (
                IconKind::Wifi,
                p.text,
                !self.state.settings.as_ref().is_some_and(|s| s.online),
            ),
            (
                IconKind::Bluetooth,
                if self.state.in_call() {
                    p.accent
                } else {
                    p.text
                },
                !self.state.call.phone_connected,
            ),
        ];
        let spacing = icon * 1.3;
        let start = cx - spacing * (slots.len() as f32 - 1.0) / 2.0;
        for (i, (kind, colour, down)) in slots.iter().enumerate() {
            let c = pos2(start + spacing * i as f32, y);
            icons::paint(
                &painter,
                *kind,
                Rect::from_center_size(c, vec2(icon, icon)),
                if *down { p.text_dim } else { *colour },
            );
            // Crossed out when it is not there: the shape says it, not only a colour.
            if *down {
                let half = vec2(icon, icon) * 0.42;
                let line = Stroke::new((icon * 0.1).max(2.0), p.warning);
                painter.line_segment([c - half, c + half], line);
            }
        }
        y += l.touch_px * 0.55;

        // The buttons, stacked from the bottom; the readouts above them are only
        // drawn where they do not run into the top button.
        let size = l.dock_button();
        let live = if self.state.nav.navigating { 1.5 } else { 0.0 };
        let call_h = if self.call_in_dock() {
            dock_call_height(l)
        } else {
            0.0
        };
        let room = area.bottom() - (y - l.touch_px * 0.25) - l.touch_px * live - call_h;
        let slots = (room / (size.y + gap)).floor().max(1.0) as usize;
        let items = self.dock_items(slots);
        let place = |i: usize| {
            let bottom = area.bottom() - gap - (size.y + gap) * i as f32;
            Rect::from_min_max(
                pos2(area.left() + gap, bottom - size.y),
                pos2(area.left() + gap + size.x, bottom),
            )
        };
        let mut button_top = place(items.len().saturating_sub(1)).top();
        if call_h > 0.0 {
            let block = Rect::from_min_max(
                pos2(area.left() + gap, button_top - call_h),
                pos2(area.right() - gap, button_top - gap),
            );
            self.draw_dock_call(ui, l, p, a, block);
            button_top = block.top();
        }
        let line = l.touch_px * 0.45;
        let fits = |y: f32| y + line / 2.0 <= button_top;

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
        // On a wide launcher they are on a card already.
        let on_card = self.stack.current() == Screen::Home
            && self.centre_is_ours()
            && l.home(l.content_rect(), false, 1).side.is_some();
        if on_card {
            readouts.clear();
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
        if self.state.nav.navigating && bar_y + l.touch_px + gap < button_top {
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
            let cancel =
                Rect::from_min_size(pos2(area.left() + gap, bar_y), vec2(size.x, l.touch_px));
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
            bar_y += l.touch_px + gap;
        }
        if self.state.external_foreground()
            && self.state.video.open
            && bar_y + l.touch_px + gap < button_top
        {
            let playing = self.state.video.playing;
            let play_rect =
                Rect::from_min_size(pos2(area.left() + gap, bar_y), vec2(size.x, l.touch_px));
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
            bar_y += l.touch_px + gap;
            let muted = self.state.video.muted;
            let mute_rect =
                Rect::from_min_size(pos2(area.left() + gap, bar_y), vec2(size.x, l.touch_px));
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

        self.home.pin_slots.clear();
        for (i, item) in items.iter().enumerate() {
            let rect = place(i);
            if matches!(item, DockItem::Pin(_) | DockItem::Empty) {
                self.home.pin_slots.push(rect);
            }
            self.draw_dock_item(ui, l, p, a, item, rect);
        }
    }

    /// Whether the dock shows the call: on every screen but the phone's own, and
    /// not for one that only rings, which has its card.
    pub(crate) fn call_in_dock(&self) -> bool {
        let phone_screen = self.stack.current() == Screen::Phone && self.centre_is_ours();
        self.state.in_call() && self.state.call.status != CallStatus::Incoming && !phone_screen
    }

    /// Who the call is with, how it stands, and a button to end it. A tap on the
    /// words opens the phone screen, which has the rest.
    fn draw_dock_call(&self, ui: &Ui, l: &Layout, p: &Palette, a: &mut Vec<UiAction>, block: Rect) {
        let painter = ui.painter();
        let words = Rect::from_min_max(
            block.min,
            pos2(block.right(), block.bottom() - l.touch_px - l.gap),
        );
        let call = &self.state.call;
        let size = l.body_text * 0.85;
        let name = phone::party_name(call.name.as_deref(), call.number.as_deref());
        let name = if widgets::fit_text(painter, name, size, words.width()) == name {
            name.to_owned()
        } else {
            short_party(name)
        };
        let status = match phone::running_time(call) {
            Some(time) if call.status == CallStatus::Active => time,
            _ => phone::status_word(call.status).to_owned(),
        };
        let colour = if call.status == CallStatus::Active {
            p.ok
        } else {
            p.text
        };
        for (text, at, colour) in [(&name, 0.28, p.text), (&status, 0.74, colour)] {
            widgets::text(
                painter,
                pos2(words.center().x, words.top() + words.height() * at),
                Align2::CENTER_CENTER,
                &widgets::fit_text(painter, text, size, words.width()),
                size,
                colour,
            );
        }
        if widgets::hit(ui, words, "dock-call").clicked() {
            a.push(UiAction::OpenApp {
                app: AppId::Phone,
                from: None,
            });
        }
        let end = Rect::from_min_max(pos2(block.left(), words.bottom() + l.gap), block.max);
        if widgets::button(
            ui,
            end,
            "",
            Some(IconKind::HangUp),
            Look::Danger,
            true,
            p,
            l.body_text,
        ) {
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::HangUp)));
        }
    }

    /// The handle at the edge that brings the dock back.
    pub(crate) fn draw_handle(&self, ui: &Ui, l: &Layout, a: &mut Vec<UiAction>) {
        let rect = Rect::from_min_size(l.origin, l.handle_size());
        let response = widgets::hit(ui, rect, "dock-handle");
        let pressed = response.is_pointer_button_down_on();
        let tab = Rect::from_min_max(
            pos2(rect.left(), rect.top() + l.gap),
            rect.max - vec2(l.gap, l.gap),
        );
        let radius = (tab.width() * 0.45) as u8;
        let shape = egui::CornerRadius {
            ne: radius,
            se: radius,
            ..egui::CornerRadius::ZERO
        };
        let shade = if pressed { 235 } else { 170 };
        ui.painter()
            .rect_filled(tab, shape, egui::Color32::from_black_alpha(shade));
        // An arrow head that points into the screen.
        let half = tab.width() * 0.16;
        let c = tab.center();
        let line = Stroke::new((half * 0.5).max(3.0), egui::Color32::WHITE);
        let tip = pos2(c.x + half * 0.6, c.y);
        for side in [-1.0, 1.0] {
            let end = pos2(c.x - half * 0.6, c.y + side * half * 1.4);
            ui.painter().line_segment([end, tip], line);
        }
        if response.clicked() {
            a.push(UiAction::FullScreen(false));
        }
    }

    fn draw_dock_item(
        &self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        item: &DockItem,
        rect: Rect,
    ) {
        let button =
            |kind, look| widgets::button(ui, rect, "", Some(kind), look, true, p, l.body_text);
        let selected = |on: bool| if on { Look::Selected } else { Look::Normal };
        match item {
            DockItem::Home => {
                if button(IconKind::Home, Look::Normal) {
                    a.push(UiAction::Home);
                }
            }
            DockItem::Back => {
                if button(IconKind::Back, Look::Normal) {
                    a.push(UiAction::Back);
                }
            }
            DockItem::Keyboard => {
                if button(IconKind::Keyboard, selected(self.type_sheet.is_some())) {
                    a.push(UiAction::TypeSheet(self.type_sheet.is_none()));
                }
            }
            DockItem::Mic => {
                if button(IconKind::Mic, selected(self.mic_on(Target::Sheet))) {
                    a.push(UiAction::Dictate);
                }
            }
            DockItem::Zoom => {
                if button(IconKind::Zoom, Look::Normal) {
                    a.push(UiAction::Zoom);
                }
            }
            DockItem::FullScreen => {
                if button(IconKind::Fullscreen, Look::Normal) {
                    a.push(UiAction::FullScreen(true));
                }
            }
            DockItem::Empty => {
                let line = Stroke::new(2.0, p.surface_hi);
                let radius = l.touch_px * 0.2;
                ui.painter()
                    .rect_stroke(rect, radius, line, egui::StrokeKind::Inside);
            }
            DockItem::App(app) | DockItem::Pin(app) => {
                let arranging = self.home.arranging.is_some();
                let response = widgets::hit(ui, rect, ("dock-app", app));
                let pressed = response.is_pointer_button_down_on();
                let mark = if *app == AppId::Phone && self.state.in_call() {
                    Some(p.ok)
                } else if *app == AppId::Assistant && self.assistant_open {
                    Some(p.surface_hi)
                } else {
                    None
                };
                if let Some(colour) = mark {
                    ui.painter().rect_filled(rect, l.touch_px * 0.2, colour);
                }
                let side = l.touch_px * if pressed { 0.86 } else { 0.92 };
                let icon = Rect::from_center_size(rect.center(), vec2(side, side));
                let opacity = if pressed { 0.8 } else { 1.0 };
                paint_app(ui.painter(), app, tiles::icon_for(app), icon, opacity, p);
                if arranging {
                    paint_badge(ui.painter(), icon, IconKind::Minus, l, p);
                }
                if response.clicked() {
                    a.push(if arranging {
                        UiAction::Unpin(app.clone())
                    } else {
                        UiAction::OpenApp {
                            app: app.clone(),
                            from: Some(icon),
                        }
                    });
                }
            }
        }
    }

    /// What the dock shows in `slots` places, the lowest first. Home is always
    /// there. The pinned apps follow and give way, the last one first, to what the
    /// moment needs: Back, the keyboard over another app, search beside a map (spec
    /// 09 section 4.3), and the phone during a call. YouTube has its own set.
    pub(crate) fn dock_items(&self, slots: usize) -> Vec<DockItem> {
        if let Some(arranging) = &self.home.arranging {
            let pins = &arranging.layout.pins;
            let shown = HomeLayout::MAX_PINS.min(slots.saturating_sub(1));
            let pin = |i: usize| pins.get(i).cloned().map_or(DockItem::Empty, DockItem::Pin);
            return std::iter::once(DockItem::Home)
                .chain((0..shown).map(pin))
                .collect();
        }
        let youtube = self.youtube_page_visible();
        let typing = self.state.external_foreground() && self.state.gates.keyboard_allowed;
        let nav = !youtube
            && (self.state.nav.navigating
                || self
                    .state
                    .foreground
                    .as_ref()
                    .is_some_and(|app| app.nav_app().is_some()));
        let pins = if youtube {
            Vec::new()
        } else {
            self.look().home.pins
        };
        let mut most = pins.len().min(HomeLayout::MAX_PINS);
        loop {
            let pins = &pins[..most];
            let mut items = vec![DockItem::Home];
            items.extend(pins.iter().cloned().map(DockItem::App));
            if self.stack.depth() > 1 || youtube {
                items.push(DockItem::Back);
            }
            if typing {
                items.push(DockItem::Keyboard);
            }
            if typing && youtube {
                items.push(DockItem::Mic);
            }
            if self.stack.current() != Screen::Home || self.state.external_foreground() {
                items.push(DockItem::FullScreen);
            }
            if self.state.external_foreground() {
                items.push(DockItem::Zoom);
            }
            for (wanted, app) in [(self.state.in_call(), AppId::Phone), (nav, AppId::Search)] {
                if wanted && !pins.contains(&app) {
                    items.push(DockItem::App(app));
                }
            }
            if items.len() <= slots || most == 0 {
                items.truncate(slots.max(1));
                return items;
            }
            most -= 1;
        }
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
        let text_x = left + icon * 1.4;
        let room = area.right() - l.gap * 0.5 - text_x;
        icons::paint(
            painter,
            kind,
            Rect::from_center_size(pos2(left + icon / 2.0, y), vec2(icon, icon)),
            p.text_dim,
        );
        widgets::text(
            painter,
            pos2(text_x, y),
            Align2::LEFT_CENTER,
            text,
            widgets::fit_size(painter, text, l.body_text * 0.85, room),
            p.text,
        );
    }
}
