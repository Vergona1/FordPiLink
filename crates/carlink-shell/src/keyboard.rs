//! The on-screen keyboard: key model, layers, shift, and auto-repeat for backspace.
//!
//! The keyboard is drawn by this crate (not by Android), so it works in every
//! screen and never depends on the seat or an IME (spec 09 section 4.3). Keys are
//! described in units: every row is exactly [`UNITS`] wide, and the geometry
//! module scales a unit to the screen.

/// Width of one keyboard row in key units.
pub const UNITS: f32 = 10.0;

/// Number of keyboard rows.
pub const ROWS: usize = 4;

/// Delay before backspace starts repeating, ms.
pub const REPEAT_DELAY_MS: u64 = 400;

/// Interval between repeats once started, ms.
pub const REPEAT_INTERVAL_MS: u64 = 80;

/// Longest text the keyboard builds, in characters. Further characters and spaces
/// are refused, so a leaning hand cannot grow a field (and the commands that carry
/// it) without limit.
pub const MAX_TEXT_CHARS: usize = 256;

/// Which character set is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Layer {
    /// Letters (QWERTY).
    #[default]
    Letters,
    /// Digits and punctuation.
    Symbols,
    /// The rest of what a password can hold.
    More,
}

/// One key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// A character key; the shifted form is used when shift is on.
    Char(char),
    /// Shift (one-shot capitals); on the symbols, the other half of them.
    Shift,
    /// Delete the character before the cursor (repeats while held).
    Backspace,
    /// Space bar.
    Space,
    /// Confirm the text (Go).
    Go,
    /// Switch between letters and symbols.
    Layer,
}

impl Key {
    /// Label drawn on the key for the given state.
    pub fn label(self, layer: Layer, shifted: bool) -> String {
        match self {
            Self::Char(c) if shifted && layer == Layer::Letters => {
                c.to_ascii_uppercase().to_string()
            }
            Self::Char(c) => c.to_string(),
            Self::Shift => match layer {
                Layer::Letters => "shift".to_owned(),
                Layer::Symbols => "=\\<".to_owned(),
                Layer::More => "123".to_owned(),
            },
            Self::Backspace => "del".to_owned(),
            Self::Space => "space".to_owned(),
            Self::Go => "Go".to_owned(),
            Self::Layer => match layer {
                Layer::Letters => "123".to_owned(),
                Layer::Symbols | Layer::More => "ABC".to_owned(),
            },
        }
    }
}

/// A key placed in a row, in key units from the row's left edge.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyCell {
    /// The key.
    pub key: Key,
    /// Row index, 0 at the top.
    pub row: usize,
    /// Left edge, in units.
    pub x: f32,
    /// Width, in units.
    pub width: f32,
}

/// What a key press did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyOutcome {
    /// The text changed.
    Edited,
    /// The user confirmed the text.
    Submit,
    /// The character set or shift state changed; the text did not.
    Layout,
    /// Nothing happened (for example backspace on empty text).
    Nothing,
}

/// Keyboard state: current layer and shift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keyboard {
    layer: Layer,
    shift: bool,
    /// Every space counts, as in a password.
    pub verbatim: bool,
    /// What the key that confirms does here: "Go", "Search" or "Done".
    pub confirm: &'static str,
    /// That key can be used. While it cannot, it is grey and takes no taps.
    pub ready: bool,
}

impl Default for Keyboard {
    fn default() -> Self {
        Self {
            layer: Layer::Letters,
            shift: false,
            verbatim: false,
            confirm: "Go",
            ready: true,
        }
    }
}

const LETTER_ROW_0: &str = "qwertyuiop";
const LETTER_ROW_1: &str = "asdfghjkl";
const LETTER_ROW_2: &str = "zxcvbnm";
const SYMBOL_ROW_0: &str = "1234567890";
const SYMBOL_ROW_1: &str = "@#$_&-+()/";
const SYMBOL_ROW_2: &str = "*\"':;!?";
const MORE_ROW_0: &str = "[]{}<>%^=~";
const MORE_ROW_1: &str = "\\|`€£¥§°¿¡";

fn push_chars(row: &mut Vec<KeyCell>, index: usize, chars: &str, x: &mut f32) {
    for c in chars.chars() {
        row.push(KeyCell {
            key: Key::Char(c),
            row: index,
            x: *x,
            width: 1.0,
        });
        *x += 1.0;
    }
}

impl Keyboard {
    /// A keyboard on the letter layer, unshifted.
    pub fn new() -> Self {
        Self::default()
    }

    /// The visible layer.
    pub fn layer(&self) -> Layer {
        self.layer
    }

    /// Whether the next character is capitalised.
    pub fn shifted(&self) -> bool {
        self.shift
    }

    /// The keys of every row, for the current layer. Each row sums to [`UNITS`].
    pub fn rows(&self) -> Vec<Vec<KeyCell>> {
        match self.layer {
            Layer::Letters => self.letter_rows(),
            Layer::Symbols => self.symbol_rows(SYMBOL_ROW_0, SYMBOL_ROW_1),
            Layer::More => self.symbol_rows(MORE_ROW_0, MORE_ROW_1),
        }
    }

    fn letter_rows(&self) -> Vec<Vec<KeyCell>> {
        let mut rows = Vec::with_capacity(ROWS);

        let mut r0 = Vec::new();
        let mut x = 0.0;
        push_chars(&mut r0, 0, LETTER_ROW_0, &mut x);
        rows.push(r0);

        // Nine keys centred in ten units: half a unit of margin on each side.
        let mut r1 = Vec::new();
        let mut x = 0.5;
        push_chars(&mut r1, 1, LETTER_ROW_1, &mut x);
        rows.push(r1);

        let mut r2 = vec![KeyCell {
            key: Key::Shift,
            row: 2,
            x: 0.0,
            width: 1.5,
        }];
        let mut x = 1.5;
        push_chars(&mut r2, 2, LETTER_ROW_2, &mut x);
        r2.push(KeyCell {
            key: Key::Backspace,
            row: 2,
            x: 8.5,
            width: 1.5,
        });
        rows.push(r2);

        rows.push(self.bottom_row(Key::Char(','), Key::Char('.')));
        rows
    }

    fn symbol_rows(&self, first: &str, second: &str) -> Vec<Vec<KeyCell>> {
        let mut rows = Vec::with_capacity(ROWS);

        let mut r0 = Vec::new();
        let mut x = 0.0;
        push_chars(&mut r0, 0, first, &mut x);
        rows.push(r0);

        let mut r1 = Vec::new();
        let mut x = 0.0;
        push_chars(&mut r1, 1, second, &mut x);
        rows.push(r1);

        // Like the letters: the switch, seven symbols, backspace.
        let mut r2 = vec![KeyCell {
            key: Key::Shift,
            row: 2,
            x: 0.0,
            width: 1.5,
        }];
        let mut x = 1.5;
        push_chars(&mut r2, 2, SYMBOL_ROW_2, &mut x);
        r2.push(KeyCell {
            key: Key::Backspace,
            row: 2,
            x: 8.5,
            width: 1.5,
        });
        rows.push(r2);

        rows.push(self.bottom_row(Key::Char(','), Key::Char('.')));
        rows
    }

    fn bottom_row(&self, comma: Key, period: Key) -> Vec<KeyCell> {
        vec![
            KeyCell {
                key: Key::Layer,
                row: 3,
                x: 0.0,
                width: 1.5,
            },
            KeyCell {
                key: comma,
                row: 3,
                x: 1.5,
                width: 1.0,
            },
            KeyCell {
                key: Key::Space,
                row: 3,
                x: 2.5,
                width: 4.5,
            },
            KeyCell {
                key: period,
                row: 3,
                x: 7.0,
                width: 1.0,
            },
            KeyCell {
                key: Key::Go,
                row: 3,
                x: 8.0,
                width: 2.0,
            },
        ]
    }

    /// Applies a key press to `text` (appended at the end; the search field has no
    /// caret in this version).
    pub fn press(&mut self, key: Key, text: &mut String) -> KeyOutcome {
        if matches!(key, Key::Char(_) | Key::Space) && text.chars().count() >= MAX_TEXT_CHARS {
            return KeyOutcome::Nothing;
        }
        match key {
            Key::Char(c) => {
                let c = if self.shift && self.layer == Layer::Letters {
                    self.shift = false;
                    c.to_ascii_uppercase()
                } else {
                    c
                };
                text.push(c);
                KeyOutcome::Edited
            }
            Key::Space => {
                if !self.verbatim && (text.is_empty() || text.ends_with(' ')) {
                    KeyOutcome::Nothing
                } else {
                    text.push(' ');
                    KeyOutcome::Edited
                }
            }
            Key::Backspace => {
                if delete_last(text) {
                    KeyOutcome::Edited
                } else {
                    KeyOutcome::Nothing
                }
            }
            Key::Shift => {
                match self.layer {
                    Layer::Letters => self.shift = !self.shift,
                    Layer::Symbols => self.layer = Layer::More,
                    Layer::More => self.layer = Layer::Symbols,
                }
                KeyOutcome::Layout
            }
            Key::Layer => {
                self.layer = match self.layer {
                    Layer::Letters => Layer::Symbols,
                    Layer::Symbols | Layer::More => Layer::Letters,
                };
                self.shift = false;
                KeyOutcome::Layout
            }
            Key::Go => KeyOutcome::Submit,
        }
    }
}

/// Deletes what is seen as the last character. An emoji can be several `char`s: a
/// flag is two, a family is people joined by U+200D, and a colour or an accent
/// follows what it belongs to.
fn delete_last(text: &mut String) -> bool {
    let follows = |c: char| {
        matches!(
            c,
            '\u{300}'..='\u{36F}' | '\u{20E3}' | '\u{FE0E}' | '\u{FE0F}'
        ) || ('\u{1F3FB}'..='\u{1F3FF}').contains(&c)
    };
    let flag = |c: char| ('\u{1F1E6}'..='\u{1F1FF}').contains(&c);
    let mut any = false;
    while let Some(c) = text.pop() {
        any = true;
        if follows(c) {
            continue;
        }
        let flags = text.chars().rev().take_while(|c| flag(*c)).count();
        if flag(c) && flags % 2 == 1 {
            text.pop();
        }
        if !text.ends_with('\u{200D}') {
            break;
        }
        text.pop();
    }
    any
}

/// Auto-repeat for backspace: fires once on press, then after [`REPEAT_DELAY_MS`]
/// every [`REPEAT_INTERVAL_MS`] while held. Times are caller-supplied milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyRepeat {
    held: Option<Held>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Held {
    key: Key,
    next_at: u64,
    started_at: u64,
}

impl KeyRepeat {
    /// A key went down at `now_ms`. Returns `true` when it should fire now.
    pub fn press(&mut self, key: Key, now_ms: u64) -> bool {
        self.held = Some(Held {
            key,
            started_at: now_ms,
            next_at: now_ms.saturating_add(REPEAT_DELAY_MS),
        });
        true
    }

    /// Time passed while the key is held. Returns `true` when a repeat is due.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        match &mut self.held {
            Some(held) if now_ms >= held.next_at && held.key == Key::Backspace => {
                held.next_at = now_ms.saturating_add(REPEAT_INTERVAL_MS);
                true
            }
            _ => false,
        }
    }

    /// The key came up.
    pub fn release(&mut self) {
        self.held = None;
    }

    /// The key currently held, if any.
    pub fn held_key(&self) -> Option<Key> {
        self.held.map(|h| h.key)
    }

    /// How long the current key has been held, ms.
    pub fn held_for(&self, now_ms: u64) -> u64 {
        self.held
            .map(|h| now_ms.saturating_sub(h.started_at))
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Left and right edges of a row, in units.
    fn row_span(row: &[KeyCell]) -> (f32, f32) {
        let left = row.iter().map(|k| k.x).fold(f32::MAX, f32::min);
        let right = row.iter().map(|k| k.x + k.width).fold(0.0, f32::max);
        (left, right)
    }

    #[test]
    fn every_row_fits_in_ten_units_and_is_centred_on_both_layers() {
        for layer in [Layer::Letters, Layer::Symbols, Layer::More] {
            let mut kb = Keyboard::new();
            if layer != Layer::Letters {
                kb.press(Key::Layer, &mut String::new());
            }
            if layer == Layer::More {
                kb.press(Key::Shift, &mut String::new());
            }
            assert_eq!(kb.layer(), layer);
            let rows = kb.rows();
            assert_eq!(rows.len(), ROWS);
            for (i, row) in rows.iter().enumerate() {
                let (left, right) = row_span(row);
                assert!(
                    left >= 0.0 && right <= UNITS + 1e-4,
                    "row {i} on {layer:?}: {left}..{right}"
                );
                assert!(
                    ((left + right) / 2.0 - UNITS / 2.0).abs() < 1e-4,
                    "row {i} on {layer:?} is not centred: {left}..{right}"
                );
            }
        }
    }

    #[test]
    fn letters_are_all_present_once() {
        let rows = Keyboard::new().rows();
        let mut seen: Vec<char> = rows
            .iter()
            .flatten()
            .filter_map(|k| match k.key {
                Key::Char(c) if c.is_ascii_alphabetic() => Some(c),
                _ => None,
            })
            .collect();
        seen.sort_unstable();
        let expected: Vec<char> = ('a'..='z').collect();
        assert_eq!(seen, expected);
    }

    #[test]
    fn keys_do_not_overlap_within_a_row() {
        for kb in [Keyboard::new()] {
            for row in kb.rows() {
                let mut sorted = row.clone();
                sorted.sort_by(|a, b| a.x.total_cmp(&b.x));
                for pair in sorted.windows(2) {
                    assert!(pair[0].x + pair[0].width <= pair[1].x + 1e-4);
                }
            }
        }
    }

    #[test]
    fn typing_shift_and_backspace() {
        let mut kb = Keyboard::new();
        let mut text = String::new();
        assert_eq!(kb.press(Key::Char('f'), &mut text), KeyOutcome::Edited);
        assert_eq!(kb.press(Key::Shift, &mut text), KeyOutcome::Layout);
        assert!(kb.shifted());
        kb.press(Key::Char('r'), &mut text);
        assert!(!kb.shifted(), "shift is one-shot");
        kb.press(Key::Char('a'), &mut text);
        assert_eq!(text, "fRa");
        assert_eq!(kb.press(Key::Backspace, &mut text), KeyOutcome::Edited);
        assert_eq!(text, "fR");
        kb.press(Key::Backspace, &mut text);
        kb.press(Key::Backspace, &mut text);
        assert_eq!(kb.press(Key::Backspace, &mut text), KeyOutcome::Nothing);
    }

    #[test]
    fn space_is_not_doubled_and_not_leading() {
        let mut kb = Keyboard::new();
        let mut text = String::new();
        assert_eq!(kb.press(Key::Space, &mut text), KeyOutcome::Nothing);
        kb.press(Key::Char('a'), &mut text);
        kb.press(Key::Space, &mut text);
        assert_eq!(kb.press(Key::Space, &mut text), KeyOutcome::Nothing);
        assert_eq!(text, "a ");
    }

    #[test]
    fn every_ascii_character_can_be_typed() {
        let mut kb = Keyboard::new();
        let mut keys = kb.rows().concat();
        for key in [Key::Layer, Key::Shift] {
            kb.press(key, &mut String::new());
            keys.extend(kb.rows().concat());
        }
        for c in '!'..='~' {
            let key = Key::Char(c.to_ascii_lowercase());
            assert!(keys.iter().any(|k| k.key == key), "{c}");
        }
    }

    #[test]
    fn a_password_keeps_its_spaces() {
        let mut kb = Keyboard::new();
        kb.verbatim = true;
        let mut text = String::new();
        for key in [Key::Space, Key::Char('a'), Key::Space, Key::Space] {
            assert_eq!(kb.press(key, &mut text), KeyOutcome::Edited);
        }
        assert_eq!(text, " a  ");
    }

    #[test]
    fn backspace_deletes_what_is_seen_as_one_character() {
        for (text, left) in [
            ("ab", "a"),
            ("a👍🏽", "a"),
            ("a❤\u{FE0F}", "a"),
            ("a👨\u{200D}👩\u{200D}👧", "a"),
            ("a🇺🇸🇩🇪", "a🇺🇸"),
            ("e\u{301}", ""),
            ("1\u{FE0F}\u{20E3}", ""),
            ("\u{200D}", ""),
        ] {
            let mut typed = text.to_owned();
            Keyboard::new().press(Key::Backspace, &mut typed);
            assert_eq!(typed, left, "{text:?}");
        }
    }

    #[test]
    fn text_is_capped() {
        let mut kb = Keyboard::new();
        let mut text = "é".repeat(MAX_TEXT_CHARS - 1);
        assert_eq!(kb.press(Key::Char('a'), &mut text), KeyOutcome::Edited);
        assert_eq!(text.chars().count(), MAX_TEXT_CHARS);
        assert_eq!(kb.press(Key::Char('b'), &mut text), KeyOutcome::Nothing);
        assert_eq!(kb.press(Key::Space, &mut text), KeyOutcome::Nothing);
        assert_eq!(text.chars().count(), MAX_TEXT_CHARS);
        // Shift is not spent by a refused key, and the other keys still work.
        kb.press(Key::Shift, &mut text);
        assert_eq!(kb.press(Key::Char('c'), &mut text), KeyOutcome::Nothing);
        assert!(kb.shifted());
        assert_eq!(kb.press(Key::Go, &mut text), KeyOutcome::Submit);
        assert_eq!(kb.press(Key::Backspace, &mut text), KeyOutcome::Edited);
        assert_eq!(kb.press(Key::Char('d'), &mut text), KeyOutcome::Edited);
        assert!(text.ends_with('D'));
    }

    #[test]
    fn layers_switch_and_go_submits() {
        let mut kb = Keyboard::new();
        let mut text = String::from("x");
        assert_eq!(kb.press(Key::Go, &mut text), KeyOutcome::Submit);
        assert_eq!(text, "x");
        kb.press(Key::Layer, &mut text);
        assert_eq!(kb.layer(), Layer::Symbols);
        kb.press(Key::Char('7'), &mut text);
        assert_eq!(text, "x7");
        kb.press(Key::Layer, &mut text);
        assert_eq!(kb.layer(), Layer::Letters);
    }

    #[test]
    fn labels_follow_state() {
        assert_eq!(Key::Char('a').label(Layer::Letters, true), "A");
        assert_eq!(Key::Char('1').label(Layer::Symbols, true), "1");
        assert_eq!(Key::Layer.label(Layer::Letters, false), "123");
        assert_eq!(Key::Layer.label(Layer::Symbols, false), "ABC");
    }

    #[test]
    fn repeat_fires_on_press_then_after_delay_for_backspace_only() {
        let mut rep = KeyRepeat::default();
        assert!(rep.press(Key::Backspace, 1000));
        assert!(!rep.tick(1000 + REPEAT_DELAY_MS - 1));
        assert!(rep.tick(1000 + REPEAT_DELAY_MS));
        assert!(!rep.tick(1000 + REPEAT_DELAY_MS + 10));
        assert!(rep.tick(1000 + REPEAT_DELAY_MS + REPEAT_INTERVAL_MS));
        rep.release();
        assert!(!rep.tick(10_000));
        rep.press(Key::Char('a'), 0);
        assert!(!rep.tick(10_000), "characters do not repeat");
        assert_eq!(rep.held_key(), Some(Key::Char('a')));
        assert_eq!(rep.held_for(25), 25);
    }
}
