//! "Set up with your phone": a sheet with a QR code. The phone's camera opens the
//! car's setup page with it, where keys are replaced and accounts are signed in.
//!
//! The link in the code holds a one-time secret: it is drawn, never logged.

use egui::text::LayoutJob;
use egui::{Align, Align2, Color32, Mesh, Rect, Shape, Ui, pos2, vec2};
use qrcodegen::{QrCode, QrCodeEcc};

use carlink_core::ShellCommand;
use carlink_core::ipc::{PairingCommand, PairingState};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::icons::{self, IconKind};
use crate::layout::Layout;
use crate::screen::Screen;
use crate::screen::grid::{Grid, Pen};
use crate::sizes::settings::GROUP_RADIUS;
use crate::sizes::{BODY, CONTROL, TITLE, frame};
use crate::theme::Palette;
use crate::ui::search::rows;
use crate::ui::widgets::{self, Look};

/// How long the daemon has to answer before the sheet says what is wrong, ms.
const ANSWER_MS: u64 = 1_500;
/// How long "Phone connected" stays, ms.
const CONNECTED_MS: u64 = 3_000;
/// Light modules around the code that a camera needs to find it.
const QUIET: i32 = 4;

/// What identifies one opened window: its code and its link.
type Offer = (Option<String>, Option<String>);

fn offer(state: &PairingState) -> Offer {
    (state.http_code.clone(), state.setup_link.clone())
}

/// What the sheet shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    /// Asked for a code, no answer yet.
    Waiting,
    /// The code.
    Code,
    /// The Pi has no address a phone could reach.
    NoWifi,
    /// The daemon gave no code.
    NoCode,
    /// The code is used up.
    Expired,
    /// A phone paired.
    Connected,
}

impl View {
    /// The button that helps, if one does.
    fn helps(self) -> Option<&'static str> {
        match self {
            Self::NoWifi | Self::NoCode => Some("Try again"),
            Self::Expired => Some("New code"),
            Self::Waiting | Self::Code | Self::Connected => None,
        }
    }
}

/// The open sheet. It has no `Debug`, so the link cannot end up in a log.
pub(crate) struct SetupSheet {
    asked_ms: u64,
    /// What the daemon offered before it was asked: not the answer.
    before: Offer,
    /// The answer being shown.
    shown: Option<Offer>,
    qr: Option<QrCode>,
    /// When the code runs out. Counted here: the daemon sends the time only once.
    ends_ms: Option<u64>,
    /// The phones that were paired before the first code.
    known: Vec<String>,
    offered: bool,
    connected_ms: Option<u64>,
}

impl SetupSheet {
    fn new(state: &PairingState, now_ms: u64) -> Self {
        Self {
            asked_ms: now_ms,
            before: offer(state),
            shown: None,
            qr: None,
            ends_ms: None,
            known: Vec::new(),
            offered: false,
            connected_ms: None,
        }
    }

    /// Takes in what the daemon says now.
    fn watch(&mut self, state: &PairingState, now_ms: u64) {
        let now = offer(state);
        if now.0.is_some() && now != self.before {
            if self.shown.as_ref() != Some(&now) {
                self.qr = now.1.as_deref().and_then(encode);
                // The same code with a link is still the same window.
                if self.shown.as_ref().is_none_or(|s| s.0 != now.0) {
                    self.ends_ms = None;
                }
                self.shown = Some(now);
            }
            if let Some(left) = state.http_code_expires_s {
                let ends = now_ms.saturating_add(u64::from(left) * 1000);
                self.ends_ms = Some(self.ends_ms.map_or(ends, |e| e.min(ends)));
            }
        }
        let ids = || state.http_devices.iter().map(|d| &d.device_id);
        if !self.offered {
            self.known = ids().cloned().collect();
            self.offered = self.shown.is_some();
        } else if self.connected_ms.is_none() && ids().any(|id| !self.known.contains(id)) {
            self.connected_ms = Some(now_ms);
        }
    }

    fn view(&self, state: &PairingState, has_wifi: bool, now_ms: u64) -> View {
        if self.connected_ms.is_some() {
            return View::Connected;
        }
        let waiting = now_ms.saturating_sub(self.asked_ms) < ANSWER_MS;
        if let Some(shown) = &self.shown {
            let open = *shown == offer(state) && self.ends_ms.is_none_or(|end| now_ms < end);
            return match (open, shown.1.is_some()) {
                (false, _) => View::Expired,
                (true, true) => View::Code,
                (true, false) if waiting => View::Waiting,
                (true, false) => View::NoWifi,
            };
        }
        if waiting {
            View::Waiting
        } else if has_wifi {
            View::NoCode
        } else {
            View::NoWifi
        }
    }
}

/// The code for a link, unless it is too long for one.
fn encode(link: &str) -> Option<QrCode> {
    let code = QrCode::encode_text(link, QrCodeEcc::Medium).ok();
    if code.is_none() {
        tracing::warn!(bytes = link.len(), "setup link is too long for a QR code");
    }
    code
}

/// The largest square in the top left corner of `room` that a code of `modules` fills with
/// its margin, and the size of a module: both in whole pixels, so every edge is
/// sharp. `None` when not even one pixel per module fits.
fn place_code(room: Rect, modules: i32) -> Option<(Rect, f32)> {
    let count = (modules + 2 * QUIET) as f32;
    let module = (room.width().min(room.height()) / count).floor();
    if module < 1.0 {
        return None;
    }
    let side = module * count;
    let corner = room.min.ceil();
    Some((Rect::from_min_size(corner, vec2(side, side)), module))
}

/// Draws a code, dark on white in both themes. A mesh, because the edges of
/// painted rectangles are softened.
fn paint_code(painter: &egui::Painter, room: Rect, code: &QrCode) {
    let Some((square, module)) = place_code(room, code.size()) else {
        return;
    };
    let mut mesh = Mesh::default();
    mesh.add_colored_rect(square, Color32::WHITE);
    for y in 0..code.size() {
        let mut x = 0;
        while x < code.size() {
            let from = x;
            while x < code.size() && code.get_module(x, y) {
                x += 1;
            }
            if x > from {
                let at = square.min + vec2((from + QUIET) as f32, (y + QUIET) as f32) * module;
                let run = Rect::from_min_size(at, vec2((x - from) as f32, 1.0) * module);
                mesh.add_colored_rect(run, Color32::BLACK);
            }
            x += 1;
        }
    }
    painter.add(Shape::mesh(mesh));
}

/// Where things are on the sheet.
struct Geometry {
    close: Rect,
    /// Room for the code, a square.
    code: Rect,
    /// The words beside it.
    words: Rect,
    /// "New code" or "Try again", in the place of the code below what is the matter.
    again: Rect,
}

fn geometry(l: &Layout) -> Geometry {
    let (sheet, g) = (rows::content(l), Grid::new(l));
    let close = Rect::from_center_size(
        pos2(
            sheet.right() - l.touch_px * 0.8,
            g.at(0.0, frame::TITLE_CY).y,
        ),
        vec2(l.touch_px * 1.6, l.touch_px),
    );
    let top = g.at(0.0, frame::TOP).y.max(close.bottom() + l.gap);
    let side = (sheet.bottom() - top).min(sheet.width() * 0.52);
    let code = Rect::from_min_size(pos2(sheet.left(), top), vec2(side, side));
    let words = Rect::from_min_max(pos2(code.right() + l.gap * 3.0, top), sheet.max);
    let again = Rect::from_center_size(
        code.center() + vec2(0.0, l.touch_px * 0.8),
        vec2((side - l.gap * 4.0).min(g.px(360.0)), l.touch_px),
    );
    Geometry {
        close,
        code,
        words,
        again,
    }
}

impl ShellApp {
    /// Opens the sheet, or asks for a new code when it is open.
    pub(crate) fn open_setup(&mut self, now_ms: u64) {
        let mut fresh = SetupSheet::new(&self.state.pairing, now_ms);
        if let Some(sheet) = self.setup.take().filter(|s| s.offered) {
            // A phone that pairs with the new code is still a new phone.
            fresh.known = sheet.known;
            fresh.offered = true;
        }
        self.setup = Some(fresh);
        self.send(ShellCommand::Pairing(PairingCommand::StartHttpPairing));
    }

    /// Closes the sheet; its code stops working.
    pub(crate) fn close_setup(&mut self) {
        if self.setup.take().is_some() {
            self.send(ShellCommand::Pairing(PairingCommand::CancelHttpPairing));
        }
    }

    /// Follows the pairing, and closes the sheet when it is done or something else
    /// took the screen.
    pub(crate) fn watch_setup(&mut self, now_ms: u64) {
        let Some(sheet) = &mut self.setup else {
            return;
        };
        sheet.watch(&self.state.pairing, now_ms);
        let done = sheet
            .connected_ms
            .is_some_and(|since| now_ms.saturating_sub(since) >= CONNECTED_MS);
        if done || self.stack.current() != Screen::Settings || self.state.external_foreground() {
            self.close_setup();
        }
    }

    /// The sheet, over the settings.
    pub(crate) fn draw_setup(
        &self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let Some(sheet) = &self.setup else {
            return;
        };
        let pairing = &self.state.pairing;
        let wifi = self
            .state
            .settings
            .as_ref()
            .and_then(|s| s.wifi_ssid.as_deref());
        let view = sheet.view(pairing, wifi.is_some(), now_ms);
        let g = geometry(l);
        let painter = ui.painter().clone();
        // Nothing of the settings may show or take taps around the sheet.
        let mut all = l.screen();
        all.min.x += l.dock_w;
        let _ = widgets::hit(ui, all, "setup-backdrop");
        painter.rect_filled(all, 0.0, p.background);

        let title = "Set up with your phone";
        let pen = &Pen::new(ui, l, p);
        let close = pen.g.back(g.close);
        pen.title(title, false, close.left() - 20.0);
        let size = pen.g.text(BODY);
        if pen.button(close, "Close", None, Look::Ghost, true) {
            a.push(UiAction::PhoneSetup(false));
        }

        // The code, or in its place what is the matter.
        let message = match view {
            View::Code if sheet.qr.is_some() => None,
            View::Code => Some("Type the address on your phone"),
            View::Waiting => Some("Getting a code"),
            View::NoWifi => Some("The car is not on Wi-Fi"),
            View::NoCode => Some("No code came"),
            View::Expired => Some("The code has expired"),
            View::Connected => Some("Phone connected"),
        };
        match (message, &sheet.qr) {
            (None, Some(code)) => paint_code(&painter, g.code, code),
            (message, _) => {
                pen.fill(pen.g.back(g.code), GROUP_RADIUS, p.raised);
                let text = message.unwrap_or_default();
                let mut middle = g.code.center();
                if view.helps().is_some() {
                    middle.y -= l.touch_px * 0.4;
                }
                if view == View::Connected {
                    let mark = Rect::from_center_size(
                        middle - vec2(0.0, l.touch_px * 0.8),
                        vec2(l.touch_px, l.touch_px),
                    );
                    icons::paint(&painter, IconKind::Check, mark, p.ok);
                }
                // On as many lines as it needs.
                let size = pen.g.text(CONTROL);
                let mut job = LayoutJob::simple(
                    text.to_owned(),
                    widgets::bold_font(&painter, size),
                    p.text,
                    g.code.width() - l.gap * 4.0,
                );
                job.halign = Align::Center;
                let words = painter.layout_job(job);
                let at = middle - vec2(0.0, words.size().y / 2.0);
                painter.galley(at, words, p.text);
            }
        }

        // The words. Each piece starts below the one before.
        let mut y = g.words.top();
        let chars = (g.words.width() / (size * 0.52)).max(10.0) as usize;
        let mut say = |text: &str, colour: Color32| {
            for line in widgets::wrap_text(text, chars) {
                let line = widgets::fit_text(&painter, &line, size, g.words.width());
                let at = pos2(g.words.left(), y);
                widgets::text(&painter, at, Align2::LEFT_TOP, &line, size, colour);
                y += size * 1.3;
            }
            y += size * 0.4;
            y
        };
        match view {
            View::Waiting | View::Code => {
                let first = match wifi {
                    Some(name) => format!("1. Join the same Wi-Fi as the car: {name}"),
                    None => "1. Join the same Wi-Fi as the car".to_owned(),
                };
                say(&first, p.text);
                say("2. Point the phone's camera at the code", p.text);
                say("3. Replace keys and sign in there", p.text);
            }
            View::NoWifi => {
                say(
                    "Turn on a phone hotspot, or park near a Wi-Fi network, that the car \
                     already knows. It joins by itself.",
                    p.text,
                );
            }
            View::NoCode => {
                say("The car did not give a code. Wait a moment.", p.text);
            }
            // The sentence in the place of the code says it all.
            View::Expired => {}
            View::Connected => {
                say("Go on with the setup on your phone.", p.text);
            }
        }
        if view == View::Code
            && let (Some(url), Some(code)) = (&pairing.http_url, &pairing.http_code)
        {
            say("Or type this address and code:", p.text_dim);
            let y = say(url.trim_end_matches('/'), p.text);
            widgets::text(
                &painter,
                pos2(g.words.left(), y),
                Align2::LEFT_TOP,
                &format::pairing_code(code),
                pen.g.text(TITLE),
                p.text,
            );
            if let Some(end) = sheet.ends_ms {
                let left = end.saturating_sub(now_ms).div_ceil(1000);
                widgets::text(
                    &painter,
                    pos2(g.words.right(), y + pen.g.text(TITLE) * 0.65),
                    Align2::RIGHT_CENTER,
                    &format!("{} left", format::duration_s(left as f64)),
                    size,
                    p.text_dim,
                );
            }
        }
        if let Some(label) = view.helps()
            && pen.button(pen.g.back(g.again), label, None, Look::Primary, true)
        {
            a.push(UiAction::PhoneSetup(true));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::testing::{demo, take_targets, tap};
    use carlink_core::ipc::PairedDevice;

    const SIZES: [(u32, u32); 3] = [(800, 480), (1280, 720), (1920, 720)];

    fn opened() -> ShellApp {
        let mut app = demo();
        app.open(Screen::Settings);
        app.pump(0);
        app.open_setup(0);
        app.pump(0);
        app
    }

    fn view(app: &ShellApp, now_ms: u64) -> Option<View> {
        let wifi = app
            .state
            .settings
            .as_ref()
            .is_some_and(|s| s.wifi_ssid.is_some());
        let sheet = app.setup.as_ref()?;
        Some(sheet.view(&app.state.pairing, wifi, now_ms))
    }

    fn sent(app: &ShellApp, command: PairingCommand) -> usize {
        let command = ShellCommand::Pairing(command);
        app.sent.iter().filter(|c| **c == command).count()
    }

    #[test]
    fn a_code_is_sharp_and_large_enough_at_every_size() {
        for (w, h) in SIZES {
            for mm in [0, w * 25 / 160] {
                let l = Layout::new(w, h, mm, 12.0, None);
                for chars in [30, 80, 200] {
                    let link = format!("http://10.0.0.2/#{}", "a1".repeat(chars))
                        .chars()
                        .take(chars)
                        .collect::<String>();
                    let code = encode(&link).expect("a code");
                    let dark = (0..code.size())
                        .flat_map(|y| (0..code.size()).map(move |x| (x, y)))
                        .filter(|(x, y)| code.get_module(*x, *y))
                        .count();
                    assert!(dark > 100, "{dark} dark modules");
                    // More than asked for where it costs no room.
                    assert_ne!(code.error_correction_level(), QrCodeEcc::Low);
                    let g = geometry(&l);
                    let (square, module) = place_code(g.code, code.size()).expect("room");
                    let what = format!("{w}x{h} {mm} mm, {chars} characters: {module} px");
                    assert_eq!(module.fract(), 0.0, "{what}");
                    assert!(module >= 3.0, "{what}");
                    assert_eq!(square.min, square.min.round(), "{what}");
                    assert_eq!(square.width(), module * (code.size() + 8) as f32, "{what}");
                    assert!(square.height() >= h as f32 * 0.4, "{what}");
                    assert!(g.code.expand(1.0).contains_rect(square), "{what}");
                    assert!(!g.words.intersects(g.code), "{what}");
                    assert!(rows::content(&l).contains_rect(g.words), "{what}");
                }
            }
        }
        assert!(encode(&"x".repeat(5_000)).is_none());
    }

    #[test]
    fn settings_opens_the_sheet_and_close_ends_the_pairing() {
        for (w, h) in SIZES {
            let mut app = demo();
            app.open(Screen::Settings);
            app.pump(0);
            let l = app.layout(w, h);
            let palette = app.palette();
            let mut entry = egui::Pos2::ZERO;
            for _ in 0..2 {
                take_targets();
                let actions = tap(&l, entry, |ui, a| app.draw_settings(ui, &l, &palette, a));
                if entry != egui::Pos2::ZERO {
                    assert_eq!(actions, [UiAction::PhoneSetup(true)]);
                }
                let all = take_targets();
                let row = all.iter().find(|(_, name)| name.contains("Set up with"));
                entry = row.expect("the row").0.center();
            }
            app.apply(UiAction::PhoneSetup(true));
            app.pump(0);
            assert_eq!(sent(&app, PairingCommand::StartHttpPairing), 1);
            assert_eq!(view(&app, 0), Some(View::Code));

            let actions = tap(&l, geometry(&l).close.center(), |ui, a| {
                app.draw_settings(ui, &l, &palette, a);
                app.draw_overlays(ui, &l, &palette, a, 0);
            });
            assert_eq!(actions, [UiAction::PhoneSetup(false)]);
            app.apply(UiAction::PhoneSetup(false));
            assert!(app.setup.is_none());
            assert_eq!(sent(&app, PairingCommand::CancelHttpPairing), 1);
        }
    }

    #[test]
    fn an_expired_code_can_be_replaced() {
        let mut app = opened();
        let seconds = app.state.pairing.http_code_expires_s.expect("a time");
        let end = u64::from(seconds) * 1000;
        assert_eq!(view(&app, end - 1), Some(View::Code));
        // The same news again, with the old time, does not make it last longer.
        app.pump(end - 1);
        assert_eq!(view(&app, end), Some(View::Expired));

        let l = app.layout(800, 480);
        let palette = app.palette();
        let actions = tap(&l, geometry(&l).again.center(), |ui, a| {
            app.draw_overlays(ui, &l, &palette, a, end);
        });
        assert_eq!(actions, [UiAction::PhoneSetup(true)]);
        app.open_setup(end);
        assert_eq!(view(&app, end), Some(View::Waiting), "the old code is over");
        app.pump(end);
        assert_eq!(view(&app, end), Some(View::Code));
        assert_eq!(sent(&app, PairingCommand::StartHttpPairing), 2);
        // The daemon closed it.
        app.state.pairing.http_code = None;
        app.state.pairing.setup_link = None;
        app.pump(end);
        assert_eq!(view(&app, end), Some(View::Expired));
    }

    #[test]
    fn a_phone_that_pairs_closes_the_sheet_by_itself() {
        // Also with the second code.
        for again in [false, true] {
            let mut app = opened();
            if again {
                app.open_setup(0);
                app.pump(0);
            }
            assert_eq!(view(&app, 0), Some(View::Code), "known phones do not count");
            let pairing = &mut app.state.pairing;
            pairing.http_devices.push(PairedDevice {
                device_id: "new".into(),
                name: "New phone".into(),
                created_unix_ms: 1,
                last_used_unix_ms: None,
            });
            pairing.http_code = None;
            pairing.setup_link = None;
            app.pump(1_000);
            assert_eq!(view(&app, 1_000), Some(View::Connected));
            app.pump(1_000 + CONNECTED_MS - 1);
            assert!(app.setup.is_some());
            app.pump(1_000 + CONNECTED_MS);
            assert!(app.setup.is_none());
            assert_eq!(app.stack.current(), Screen::Settings);
        }
    }

    #[test]
    fn without_wifi_the_sheet_says_so_and_goes_on_when_it_is_back() {
        let mut app = opened();
        let link = app.state.pairing.setup_link.take();
        app.setup = None;
        app.setup = Some(SetupSheet::new(&PairingState::default(), 0));
        app.pump(0);
        assert_eq!(view(&app, ANSWER_MS - 1), Some(View::Waiting));
        assert_eq!(view(&app, ANSWER_MS), Some(View::NoWifi));
        app.state.pairing.setup_link = link;
        app.pump(ANSWER_MS);
        assert_eq!(view(&app, ANSWER_MS), Some(View::Code));

        // No answer at all: the reason follows from the Wi-Fi.
        app.state.pairing = PairingState::default();
        app.setup = Some(SetupSheet::new(&app.state.pairing, 0));
        app.pump(0);
        assert_eq!(view(&app, ANSWER_MS), Some(View::NoCode));
        app.state.settings.as_mut().expect("settings").wifi_ssid = None;
        assert_eq!(view(&app, ANSWER_MS), Some(View::NoWifi));
    }

    #[test]
    fn whatever_takes_the_screen_closes_the_sheet() {
        let leave: [fn(&mut ShellApp); 4] = [
            |app| app.apply(UiAction::Back),
            |app| app.apply(UiAction::Home),
            |app| app.open(Screen::Pairing),
            |app| {
                app.send(ShellCommand::Launch {
                    app: carlink_core::AppId::Waze,
                });
                app.pump(0);
            },
        ];
        for (i, leave) in leave.into_iter().enumerate() {
            let mut app = opened();
            leave(&mut app);
            app.pump(0);
            assert!(app.setup.is_none(), "{i}");
            assert_eq!(sent(&app, PairingCommand::CancelHttpPairing), 1, "{i}");
            if i == 0 {
                assert_eq!(app.stack.current(), Screen::Settings);
            }
        }
    }

    #[test]
    fn a_new_daemon_is_asked_for_a_new_code() {
        let mut app = opened();
        app.state.hello_count += 1;
        app.pump(10);
        assert_eq!(sent(&app, PairingCommand::StartHttpPairing), 2);
        app.pump(10);
        assert_eq!(view(&app, 10), Some(View::Code));
    }

    #[test]
    fn the_sheet_stands_in_the_frame_of_every_screen() {
        for width in [1334, 1920] {
            let l = Layout::new(width, 882, 0, 12.0, None);
            let g = geometry(&l);
            assert_eq!(g.code.min, pos2(frame::LEFT, frame::TOP));
            assert_eq!(g.words.top(), g.code.top());
            assert_eq!(g.close.center().y, frame::TITLE_CY);
            assert!((g.again.center().x - g.code.center().x).abs() < 0.1);
            assert!(g.code.contains_rect(g.again));
            let (square, _) = place_code(g.code, 33).expect("room");
            assert_eq!(square.min, g.code.min);
        }
    }

    #[test]
    fn a_long_network_name_leaves_the_words_on_the_sheet() {
        for (w, h) in SIZES {
            let mut app = opened();
            let settings = app.state.settings.as_mut().expect("settings");
            settings.wifi_ssid = Some("WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW".into());
            let l = app.layout(w, h);
            let palette = app.palette();
            let ctx = egui::Context::default();
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                app.draw_setup(ui, &l, &palette, &mut Vec::new(), 0);
            });
            out.textures_delta.clear();
            let sheet = rows::content(&l).expand(1.0);
            for shape in &out.shapes {
                if let Shape::Text(text) = &shape.shape {
                    let rect = text.visual_bounding_rect();
                    let words = text.galley.text();
                    assert!(sheet.contains_rect(rect), "{w}x{h}: {words:?} at {rect:?}");
                }
            }
        }
    }
}
