//! The dial pad: the number, large round keys below it, and the green key that calls.

use std::time::Duration;

use egui::{Align2, Response, pos2};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::icons::IconKind;
use crate::keyboard::{Key, REPEAT_INTERVAL_MS};
use crate::screen::grid::{Pen, around};
use crate::sizes::phone::{DIGIT, LEFT, PAD_KEY};
use crate::sizes::{self, CONTROL, MIN_TEXT, MIN_TOUCH, frame};
use crate::theme;
use crate::ui::phone::{contact_of, plus_allowed};
use crate::ui::search::rows;

/// The keys and the letters that a number can be spelled with.
const KEYS: [[(&str, &str); 3]; 4] = [
    [("1", ""), ("2", "ABC"), ("3", "DEF")],
    [("4", "GHI"), ("5", "JKL"), ("6", "MNO")],
    [("7", "PQRS"), ("8", "TUV"), ("9", "WXYZ")],
    [("*", ""), ("0", "+"), ("#", "")],
];
/// Longest number that is typed.
const MAX_DIGITS: usize = 24;
/// Middle of the number, and of the name of who has it.
const NUMBER_CY: f32 = 174.0;
const NAME_CY: f32 = 228.0;
/// Middle of the first keys, and from one row to the next.
const FIRST_CY: f32 = 332.0;
const PITCH: f32 = 120.0;
/// From one column to the next on the smaller and on the wide screen.
const COLUMN: [f32; 2] = [180.0, 200.0];
/// From the middle to the key that takes a digit away.
const DELETE_X: f32 = 330.0;
/// 0 becomes a plus when the finger rests on it for this long, ms.
const PLUS_MS: u64 = 500;

/// The finger on 0: since when, and whether it has typed already.
type Zero = Option<(u64, bool)>;

impl ShellApp {
    /// Keys, number and name in the middle of the page.
    pub(super) fn draw_dial_pad(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        let p = &pen.p;
        let cx = (LEFT + rows::right(&pen.g)) / 2.0;
        let column = COLUMN[usize::from(pen.g.width >= sizes::WIDE_FROM)];
        for (r, row) in KEYS.iter().enumerate() {
            for (c, (digit, letters)) in row.iter().enumerate() {
                let at = [cx + column * (c as f32 - 1.0), FIRST_CY + PITCH * r as f32];
                let response = key(pen, at, digit, letters);
                if *digit == "0" {
                    self.zero(pen, &response);
                } else if response.clicked() {
                    self.type_digit(digit);
                }
            }
        }

        let digits = self.phone_digits.clone();
        let can_dial = format::phone_digits(&digits).len() >= 3;
        if call_key(pen, cx, FIRST_CY + PITCH * 4.0, can_dial) {
            self.dial(digits.clone(), a);
        }
        if digits.is_empty() {
            return;
        }
        self.delete_key(pen, cx + DELETE_X);
        // The last digits stay in sight.
        let room = (DELETE_X - MIN_TOUCH / 2.0 - 12.0) * 2.0;
        let whole = format::phone_number(&digits);
        let mut shown = whole.as_str();
        while pen.width(shown, DIGIT) > room && shown.len() > 1 {
            let mut rest = shown.chars();
            rest.next();
            shown = rest.as_str();
        }
        let middle = Align2::CENTER_CENTER;
        pen.text(cx, NUMBER_CY, middle, shown, DIGIT, p.text, room + 2.0);
        self.follow_book();
        let known = self.book.with_number(&digits);
        let known = known.and_then(|(who, _)| self.state.contacts.get(who));
        let known = known.or_else(|| contact_of(&self.state.phone_lists.favourites, &digits));
        if let Some(contact) = known {
            let (name, room) = (&contact.name, rows::right(&pen.g) - LEFT);
            pen.text(cx, NAME_CY, middle, name, CONTROL, p.text_dim, room);
        }
    }

    fn type_digit(&mut self, digit: &str) {
        if self.phone_digits.chars().count() < MAX_DIGITS {
            self.phone_digits.push_str(digit);
        }
    }

    /// 0 types when it is let go, or a plus once it was held. That can only begin a
    /// number: it stands for the code of another country.
    fn zero(&mut self, pen: &Pen<'_>, response: &Response) {
        let (ctx, id) = (pen.ui.ctx(), response.id.with("held"));
        let before: Zero = ctx.data(|d| d.get_temp(id)).unwrap_or_default();
        let now = self.motion.now();
        let finger = response.is_pointer_button_down_on();
        let after = match before {
            _ if !finger => {
                let typed = before.is_some_and(|(_, typed)| typed);
                if response.clicked() && !typed {
                    self.type_digit("0");
                }
                None
            }
            None => {
                ctx.request_repaint_after(Duration::from_millis(PLUS_MS));
                Some((now, false))
            }
            Some((since, false)) if now.saturating_sub(since) >= PLUS_MS => {
                let plus = plus_allowed(&self.phone_digits);
                // A finger that moved away wants nothing.
                if response.contains_pointer() {
                    self.type_digit(if plus { "+" } else { "0" });
                }
                Some((since, true))
            }
            Some((since, typed)) => {
                if !typed {
                    let left = PLUS_MS - now.saturating_sub(since);
                    ctx.request_repaint_after(Duration::from_millis(left));
                }
                before
            }
        };
        if after != before {
            ctx.data_mut(|d| d.insert_temp(id, after));
        }
    }

    /// Takes the last digit away, and goes on while the finger stays.
    fn delete_key(&mut self, pen: &Pen<'_>, cx: f32) {
        let r = around(cx, frame::TOP + MIN_TOUCH / 2.0, MIN_TOUCH, MIN_TOUCH);
        let response = pen.hit(r, ("dial-key", "Delete"));
        pen.press(around(cx, NUMBER_CY, 80.0, 80.0), 40.0, &response);
        pen.icon(IconKind::Backspace, cx, NUMBER_CY, 52.0, pen.p.text_dim);
        let now = self.motion.now();
        let held = self.repeat.held_key() == Some(Key::Backspace);
        let deletes = if response.is_pointer_button_down_on() {
            let wait = Duration::from_millis(REPEAT_INTERVAL_MS);
            pen.ui.ctx().request_repaint_after(wait);
            if held {
                self.repeat.tick(now)
            } else {
                self.repeat.press(Key::Backspace, now)
            }
        } else if held {
            self.repeat.release();
            false
        } else {
            response.clicked()
        };
        if deletes {
            self.phone_digits.pop();
        }
    }
}

/// A round key: the digit, and its letters below it.
fn key(pen: &Pen<'_>, [cx, cy]: [f32; 2], digit: &str, letters: &str) -> Response {
    let p = &pen.p;
    let r = around(cx, cy, PAD_KEY, PAD_KEY);
    let response = pen.hit(r, ("dial-key", digit));
    disc(pen, cx, cy, p.raised);
    pen.press_on(r, PAD_KEY / 2.0, &response, p.raised);
    let middle = Align2::CENTER_CENTER;
    // A lone digit stands in the middle, one with letters a little higher.
    let (up, down) = if letters.is_empty() {
        (0.0, 0.0)
    } else {
        (18.0, 21.0)
    };
    // The star of the font hangs at the height of an accent.
    let drop = if digit == "*" { 10.0 } else { 0.0 };
    pen.text(cx, cy - up + drop, middle, digit, DIGIT, p.text, PAD_KEY);
    let ink = p.text_dim;
    pen.text(cx, cy + down, middle, letters, MIN_TEXT, ink, PAD_KEY);
    response
}

/// The green key. It stays in its place, greyed out, while there is no number.
fn call_key(pen: &Pen<'_>, cx: f32, cy: f32, enabled: bool) -> bool {
    let r = around(cx, cy, PAD_KEY, PAD_KEY);
    let response = pen.hit(r, ("dial-key", "Call"));
    let (ground, ink) = if enabled {
        (theme::ANSWER, egui::Color32::WHITE)
    } else {
        (pen.p.raised, pen.p.text_dim.gamma_multiply(0.6))
    };
    disc(pen, cx, cy, ground);
    if enabled {
        pen.press_on(r, PAD_KEY / 2.0, &response, ground);
    }
    pen.icon(IconKind::Phone, cx, cy, 58.0, ink);
    enabled && response.clicked()
}

fn disc(pen: &Pen<'_>, cx: f32, cy: f32, ground: egui::Color32) {
    let c = pen.g.at(cx, cy);
    let r = pen.g.px(PAD_KEY / 2.0);
    pen.painter.circle_filled(pos2(c.x, c.y), r, ground);
}
