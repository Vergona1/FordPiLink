//! Phone: keypad dialling (digits, `*`, `#` and a leading `+`), the active-call
//! card with a DTMF keypad, and the contacts list with a name filter.
//!
//! While the name filter is being typed, the keyboard takes the full width of the
//! content area (its keys are then as large as on the search screen) with the
//! field and the matching contacts above it; the dial pad comes back on Done.

use egui::{Align2, Rect, Ui, pos2, vec2};

use carlink_core::ipc::CallCommand;
use carlink_core::{CallStatus, ShellCommand};

use crate::app::{ShellApp, UiAction};
use crate::dictation::Target;
use crate::format;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::theme::Palette;
use crate::ui::search::row;
use crate::ui::widgets::{self, Look};

const KEYPAD: [[&str; 3]; 4] = [
    ["1", "2", "3"],
    ["4", "5", "6"],
    ["7", "8", "9"],
    ["*", "0", "#"],
];

/// Longest number typed on the dial pad.
const MAX_DIGITS: usize = 24;

impl ShellApp {
    /// The phone screen.
    pub(crate) fn draw_phone(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let content = l.content_rect();
        let painter = ui.painter().clone();
        let call = self.state.call.clone();
        let in_call = call.status != CallStatus::Idle;
        if !in_call {
            self.call_keypad = false;
        }
        if self.contact_filter_open {
            self.draw_contact_filter(ui, l, p, a, content, in_call, now_ms);
            return;
        }

        // Left: call card when a call exists, else the dial pad.
        let split = content.left() + content.width() * 0.46;
        let left = Rect::from_min_max(content.left_top(), pos2(split - l.gap, content.bottom()));
        let right = Rect::from_min_max(pos2(split + l.gap, content.top()), content.right_bottom());

        if in_call {
            self.draw_call_card(ui, l, p, a, left, &call);
        } else {
            self.draw_dial_pad(ui, l, p, a, left);
        }

        // Right: contacts, with a refresh and a name filter.
        let header = Rect::from_min_size(right.left_top(), vec2(right.width(), l.touch_px));
        widgets::text(
            &painter,
            pos2(header.left(), header.center().y),
            Align2::LEFT_CENTER,
            "Contacts",
            l.title_text * 0.8,
            p.text,
        );
        let refresh = Rect::from_min_size(
            pos2(header.right() - l.touch_px * 2.4, header.top()),
            vec2(l.touch_px * 2.4, header.height()),
        );
        if widgets::button(
            ui,
            refresh,
            "Refresh",
            Some(IconKind::Refresh),
            Look::Normal,
            true,
            p,
            l.body_text * 0.9,
        ) {
            self.search_contacts(a);
        }

        let filter = Rect::from_min_size(
            pos2(right.left(), header.bottom() + l.gap),
            vec2(right.width(), l.touch_px),
        );
        widgets::text_field(
            &painter,
            filter,
            &self.contact_filter,
            "Filter by name",
            p,
            l.body_text,
            false,
        );
        if widgets::hit(ui, filter, "contact-filter").clicked() {
            self.contact_filter_open = true;
            self.keyboard = crate::keyboard::Keyboard::new();
            self.repeat.release();
            self.list_offset = 0;
        }

        let list_top = filter.bottom() + l.gap;
        let row_h = l.touch_px * 1.0;
        let pager_h = l.touch_px;
        let list_bottom = right.bottom() - pager_h - l.gap;
        let capacity = (((list_bottom - list_top) / row_h).floor().max(1.0)) as usize;
        let contacts = self.state.contacts.clone();
        if contacts.is_empty() {
            widgets::paragraph(
                &painter,
                Rect::from_min_size(
                    pos2(right.left(), list_top),
                    vec2(right.width(), row_h * 2.0),
                ),
                "No contacts yet. Connect a phone with Bluetooth, then refresh.",
                l.body_text,
                p.text_dim,
            );
        }
        let range = widgets::window(self.list_offset, contacts.len(), capacity);
        for (slot, index) in range.clone().enumerate() {
            let contact = &contacts[index];
            let rect = Rect::from_min_size(
                pos2(right.left(), list_top + row_h * slot as f32),
                vec2(right.width(), row_h - l.gap),
            );
            let number = contact.numbers.first().map(|n| n.number.clone());
            if row(
                ui,
                &painter,
                p,
                l,
                rect,
                &contact.name,
                number.as_deref(),
                index,
            ) && let Some(number) = number
            {
                self.dial(number, a);
            }
        }
        let pager_rect = Rect::from_min_size(
            pos2(right.left(), right.bottom() - pager_h),
            vec2(right.width(), pager_h),
        );
        widgets::pager(
            ui,
            pager_rect,
            &mut self.list_offset,
            contacts.len(),
            capacity,
            p,
            l.body_text,
        );
    }

    /// The name filter with its keyboard, over the whole content area: the field
    /// (with Done, and End while a call is up) at the top, the contacts that match
    /// what is typed so far, and the full-width keyboard at the bottom. Done or Go
    /// asks the daemon for the filtered list and returns to the dial pad.
    #[allow(clippy::too_many_arguments)]
    fn draw_contact_filter(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        content: Rect,
        in_call: bool,
        now_ms: u64,
    ) {
        let painter = ui.painter().clone();
        let geometry = l.search(content);
        let button_w = l.touch_px * 1.6;
        let mut field = geometry.field;
        let done = Rect::from_min_max(pos2(field.right() - button_w, field.top()), field.max);
        field.max.x = done.left() - l.gap;
        let end = in_call.then(|| {
            let rect = Rect::from_min_max(pos2(field.right() - button_w, field.top()), field.max);
            field.max.x = rect.left() - l.gap;
            rect
        });
        // During a call the microphone belongs to the call.
        if !in_call {
            let filter = self.contact_filter.clone();
            self.draw_mic(ui, l, p, &mut field, Target::Contacts, &filter, now_ms);
        }
        widgets::text_field(
            &painter,
            field,
            &self.contact_filter,
            "Filter contacts by name",
            p,
            l.body_text * 1.1,
            true,
        );
        let mut close = widgets::button(
            ui,
            done,
            "Done",
            None,
            Look::Primary,
            true,
            p,
            l.body_text * 0.9,
        );
        if let Some(end) = end
            && widgets::button(
                ui,
                end,
                "End",
                Some(IconKind::Close),
                Look::Danger,
                true,
                p,
                l.body_text * 0.9,
            )
        {
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::HangUp)));
        }

        // The contacts already on screen, narrowed as the name is typed.
        let list = Rect::from_min_max(
            pos2(content.left(), field.bottom() + l.gap),
            pos2(content.right(), geometry.keyboard.top() - l.gap),
        );
        let row_h = l.touch_px;
        let capacity = (list.height().max(0.0) / row_h).floor() as usize;
        let matches: Vec<(usize, carlink_core::Contact)> = self
            .state
            .contacts
            .iter()
            .enumerate()
            .filter(|(_, c)| name_matches(&c.name, &self.contact_filter))
            .take(capacity)
            .map(|(i, c)| (i, c.clone()))
            .collect();
        for (slot, (index, contact)) in matches.iter().enumerate() {
            let rect = Rect::from_min_size(
                pos2(list.left(), list.top() + row_h * slot as f32),
                vec2(list.width(), row_h - l.gap),
            );
            let number = contact.numbers.first().map(|n| n.number.clone());
            if row(
                ui,
                &painter,
                p,
                l,
                rect,
                &contact.name,
                number.as_deref(),
                *index,
            ) && let Some(number) = number
            {
                self.dial(number, a);
                close = true;
            }
        }

        let mut text = self.contact_filter.clone();
        let out = widgets::gated_keyboard(
            ui,
            geometry.keyboard,
            l,
            p,
            self.state.gates.keyboard_allowed,
            &mut self.keyboard,
            &mut self.repeat,
            &mut text,
            now_ms,
        );
        if out.edited {
            self.contact_filter = text;
        }
        if out.submit || close {
            self.close_contact_filter(a);
        }
    }

    /// The card for a call in progress or ringing: name, status, keypad, hold (or
    /// swap), and the call buttons. A call that waits meanwhile has its own card,
    /// drawn over every screen (`ui::overlay`).
    fn draw_call_card(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        left: Rect,
        call: &carlink_core::CallState,
    ) {
        let painter = ui.painter().clone();
        let name = call
            .name
            .clone()
            .or_else(|| call.number.clone())
            .unwrap_or_else(|| "Unknown".to_owned());
        widgets::text(
            &painter,
            pos2(left.left(), left.top()),
            Align2::LEFT_TOP,
            &widgets::fit_text(&painter, &name, l.title_text * 0.8, left.width()),
            l.title_text * 0.8,
            p.text,
        );
        let status = match call.status {
            CallStatus::Incoming => "Incoming call",
            CallStatus::Dialing => "Calling",
            CallStatus::Alerting => "Ringing",
            CallStatus::Active => "On call",
            CallStatus::Held => "On hold",
            CallStatus::Idle => "",
        };
        let elapsed = call.active_since_unix_ms.map(|start| {
            let now = crate::app::unix_ms();
            format::duration_s(now.saturating_sub(start) as f64 / 1000.0)
        });
        let line = match elapsed {
            Some(e) if call.status == CallStatus::Active => format!("{status} · {e}"),
            _ => status.to_owned(),
        };
        widgets::text(
            &painter,
            pos2(left.left(), left.top() + l.title_text * 1.2),
            Align2::LEFT_TOP,
            &line,
            l.body_text,
            p.text_dim,
        );

        let button_top = left.bottom() - l.touch_px * 1.1;
        // A third button, End all, when a second call is on hold behind this one.
        let columns = if self.second_call { 3.0 } else { 2.0 };
        let w = (left.width() - l.gap * (columns - 1.0)) / columns;
        let h = l.touch_px * 1.0;
        let first = Rect::from_min_size(pos2(left.left(), button_top), vec2(w, h));
        let second = first.translate(vec2(w + l.gap, 0.0));
        let third = second.translate(vec2(w + l.gap, 0.0));

        if call.status == CallStatus::Incoming {
            if widgets::button(
                ui,
                first,
                "Answer",
                Some(IconKind::Phone),
                Look::Ok,
                true,
                p,
                l.body_text,
            ) {
                a.push(UiAction::Send(ShellCommand::Call(CallCommand::Answer)));
            }
            if widgets::button(
                ui,
                second,
                "Decline",
                Some(IconKind::Close),
                Look::Danger,
                true,
                p,
                l.body_text,
            ) {
                a.push(UiAction::Send(ShellCommand::Call(CallCommand::HangUp)));
            }
            return;
        }

        // Mute follows the daemon's state, so it stays right after a reconnect.
        let muted = call.muted;
        if widgets::button(
            ui,
            first,
            if muted { "Unmute" } else { "Mute" },
            Some(IconKind::Mic),
            if muted { Look::Selected } else { Look::Normal },
            true,
            p,
            l.body_text,
        ) {
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::SetMuted {
                muted: !muted,
            })));
        }
        if widgets::button(
            ui,
            second,
            "End",
            Some(IconKind::Close),
            Look::Danger,
            true,
            p,
            l.body_text,
        ) {
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::HangUp)));
        }
        if self.second_call
            && widgets::button(
                ui,
                third,
                "End all",
                None,
                Look::Danger,
                true,
                p,
                l.body_text,
            )
        {
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::HangUpAll)));
        }

        // The DTMF keypad, for phone menus during the call.
        let toggle = Rect::from_min_size(
            pos2(left.left(), left.top() + l.title_text * 2.2),
            vec2(
                (l.touch_px * 2.6).min((left.width() - l.gap) / 2.0),
                l.touch_px,
            ),
        );
        if let Some(label) = hold_label(call.status, self.second_call) {
            let hold = toggle.translate(vec2(toggle.width() + l.gap, 0.0));
            if widgets::button(
                ui,
                hold,
                label,
                None,
                Look::Normal,
                true,
                p,
                l.body_text * 0.9,
            ) {
                a.push(UiAction::Send(ShellCommand::Call(CallCommand::Swap)));
            }
        }
        if widgets::button(
            ui,
            toggle,
            "Keypad",
            Some(IconKind::Keyboard),
            if self.call_keypad {
                Look::Selected
            } else {
                Look::Normal
            },
            true,
            p,
            l.body_text * 0.9,
        ) {
            self.call_keypad = !self.call_keypad;
        }
        if self.call_keypad {
            let area = Rect::from_min_max(
                pos2(left.left(), toggle.bottom() + l.gap),
                pos2(left.right(), button_top - l.gap),
            );
            if area.height() > l.touch_px {
                self.draw_keys(ui, l, p, a, area, true);
            }
        }
    }

    /// Dial pad: the number field, the keys, and Call.
    fn draw_dial_pad(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        area: Rect,
    ) {
        let painter = ui.painter().clone();
        let display = Rect::from_min_size(area.left_top(), vec2(area.width(), l.touch_px));
        widgets::text_field(
            &painter,
            display,
            &self.phone_digits,
            "Enter a number",
            p,
            l.title_text * 0.7,
            true,
        );
        let key_top = display.bottom() + l.gap;
        let action_h = l.touch_px;
        let grid_h = area.bottom() - action_h - l.gap - key_top;
        let key_w = (area.width() - l.gap * 2.0) / 3.0;
        let grid = Rect::from_min_size(pos2(area.left(), key_top), vec2(area.width(), grid_h));
        self.draw_keys(ui, l, p, a, grid, false);

        // Under the keys, in their three columns: plus, Call, backspace. The plus is
        // the international prefix, so it is offered only as the first character.
        let action_y = area.bottom() - action_h;
        let column = |c: f32| {
            Rect::from_min_size(
                pos2(area.left() + (key_w + l.gap) * c, action_y),
                vec2(key_w, action_h),
            )
        };
        if widgets::button(
            ui,
            column(0.0),
            "+",
            None,
            Look::Normal,
            plus_allowed(&self.phone_digits),
            p,
            l.title_text * 0.8,
        ) && plus_allowed(&self.phone_digits)
        {
            self.phone_digits.push('+');
        }
        let back = column(2.0);
        if widgets::button(
            ui,
            back,
            "",
            Some(IconKind::Backspace),
            Look::Ghost,
            !self.phone_digits.is_empty(),
            p,
            l.body_text,
        ) {
            self.phone_digits.pop();
        }
        let call_rect = column(1.0);
        let digits = self.phone_digits.clone();
        let can_dial = format::phone_digits(&digits).len() >= 3;
        if widgets::button(
            ui,
            call_rect,
            "Call",
            Some(IconKind::Phone),
            Look::Ok,
            can_dial,
            p,
            l.body_text,
        ) {
            self.dial(digits, a);
        }
    }

    /// The 4 x 3 key grid inside `area`. On the dial pad a key adds a digit; during a
    /// call (`dtmf`) a key sends the tone.
    fn draw_keys(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        area: Rect,
        dtmf: bool,
    ) {
        let key_h = (area.height() - l.gap * 3.0) / 4.0;
        let key_w = (area.width() - l.gap * 2.0) / 3.0;
        for (r, row_keys) in KEYPAD.iter().enumerate() {
            for (c, key) in row_keys.iter().enumerate() {
                let rect = Rect::from_min_size(
                    pos2(
                        area.left() + (key_w + l.gap) * c as f32,
                        area.top() + (key_h + l.gap) * r as f32,
                    ),
                    vec2(key_w, key_h),
                );
                if widgets::button(
                    ui,
                    rect,
                    key,
                    None,
                    Look::Normal,
                    true,
                    p,
                    l.title_text * 0.8,
                ) {
                    if dtmf {
                        a.push(UiAction::Send(ShellCommand::Call(CallCommand::Dtmf {
                            digits: (*key).to_owned(),
                        })));
                    } else if self.phone_digits.chars().count() < MAX_DIGITS {
                        self.phone_digits.push_str(key);
                    }
                }
            }
        }
    }

    /// Asks for the contacts that match the current filter.
    fn search_contacts(&mut self, a: &mut Vec<UiAction>) {
        let request_id = self.request_id();
        a.push(UiAction::Send(ShellCommand::Call(
            CallCommand::FindContacts {
                request_id,
                query: self.contact_filter.trim().to_owned(),
            },
        )));
    }

    /// Hides the filter keyboard and asks for the filtered list.
    fn close_contact_filter(&mut self, a: &mut Vec<UiAction>) {
        self.contact_filter_open = false;
        self.list_offset = 0;
        self.repeat.release();
        self.search_contacts(a);
    }

    /// Dials a number (digits only are sent; the daemon validates the rest).
    fn dial(&mut self, number: String, a: &mut Vec<UiAction>) {
        let digits = format::phone_digits(&number);
        if digits.is_empty() {
            return;
        }
        a.push(UiAction::Send(ShellCommand::Call(CallCommand::Dial {
            number: digits,
        })));
    }
}

/// The button that sends `Swap`: with one call that holds or resumes it, with two it
/// changes over. A call that is still being placed has none.
pub fn hold_label(status: CallStatus, second_call: bool) -> Option<&'static str> {
    match status {
        CallStatus::Active | CallStatus::Held if second_call => Some("Swap"),
        CallStatus::Active => Some("Hold"),
        CallStatus::Held => Some("Resume"),
        CallStatus::Idle | CallStatus::Incoming | CallStatus::Dialing | CallStatus::Alerting => {
            None
        }
    }
}

/// A `+` may only start a number (the international prefix).
pub fn plus_allowed(digits: &str) -> bool {
    digits.is_empty()
}

/// Whether a contact name matches what is typed in the filter so far (any part of
/// the name, ignoring case). An empty filter matches every name.
pub fn name_matches(name: &str, filter: &str) -> bool {
    let filter = filter.trim();
    filter.is_empty() || name.to_lowercase().contains(&filter.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plus_is_only_a_prefix_and_survives_the_dialled_digits() {
        assert!(plus_allowed(""));
        assert!(!plus_allowed("+"));
        assert!(!plus_allowed("44"));
        assert_eq!(format::phone_digits("+44 20 7946 0000"), "+442079460000");
    }

    #[test]
    fn the_hold_button_says_what_swap_will_do() {
        assert_eq!(hold_label(CallStatus::Active, false), Some("Hold"));
        assert_eq!(hold_label(CallStatus::Held, false), Some("Resume"));
        assert_eq!(hold_label(CallStatus::Active, true), Some("Swap"));
        assert_eq!(hold_label(CallStatus::Held, true), Some("Swap"));
        assert_eq!(hold_label(CallStatus::Dialing, false), None);
        assert_eq!(hold_label(CallStatus::Incoming, true), None);
    }

    #[test]
    fn two_calls_can_be_swapped_and_ended_together() {
        let mut app = crate::ui::testing::demo();
        app.state.call.status = CallStatus::Active;
        let l = app.layout(800, 480);
        let palette = app.palette();
        let content = l.content_rect();
        let right = content.left() + content.width() * 0.46 - l.gap;
        // The right end of the button row, and the button beside Keypad.
        let last = pos2(right - l.gap, content.bottom() - l.touch_px * 0.6);
        let hold = pos2(
            content.left() + l.touch_px * 3.2,
            content.top() + l.title_text * 2.2 + l.touch_px * 0.4,
        );
        for (second_call, last_command) in
            [(false, CallCommand::HangUp), (true, CallCommand::HangUpAll)]
        {
            app.second_call = second_call;
            for (at, command) in [(last, last_command), (hold, CallCommand::Swap)] {
                let actions = crate::ui::testing::tap(&l, at, |ui, a| {
                    app.draw_phone(ui, &l, &palette, a, 0);
                });
                assert_eq!(actions, [UiAction::Send(ShellCommand::Call(command))]);
            }
        }
    }

    #[test]
    fn the_filter_matches_any_part_of_a_name() {
        assert!(name_matches("Ana Souza", ""));
        assert!(name_matches("Ana Souza", "  "));
        assert!(name_matches("Ana Souza", "sou"));
        assert!(name_matches("Ana Souza", "ANA"));
        assert!(!name_matches("Ana Souza", "bob"));
    }

    #[test]
    fn the_filter_keyboard_gets_the_full_content_width() {
        // On the 8 inch panel the keys are at least a touch target wide; in the
        // right-hand pane they were about 38 px.
        let l = Layout::new(800, 480, 0, 12.0, None);
        let content = l.content_rect();
        let geometry = l.search(content);
        assert_eq!(geometry.keyboard.width(), content.width());
        let keys = l.keyboard_keys(
            geometry.keyboard,
            &crate::keyboard::Keyboard::new().rows().concat(),
        );
        let narrowest = keys.iter().map(|(_, r)| r.width()).fold(f32::MAX, f32::min);
        assert!(
            narrowest >= crate::layout::MIN_TOUCH_PX,
            "narrowest key {narrowest}"
        );
        // And there is room for contact rows between the field and the keyboard.
        let room = geometry.keyboard.top() - l.gap - (geometry.field.bottom() + l.gap);
        assert!(room >= l.touch_px * 2.0, "{room}");
    }
}
