//! The dial pad: large round keys at the left, the number and the green key at the
//! right.

use std::time::Duration;

use egui::{Align2, Rect, Response, Vec2, vec2};

use crate::app::{ShellApp, UiAction};
use crate::format;
use crate::icons::IconKind;
use crate::keyboard::{Key, REPEAT_INTERVAL_MS};
use crate::screen::grid::{Pen, around};
use crate::sizes::phone::{DIGIT, LEFT, PAD_KEY, ROUND};
use crate::sizes::{CONTROL, MIN_TEXT};
use crate::theme;
use crate::ui::phone::{contact_of, plus_allowed};
use crate::ui::search::rows;
use crate::ui::widgets;

/// The keys and the letters that a number can be spelled with.
const KEYS: [[(&str, &str); 3]; 4] = [
    [("1", ""), ("2", "ABC"), ("3", "DEF")],
    [("4", "GHI"), ("5", "JKL"), ("6", "MNO")],
    [("7", "PQRS"), ("8", "TUV"), ("9", "WXYZ")],
    [("*", ""), ("0", "+"), ("#", "")],
];
/// Longest number that is typed.
const MAX_DIGITS: usize = 24;
/// From one key to the next.
const PITCH: Vec2 = vec2(170.0, 150.0);
/// The middle of the page below the tabs.
const CY: f32 = 490.0;
/// From the middle of the page to the middle of the keys at the left, and of the number
/// at the right: this share of the width, and no more than so much.
const APART: (f32, f32) = (0.24, 330.0);
/// Widest number.
const NUMBER_ROOM: f32 = 560.0;
/// Middle of the number, of the name of who has it, and of the green key, from [`CY`].
const NUMBER_DY: f32 = -160.0;
const NAME_DY: f32 = -100.0;
const CALL_DY: f32 = 60.0;
/// The key that takes a digit away, and how far it is from the green one.
const DELETE: f32 = 110.0;
const DELETE_DX: f32 = 190.0;
/// How far a digit goes up and its letters go down from the middle of the key.
const LETTERS_DY: (f32, f32) = (22.0, 21.0);
/// 0 becomes a plus when the finger rests on it for this long, ms.
const PLUS_MS: u64 = 500;

/// The finger on 0: since when, and whether it has typed already.
type Zero = Option<(u64, bool)>;

impl ShellApp {
    /// The keys in the left half, and the number with the green key in the right one.
    pub(super) fn draw_dial_pad(&mut self, pen: &Pen<'_>, a: &mut Vec<UiAction>) {
        let p = &pen.p;
        let right = rows::right(&pen.g);
        let (cx, apart) = ((LEFT + right) / 2.0, half_apart(right - LEFT));
        for (r, row) in KEYS.iter().enumerate() {
            for (c, (digit, letters)) in row.iter().enumerate() {
                let x = cx - apart + PITCH.x * (c as f32 - 1.0);
                let y = CY + PITCH.y * (r as f32 - 1.5);
                let response = key(pen, [x, y], digit, letters);
                if *digit == "0" {
                    self.zero(pen, &response);
                } else if response.clicked() {
                    self.type_digit(digit);
                }
            }
        }

        let cx = cx + apart;
        let digits = self.phone_digits.clone();
        let can_dial = format::phone_digits(&digits).len() >= 3;
        if call_key(pen, cx, CY + CALL_DY, can_dial) {
            self.dial(digits.clone(), a);
        }
        let (middle, cy) = (Align2::CENTER_CENTER, CY + NUMBER_DY);
        let room = NUMBER_ROOM.min((right - cx) * 2.0);
        if digits.is_empty() {
            let ink = p.text_dim;
            pen.text(cx, cy, middle, "Enter a number", CONTROL, ink, room);
            return;
        }
        self.delete_key(pen, cx + DELETE_DX, CY + CALL_DY);
        // The last digits stay in sight.
        let shown = format::phone_number(&digits);
        let size = pen.g.text(DIGIT);
        let shown = widgets::fit_tail(&pen.painter, &shown, size, pen.g.px(room));
        pen.text(cx, cy, middle, &shown, DIGIT, p.text, room + 2.0);
        self.follow_book();
        let known = self.book.with_number(&digits);
        let known = known.and_then(|(who, _)| self.state.contacts.get(who));
        let known = known.or_else(|| contact_of(&self.state.phone_lists.favourites, &digits));
        if let Some(contact) = known {
            let (name, cy) = (&contact.name, CY + NAME_DY);
            pen.text(cx, cy, middle, name, CONTROL, p.text_dim, room);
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
    fn delete_key(&mut self, pen: &Pen<'_>, cx: f32, cy: f32) {
        let r = around(cx, cy, DELETE, DELETE);
        let response = pen.hit(r, ("dial-key", "Delete"));
        key_ground(pen, r, Some(&response));
        pen.icon(IconKind::Backspace, cx - 3.0, cy, 54.0, pen.p.text);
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

/// How far the keys and the number are from the middle of a page of this width.
fn half_apart(width: f32) -> f32 {
    (width * APART.0).min(APART.1)
}

/// The ground of a round key, with the edge that every key has.
fn key_ground(pen: &Pen<'_>, r: Rect, response: Option<&Response>) {
    let radius = r.height() / 2.0;
    pen.fill(r, radius, pen.p.key);
    pen.edge(r, radius);
    if let Some(response) = response {
        pen.press_on(r, radius, response, pen.p.key);
    }
}

/// A round key: the digit, and its letters below it.
fn key(pen: &Pen<'_>, [cx, cy]: [f32; 2], digit: &str, letters: &str) -> Response {
    let p = &pen.p;
    let r = around(cx, cy, PAD_KEY, PAD_KEY);
    let response = pen.hit(r, ("dial-key", digit));
    key_ground(pen, r, Some(&response));
    let middle = Align2::CENTER_CENTER;
    // A lone digit stands in the middle, one with letters a little higher.
    let (up, down) = if letters.is_empty() {
        (0.0, 0.0)
    } else {
        LETTERS_DY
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
    let r = around(cx, cy, ROUND, ROUND);
    let response = pen.hit(r, ("dial-key", "Call"));
    let ink = if enabled {
        pen.fill(r, ROUND / 2.0, theme::ANSWER);
        pen.press_on(r, ROUND / 2.0, &response, theme::ANSWER);
        egui::Color32::WHITE
    } else {
        key_ground(pen, r, None);
        pen.p.text_dim.gamma_multiply(0.6)
    };
    pen.icon(IconKind::Phone, cx, cy, 72.0, ink);
    enabled && response.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sizes::TOUCH_GAP;

    #[test]
    fn the_letters_have_room_inside_the_round_keys() {
        let app = crate::ui::testing::demo();
        let (l, palette) = (app.layout(1334, 882), app.palette());
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let pen = Pen::new(ui, &l, &palette);
            for (_, letters) in KEYS.iter().flatten() {
                // The circle at the feet of the letters.
                let (radius, low) = (PAD_KEY / 2.0, LETTERS_DY.1 + MIN_TEXT * 0.37);
                let chord = 2.0 * (radius * radius - low * low).sqrt();
                let wide = pen.width(letters, MIN_TEXT);
                assert!(chord - wide >= 20.0, "{letters}: {wide} of {chord}");
            }
        });
        out.textures_delta.clear();
    }

    #[test]
    fn the_green_key_is_far_from_the_digits() {
        for width in [1134.0, 1720.0] {
            let apart = half_apart(width);
            let digits = PITCH.x + PAD_KEY / 2.0 - apart;
            assert!(apart - ROUND / 2.0 - digits >= 100.0, "{width}");
            assert!(apart + DELETE_DX + DELETE / 2.0 <= width / 2.0, "{width}");
        }
        let gap = DELETE_DX - (DELETE + ROUND) / 2.0;
        let between = (PITCH - Vec2::splat(PAD_KEY)).min_elem();
        assert!(gap >= TOUCH_GAP && between >= 20.0);
    }
}
