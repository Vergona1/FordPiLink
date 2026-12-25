//! Settings (runtime toggles the daemon validates, the Spotify sign-ins) and the
//! pairing screen. One column with one level per page, as in CarPlay.
//! The shell holds no secrets: the pairing code is shown only while the daemon is
//! offering it, and nothing here displays or edits a key.

use egui::{Align2, Rect, Ui};
use serde_json::json;

use carlink_core::config::ThemeMode;
use carlink_core::ipc::{PairingCommand, SpotifyCommand};
use carlink_core::{AssistantSpend, HomeLayout, NavApp, ShellCommand, SignInState, SpotifyAccount};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::screen::grid::{EDGE, Pen, area, around};
use crate::screen::{Screen, SettingsPage};
use crate::sizes::settings::{GROUP_RADIUS, LEFT, NAME, RIGHT, ROW, SWITCH};
use crate::sizes::{BODY, HEADING, MAIN_TOUCH, MIN_TEXT, SMALL_TEXT, TITLE};
use crate::theme::Palette;
use crate::ui::widgets::Look;

/// Top of the first group, below the title.
const FIRST: f32 = 132.0;
/// Free space at both ends of a row.
const INSET: f32 = 30.0;
/// How large Android apps can draw, per cent.
const APP_SIZES: [u16; 3] = [100, 125, 150];
/// Paired phones shown of each kind.
const MAX_DEVICES: usize = 3;

/// What a row of the settings shows at its right end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End<'a> {
    /// A switch, on or off.
    Switch(bool),
    /// The value that holds now.
    Value(&'a str),
    /// The same, and a tap leads to a page of its own.
    Leads(&'a str),
}

/// A group of rows below the title, and which of them come next.
struct Group {
    left: f32,
    width: f32,
    top: f32,
    next: usize,
}

impl Group {
    /// Draws the ground of `count` rows from `top` on.
    fn new(pen: &Pen<'_>, top: f32, count: usize) -> Self {
        let r = column(pen);
        let group = area(r.left(), top, r.width(), ROW * count as f32);
        pen.fill(group, GROUP_RADIUS, pen.p.raised);
        for i in 1..count {
            let line = area(
                r.left() + INSET,
                top + ROW * i as f32 - 1.0,
                r.width() - INSET,
                2.0,
            );
            pen.fill(line, 0.0, pen.p.raised);
        }
        Self {
            left: r.left(),
            width: r.width(),
            top,
            next: 0,
        }
    }

    /// The place of the next row.
    fn place(&mut self) -> Rect {
        let top = self.top + ROW * self.next as f32;
        self.next += 1;
        area(self.left, top, self.width, ROW)
    }

    /// The next row: its name, words below it, and what is at its end. All of it
    /// is the target. Returns `true` on the frame it is tapped.
    fn row(
        &mut self,
        pen: &Pen<'_>,
        name: &str,
        hint: Option<&str>,
        end: End<'_>,
        enabled: bool,
    ) -> bool {
        let (r, p) = (self.place(), &pen.p);
        let response = pen.hit(r, ("setting", name));
        if enabled {
            pen.press(r, GROUP_RADIUS, &response);
        }
        let (mut right, cy) = (r.right() - INSET, r.center().y);
        let quiet = p.text_dim;
        match end {
            End::Switch(on) => {
                let track = area(right - SWITCH.x, cy - SWITCH.y / 2.0, SWITCH.x, SWITCH.y);
                let radius = SWITCH.y / 2.0;
                let fill = match (enabled, on) {
                    (true, true) => p.ok,
                    _ => p.text_dim.gamma_multiply(0.5),
                };
                pen.fill(track, radius, fill);
                let cx = if on {
                    track.right() - radius
                } else {
                    track.left() + radius
                };
                let knob = around(cx, cy, SWITCH.y - 10.0, SWITCH.y - 10.0);
                pen.fill(knob, radius, egui::Color32::WHITE);
                right = track.left();
            }
            End::Value(value) | End::Leads(value) => {
                if matches!(end, End::Leads(_)) {
                    pen.leads_on(right - 8.0, cy, quiet);
                    right -= 36.0;
                }
                let room = r.width() * 0.5;
                let align = Align2::RIGHT_CENTER;
                pen.text(right, cy, align, value, BODY, quiet, room);
                right -= pen.width(value, BODY).min(room);
            }
        }
        let (x, left) = (r.left() + INSET, Align2::LEFT_CENTER);
        let room = right - 24.0 - x;
        // Only a switch that cannot be used is greyed out; a value is there to read.
        let off = !enabled && matches!(end, End::Switch(_));
        let ink = if off { quiet } else { p.text };
        match hint {
            Some(hint) => {
                pen.text(x, cy - 20.0, left, name, NAME, ink, room);
                pen.text(x, cy + 24.0, left, hint, MIN_TEXT, quiet, room);
            }
            None => pen.text(x, cy, left, name, NAME, ink, room),
        }
        enabled && response.clicked()
    }

    /// The next row: its name and pills to choose from. Returns the one that was
    /// tapped and does not hold already.
    fn choices(
        &mut self,
        pen: &Pen<'_>,
        name: &str,
        choices: &[&str],
        chosen: Option<usize>,
    ) -> Option<usize> {
        let r = self.place();
        let step = (r.width() * 0.6 / choices.len().max(1) as f32).min(260.0);
        let first = r.right() - 10.0 - step * choices.len() as f32;
        let cy = r.center().y;
        let mut tapped = None;
        for (i, choice) in choices.iter().enumerate() {
            let place = area(first + step * i as f32, r.top() + 6.0, step, ROW - 12.0);
            let response = pen.hit(place, ("choice", name, *choice));
            let c = place.center();
            let pill = around(c.x, c.y, step - 10.0, 76.0);
            let on = chosen == Some(i);
            let ink = if on {
                pen.fill(pill, 38.0, pen.p.accent);
                pen.p.on_accent
            } else {
                pen.p.text
            };
            pen.press(pill, 38.0, &response);
            let (middle, room) = (Align2::CENTER_CENTER, step - 24.0);
            pen.text(c.x, c.y, middle, choice, BODY, ink, room);
            if response.clicked() && !on {
                tapped = Some(i);
            }
        }
        let (x, left) = (r.left() + INSET, Align2::LEFT_CENTER);
        pen.text(x, cy, left, name, NAME, pen.p.text, first - 20.0 - x);
        tapped
    }
}

/// The one column of the settings.
fn column(pen: &Pen<'_>) -> Rect {
    let width = pen.g.width - RIGHT - LEFT;
    area(LEFT, FIRST, width, pen.g.height - FIRST)
}

fn set(key: &str, value: serde_json::Value) -> UiAction {
    UiAction::Send(ShellCommand::SetSetting {
        key: key.to_owned(),
        value,
    })
}

impl ShellApp {
    /// The settings: one page with the way to all others.
    pub(crate) fn draw_settings(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        let pen = &Pen::new(ui, l, p);
        let title = match self.stack.page() {
            SettingsPage::Main => return self.draw_settings_main(pen, a),
            SettingsPage::Driving => "Driving",
            SettingsPage::Spotify => "Spotify",
            SettingsPage::Vehicle => "Vehicle",
            SettingsPage::About => "About",
        };
        if pen.back_circle() {
            a.push(UiAction::Back);
        }
        pen.title(title, true, column(pen).right());
        match self.stack.page() {
            SettingsPage::Main => {}
            SettingsPage::Driving => self.draw_driving(pen, a),
            SettingsPage::Spotify => self.draw_spotify(pen, a),
            SettingsPage::Vehicle => self.draw_vehicle(pen),
            SettingsPage::About => self.draw_about(pen),
        }
    }

    fn draw_settings_main(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        pen.title("Settings", false, column(pen).right());
        let s = self.state.settings.clone().unwrap_or_default();
        // The way to everything that is tedious to type in a car comes first.
        let mut first = Group::new(pen, FIRST, 1);
        let keys = End::Leads("Keys and sign-ins");
        if first.row(pen, "Set up with your phone", None, keys, true) {
            a.push(UiAction::PhoneSetup(true));
        }

        let phone = match &self.state.call.phone_name {
            _ if !s.bluetooth => "Off",
            Some(name) if self.state.call.phone_connected => name,
            _ => "",
        };
        let theme = match self.look().theme {
            ThemeMode::Auto => "Auto",
            ThemeMode::Light => "Day",
            ThemeMode::Dark => "Night",
        };
        let spotify = &self.state.spotify;
        let ready = spotify.connect_device == SignInState::SignedIn;
        let warm = self.state.vehicle.outside_temp_c.map(|t| t.value);
        let warm = warm.map(|t| format::temperature(t, self.imperial()));
        let rows = [
            ("Bluetooth", phone, None, Some(Screen::Bluetooth)),
            ("Display", theme, None, Some(Screen::Display)),
            (
                "Driving",
                s.default_nav_app.display_name(),
                Some(SettingsPage::Driving),
                None,
            ),
            (
                "Spotify",
                if ready { "Signed in" } else { "Sign in" },
                Some(SettingsPage::Spotify),
                None,
            ),
            (
                "Vehicle",
                warm.as_deref().unwrap_or_default(),
                Some(SettingsPage::Vehicle),
                None,
            ),
            (
                "About",
                if s.online { "" } else { "No internet" },
                Some(SettingsPage::About),
                None,
            ),
        ];
        let mut group = Group::new(pen, FIRST + ROW + 14.0, rows.len());
        let mut to = None;
        for (name, value, page, screen) in rows {
            if group.row(pen, name, None, End::Leads(value), true) {
                to = page;
                a.extend(screen.map(UiAction::Open));
            }
        }
        if let Some(page) = to {
            self.stack.open_page(page);
        }
    }

    /// Units, the navigation app, what is allowed while driving, and whether the
    /// last drive goes on.
    fn draw_driving(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        let s = self.state.settings.clone().unwrap_or_default();
        let mut group = Group::new(pen, FIRST, 5);
        let apps = ["Waze", "Google Maps"];
        let chosen = usize::from(s.default_nav_app != NavApp::Waze);
        if let Some(i) = group.choices(pen, "Navigation app", &apps, Some(chosen)) {
            let app = ["waze", "google_maps"][i];
            a.push(set("nav.default_app", json!(app)));
        }
        let units = ["Miles, °F", "Km, °C"];
        let chosen = usize::from(!s.imperial_units);
        if let Some(i) = group.choices(pen, "Units", &units, Some(chosen)) {
            a.push(set("general.units", json!(["imperial", "metric"][i])));
        }
        for (name, key, on) in [
            (
                "Video while moving",
                "safety.allow_video_in_motion",
                s.allow_video_in_motion,
            ),
            (
                "Keyboard while moving",
                "safety.allow_keyboard_in_motion",
                s.allow_keyboard_in_motion,
            ),
            ("Pick up where I left off", "general.pick_up", s.pick_up),
        ] {
            if group.row(pen, name, None, End::Switch(on), true) {
                a.push(set(key, json!(!on)));
            }
        }
    }

    /// Spotify has two sign-ins. The daemon opens the page in the browser on the
    /// Pi; when it is done, or on Back, this page shows again.
    fn draw_spotify(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        let spotify = self.state.spotify.clone();
        let settings = self.state.settings.as_ref();
        let account = settings.and_then(|s| s.spotify_account.clone());
        let mut group = Group::new(pen, FIRST, 3);
        for (account, state) in [
            (SpotifyAccount::WebApi, spotify.web_api),
            (SpotifyAccount::ConnectDevice, spotify.connect_device),
        ] {
            let (label, value, enabled) = spotify_label(account, state);
            let end = if enabled {
                End::Leads(value)
            } else {
                End::Value(value)
            };
            if group.row(pen, label, None, end, enabled) {
                a.push(UiAction::Send(ShellCommand::Spotify(
                    SpotifyCommand::SignIn { account },
                )));
            }
        }
        let account = account.unwrap_or_else(|| "No account".to_owned());
        group.row(pen, "Account", None, End::Value(&account), false);
        let r = column(pen);
        let mut top = FIRST + ROW * 3.0 + 24.0;
        let words = |top: f32| area(r.left() + INSET, top, r.width() - INSET * 2.0, 110.0);
        if let Some(detail) = &spotify.detail {
            pen.paragraph(words(top), detail, BODY, pen.p.warning);
            top += 120.0;
        }
        if spotify.connect_device != SignInState::SignedIn {
            pen.paragraph(words(top), SPOTIFY_HINT, BODY, pen.p.text_dim);
        }
    }

    /// What the car reports.
    fn draw_vehicle(&mut self, pen: &Pen<'_>) {
        let (v, imperial) = (&self.state.vehicle, self.imperial());
        let unknown = || "Not known".to_owned();
        let warm = v.outside_temp_c.map(|t| t.value);
        let range = v.range_km.map(|r| r.value);
        let fuel = v.fuel_level_pct.map(|f| f.value);
        let rows = [
            (
                "Outside temperature",
                warm.map(|t| format::temperature(t, imperial)),
            ),
            ("Range", range.map(|r| format::range(r, imperial))),
            ("Fuel", fuel.map(format::percent)),
        ];
        let mut group = Group::new(pen, FIRST, rows.len());
        for (name, value) in rows {
            let value = value.unwrap_or_else(unknown);
            group.row(pen, name, None, End::Value(&value), false);
        }
    }

    /// Network, assistant and software, to read only.
    fn draw_about(&mut self, pen: &Pen<'_>) {
        let s = self.state.settings.clone().unwrap_or_default();
        let or = |text: &Option<String>, else_: &str| match text {
            Some(text) => text.clone(),
            None => else_.to_owned(),
        };
        let mut rows = vec![
            ("Wi-Fi", or(&s.wifi_ssid, "Not connected")),
            (
                "Internet",
                if s.online { "Reachable" } else { "Offline" }.to_owned(),
            ),
            (
                "Assistant",
                if s.assistant_enabled { "On" } else { "Off" }.to_owned(),
            ),
        ];
        if let Some(spend) = s.assistant_spend {
            let (today, month) = assistant_cost(spend);
            rows.push(("Assistant today", today));
            rows.push(("Assistant this month", month));
        }
        rows.push(("OpenAI key", or(&s.openai_key, "Missing")));
        rows.push(("Software", s.version.clone()));
        let mut group = Group::new(pen, FIRST, rows.len());
        for (name, value) in rows {
            group.row(pen, name, None, End::Value(&value), false);
        }
    }

    /// Bluetooth itself, and what it does with the phone.
    pub(crate) fn draw_bluetooth(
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
        pen.title("Bluetooth", true, column(pen).right());
        let s = self.state.settings.clone().unwrap_or_default();
        let on = s.bluetooth;
        let mut group = Group::new(pen, FIRST, 3);
        for (name, hint, key, value, enabled) in [
            (
                "Bluetooth",
                "Off also ends hands-free calls in the car",
                "phone.bluetooth",
                on,
                true,
            ),
            (
                "Connect my phone automatically",
                "As soon as the car is on, the last phone first",
                "phone.auto_connect",
                s.phone_auto_connect,
                on,
            ),
            (
                "Play phone audio in the car",
                "Music and videos on the phone, not calls",
                "phone.play_audio",
                s.phone_audio,
                on,
            ),
        ] {
            // What is off with Bluetooth shows as off.
            let end = End::Switch(value && enabled);
            if group.row(pen, name, Some(hint), end, enabled) {
                a.push(set(key, json!(!value)));
            }
        }
        let call = &self.state.call;
        let state = match &call.phone_name {
            _ if !on => "Bluetooth is off",
            Some(name) if call.phone_connected => name,
            None if call.phone_connected => "Connected",
            _ => "Not connected",
        };
        let mut phone = Group::new(pen, FIRST + ROW * 3.0 + 24.0, 2);
        phone.row(pen, "Phone", None, End::Value(state), false);
        if phone.row(pen, "Pair a phone", None, End::Leads(""), true) {
            a.push(UiAction::Open(Screen::Pairing));
        }
    }

    /// Theme, size of the apps, movement, and the launcher as it was in the
    /// beginning.
    pub(crate) fn draw_display(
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
        pen.title("Display", true, column(pen).right());
        let look = self.look();
        let mut group = Group::new(pen, FIRST, 3);
        let themes = [ThemeMode::Auto, ThemeMode::Light, ThemeMode::Dark];
        let chosen = themes.iter().position(|mode| *mode == look.theme);
        let names = ["Auto", "Day", "Night"];
        if let Some(i) = group.choices(pen, "Colours", &names, chosen) {
            a.push(set("shell.theme", json!(["auto", "light", "dark"][i])));
        }
        let names = APP_SIZES.map(|percent| format!("{percent} %"));
        let names = names.each_ref().map(String::as_str);
        let chosen = APP_SIZES
            .iter()
            .position(|percent| *percent == look.app_size_pct);
        if let Some(i) = group.choices(pen, "App size", &names, chosen) {
            a.push(UiAction::Zoom(APP_SIZES[i]));
        }
        let reduced = look.reduce_motion;
        if group.row(pen, "Reduce motion", None, End::Switch(reduced), true) {
            a.push(set("shell.reduce_motion", json!(!reduced)));
        }
        let mut apps = Group::new(pen, FIRST + ROW * 3.0 + 24.0, 1);
        let end = End::Value("Every app where it was at first");
        if apps.row(pen, "Reset app layout", None, end, true) {
            a.push(set("shell.home", json!(HomeLayout::default())));
        }
    }

    /// Pairing: HTTP code for "send from iPhone", Bluetooth discoverability and passkey.
    pub(crate) fn draw_pairing(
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
        let all = area(
            LEFT,
            FIRST,
            pen.g.width - RIGHT - LEFT,
            pen.g.height - FIRST,
        );
        pen.title("Pairing", true, all.right());
        let pairing = self.state.pairing.clone();
        let send = |command| UiAction::Send(ShellCommand::Pairing(command));
        let half = (all.width() - 20.0) / 2.0;
        let height = all.height() - EDGE;
        let card = |i: f32| area(all.left() + (half + 20.0) * i, FIRST, half, height);
        let room = half - INSET * 2.0;
        let left = Align2::LEFT_CENTER;
        let bottom = card(0.0).bottom() - 10.0;

        // Both cards end below the last button.
        let grounds = [pen.fill_later(), pen.fill_later()];

        // HTTP: the code the phone types in, plus the URL, and open/close.
        let r = card(0.0);
        let (x, mut y) = (r.left() + INSET, r.top());
        let heading = "Send from iPhone";
        pen.bold(x, y + 44.0, left, heading, HEADING, p.text, room);
        y += 88.0;
        if let Some(code) = &pairing.http_code {
            let code = format_code(code);
            pen.bold(x, y + 30.0, left, &code, TITLE, p.accent, room);
            let url = pairing.http_url.clone().unwrap_or_default();
            pen.text(x, y + 88.0, left, &url, BODY, p.text, room);
            if let Some(secs) = pairing.http_code_expires_s {
                let text = format!("Expires in {}", format::duration_s(f64::from(secs)));
                pen.text(x, y + 134.0, left, &text, SMALL_TEXT, p.text_dim, room);
            }
            y += 166.0;
        }
        let (label, look, command) = if pairing.http_code.is_some() {
            (
                "Stop pairing",
                Look::Danger,
                PairingCommand::CancelHttpPairing,
            )
        } else {
            ("Show code", Look::Primary, PairingCommand::StartHttpPairing)
        };
        if pen.button(area(x, y, room, MAIN_TOUCH), label, None, look, true) {
            a.push(send(command));
        }
        y += MAIN_TOUCH + EDGE;
        for device in pairing.http_devices.iter().take(MAX_DEVICES) {
            let r = area(x, y, room, MAIN_TOUCH);
            if r.bottom() > bottom {
                break;
            }
            let label = format!("Remove {}", device.name);
            if pen.button(r, &label, None, Look::Normal, true) {
                let device_id = device.device_id.clone();
                a.push(send(PairingCommand::RevokeHttpDevice { device_id }));
            }
            y += MAIN_TOUCH + EDGE;
        }

        // Bluetooth: discoverable toggle, passkey confirmation, paired phones.
        let first_end = y;
        let r = card(1.0);
        let (x, mut y) = (r.left() + INSET, r.top());
        let heading = "Bluetooth phone";
        pen.bold(x, y + 44.0, left, heading, HEADING, p.text, room);
        y += 88.0;
        if let Some(passkey) = &pairing.bluetooth_passkey {
            let who = pairing.bluetooth_candidate.as_deref();
            let text = format!("{} wants to pair", who.unwrap_or("A phone"));
            pen.text(x, y + 18.0, left, &text, BODY, p.text, room);
            let code = format_code(passkey);
            pen.bold(x, y + 78.0, left, &code, TITLE, p.accent, room);
            y += 118.0;
            let w = (room - EDGE) / 2.0;
            for (i, label, look, accept) in [
                (0.0, "Matches", Look::Ok, true),
                (1.0, "No match", Look::Danger, false),
            ] {
                let r = area(x + (w + EDGE) * i, y, w, MAIN_TOUCH);
                if pen.button(r, label, None, look, true) {
                    a.push(send(PairingCommand::ConfirmBluetoothPasskey { accept }));
                }
            }
            y += MAIN_TOUCH + EDGE;
        }
        let (label, command) = if pairing.bluetooth_discoverable {
            ("Stop searching", PairingCommand::CancelBluetoothPairing)
        } else {
            ("Add a phone", PairingCommand::StartBluetoothPairing)
        };
        let icon = Some(IconKind::Bluetooth);
        let r = area(x, y, room, MAIN_TOUCH);
        if pen.button(r, label, icon, Look::Primary, true) {
            a.push(send(command));
        }
        y += MAIN_TOUCH + EDGE;
        for (address, name) in pairing.bluetooth_devices.iter().take(MAX_DEVICES) {
            let r = area(x, y, room, MAIN_TOUCH);
            if r.bottom() > bottom {
                break;
            }
            let label = format!("Forget {name}");
            if pen.button(r, &label, None, Look::Normal, true) {
                let address = address.clone();
                a.push(send(PairingCommand::ForgetBluetoothDevice { address }));
            }
            y += MAIN_TOUCH + EDGE;
        }
        let end = first_end.max(y) + EDGE;
        for (i, kept) in [0.0, 1.0].into_iter().zip(grounds) {
            let ground = card(i).with_max_y(end);
            pen.fill_kept(kept, ground, GROUP_RADIUS, p.raised);
        }
    }
}

/// The way to play without signing in on the car's screen.
const SPOTIFY_HINT: &str =
    "Or open Spotify on your phone, tap the devices icon and choose this car";

/// Name, state and whether a tap does something, for one Spotify sign-in. A tap
/// while the page is open starts again, and one when signed in signs in anew (for
/// example with another account).
fn spotify_label(
    account: SpotifyAccount,
    state: SignInState,
) -> (&'static str, &'static str, bool) {
    let name = match account {
        SpotifyAccount::WebApi => "Spotify library",
        SpotifyAccount::ConnectDevice => "Spotify player",
    };
    let (text, enabled) = match state {
        SignInState::Unavailable => ("Not available", false),
        SignInState::SignedOut => ("Sign in", true),
        SignInState::InProgress => ("Waiting, tap to retry", true),
        SignInState::SignedIn => ("Signed in", true),
    };
    (name, text, enabled)
}

/// What the assistant has cost today and this month.
fn assistant_cost(spend: AssistantSpend) -> (String, String) {
    let today = format!("${:.2}", spend.today_usd);
    let budget = spend.daily_budget_usd;
    let today = if spend.is_exhausted() {
        format!("{today} of ${budget:.2}, used up")
    } else if budget > 0.0 {
        format!("{today} of ${budget:.2}")
    } else {
        today
    };
    (today, format!("${:.2}", spend.month_usd))
}

/// Groups a code in threes for reading aloud: "123 456".
fn format_code(code: &str) -> String {
    let digits: Vec<char> = code.chars().filter(|c| !c.is_whitespace()).collect();
    if digits.len() <= 3 {
        return digits.into_iter().collect();
    }
    let (head, tail) = digits.split_at(digits.len() / 2);
    format!(
        "{} {}",
        head.iter().collect::<String>(),
        tail.iter().collect::<String>()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::testing::{demo, take_targets, tap};

    #[test]
    fn a_sign_in_says_its_state_in_words() {
        let shown = spotify_label(SpotifyAccount::WebApi, SignInState::SignedIn);
        assert_eq!(shown, ("Spotify library", "Signed in", true));
        let shown = spotify_label(SpotifyAccount::ConnectDevice, SignInState::SignedOut);
        assert_eq!(shown, ("Spotify player", "Sign in", true));
    }

    /// Taps the target that `what` names on a page of the settings, and carries
    /// out what that asks for.
    fn tap_row(app: &mut ShellApp, size: (u32, u32), what: &str) -> Vec<UiAction> {
        let l = app.layout(size.0, size.1);
        let palette = app.palette();
        let draw = |app: &mut ShellApp, at| {
            take_targets();
            tap(&l, at, |ui, a| match app.stack.current() {
                Screen::Display => app.draw_display(ui, &l, &palette, a),
                Screen::Bluetooth => app.draw_bluetooth(ui, &l, &palette, a),
                Screen::Pairing => app.draw_pairing(ui, &l, &palette, a),
                _ => app.draw_settings(ui, &l, &palette, a),
            })
        };
        draw(app, egui::pos2(-9.0, -9.0));
        let all = take_targets();
        let found = all.iter().find(|(_, name)| name.contains(what));
        let at = found.unwrap_or_else(|| panic!("no {what} in {all:?}")).0;
        let actions = draw(app, at.center());
        for action in actions.clone() {
            app.apply(action);
        }
        app.pump(0);
        actions
    }

    const SIZES: [(u32, u32); 3] = [(800, 480), (1334, 882), (1920, 882)];

    fn set_to(key: &str, value: serde_json::Value) -> [UiAction; 1] {
        [set(key, value)]
    }

    #[test]
    fn both_spotify_sign_ins_start_from_their_page() {
        for (row, account) in [
            ("Spotify library", SpotifyAccount::WebApi),
            ("Spotify player", SpotifyAccount::ConnectDevice),
        ] {
            for size in SIZES {
                let mut app = demo();
                app.open(Screen::Settings);
                app.pump(0);
                assert!(tap_row(&mut app, size, "\"Spotify\"").is_empty());
                assert_eq!(app.stack.page(), SettingsPage::Spotify);
                let sign_in = ShellCommand::Spotify(SpotifyCommand::SignIn { account });
                let actions = tap_row(&mut app, size, row);
                assert_eq!(actions, [UiAction::Send(sign_in)]);
            }
        }
    }

    #[test]
    fn a_sign_in_that_is_not_available_does_nothing() {
        let mut app = demo();
        app.open(Screen::Settings);
        app.stack.open_page(SettingsPage::Spotify);
        app.state.spotify.web_api = SignInState::Unavailable;
        assert!(tap_row(&mut app, SIZES[0], "Spotify library").is_empty());
    }

    #[test]
    fn the_cost_of_the_assistant_and_its_budget_are_told() {
        let mut spend = AssistantSpend {
            today_usd: 0.25,
            month_usd: 3.5,
            daily_budget_usd: 2.0,
        };
        let told = |spend| assistant_cost(spend).0;
        assert_eq!(
            assistant_cost(spend),
            ("$0.25 of $2.00".into(), "$3.50".into())
        );
        spend.daily_budget_usd = 0.0;
        assert_eq!(told(spend), "$0.25");
        spend.daily_budget_usd = 0.25;
        assert!(told(spend).contains("used up"));
    }

    #[test]
    fn every_page_is_one_tap_away_and_its_circle_leads_back() {
        for size in SIZES {
            for (row, page) in [
                ("Driving", SettingsPage::Driving),
                ("\"Spotify\"", SettingsPage::Spotify),
                ("Vehicle", SettingsPage::Vehicle),
                ("About", SettingsPage::About),
            ] {
                let mut app = demo();
                app.open(Screen::Settings);
                tap_row(&mut app, size, row);
                assert_eq!(app.stack.page(), page);
                tap_row(&mut app, size, "back-circle");
                assert_eq!(app.stack.page(), SettingsPage::Main);
                assert_eq!(app.stack.current(), Screen::Settings);
            }
            for (row, screen) in [
                ("Bluetooth", Screen::Bluetooth),
                ("Display", Screen::Display),
            ] {
                let mut app = demo();
                app.open(Screen::Settings);
                tap_row(&mut app, size, row);
                assert_eq!(app.stack.current(), screen);
                if screen == Screen::Bluetooth {
                    tap_row(&mut app, size, "Pair a phone");
                    assert_eq!(app.stack.current(), Screen::Pairing);
                    tap_row(&mut app, size, "back-circle");
                }
                tap_row(&mut app, size, "back-circle");
                assert_eq!(app.stack.current(), Screen::Settings);
            }
        }
    }

    #[test]
    fn the_size_of_the_apps_is_sent_and_stays_chosen() {
        for size in SIZES {
            let mut app = demo();
            app.open(Screen::Display);
            let sent = |percent| [UiAction::Zoom(percent)];
            for (name, percent) in [("125 %", 125), ("150 %", 150)] {
                assert_eq!(tap_row(&mut app, size, name), sent(percent));
                assert!(app.sent.contains(&ShellCommand::Zoom { percent }));
            }
            assert!(tap_row(&mut app, size, "150 %").is_empty(), "it holds now");
            app.apply(UiAction::Home);
            app.open(Screen::Display);
            assert_eq!(tap_row(&mut app, size, "100 %"), sent(100));
        }
    }

    #[test]
    fn the_choices_and_switches_send_their_settings() {
        for size in SIZES {
            let mut app = demo();
            app.state.settings.as_mut().unwrap().imperial_units = true;
            app.open(Screen::Settings);
            app.stack.open_page(SettingsPage::Driving);
            let metric = set_to("general.units", json!("metric"));
            assert_eq!(tap_row(&mut app, size, "Km"), metric);
            let video = !app.state.settings.as_ref().unwrap().allow_video_in_motion;
            let video = set_to("safety.allow_video_in_motion", json!(video));
            assert_eq!(tap_row(&mut app, size, "Video while"), video);
            app.open(Screen::Display);
            let night = set_to("shell.theme", json!("dark"));
            assert_eq!(tap_row(&mut app, size, "Night"), night);
            let reset = set_to("shell.home", json!(HomeLayout::default()));
            assert_eq!(tap_row(&mut app, size, "Reset"), reset);
        }
    }

    #[test]
    fn the_bluetooth_switches_send_their_settings() {
        let mut app = demo();
        app.open(Screen::Bluetooth);
        app.pump(0);
        for (name, key) in [
            ("Play phone", "phone.play_audio"),
            ("Connect my", "phone.auto_connect"),
            ("\"Bluetooth\"", "phone.bluetooth"),
        ] {
            let off = set_to(key, json!(false));
            assert_eq!(tap_row(&mut app, SIZES[0], name), off);
        }
        // Without Bluetooth the other two have nothing to switch.
        assert!(tap_row(&mut app, SIZES[0], "Play phone").is_empty());
    }

    #[test]
    fn codes_are_grouped_for_reading() {
        assert_eq!(format_code("123456"), "123 456");
        assert_eq!(format_code("12"), "12");
        assert_eq!(format_code(""), "");
    }
}
