//! Settings (runtime toggles the daemon validates, the Spotify sign-ins) and the
//! pairing screen.
//! The shell holds no secrets: the pairing code is shown only while the daemon is
//! offering it, and nothing here displays or edits a key.

use egui::{Align2, Rect, Ui, pos2, vec2};
use serde_json::json;

use carlink_core::config::ThemeMode;
use carlink_core::ipc::{PairingCommand, SpotifyCommand};
use carlink_core::{AssistantSpend, HomeLayout, NavApp, ShellCommand, SignInState, SpotifyAccount};

use crate::app::{ShellApp, UiAction};
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::screen::Screen;
use crate::theme::Palette;
use crate::ui::widgets::{self, Look};

/// Smallest distance between two status lines, px.
const MIN_STATUS_PITCH: f32 = 19.0;

impl ShellApp {
    /// Settings: toggles, the two Spotify sign-ins, and read-only status.
    pub(crate) fn draw_settings(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        let content = l.content_rect();
        let painter = ui.painter().clone();
        widgets::text(
            &painter,
            pos2(content.left(), content.top()),
            Align2::LEFT_TOP,
            "Settings",
            l.title_text,
            p.text,
        );
        let s = self.state.settings.clone().unwrap_or_default();

        // The way to everything that is tedious to type in a car comes first.
        let entry = "Set up with your phone";
        let icon = Some(IconKind::Phone);
        let look = Look::Primary;
        if widgets::button(ui, row_rect(l, 0), entry, icon, look, true, p, l.body_text) {
            a.push(UiAction::PhoneSetup(true));
        }

        let col_w = (content.width() - l.gap) / 2.0;
        let toggles: [(&str, bool, &str, serde_json::Value); 4] = [
            (
                "Video while moving",
                s.allow_video_in_motion,
                "safety.allow_video_in_motion",
                json!(!s.allow_video_in_motion),
            ),
            (
                "Keyboard while moving",
                s.allow_keyboard_in_motion,
                "safety.allow_keyboard_in_motion",
                json!(!s.allow_keyboard_in_motion),
            ),
            (
                "Imperial units",
                s.imperial_units,
                "general.units",
                json!(if s.imperial_units {
                    "metric"
                } else {
                    "imperial"
                }),
            ),
            (
                "Default navigation: Waze",
                s.default_nav_app == NavApp::Waze,
                "nav.default_app",
                json!(if s.default_nav_app == NavApp::Waze {
                    "google_maps"
                } else {
                    "waze"
                }),
            ),
        ];
        for (i, (label, on, key, value)) in toggles.iter().enumerate() {
            let col = (i % 2) as f32;
            let row = row_rect(l, 1 + i / 2);
            let rect = Rect::from_min_size(
                row.min + vec2((col_w + l.gap) * col, 0.0),
                vec2(col_w, row.height()),
            );
            let text = if i == 3 {
                "Default navigation".to_owned()
            } else {
                (*label).to_owned()
            };
            let value_label = if i == 3 {
                if s.default_nav_app == NavApp::Waze {
                    "Waze"
                } else {
                    "Google Maps"
                }
            } else if *on {
                "On"
            } else {
                "Off"
            };
            let shown = format!("{text}: {value_label}");
            let look = toggle_look(*on);
            if widgets::button(ui, rect, &shown, None, look, true, p, l.body_text) {
                a.push(UiAction::Send(ShellCommand::SetSetting {
                    key: (*key).to_owned(),
                    value: value.clone(),
                }));
            }
        }

        // Spotify has two sign-ins. The daemon opens the page in the browser on the
        // Pi; when it is done, or on Back, this screen shows again.
        let spotify = self.state.spotify.clone();
        for (account, rect) in spotify_buttons(l) {
            let state = match account {
                SpotifyAccount::WebApi => spotify.web_api,
                SpotifyAccount::ConnectDevice => spotify.connect_device,
            };
            let (label, look, enabled) = spotify_label(account, state);
            if widgets::button(ui, rect, &label, None, look, enabled, p, l.body_text) {
                a.push(UiAction::Send(ShellCommand::Spotify(
                    SpotifyCommand::SignIn { account },
                )));
            }
        }

        let mut status_top = row_rect(l, 3).bottom() + l.gap;
        if spotify.connect_device != SignInState::SignedIn {
            let size =
                widgets::fit_size(&painter, SPOTIFY_HINT, l.body_text * 0.9, content.width());
            widgets::text(
                &painter,
                pos2(content.left(), status_top),
                Align2::LEFT_TOP,
                SPOTIFY_HINT,
                size.max(MIN_TEXT),
                p.text_dim,
            );
            status_top += l.body_text * 1.4;
        }
        status_top += l.gap;

        // Read-only status. The lines get closer (and smaller) on a short screen; the
        // last ones are left out rather than drawn too small to read.
        let exhausted = s.assistant_spend.is_some_and(|c| c.is_exhausted());
        let lines = [
            (
                "Wi-Fi".to_owned(),
                s.wifi_ssid
                    .clone()
                    .unwrap_or_else(|| "not connected".to_owned()),
            ),
            (
                "Internet".to_owned(),
                if s.online {
                    "reachable".to_owned()
                } else {
                    "offline".to_owned()
                },
            ),
            (
                "Assistant".to_owned(),
                assistant_line(s.assistant_enabled, s.assistant_spend),
            ),
            (
                "OpenAI key".to_owned(),
                s.openai_key.clone().unwrap_or_else(|| "missing".to_owned()),
            ),
            (
                "Spotify".to_owned(),
                spotify
                    .detail
                    .clone()
                    .or_else(|| s.spotify_account.clone())
                    .unwrap_or_else(|| "no account".to_owned()),
            ),
            ("Software".to_owned(), s.version.clone()),
        ];
        let room = content.bottom() - status_top;
        let pitch = (room / lines.len() as f32).clamp(MIN_STATUS_PITCH, l.body_text * 1.8);
        let shown = (room / pitch).floor().max(0.0) as usize;
        let size = (pitch / 1.25).clamp(MIN_TEXT, l.body_text.max(MIN_TEXT));
        let value_x = content.left() + col_w * 0.5;
        for (i, (label, value)) in lines.iter().take(shown).enumerate() {
            let y = status_top + pitch * i as f32;
            let warn = match label.as_str() {
                "Assistant" => exhausted,
                "Spotify" => spotify.detail.is_some(),
                _ => false,
            };
            widgets::text(
                &painter,
                pos2(content.left(), y),
                Align2::LEFT_TOP,
                label,
                size,
                p.text_dim,
            );
            widgets::text(
                &painter,
                pos2(value_x, y),
                Align2::LEFT_TOP,
                &widgets::fit_text(&painter, value, size, content.right() - value_x),
                size,
                if warn { p.warning } else { p.text },
            );
        }

        let pairing = Rect::from_min_size(
            pos2(content.right() - l.touch_px * 3.6, content.top()),
            vec2(l.touch_px * 3.6, l.touch_px),
        );
        if widgets::button(
            ui,
            pairing,
            "Pairing",
            Some(IconKind::Link),
            Look::Normal,
            true,
            p,
            l.body_text,
        ) {
            a.push(UiAction::Open(Screen::Pairing));
        }
        let display = pairing.translate(vec2(-pairing.width() - l.gap, 0.0));
        let look = Look::Normal;
        if widgets::button(ui, display, "Display", None, look, true, p, l.body_text) {
            a.push(UiAction::Open(Screen::Display));
        }
    }

    /// Theme, movement, and the launcher as it was in the beginning.
    pub(crate) fn draw_display(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        let content = l.content_rect();
        let painter = ui.painter().clone();
        let at = content.left_top();
        widgets::text(
            &painter,
            at,
            Align2::LEFT_TOP,
            "Display",
            l.title_text,
            p.text,
        );
        let look = self.look();
        let theme = |mode| look.theme == mode;
        let (still, reduced) = (!look.moving_background, look.reduce_motion);
        // Name, key, and per choice its text, value and whether it holds now.
        type Choice<'a> = (&'a str, serde_json::Value, bool);
        let rows: [(&str, &str, Vec<Choice<'_>>); 4] = [
            (
                "Colours",
                "shell.theme",
                vec![
                    ("Auto", json!("auto"), theme(ThemeMode::Auto)),
                    ("Day", json!("light"), theme(ThemeMode::Light)),
                    ("Night", json!("dark"), theme(ThemeMode::Dark)),
                ],
            ),
            (
                "Background",
                "shell.moving_background",
                vec![
                    ("Moving", json!(true), !still),
                    ("Still", json!(false), still),
                ],
            ),
            (
                "Motion",
                "shell.reduce_motion",
                vec![
                    ("Full", json!(false), !reduced),
                    ("Reduced", json!(true), reduced),
                ],
            ),
            (
                "App layout",
                "shell.home",
                vec![("Reset app layout", json!(HomeLayout::default()), false)],
            ),
        ];
        let row_h = l.touch_px;
        let split = content.left() + content.width() * 0.3;
        for (i, (name, key, choices)) in rows.into_iter().enumerate() {
            let top = content.top() + (l.touch_px + l.gap) * (i as f32 + 1.0);
            widgets::text(
                &painter,
                pos2(content.left(), top + row_h / 2.0),
                Align2::LEFT_CENTER,
                name,
                l.body_text,
                p.text,
            );
            let width = (content.right() - split - l.gap * 2.0) / 3.0;
            for (n, (label, value, on)) in choices.into_iter().enumerate() {
                let rect = Rect::from_min_size(
                    pos2(split + (width + l.gap) * n as f32, top),
                    vec2(width, row_h),
                );
                let look = if on { Look::Primary } else { Look::Normal };
                if widgets::button(ui, rect, label, None, look, true, p, l.body_text) && !on {
                    a.push(UiAction::Send(ShellCommand::SetSetting {
                        key: key.to_owned(),
                        value,
                    }));
                }
            }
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
        let content = l.content_rect();
        let painter = ui.painter().clone();
        let pairing = self.state.pairing.clone();
        widgets::text(
            &painter,
            pos2(content.left(), content.top()),
            Align2::LEFT_TOP,
            "Pairing",
            l.title_text,
            p.text,
        );

        let half = (content.width() - l.gap) / 2.0;
        let left = Rect::from_min_size(
            pos2(content.left(), content.top() + l.touch_px),
            vec2(half, content.height() - l.touch_px),
        );
        let right = Rect::from_min_size(
            pos2(left.right() + l.gap, left.top()),
            vec2(half, left.height()),
        );

        // HTTP: the code the phone types in, plus the URL, and open/close.
        widgets::card(&painter, left, p.surface);
        let x = left.left() + l.gap * 2.0;
        widgets::text(
            &painter,
            pos2(x, left.top() + l.gap * 2.0),
            Align2::LEFT_TOP,
            "Send from iPhone",
            l.body_text * 1.1,
            p.text,
        );
        match &pairing.http_code {
            Some(code) => {
                widgets::text(
                    &painter,
                    pos2(x, left.top() + l.touch_px * 0.9),
                    Align2::LEFT_TOP,
                    &format_code(code),
                    l.title_text * 1.3,
                    p.accent,
                );
                let url = pairing.http_url.clone().unwrap_or_default();
                widgets::text(
                    &painter,
                    pos2(x, left.top() + l.touch_px * 1.8),
                    Align2::LEFT_TOP,
                    &widgets::truncate(&url, 36),
                    l.body_text,
                    p.text_dim,
                );
                if let Some(secs) = pairing.http_code_expires_s {
                    let text = format!("Expires in {}", crate::format::duration_s(f64::from(secs)));
                    widgets::text(
                        &painter,
                        pos2(x, left.top() + l.touch_px * 2.5),
                        Align2::LEFT_TOP,
                        &text,
                        l.body_text * 0.85,
                        p.text_dim,
                    );
                }
                let cancel = Rect::from_min_size(
                    pos2(x, left.bottom() - l.touch_px * 1.1),
                    vec2(half - l.gap * 4.0, l.touch_px),
                );
                if widgets::button(
                    ui,
                    cancel,
                    "Stop pairing",
                    None,
                    Look::Danger,
                    true,
                    p,
                    l.body_text,
                ) {
                    a.push(UiAction::Send(ShellCommand::Pairing(
                        PairingCommand::CancelHttpPairing,
                    )));
                }
            }
            None => {
                let start = Rect::from_min_size(
                    pos2(x, left.bottom() - l.touch_px * 1.1),
                    vec2(half - l.gap * 4.0, l.touch_px),
                );
                if widgets::button(
                    ui,
                    start,
                    "Show code",
                    Some(IconKind::Link),
                    Look::Primary,
                    true,
                    p,
                    l.body_text,
                ) {
                    a.push(UiAction::Send(ShellCommand::Pairing(
                        PairingCommand::StartHttpPairing,
                    )));
                }
            }
        }
        let mut y = left.top() + l.touch_px * 3.0;
        for device in pairing.http_devices.iter().take(3) {
            let rect = Rect::from_min_size(pos2(x, y), vec2(half - l.gap * 4.0, l.touch_px));
            if rect.bottom() > left.bottom() - l.touch_px * 1.1 {
                break;
            }
            let name = widgets::truncate(&device.name, 20);
            let id = device.device_id.clone();
            if widgets::button(
                ui,
                rect,
                &format!("Remove {name}"),
                None,
                Look::Normal,
                true,
                p,
                l.body_text * 0.9,
            ) {
                a.push(UiAction::Send(ShellCommand::Pairing(
                    PairingCommand::RevokeHttpDevice { device_id: id },
                )));
            }
            y += l.touch_px + l.gap;
        }

        // Bluetooth: discoverable toggle, passkey confirmation, paired phones.
        widgets::card(&painter, right, p.surface);
        let x = right.left() + l.gap * 2.0;
        widgets::text(
            &painter,
            pos2(x, right.top() + l.gap * 2.0),
            Align2::LEFT_TOP,
            "Bluetooth phone",
            l.body_text * 1.1,
            p.text,
        );
        let mut y = right.top() + l.touch_px * 0.9;
        let bt_w = right.width() - l.gap * 4.0;
        if let Some(passkey) = &pairing.bluetooth_passkey {
            let who = pairing
                .bluetooth_candidate
                .clone()
                .unwrap_or_else(|| "A phone".to_owned());
            widgets::text(
                &painter,
                pos2(x, y),
                Align2::LEFT_TOP,
                &widgets::truncate(&format!("{who} wants to pair"), 32),
                l.body_text,
                p.text,
            );
            y += l.body_text * 1.6;
            widgets::text(
                &painter,
                pos2(x, y),
                Align2::LEFT_TOP,
                &format_code(passkey),
                l.title_text,
                p.accent,
            );
            y += l.touch_px * 0.9;
            let w = (bt_w - l.gap) / 2.0;
            let yes = Rect::from_min_size(pos2(x, y), vec2(w, l.touch_px));
            let no = Rect::from_min_size(pos2(x + w + l.gap, y), vec2(w, l.touch_px));
            if widgets::button(ui, yes, "Matches", None, Look::Ok, true, p, l.body_text) {
                a.push(UiAction::Send(ShellCommand::Pairing(
                    PairingCommand::ConfirmBluetoothPasskey { accept: true },
                )));
            }
            if widgets::button(ui, no, "No match", None, Look::Danger, true, p, l.body_text) {
                a.push(UiAction::Send(ShellCommand::Pairing(
                    PairingCommand::ConfirmBluetoothPasskey { accept: false },
                )));
            }
            y += l.touch_px + l.gap;
        }
        let toggle_label = if pairing.bluetooth_discoverable {
            "Stop discoverable"
        } else {
            "Make discoverable"
        };
        let toggle = Rect::from_min_size(pos2(x, y), vec2(bt_w, l.touch_px));
        if widgets::button(
            ui,
            toggle,
            toggle_label,
            Some(IconKind::Link),
            Look::Normal,
            true,
            p,
            l.body_text,
        ) {
            let command = if pairing.bluetooth_discoverable {
                PairingCommand::CancelBluetoothPairing
            } else {
                PairingCommand::StartBluetoothPairing
            };
            a.push(UiAction::Send(ShellCommand::Pairing(command)));
        }
        y += l.touch_px + l.gap;
        for (address, name) in pairing.bluetooth_devices.iter().take(3) {
            let rect = Rect::from_min_size(pos2(x, y), vec2(bt_w, l.touch_px));
            if rect.bottom() > right.bottom() {
                break;
            }
            let label = widgets::truncate(&format!("Forget {name}"), 28);
            if widgets::button(
                ui,
                rect,
                &label,
                None,
                Look::Normal,
                true,
                p,
                l.body_text * 0.9,
            ) {
                a.push(UiAction::Send(ShellCommand::Pairing(
                    PairingCommand::ForgetBluetoothDevice {
                        address: address.clone(),
                    },
                )));
            }
            y += l.touch_px + l.gap;
        }
    }
}

/// Smallest text, px.
const MIN_TEXT: f32 = 15.0;

/// The way to play without signing in on the car's screen.
const SPOTIFY_HINT: &str =
    "Or open Spotify on your phone, tap the devices icon and choose this car";

/// Row `n` of the settings, below the title: the phone setup, two rows of
/// switches, Spotify.
pub(crate) fn row_rect(l: &Layout, n: usize) -> Rect {
    let content = l.content_rect();
    let y = content.top() + (l.touch_px + l.gap) * (n as f32 + 1.0);
    Rect::from_min_size(pos2(content.left(), y), vec2(content.width(), l.touch_px))
}

/// A switch: filled with the accent while it is on, like a chosen value.
const fn toggle_look(on: bool) -> Look {
    if on { Look::Primary } else { Look::Normal }
}

/// Where the two Spotify buttons sit.
fn spotify_buttons(l: &Layout) -> [(SpotifyAccount, Rect); 2] {
    let row = row_rect(l, 3);
    let col_w = (row.width() - l.gap) / 2.0;
    let left = Rect::from_min_size(row.min, vec2(col_w, row.height()));
    [
        (SpotifyAccount::WebApi, left),
        (
            SpotifyAccount::ConnectDevice,
            left.translate(vec2(col_w + l.gap, 0.0)),
        ),
    ]
}

/// Label, look and whether a tap does something, for one Spotify sign-in. A tap
/// while the page is open starts again, and one when signed in signs in anew (for
/// example with another account).
fn spotify_label(account: SpotifyAccount, state: SignInState) -> (String, Look, bool) {
    let name = match account {
        SpotifyAccount::WebApi => "Spotify library",
        SpotifyAccount::ConnectDevice => "Spotify player",
    };
    let (text, look, enabled) = match state {
        SignInState::Unavailable => ("not available", Look::Normal, false),
        SignInState::SignedOut => ("sign in", Look::Normal, true),
        SignInState::InProgress => ("waiting, tap to retry", Look::Normal, true),
        SignInState::SignedIn => ("signed in", toggle_look(true), true),
    };
    (format!("{name}: {text}"), look, enabled)
}

/// The assistant line: on or off, and what it has cost.
fn assistant_line(enabled: bool, spend: Option<AssistantSpend>) -> String {
    let state = if enabled { "on" } else { "off" };
    let Some(spend) = spend else {
        return state.to_owned();
    };
    let budget = if spend.is_exhausted() {
        format!(" of ${:.2}, budget used up", spend.daily_budget_usd)
    } else if spend.daily_budget_usd > 0.0 {
        format!(" of ${:.2}", spend.daily_budget_usd)
    } else {
        String::new()
    };
    format!(
        "{state} · today ${:.2}{budget} · month ${:.2}",
        spend.today_usd, spend.month_usd
    )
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
    use crate::ui::testing::{demo, tap};

    #[test]
    fn switches_are_readable_on_and_off() {
        let (_, signed_in, _) = spotify_label(SpotifyAccount::WebApi, SignInState::SignedIn);
        for p in [Palette::DARK, Palette::LIGHT] {
            for look in [toggle_look(true), toggle_look(false), signed_in] {
                let (fill, text) = widgets::colours(look, &p);
                assert!(crate::theme::contrast(text, fill) >= 4.5, "{look:?}");
            }
        }
    }

    #[test]
    fn both_spotify_sign_ins_start_from_settings() {
        for index in 0..2 {
            let mut app = demo();
            app.open(Screen::Settings);
            app.pump(0);
            let l = app.layout(800, 480);
            let (account, rect) = spotify_buttons(&l)[index];
            let palette = app.palette();
            let actions = tap(&l, rect.center(), |ui, a| {
                app.draw_settings(ui, &l, &palette, a)
            });
            let expected = ShellCommand::Spotify(SpotifyCommand::SignIn { account });
            assert_eq!(actions, [UiAction::Send(expected)]);
        }
    }

    #[test]
    fn a_sign_in_that_is_not_available_does_nothing() {
        let mut app = demo();
        app.state.spotify.web_api = SignInState::Unavailable;
        let l = app.layout(800, 480);
        let (_, rect) = spotify_buttons(&l)[0];
        let palette = app.palette();
        let actions = tap(&l, rect.center(), |ui, a| {
            app.draw_settings(ui, &l, &palette, a)
        });
        assert!(actions.is_empty());
    }

    #[test]
    fn the_assistant_line_shows_the_cost_and_the_budget() {
        assert_eq!(assistant_line(true, None), "on");
        assert_eq!(assistant_line(false, None), "off");
        let mut spend = AssistantSpend {
            today_usd: 0.25,
            month_usd: 3.5,
            daily_budget_usd: 2.0,
        };
        assert_eq!(
            assistant_line(true, Some(spend)),
            "on · today $0.25 of $2.00 · month $3.50"
        );
        spend.daily_budget_usd = 0.0;
        assert_eq!(
            assistant_line(true, Some(spend)),
            "on · today $0.25 · month $3.50"
        );
        spend.daily_budget_usd = 0.25;
        assert!(assistant_line(true, Some(spend)).contains("budget used up"));
    }

    #[test]
    fn codes_are_grouped_for_reading() {
        assert_eq!(format_code("123456"), "123 456");
        assert_eq!(format_code("12"), "12");
        assert_eq!(format_code(""), "");
    }
}
