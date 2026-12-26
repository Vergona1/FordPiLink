//! Settings (runtime toggles the daemon validates, the Spotify sign-ins) and the
//! pairing screen. One column with one level per page, as in CarPlay.
//! The shell holds no secrets: the pairing code is shown only while the daemon is
//! offering it, and nothing here displays or edits a key.

use egui::{Align2, Rect, Ui};
use serde_json::json;

use carlink_core::apps::MediaSource;
use carlink_core::config::{MapQuality, ThemeMode};
use carlink_core::ipc::{CallCommand, PairingCommand, SpotifyCommand};
use carlink_core::{
    AppId, AssistantSpend, ContactsRead, HomeLayout, NavApp, ShellCommand, SignInState,
    SpotifyAccount,
};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::screen::grid::{EDGE, Pen, area, around};
use crate::screen::{Screen, SettingsPage};
use crate::sizes::settings::{GROUP_RADIUS, LEFT, NAME, RIGHT, ROW, SWITCH};
use crate::sizes::{BODY, HEADING, MAIN_TOUCH, MIN_TEXT, MIN_TOUCH, SMALL_TEXT, TITLE, frame};
use crate::theme::Palette;
use crate::tiles;
use crate::ui::calls;
use crate::ui::home::paint_app;
use crate::ui::places::page_title;
use crate::ui::roll::{Frame, Lying, TOP_BAR};
use crate::ui::widgets::Look;

/// Top of the first group, below the title.
pub(super) const FIRST: f32 = frame::TOP;
/// Free space at both ends of a row.
pub(super) const INSET: f32 = 30.0;
/// How large Android apps can draw, per cent.
const APP_SIZES: [u16; 3] = [100, 125, 150];
/// How long a button to forget a device asks for a second tap, and how soon after the
/// first one that counts, ms.
pub(crate) const FORGET_ASKS_MS: u64 = 5_000;
const FORGET_SOON_MS: u64 = 400;
/// Asks for a second tap before all apps start anew.
pub(crate) const ALL_APPS: &str = "all apps";
/// Edge of the icon of an app in a row, and width and height of a row's button.
const ICON: f32 = 72.0;
const BUTTON: egui::Vec2 = egui::vec2(230.0, 76.0);
/// Paired phones shown of each kind.
const MAX_DEVICES: usize = 3;

/// What a row of the settings shows at its right end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End<'a> {
    /// A switch, on or off.
    Switch(bool),
    /// The value that holds now.
    Value(&'a str),
    /// The same, and it says that something went wrong.
    Trouble(&'a str),
    /// A value, and a tap leads to a page of its own.
    Leads(&'a str),
    /// Words of what a tap does at once.
    Action(&'a str),
}

/// What a button in a row is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Button<'a> {
    /// The word on it.
    Does(&'a str),
    /// It asks for a second tap.
    Asks,
}

/// A group of rows below the title, and which of them come next.
pub(super) struct Group {
    /// The list they lie in, if they move with one.
    list: Option<Lying>,
    left: f32,
    width: f32,
    top: f32,
    next: usize,
    count: usize,
    /// Height of a row.
    row: f32,
}

impl Group {
    /// Draws the ground of `count` rows from `top` on.
    pub(super) fn new(pen: &Pen<'_>, top: f32, count: usize) -> Self {
        Self::of(pen, top, count, ROW)
    }

    fn of(pen: &Pen<'_>, top: f32, count: usize, row: f32) -> Self {
        let r = column(pen);
        let group = area(r.left(), top, r.width(), row * count as f32);
        pen.fill(group, GROUP_RADIUS, pen.p.raised);
        for i in 1..count {
            let line = area(
                r.left() + INSET,
                top + row * i as f32 - frame::LINE,
                r.width() - INSET * 2.0,
                frame::LINE,
            );
            pen.fill(line, 0.0, pen.p.edge);
        }
        Self {
            list: None,
            left: r.left(),
            width: r.width(),
            top,
            next: 0,
            count,
            row,
        }
    }

    /// The same as a part of a list that a finger moves. `pen` draws only where one
    /// sees the list.
    pub(super) fn lying(pen: &Pen<'_>, list: Lying, top: f32, count: usize) -> Self {
        Self::lying_of(pen, list, top, count, ROW)
    }

    fn lying_of(pen: &Pen<'_>, list: Lying, top: f32, count: usize, row: f32) -> Self {
        Self {
            list: Some(list),
            ..Self::of(pen, top, count, row)
        }
    }

    /// The place of the next row.
    pub(super) fn place(&mut self) -> Rect {
        debug_assert!(self.next < self.count, "a row below its ground");
        let top = self.top + self.row * self.next as f32;
        self.next += 1;
        area(self.left, top, self.width, self.row)
    }

    /// The next row: its name, words below it, and what is at its end. All of it
    /// is the target. Returns `true` on the frame it is tapped.
    pub(super) fn row(
        &mut self,
        pen: &Pen<'_>,
        name: &str,
        hint: Option<&str>,
        end: End<'_>,
        enabled: bool,
    ) -> bool {
        self.row_of(pen, ("setting", name), name, hint, end, enabled)
    }

    /// The same for a row whose name is not the only one: `salt` tells it apart.
    pub(super) fn row_of(
        &mut self,
        pen: &Pen<'_>,
        salt: impl std::hash::Hash + std::fmt::Debug,
        name: &str,
        hint: Option<&str>,
        end: End<'_>,
        enabled: bool,
    ) -> bool {
        let (r, p) = (self.place(), &pen.p);
        // Of a row at the edge of a list only the part that one sees takes a tap.
        let reach = self.list.map_or(Some(r), |list| list.reach(r));
        let response = reach.map(|reach| pen.hit(reach, salt));
        if let Some(response) = response.as_ref().filter(|_| enabled) {
            pen.press(r, GROUP_RADIUS, response);
        }
        let (mut right, cy) = (r.right() - INSET, r.center().y);
        let quiet = p.text_dim;
        match end {
            End::Trouble(value) => {
                let room = r.width() * 0.5;
                pen.text(
                    right,
                    cy,
                    Align2::RIGHT_CENTER,
                    value,
                    BODY,
                    p.warning,
                    room,
                );
                right -= pen.width(value, BODY).min(room) + 38.0;
                pen.icon(IconKind::Warning, right, cy, 44.0, p.warning);
                right -= 22.0;
            }
            End::Switch(on) => {
                let track = area(right - SWITCH.x, cy - SWITCH.y / 2.0, SWITCH.x, SWITCH.y);
                let radius = SWITCH.y / 2.0;
                let (fill, ink) = match (enabled, on) {
                    (true, true) => (p.accent, p.on_accent),
                    _ => (p.text_dim.gamma_multiply(0.5), egui::Color32::WHITE),
                };
                pen.fill(track, radius, fill);
                let cx = if on {
                    track.right() - radius
                } else {
                    track.left() + radius
                };
                let knob = around(cx, cy, SWITCH.y - 10.0, SWITCH.y - 10.0);
                pen.fill(knob, radius, ink);
                right = track.left();
            }
            End::Value(value) | End::Leads(value) | End::Action(value) => {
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
        // Only a switch that cannot be used is greyed out; a value is there to read.
        let off = !enabled && matches!(end, End::Switch(_));
        let ink = match end {
            _ if off => quiet,
            End::Action(_) => p.accent,
            _ => p.text,
        };
        words(pen, (r.left() + INSET, right - 24.0, cy), name, hint, ink);
        enabled && response.is_some_and(|r| r.clicked())
    }

    /// The next row: the icon of an app, a name, words below it, and a button. Only
    /// the button takes a tap: a finger that moves the list must not start a thing.
    pub(super) fn button(
        &mut self,
        pen: &Pen<'_>,
        app: Option<&AppId>,
        name: &str,
        hint: Option<&str>,
        button: Button<'_>,
    ) -> bool {
        let (r, p) = (self.place(), &pen.p);
        let cy = r.center().y;
        let pill = around(r.right() - 20.0 - BUTTON.x / 2.0, cy, BUTTON.x, BUTTON.y);
        let target = Rect::from_x_y_ranges(pill.x_range().expand(10.0), r.y_range());
        let part = self.list.map_or(Some(target), |list| list.reach(target));
        let response = part.map(|part| pen.hit(part, ("button", name)));
        let (word, ground, ink) = match button {
            Button::Does(word) => (word, p.surface_hi, p.text),
            Button::Asks => ("Tap again", p.danger_fill, egui::Color32::WHITE),
        };
        pen.fill(pill, BUTTON.y / 2.0, ground);
        if let Some(response) = &response {
            pen.press(pill, BUTTON.y / 2.0, response);
        }
        let (middle, c) = (Align2::CENTER_CENTER, pill.center());
        pen.text(c.x, c.y, middle, word, BODY, ink, BUTTON.x - 24.0);
        let mut x = r.left() + INSET;
        if let Some(app) = app {
            let icon = pen.g.rect(around(x + ICON / 2.0, cy, ICON, ICON));
            paint_app(&pen.painter, app, tiles::icon_for(app), icon, 1.0);
            x += ICON + 24.0;
        }
        words(pen, (x, target.left() - 14.0, cy), name, hint, p.text);
        response.is_some_and(|r| r.clicked())
    }

    /// The next row: its name, words below it, and pills to choose from. Returns the one
    /// that was tapped and does not hold already.
    pub(super) fn choices(
        &mut self,
        pen: &Pen<'_>,
        name: &str,
        hint: Option<&str>,
        choices: &[&str],
        chosen: Option<usize>,
    ) -> Option<usize> {
        let r = self.place();
        // Four of them need more room for their words.
        let share = if choices.len() > 3 { 0.66 } else { 0.6 };
        let step = (r.width() * share / choices.len().max(1) as f32).min(260.0);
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
        let x = r.left() + INSET;
        words(pen, (x, first - 20.0, cy), name, hint, pen.p.text);
        tapped
    }
}

/// The name of a row and the words below it, between two ends and round a height.
fn words(
    pen: &Pen<'_>,
    (x, end, cy): (f32, f32, f32),
    name: &str,
    hint: Option<&str>,
    ink: egui::Color32,
) {
    let (left, room) = (Align2::LEFT_CENTER, end - x);
    let Some(hint) = hint else {
        pen.text(x, cy, left, name, NAME, ink, room);
        return;
    };
    pen.text(x, cy - 20.0, left, name, NAME, ink, room);
    pen.text(x, cy + 24.0, left, hint, MIN_TEXT, pen.p.text_dim, room);
}

/// The one column of the settings.
pub(super) fn column(pen: &Pen<'_>) -> Rect {
    let width = pen.g.width - RIGHT - LEFT;
    area(LEFT, FIRST, width, pen.g.height - FIRST)
}

pub(super) fn set(key: &str, value: serde_json::Value) -> UiAction {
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
        let of_places = page_title(self, self.stack.page());
        let title = match self.stack.page() {
            SettingsPage::Main => return self.draw_settings_main(pen, a),
            SettingsPage::Places | SettingsPage::Place | SettingsPage::PlaceName => {
                of_places.as_deref().unwrap_or_default()
            }
            SettingsPage::Apps => "Apps",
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
            SettingsPage::Apps => self.draw_apps(pen, a),
            SettingsPage::Driving => self.draw_driving(pen, a),
            SettingsPage::Places => self.draw_places(pen, a),
            SettingsPage::Place => self.draw_place(pen, a),
            SettingsPage::PlaceName => {
                let now_ms = self.now_ms();
                self.draw_place_name(pen, l, a, now_ms);
            }
            SettingsPage::Spotify => self.draw_spotify(pen, a),
            SettingsPage::Vehicle => self.draw_vehicle(pen),
            SettingsPage::About => self.draw_about(pen),
        }
    }

    fn draw_settings_main(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        pen.title("Settings", false, column(pen).right());
        let s = self.state.settings.clone().unwrap_or_default();
        let phone_name = self.state.call.phone_name.clone();
        let phone = match &phone_name {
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
        let wifi = self.state.wifi.clone();
        let wifi = match (&wifi.joined, &wifi.joining) {
            _ if !wifi.available => s.wifi_ssid.as_deref().unwrap_or_default(),
            _ if !wifi.on => "Off",
            (_, Some(_)) => "Joining…",
            (Some(name), _) => name,
            _ => "Not connected",
        };
        let rows = [
            ("iPhone", phone, None, Some(Screen::Bluetooth)),
            ("Wi-Fi", wifi, None, Some(Screen::Wifi)),
            ("Display", theme, None, Some(Screen::Display)),
            ("Apps", "Restart", Some(SettingsPage::Apps), None),
            (
                "Driving",
                s.default_nav_app.display_name(),
                Some(SettingsPage::Driving),
                None,
            ),
            (
                "Places",
                if s.suggest_places { "On" } else { "Off" },
                Some(SettingsPage::Places),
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
                if self.state.offline() {
                    "No internet"
                } else {
                    ""
                },
                Some(SettingsPage::About),
                None,
            ),
        ];
        let count = rows.len() + 1;
        // Lower rows rather than one that is out of sight. More of them move.
        let room = pen.g.height - EDGE - FIRST;
        let row = (room / count as f32).clamp(MIN_TOUCH, ROW);
        let frame = Frame::down(pen, LEFT, TOP_BAR, FIRST).of(row, count);
        // The bar is there once the page was moved.
        let bar = self.list.y() > 0.5;
        let list = self.roll_page(pen, frame, bar);
        let pen = &pen.clipped(list.seen);
        let mut group = Group::lying_of(pen, list, list.first(), count, row);
        // The way to everything that is tedious to type in a car comes first.
        let keys = End::Leads("Keys and sign-ins");
        if group.row(pen, "Set up with your phone", None, keys, true) {
            a.push(UiAction::PhoneSetup(true));
        }
        let mut to = None;
        for (name, value, page, screen) in rows {
            if group.row(pen, name, None, End::Leads(value), true) {
                to = page;
                a.extend(screen.map(UiAction::Open));
            }
        }
        if let Some(page) = to {
            if page == SettingsPage::Places {
                return self.open_place_page(page);
            }
            self.list = crate::ui::roll::List::default();
            self.stack.open_page(page);
        }
    }

    /// Every app that can hang, and a button that starts it anew. Then all of them. Below
    /// YouTube is the switch that the full screen of a Short has as well.
    fn draw_apps(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        let restarts = |app: &AppId| {
            !matches!(
                app,
                AppId::Phone | AppId::Settings | AppId::Assistant | AppId::Home | AppId::Search
            )
        };
        let apps = tiles::launcher_tiles(&self.state.apps).into_iter();
        let apps: Vec<_> = apps
            .filter(|tile| tile.available && restarts(&tile.id))
            .collect();
        let shorts = usize::from(apps.iter().any(|tile| tile.id == AppId::YouTube));
        let rows = apps.len() + shorts;
        let gap = frame::GROUP_GAP;
        // The room between the groups counts as the head of the list.
        let frame = Frame {
            head: gap,
            ..Frame::down(pen, LEFT, TOP_BAR, FIRST).of(ROW, rows + 1)
        };
        let list = self.roll_page(pen, frame, true);
        let pen = &pen.clipped(list.seen);

        let mut group = Group::lying(pen, list, list.top, rows);
        for tile in &apps {
            let nav = &self.state.nav;
            let guides = nav.app.map(AppId::from_nav_app).as_ref() == Some(&tile.id);
            let route = nav.navigating && guides;
            let hint = route.then_some(if nav.destination.is_some() {
                "Your route stops for a moment"
            } else {
                // Nobody knows here where it goes, so nobody can start it again.
                "Your route ends"
            });
            let name = tile.title.as_str();
            let button = self.restart_button(name, route);
            if group.button(pen, Some(&tile.id), name, hint, button) && self.sure(name, route) {
                a.push(UiAction::RestartApp(tile.id.clone()));
            }
            if tile.id == AppId::YouTube {
                let on = (self.state.settings.as_ref()).is_some_and(|s| s.shorts_autoplay);
                let hint = Some(if on {
                    "The next one comes at the end"
                } else {
                    "Each one repeats"
                });
                if group.row(pen, "Autoplay Shorts", hint, End::Switch(on), true) {
                    a.push(set("apps.youtube.shorts_autoplay", json!(!on)));
                }
            }
        }
        let top = list.top + ROW * rows as f32 + gap;
        let mut group = Group::lying(pen, list, top, 1);
        let hint = Some(if self.state.nav.navigating {
            "Your route stops. About a minute"
        } else {
            "About a minute"
        });
        let button = self.restart_button(ALL_APPS, true);
        if group.button(pen, None, "Restart all apps", hint, button) && self.sure(ALL_APPS, true) {
            a.push(UiAction::Send(ShellCommand::RestartAll));
        }
    }

    /// The button that starts something anew. It asks again if something is `lost`.
    fn restart_button(&self, id: &str, lost: bool) -> Button<'static> {
        if lost && self.is_asked(id) {
            Button::Asks
        } else {
            Button::Does("Restart")
        }
    }

    /// A tap on that button counts: the second one if something is `lost`.
    fn sure(&mut self, id: &str, lost: bool) -> bool {
        !lost || self.second_tap(id)
    }

    /// Units, the navigation app, what is allowed while driving, and whether the
    /// last drive goes on.
    fn draw_driving(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        let s = self.state.settings.clone().unwrap_or_default();
        let mut group = Group::new(pen, FIRST, 7);
        let apps = ["Waze", "Google Maps"];
        let chosen = usize::from(s.default_nav_app != NavApp::Waze);
        if let Some(i) = group.choices(pen, "Navigation app", None, &apps, Some(chosen)) {
            let app = ["waze", "google_maps"][i];
            a.push(set("nav.default_app", json!(app)));
        }
        let hint = Some("When north stays at the top");
        if group.button(pen, None, "Waze map", hint, Button::Does("Fix")) {
            a.push(UiAction::Send(ShellCommand::TurnMapWithCar));
        }
        let units = ["Miles, °F", "Km, °C"];
        let chosen = usize::from(!s.imperial_units);
        if let Some(i) = group.choices(pen, "Units", None, &units, Some(chosen)) {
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
            (
                "Play music at startup",
                "general.play_at_start",
                s.play_at_start,
            ),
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
        let mut group = Group::new(pen, FIRST, 4);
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
        let on = settings.is_none_or(|s| s.phone_to_spotify);
        let (name, hint) = ("Move phone music to Spotify in the car", MOVE_HINT);
        if group.row(pen, name, Some(hint), End::Switch(on), true) {
            a.push(set("phone.to_spotify", json!(!on)));
        }
        let r = column(pen);
        let mut top = FIRST + ROW * 4.0 + frame::TILE_GAP;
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
                match s.online {
                    Some(true) => "Reachable",
                    Some(false) => "Offline",
                    None => "Not known yet",
                }
                .to_owned(),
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

    /// The page of the iPhone: calls, music and its lists with what is known of each.
    pub(crate) fn draw_iphone(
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
        let r = column(pen);
        pen.title("iPhone", true, r.right() - ASK_WIDTH - 24.0);
        let on = self.state.settings.as_ref().is_none_or(|s| s.bluetooth);
        let connected = on && self.state.call.phone_connected;
        let troubles = self.lists().iter().any(|(_, read)| trouble(*read));
        // Somebody may just have turned a switch on the phone.
        let now_ms = self.now_ms();
        let left = self.lists_awaited(now_ms).into_iter().flatten().max();
        if connected && (troubles || left.is_some()) {
            let ask = area(r.right() - ASK_WIDTH, 12.0, ASK_WIDTH, MAIN_TOUCH);
            let words = if left.is_some() {
                "Asking"
            } else {
                "Ask again"
            };
            if let Some(left) = left {
                let ctx = pen.ui.ctx();
                ctx.request_repaint_after(std::time::Duration::from_millis(left));
            }
            if pen.button(ask, words, None, Look::Primary, left.is_none()) {
                self.state.ask_lists(now_ms);
                a.push(UiAction::Send(ShellCommand::Call(CallCommand::ReadLists)));
            }
        }
        if self.is_turned_down() {
            let asked = self.connect_ask.look(now_ms);
            let words = if asked.answer_due {
                "Asking"
            } else {
                "Connect"
            };
            let ask = area(r.right() - ASK_WIDTH, 12.0, ASK_WIDTH, MAIN_TOUCH);
            let tapped = pen.button(ask, words, None, Look::Primary, !asked.answer_due);
            if tapped {
                self.connect_ask.tapped(now_ms);
            }
            if tapped || asked.again {
                let command = PairingCommand::ConnectBluetooth;
                a.push(UiAction::Send(ShellCommand::Pairing(command)));
            }
            let soon = std::time::Duration::from_secs(1);
            pen.ui.ctx().request_repaint_after(soon);
        }
        let rows = self.iphone_rows(crate::app::unix_ms());
        let mut group = Group::new(pen, FIRST, rows.len() + 1);
        for row in &rows {
            let end = if row.trouble {
                End::Trouble(&row.value)
            } else {
                End::Value(&row.value)
            };
            group.row(pen, row.name, row.hint.as_deref(), end, false);
        }
        let end = End::Leads(if on { "On" } else { "Off" });
        if group.row(pen, "Bluetooth", None, end, true) {
            a.push(UiAction::Open(Screen::BluetoothSwitches));
        }
        let hint = if connected {
            self.lists_hint()
        } else {
            self.is_turned_down().then_some(TRUCK_HINT)
        };
        if let Some(hint) = hint {
            let top = FIRST + ROW * (rows.len() + 1) as f32 + 16.0;
            let words = area(r.left() + INSET, top, r.width() - INSET * 2.0, 100.0);
            pen.paragraph(words, hint, SMALL_TEXT, pen.p.text_dim);
        }
    }

    /// The lists of the iPhone, and how the last read of each ended.
    fn lists(&self) -> [(&'static str, ContactsRead); 3] {
        let lists = &self.state.phone_lists;
        [
            ("Contacts", self.state.call.contacts),
            ("Favorites", lists.favourites_read),
            ("Recents", lists.calls_read),
        ]
    }

    /// How long the answer of each list is awaited after somebody asked, ms.
    fn lists_awaited(&self, now_ms: u64) -> [Option<u64>; 3] {
        let lists = &self.state.phone_lists;
        [
            lists.contacts_asked,
            lists.favourites_asked,
            lists.calls_asked,
        ]
        .map(|asked| self.state.awaits_list(asked, now_ms))
    }

    /// What helps when a list stays away.
    fn lists_hint(&self) -> Option<&'static str> {
        let reads = self.lists().map(|(_, read)| read);
        if reads.contains(&ContactsRead::LinkTaken) {
            return Some(LINK_HINT);
        }
        let off = reads.into_iter().any(calls::switch_may_be_off);
        off.then_some(SWITCH_HINT)
    }

    /// The iPhone is near and does not want to be connected here.
    fn is_turned_down(&self) -> bool {
        let on = self.state.settings.as_ref().is_none_or(|s| s.bluetooth);
        on && self.state.pairing.bluetooth_turned_down && !self.state.call.phone_connected
    }

    /// The lines of the iPhone's page. Only what the shell was told.
    fn iphone_rows(&self, now_ms: u64) -> [PhoneRow; 5] {
        let settings = self.state.settings.as_ref();
        let link = if settings.is_some_and(|s| !s.bluetooth) {
            Some("Bluetooth is off")
        } else if !self.state.call.phone_connected {
            Some("Not connected")
        } else {
            None
        };
        let song = self.state.now_playing.as_ref();
        let song = song.filter(|now| now.source == MediaSource::Phone);
        let music = match (link, song) {
            (Some(link), _) => link,
            _ if settings.is_some_and(|s| !s.phone_audio) => "Off",
            (None, Some(now)) if now.playing => "Playing",
            (None, Some(_)) => "Paused",
            (None, None) => "Nothing playing",
        };
        let plain = |name, value: &str| PhoneRow {
            name,
            value: value.to_owned(),
            ..PhoneRow::default()
        };
        // Contacts of an earlier drive are there before the first read.
        let some = !self.state.contacts.is_empty();
        let at = self.state.call.contacts_at_unix_ms;
        let at = at.filter(|_| self.state.clock_known());
        let at = at.map(|at| format::call_time(at, now_ms, self.imperial()));
        let mut awaited = self.lists_awaited(self.now_ms()).into_iter();
        let [contacts, favourites, recents] = self.lists().map(|(name, read)| {
            let contacts = name == "Contacts";
            if awaited.next().flatten().is_some() {
                return plain(name, "Asking");
            }
            let value = match read {
                ContactsRead::NotYet if contacts && some => "Ready",
                ContactsRead::NotYet => "Not read yet",
                ContactsRead::Read => "Ready",
                ContactsRead::Empty => "The phone sent none",
                ContactsRead::Refused => "The phone refused",
                ContactsRead::SwitchOff => "Not allowed on the phone",
                ContactsRead::LinkTaken => "The phone turned it down",
                ContactsRead::Timeout => "No answer",
                ContactsRead::NotReady | ContactsRead::Failed => "Failed",
            };
            let hint = if calls::switch_may_be_off(read) {
                let switch = match name {
                    "Contacts" => "Sync Contacts",
                    "Favorites" => "Phone Favorites",
                    _ => "Phone Recents",
                };
                Some(format!("Its switch: {switch}"))
            } else {
                let at = at.as_ref().filter(|_| contacts);
                at.map(|at| format!("Last read {at}"))
            };
            PhoneRow {
                hint,
                trouble: trouble(read),
                ..plain(name, value)
            }
        });
        let calls = if self.is_turned_down() {
            PhoneRow {
                trouble: true,
                ..plain("Calls", "Refused by your iPhone")
            }
        } else {
            plain("Calls", link.unwrap_or("Ready"))
        };
        [calls, plain("Music", music), contacts, favourites, recents]
    }

    /// Bluetooth itself, and what it does with the phone.
    pub(crate) fn draw_bluetooth_switches(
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
        let mut phone = Group::new(pen, FIRST + ROW * 3.0 + frame::GROUP_GAP, 2);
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
        let mut group = Group::new(pen, FIRST, 4);
        let themes = [ThemeMode::Auto, ThemeMode::Light, ThemeMode::Dark];
        let chosen = themes.iter().position(|mode| *mode == look.theme);
        let names = ["Auto", "Day", "Night"];
        if let Some(i) = group.choices(pen, "Appearance", None, &names, chosen) {
            a.push(set("shell.theme", json!(["auto", "light", "dark"][i])));
        }
        let names = APP_SIZES.map(|percent| format!("{percent}%"));
        let names = names.each_ref().map(String::as_str);
        let chosen = APP_SIZES
            .iter()
            .position(|percent| *percent == look.app_size_pct);
        if let Some(i) = group.choices(pen, "App size", None, &names, chosen) {
            a.push(UiAction::Zoom(APP_SIZES[i]));
        }
        let chosen = MapQuality::ALL.iter().position(|q| *q == look.map_quality);
        let names = ["Auto", "Sharp", "Balanced", "Smooth"];
        let scale = self.state.settings.as_ref().and_then(|s| s.map_scale_pct);
        let hint = match (look.map_quality, scale) {
            (MapQuality::Automatic, Some(scale)) => format!("Automatic, now {scale}%"),
            (MapQuality::Automatic, None) => "As sharp as it moves well".to_owned(),
            _ => "Smooth moves best".to_owned(),
        };
        if let Some(i) = group.choices(pen, "Map quality", Some(&hint), &names, chosen) {
            a.push(set("shell.map_quality", json!(MapQuality::ALL[i])));
        }
        let reduced = look.reduce_motion;
        if group.row(pen, "Reduce motion", None, End::Switch(reduced), true) {
            a.push(set("shell.reduce_motion", json!(!reduced)));
        }
        let mut apps = Group::new(pen, FIRST + ROW * 4.0 + frame::GROUP_GAP, 2);
        if apps.row(pen, "Side bar", None, End::Leads("Choose the apps"), true) {
            a.push(UiAction::Open(Screen::SideBar));
        }
        if let Some(before) = self.layout_before.clone() {
            let end = End::Action("The layout is reset");
            if apps.row(pen, "Undo reset", None, end, true) {
                self.layout_before = None;
                self.save_home(before);
            }
        } else {
            let end = End::Action("Back to the original order");
            if apps.row(pen, "Reset app layout", None, end, true) {
                self.layout_before = Some(look.home);
                self.save_home(HomeLayout::default());
            }
        }
    }

    /// Whether the button of this device was tapped for the second time. The first tap
    /// only asks, because the way back is to pair again.
    pub(super) fn forget(
        &mut self,
        pen: &Pen<'_>,
        r: Rect,
        verb: &str,
        name: &str,
        id: &str,
    ) -> bool {
        let asked = self.is_asked(id);
        let label = format!("{verb} {name}");
        let tapped = if asked {
            let label = format!("Tap again to {}", verb.to_lowercase());
            pen.button(r, &label, None, Look::Danger, true)
        } else {
            pen.button(r, &label, None, Look::Normal, true)
        };
        tapped && self.second_tap(id)
    }

    /// Since when this waits for a second tap, if it does.
    fn asked_since(&self, id: &str) -> Option<u64> {
        let (of, since) = self.forgets.as_ref()?;
        let waits = of == id && self.now_ms().saturating_sub(*since) < FORGET_ASKS_MS;
        waits.then_some(*since)
    }

    pub(super) fn is_asked(&self, id: &str) -> bool {
        self.asked_since(id).is_some()
    }

    /// Takes a tap on something that needs two. `true` for the second one.
    pub(super) fn second_tap(&mut self, id: &str) -> bool {
        let (now_ms, since) = (self.now_ms(), self.asked_since(id));
        // Two taps in a row are one that was meant for something else.
        let sure = since.is_some_and(|s| now_ms.saturating_sub(s) >= FORGET_SOON_MS);
        if sure {
            self.forgets = None;
        } else if since.is_none() {
            self.forgets = Some((id.to_owned(), now_ms));
        }
        sure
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
            if self.forget(pen, r, "Remove", &device.name, &device.device_id) {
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
            if self.forget(pen, r, "Forget", name, address) {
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

/// A line of the iPhone's page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PhoneRow {
    name: &'static str,
    value: String,
    /// Words below the name.
    hint: Option<String>,
    /// The value says that something went wrong.
    trouble: bool,
}

/// The last read of a list brought nothing.
fn trouble(read: ContactsRead) -> bool {
    !matches!(read, ContactsRead::NotYet | ContactsRead::Read)
}

/// Width of the button that asks the iPhone again.
const ASK_WIDTH: f32 = 260.0;

/// The way to the switches when a list is missing.
const SWITCH_HINT: &str = "On the iPhone open Settings > Bluetooth, tap (i) next to the car's name \
                           and turn on what is missing.";

/// What may help when the iPhone turns the link for calls down.
const TRUCK_HINT: &str = "The truck's Bluetooth may hold your iPhone. Disconnect it on the \
                          truck's phone page, then tap Connect.";

/// "Asking" stands this long after a tap on Connect. The phone answers in a second or two.
const CONNECT_MS: u64 = 6_000;
/// While its page is open the phone is asked again this often, since somebody may have
/// just disconnected it from the truck.
const CONNECT_EVERY_MS: u64 = 12_000;
/// But not for longer than this after the page opened or the last tap: the truck may have
/// a call right now.
const CONNECT_FOR_MS: u64 = 180_000;
/// Not drawn for this long, the page was closed in between.
const CONNECT_AWAY_MS: u64 = 5_000;

/// Asking the iPhone for its calls while its page is open.
#[derive(Debug, Default)]
pub(crate) struct ConnectAsk {
    seen_ms: Option<u64>,
    since_ms: u64,
    last_ms: u64,
    tapped_ms: Option<u64>,
}

/// What [`ConnectAsk::look`] found.
#[derive(Debug, PartialEq, Eq)]
struct Asked {
    /// It is time to ask again without a tap.
    again: bool,
    /// Somebody has just tapped.
    answer_due: bool,
}

impl ConnectAsk {
    /// Called with every picture of the page.
    fn look(&mut self, now_ms: u64) -> Asked {
        let seen = self.seen_ms.replace(now_ms);
        let away = seen.is_none_or(|at| now_ms.saturating_sub(at) > CONNECT_AWAY_MS);
        if away {
            (self.since_ms, self.tapped_ms) = (now_ms, None);
        }
        let ran = |at: u64| now_ms.saturating_sub(at);
        let again =
            away || (ran(self.last_ms) >= CONNECT_EVERY_MS && ran(self.since_ms) < CONNECT_FOR_MS);
        if again {
            self.last_ms = now_ms;
        }
        Asked {
            again,
            answer_due: self.tapped_ms.is_some_and(|at| ran(at) < CONNECT_MS),
        }
    }

    fn tapped(&mut self, now_ms: u64) {
        (self.since_ms, self.last_ms) = (now_ms, now_ms);
        self.tapped_ms = Some(now_ms);
    }
}

/// What may help when the iPhone turns the link for its contacts down.
const LINK_HINT: &str = "Another car kit may be reading your contacts. Disconnect the iPhone from the \
                         car's own Bluetooth";

/// What the switch for the music of the phone does.
const MOVE_HINT: &str = "With internet. Without it, your phone plays again";

/// The way to play without signing in on the car's screen.
const SPOTIFY_HINT: &str = "Or without signing in here: open Spotify on your phone, tap the devices icon and choose this car";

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
                Screen::SideBar => app.draw_side_bar_settings(ui, &l, &palette, a),
                Screen::Bluetooth => app.draw_iphone(ui, &l, &palette, a),
                Screen::BluetoothSwitches => app.draw_bluetooth_switches(ui, &l, &palette, a),
                Screen::Pairing => app.draw_pairing(ui, &l, &palette, a),
                Screen::Wifi => app.draw_wifi(ui, &l, &palette, a, 0),
                _ => app.draw_settings(ui, &l, &palette, a),
            })
        };
        draw(app, egui::pos2(-9.0, -9.0));
        let mut all = take_targets();
        if !all.iter().any(|(_, name)| name.contains(what)) {
            // It is further down.
            app.list.put(9_999.0);
            draw(app, egui::pos2(-9.0, -9.0));
            all = take_targets();
        }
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
    fn the_music_of_the_phone_is_kept_there_with_one_switch() {
        for size in SIZES {
            let mut app = demo();
            app.open(Screen::Settings);
            app.stack.open_page(SettingsPage::Spotify);
            let off = set_to("phone.to_spotify", json!(false));
            assert_eq!(tap_row(&mut app, size, "Move phone music"), off);
            app.state.settings.as_mut().unwrap().phone_to_spotify = false;
            let on = set_to("phone.to_spotify", json!(true));
            assert_eq!(tap_row(&mut app, size, "Move phone music"), on);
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
                ("\"Apps\"", SettingsPage::Apps),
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
                ("iPhone", Screen::Bluetooth),
                ("\"Wi-Fi\"", Screen::Wifi),
                ("Display", Screen::Display),
            ] {
                let mut app = demo();
                app.open(Screen::Settings);
                tap_row(&mut app, size, row);
                assert_eq!(app.stack.current(), screen);
                if screen == Screen::Bluetooth {
                    tap_row(&mut app, size, "\"Bluetooth\"");
                    assert_eq!(app.stack.current(), Screen::BluetoothSwitches);
                    tap_row(&mut app, size, "Pair a phone");
                    assert_eq!(app.stack.current(), Screen::Pairing);
                    tap_row(&mut app, size, "back-circle");
                    assert_eq!(app.stack.current(), Screen::BluetoothSwitches);
                    tap_row(&mut app, size, "back-circle");
                    assert_eq!(app.stack.current(), Screen::Bluetooth);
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
            for (name, percent) in [("125%", 125), ("150%", 150)] {
                assert_eq!(tap_row(&mut app, size, name), sent(percent));
                assert!(app.sent.contains(&ShellCommand::Zoom { percent }));
            }
            assert!(tap_row(&mut app, size, "150%").is_empty(), "it holds now");
            app.apply(UiAction::Home);
            app.open(Screen::Display);
            assert_eq!(tap_row(&mut app, size, "100%"), sent(100));
        }
    }

    #[test]
    fn the_choices_and_switches_send_their_settings() {
        for size in SIZES {
            let mut app = demo();
            app.state.settings.as_mut().unwrap().imperial_units = true;
            app.open(Screen::Settings);
            app.stack.open_page(SettingsPage::Driving);
            let turn = UiAction::Send(ShellCommand::TurnMapWithCar);
            assert_eq!(tap_row(&mut app, size, "Waze map"), [turn]);
            app.open(Screen::Settings);
            app.stack.open_page(SettingsPage::Driving);
            let metric = set_to("general.units", json!("metric"));
            assert_eq!(tap_row(&mut app, size, "Km"), metric);
            let video = !app.state.settings.as_ref().unwrap().allow_video_in_motion;
            let video = set_to("safety.allow_video_in_motion", json!(video));
            assert_eq!(tap_row(&mut app, size, "Video while"), video);
            app.open(Screen::Settings);
            app.stack.open_page(SettingsPage::Apps);
            for on in [true, false] {
                let chosen = set_to("apps.youtube.shorts_autoplay", json!(on));
                assert_eq!(tap_row(&mut app, size, "Autoplay"), chosen);
                app.pump(0);
            }
            app.open(Screen::Display);
            for (name, theme) in [("Auto", "auto"), ("Day", "light"), ("Night", "dark")] {
                let chosen = set_to("shell.theme", json!(theme));
                assert_eq!(tap_row(&mut app, size, name), chosen);
            }
            for (name, quality) in [
                ("Smooth", "smooth"),
                ("\"Map quality\", \"Auto\"", "automatic"),
                ("Sharp", "sharp"),
            ] {
                let chosen = set_to("shell.map_quality", json!(quality));
                assert_eq!(tap_row(&mut app, size, name), chosen);
            }
            let side_bar = [UiAction::Open(Screen::SideBar)];
            assert_eq!(tap_row(&mut app, size, "Side bar"), side_bar);
            tap_row(&mut app, size, "back-circle");
            assert_eq!(app.stack.current(), Screen::Display);
            let before = app.look().home;
            tap_row(&mut app, size, "Reset");
            assert_eq!(app.look().home, HomeLayout::default());
            // The next row is the way back, once.
            tap_row(&mut app, size, "Undo reset");
            assert_eq!(app.look().home, before);
            tap_row(&mut app, size, "Reset");
            app.apply(UiAction::Home);
            app.pump(0);
            assert_eq!(app.layout_before, None);
        }
    }

    #[test]
    fn a_tap_restarts_an_app_and_two_restart_them_all() {
        for size in SIZES {
            let open = |app: &mut ShellApp| {
                app.apply(UiAction::Home);
                app.open(Screen::Settings);
                app.stack.open_page(SettingsPage::Apps);
                app.pump(0);
            };
            let mut app = demo();
            app.set_clock(100);
            open(&mut app);
            for (name, id) in [
                ("\"Google Maps\"", AppId::GoogleMaps),
                ("\"Waze\"", AppId::Waze),
                ("\"YouTube\"", AppId::YouTube),
                ("\"Spotify\"", AppId::Spotify),
            ] {
                assert_eq!(
                    tap_row(&mut app, size, name),
                    [UiAction::RestartApp(id.clone())]
                );
                assert_eq!(
                    app.sent.last(),
                    Some(&ShellCommand::RestartApp { app: id.clone() })
                );
                open(&mut app);
            }
            // Only the buttons take a tap, and a screen of ours has none.
            let l = app.layout(size.0, size.1);
            let palette = app.palette();
            let mut draw = |at| {
                take_targets();
                tap(&l, at, |ui, a| app.draw_settings(ui, &l, &palette, a))
            };
            draw(egui::pos2(-9.0, -9.0));
            let all = take_targets();
            assert!(!all.iter().any(|(_, name)| name.contains("Destination")));
            let waze = all.iter().find(|(_, name)| name.contains("\"Waze\""));
            let button = waze.unwrap().0;
            let beside = egui::pos2(button.left() - 40.0, button.center().y);
            assert!(draw(beside).is_empty());
            assert!(tap_row(&mut app, size, "Restart all").is_empty());
            app.set_clock(1_000);
            app.pump(1_000);
            assert_eq!(
                tap_row(&mut app, size, "Restart all"),
                [UiAction::Send(ShellCommand::RestartAll)]
            );
        }
    }

    #[test]
    fn a_route_is_not_stopped_by_one_tap() {
        use carlink_core::nav::{Destination, DestinationSource};
        let lake = Destination::from_query("the lake", DestinationSource::Screen);
        for destination in [None, Some(lake)] {
            for (name, id, taps) in [
                ("\"Waze\"", AppId::Waze, 2),
                ("\"Google Maps\"", AppId::GoogleMaps, 1),
            ] {
                let mut app = demo();
                app.set_clock(100);
                app.open(Screen::Settings);
                app.stack.open_page(SettingsPage::Apps);
                app.pump(0);
                app.state.nav.navigating = true;
                app.state.nav.app = Some(NavApp::Waze);
                app.state.nav.destination = destination.clone();
                if taps == 2 {
                    assert!(tap_row(&mut app, SIZES[1], name).is_empty());
                    app.set_clock(1_000);
                }
                let restart = [UiAction::RestartApp(id)];
                assert_eq!(tap_row(&mut app, SIZES[1], name), restart);
            }
        }
    }

    #[test]
    fn a_phone_is_forgotten_with_a_second_tap_only() {
        let mut app = demo();
        app.open(Screen::Pairing);
        app.state.pairing.bluetooth_devices = vec![
            ("aa".into(), "Phone one".into()),
            ("bb".into(), "Two".into()),
        ];
        let gone = |address: &str| {
            let address = address.to_owned();
            [UiAction::Send(ShellCommand::Pairing(
                PairingCommand::ForgetBluetoothDevice { address },
            ))]
        };
        let size = SIZES[2];
        let mut tap = |ms, what| {
            app.set_clock(ms);
            app.pump(ms);
            let l = app.layout(size.0, size.1);
            let palette = app.palette();
            let mut draw = |at| {
                take_targets();
                tap(&l, at, |ui, a| app.draw_pairing(ui, &l, &palette, a))
            };
            draw(egui::pos2(-9.0, -9.0));
            let all = take_targets();
            let found = all.iter().find(|(_, name)| name.contains(what));
            let at = found.unwrap_or_else(|| panic!("no {what} in {all:?}")).0;
            draw(at.center())
        };
        assert!(tap(1_000, "Forget Phone one").is_empty());
        assert!(tap(1_200, "Tap again").is_empty(), "too soon to be meant");
        // Another phone asks for itself.
        assert!(tap(2_000, "Forget Two").is_empty());
        assert_eq!(tap(3_000, "Tap again"), gone("bb"));
        // The question does not wait for ever.
        assert!(tap(4_000, "Forget Two").is_empty());
        assert!(tap(4_000 + FORGET_ASKS_MS, "Forget Two").is_empty());
    }

    #[test]
    fn the_bluetooth_switches_send_their_settings() {
        let mut app = demo();
        app.open(Screen::BluetoothSwitches);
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
    fn the_page_of_the_iphone_tells_only_what_is_known() {
        let mut app = demo();
        const NOW: u64 = 1_800_000_000_000;
        app.state.contacts.clear();
        app.state.call.contacts = ContactsRead::NotYet;
        app.state.call.contacts_at_unix_ms = None;
        app.state.phone_lists = carlink_core::PhoneLists::default();
        let known = |app: &ShellApp| app.iphone_rows(NOW).map(|row| row.value);
        let not_yet = "Not read yet";
        // The song of the demo is Spotify's, not the phone's.
        let first = ["Ready", "Nothing playing", not_yet, not_yet, not_yet];
        assert_eq!(known(&app), first);
        app.open(Screen::Bluetooth);
        app.pump(0);
        assert_eq!(known(&app)[2..], ["Ready", not_yet, not_yet]);
        let now = app.state.now_playing.as_mut().expect("a song");
        (now.source, now.playing) = (MediaSource::Phone, true);
        assert_eq!(known(&app)[1], "Playing");
        app.state.settings.as_mut().unwrap().phone_audio = false;
        assert_eq!(known(&app)[1], "Off");
        // How the last read ended, and when one brought something.
        app.state.call.contacts_at_unix_ms = Some(NOW);
        let at = format::clock_text(NOW, app.imperial());
        let hint = app.iphone_rows(NOW)[2].hint.clone();
        assert_eq!(hint, Some(format!("Last read {at}")));
        assert_eq!(app.lists_hint(), None);
        for (read, value, hint) in [
            (
                ContactsRead::Refused,
                "The phone refused",
                Some(SWITCH_HINT),
            ),
            (
                ContactsRead::Empty,
                "The phone sent none",
                Some(SWITCH_HINT),
            ),
            (
                ContactsRead::LinkTaken,
                "The phone turned it down",
                Some(LINK_HINT),
            ),
            (ContactsRead::Timeout, "No answer", None),
            (ContactsRead::Read, "Ready", None),
        ] {
            for list in 0..3 {
                let ready = ContactsRead::Read;
                let lists = &mut app.state.phone_lists;
                let mut reads = [ready; 3];
                reads[list] = read;
                app.state.call.contacts = reads[0];
                (lists.favourites_read, lists.calls_read) = (reads[1], reads[2]);
                let p = app.palette();
                let bad = read != ready;
                let colour = if bad { p.warning } else { p.text_dim };
                assert_eq!(value_colour(&mut app, value), Some(colour));
                assert_eq!(
                    (known(&app)[2 + list].as_str(), app.lists_hint()),
                    (value, hint)
                );
                assert_eq!(app.iphone_rows(NOW)[2 + list].trouble, bad);
                // Asking again helps only when something is missing.
                let ask = UiAction::Send(ShellCommand::Call(CallCommand::ReadLists));
                app.open(Screen::Bluetooth);
                let targets = targets_of(&mut app);
                assert_eq!(targets.iter().any(|t| t.contains("Ask again")), bad);
                if bad {
                    let mut lists = app.state.phone_lists.clone();
                    assert_eq!(tap_row(&mut app, SIZES[0], "Ask again"), [ask]);
                    // It says so until the answers are there, and takes no more taps.
                    assert_eq!(known(&app)[2..], ["Asking"; 3]);
                    assert!(value_colour(&mut app, "Ask again").is_none());
                    assert!(tap_row(&mut app, SIZES[0], "Asking").is_empty());
                    lists.set_asked(true);
                    let tell = |app: &mut ShellApp, lists: &carlink_core::PhoneLists| {
                        app.show_event(carlink_core::ShellEvent::PhoneLists(lists.clone()));
                    };
                    tell(&mut app, &lists);
                    assert_eq!(known(&app)[2..], ["Asking"; 3]);
                    lists.set_asked(false);
                    tell(&mut app, &lists);
                    assert_eq!(known(&app)[2 + list], value);
                }
            }
        }
        app.state.pairing.bluetooth_turned_down = true;
        assert_eq!(known(&app)[0], "Ready", "it is connected after all");
        app.state.call.phone_connected = false;
        let turned_down = "Refused by your iPhone";
        assert_eq!(known(&app)[..2], [turned_down, "Not connected"]);
        assert!(value_colour(&mut app, TRUCK_HINT).is_some());
        app.state.pairing.bluetooth_turned_down = false;
        assert_eq!(known(&app)[..2], ["Not connected"; 2]);
        assert!(value_colour(&mut app, TRUCK_HINT).is_none());
        app.state.settings.as_mut().unwrap().bluetooth = false;
        assert_eq!(known(&app)[..2], ["Bluetooth is off"; 2]);
    }

    #[test]
    fn a_phone_that_refuses_can_be_asked_again_from_its_page() {
        let mut app = demo();
        app.open(Screen::Bluetooth);
        assert!(value_colour(&mut app, "Connect").is_none(), "it is here");
        app.state.call.phone_connected = false;
        app.state.pairing.bluetooth_turned_down = true;
        app.set_clock(20_000);
        let ask = || UiAction::Send(ShellCommand::Pairing(PairingCommand::ConnectBluetooth));
        assert!(tap_row(&mut app, SIZES[0], "Connect").contains(&ask()));
        assert!(value_colour(&mut app, "Asking").is_some());
        assert!(tap_row(&mut app, SIZES[0], "Asking").is_empty());
        app.set_clock(20_000 + CONNECT_MS);
        assert!(value_colour(&mut app, "Connect").is_some());
    }

    #[test]
    fn an_open_page_asks_the_phone_now_and_then_and_not_for_ever() {
        let mut ask = ConnectAsk::default();
        let asked = |ask: &mut ConnectAsk, from: u64, to: u64| {
            let times = (from..to).step_by(1_000).filter(|ms| ask.look(*ms).again);
            times.count()
        };
        assert_eq!(asked(&mut ask, 0, 36_000), 3, "at once, then every 12 s");
        assert_eq!(asked(&mut ask, 36_000, 600_000), 12, "3 minutes in all");
        ask.tapped(600_000);
        assert!(ask.look(600_500).answer_due);
        assert_eq!(asked(&mut ask, 601_000, 1_200_000), 14, "after a tap again");
        assert_eq!(asked(&mut ask, 1_300_000, 1_301_000), 1, "opened again");
    }

    /// What can be tapped on the page of the iPhone.
    fn targets_of(app: &mut ShellApp) -> Vec<String> {
        take_targets();
        let _ = value_colour(app, "");
        take_targets().into_iter().map(|(_, name)| name).collect()
    }

    /// The colour of the first of these words on the page of the iPhone.
    fn value_colour(app: &mut ShellApp, words: &str) -> Option<egui::Color32> {
        let (l, palette) = (app.layout(1334, 882), app.palette());
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            app.draw_iphone(ui, &l, &palette, &mut Vec::new());
        });
        out.textures_delta.clear();
        out.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text() == words => {
                Some(t.galley.job.sections[0].format.color)
            }
            _ => None,
        })
    }

    #[test]
    fn codes_are_grouped_for_reading() {
        assert_eq!(format_code("123456"), "123 456");
        assert_eq!(format_code("12"), "12");
        assert_eq!(format_code(""), "");
    }
}
