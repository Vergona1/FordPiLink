//! Settings (runtime toggles the daemon validates) and the pairing screen.
//! The shell holds no secrets: the pairing code is shown only while the daemon is
//! offering it, and nothing here displays or edits a key.

use egui::{Align2, Rect, Ui, pos2, vec2};
use serde_json::json;

use carlink_core::ipc::PairingCommand;
use carlink_core::{NavApp, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::screen::Screen;
use crate::theme::Palette;
use crate::ui::widgets::{self, Look};

impl ShellApp {
    /// Settings: toggles and read-only status.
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

        let row_h = l.touch_px * 0.95;
        let top = content.top() + l.touch_px * 1.0;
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
            let r = (i / 2) as f32;
            let rect = Rect::from_min_size(
                pos2(
                    content.left() + (col_w + l.gap) * col,
                    top + (row_h + l.gap) * r,
                ),
                vec2(col_w, row_h),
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
            let look = if *on { Look::Selected } else { Look::Normal };
            if widgets::button(ui, rect, &shown, None, look, true, p, l.body_text) {
                a.push(UiAction::Send(ShellCommand::SetSetting {
                    key: (*key).to_owned(),
                    value: value.clone(),
                }));
            }
        }

        // Read-only status.
        let status_top = top + (row_h + l.gap) * 3.0 + l.gap * 2.0;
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
                if s.assistant_enabled {
                    "on".to_owned()
                } else {
                    "off".to_owned()
                },
            ),
            (
                "OpenAI key".to_owned(),
                s.openai_key.clone().unwrap_or_else(|| "missing".to_owned()),
            ),
            (
                "Spotify".to_owned(),
                s.spotify_account
                    .clone()
                    .unwrap_or_else(|| "not signed in".to_owned()),
            ),
            ("Software".to_owned(), s.version.clone()),
        ];
        for (i, (label, value)) in lines.iter().enumerate() {
            let y = status_top + l.body_text * 1.8 * i as f32;
            widgets::text(
                &painter,
                pos2(content.left(), y),
                Align2::LEFT_TOP,
                label,
                l.body_text,
                p.text_dim,
            );
            widgets::text(
                &painter,
                pos2(content.left() + col_w * 0.5, y),
                Align2::LEFT_TOP,
                &widgets::truncate(value, 40),
                l.body_text,
                p.text,
            );
        }

        let pairing = Rect::from_min_size(
            pos2(content.right() - l.touch_px * 4.0, content.top()),
            vec2(l.touch_px * 4.0, l.touch_px * 0.8),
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
                    vec2(half - l.gap * 4.0, l.touch_px * 0.9),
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
                    vec2(half - l.gap * 4.0, l.touch_px * 0.9),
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
        let mut y = left.top() + l.touch_px * 3.2;
        for device in pairing.http_devices.iter().take(3) {
            let rect = Rect::from_min_size(pos2(x, y), vec2(half - l.gap * 4.0, l.touch_px * 0.8));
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
            y += l.touch_px * 0.9;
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
            let yes = Rect::from_min_size(pos2(x, y), vec2(w, l.touch_px * 0.9));
            let no = Rect::from_min_size(pos2(x + w + l.gap, y), vec2(w, l.touch_px * 0.9));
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
            y += l.touch_px * 1.1;
        }
        let toggle_label = if pairing.bluetooth_discoverable {
            "Stop discoverable"
        } else {
            "Make discoverable"
        };
        let toggle = Rect::from_min_size(pos2(x, y), vec2(bt_w, l.touch_px * 0.9));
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
        y += l.touch_px * 1.0;
        for (address, name) in pairing.bluetooth_devices.iter().take(3) {
            let rect = Rect::from_min_size(pos2(x, y), vec2(bt_w, l.touch_px * 0.8));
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
            y += l.touch_px * 0.9;
        }
    }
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
    use super::format_code;

    #[test]
    fn codes_are_grouped_for_reading() {
        assert_eq!(format_code("123456"), "123 456");
        assert_eq!(format_code("12"), "12");
        assert_eq!(format_code(""), "");
    }
}
