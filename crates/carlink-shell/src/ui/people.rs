//! People on the pages of the phone: a round picture with the letters of a name, the
//! order of the phone book, and who has which number.
//!
//! What is worked out from the whole phone book is kept in [`Book`] until the phone
//! book changes; a picture then costs only the rows that one sees.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use egui::epaint::{Mesh, Vertex, WHITE_UV};
use egui::{Align2, Color32, Response, Shape};

use carlink_core::Contact;

use crate::format;
use crate::icons::IconKind;
use crate::screen::grid::{Pen, around};
use crate::sizes::SMALL_TEXT;
use crate::sizes::phone::{LETTER_HIGH, PERSON_ROW};

const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

/// The grounds of the letters: upper and lower colour. Calm, of one strength, and dark
/// enough for white letters. No red and no plain green: those mean something.
const TINTS: [[Color32; 2]; 8] = [
    [rgb(0x56, 0x73, 0xC0), rgb(0x42, 0x5E, 0xA8)],
    [rgb(0x75, 0x66, 0xC4), rgb(0x5F, 0x51, 0xAB)],
    [rgb(0x93, 0x5C, 0xB1), rgb(0x7C, 0x47, 0x99)],
    [rgb(0xB0, 0x58, 0x80), rgb(0x98, 0x44, 0x6B)],
    [rgb(0xAB, 0x5F, 0x43), rgb(0x92, 0x4C, 0x33)],
    [rgb(0x8E, 0x6F, 0x28), rgb(0x76, 0x5A, 0x1A)],
    [rgb(0x3F, 0x7D, 0x62), rgb(0x2F, 0x67, 0x4F)],
    [rgb(0x2B, 0x7B, 0x86), rgb(0x1E, 0x66, 0x70)],
];
/// The ground of somebody without letters.
const NOBODY: [Color32; 2] = [rgb(0x74, 0x74, 0x7F), rgb(0x5E, 0x5E, 0x69)];

/// Words before a name.
const TITLES: [&str; 6] = ["dr", "mr", "mrs", "ms", "prof", "sir"];
/// Names of places, not of people.
const PLACES: [&str; 5] = ["office", "work", "reception", "voicemail", "front desk"];

/// A cheap hash that is the same in every run: the colour of a name must not change
/// over night.
#[derive(Clone, Copy)]
pub(super) struct Steady(u64);

impl Default for Steady {
    fn default() -> Self {
        Self(0xCBF2_9CE4_8422_2325)
    }
}

impl Hasher for Steady {
    fn finish(&self) -> u64 {
        let mixed = (self.0 ^ (self.0 >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed ^ (mixed >> 32)
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01B3);
        }
    }
}

/// The colours of somebody, always the same for a name.
fn tint(name: &str) -> [Color32; 2] {
    let mut hasher = Steady::default();
    hasher.write(name.trim().to_lowercase().as_bytes());
    TINTS[(hasher.finish() % TINTS.len() as u64) as usize]
}

/// The first letters of the first and the last word of a name. None for a number, and
/// for a place.
pub(super) fn initials(name: &str) -> String {
    if PLACES.contains(&name.trim().to_lowercase().as_str()) {
        return String::new();
    }
    let words = name.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '’'));
    let words = words.filter(|w| w.starts_with(char::is_alphabetic));
    let mut words: Vec<&str> = words.collect();
    if words.len() > 1 && TITLES.contains(&words[0].to_lowercase().as_str()) {
        words.remove(0);
    }
    let last = words.last().filter(|_| words.len() > 1);
    let ends = words.first().into_iter().chain(last);
    let letters = ends.filter_map(|w| w.chars().next());
    letters.filter_map(|c| c.to_uppercase().next()).collect()
}

/// Draws a round picture with letters, or with a sign for somebody without them.
/// `press` is the finger, where the picture itself shows it.
pub(super) fn monogram(
    pen: &Pen<'_>,
    [cx, cy, across]: [f32; 3],
    name: Option<&str>,
    press: Option<&Response>,
) {
    let size = (across * 0.39).max(SMALL_TEXT);
    let mut letters = name.map(initials).unwrap_or_default();
    // Two wide letters would touch the edge.
    if pen.width_bold(&letters, size) > across * 0.74 {
        letters.truncate(letters.chars().next().map_or(0, char::len_utf8));
    }
    let known = !letters.is_empty() && has_glyphs(pen, &letters);
    let ground = name.filter(|_| known).map_or(NOBODY, tint);
    disc(pen, [cx, cy, across], ground);
    if let Some(response) = press {
        let r = around(cx, cy, across, across);
        pen.press_on(r, across / 2.0, response, ground[0]);
    }
    if known {
        let middle = Align2::CENTER_CENTER;
        pen.bold(cx, cy, middle, &letters, size, Color32::WHITE, across);
    } else {
        pen.icon(IconKind::Artist, cx, cy, across * 0.54, Color32::WHITE);
    }
}

/// The font has these letters.
fn has_glyphs(pen: &Pen<'_>, letters: &str) -> bool {
    letters.is_ascii() || {
        let font = egui::FontId::proportional(20.0);
        pen.painter
            .fonts_mut(|fonts| letters.chars().all(|c| fonts.has_glyph(&font, c)))
    }
}

/// A disc whose colour runs from the first at the top to the second at the bottom,
/// with a soft edge of one pixel.
fn disc(pen: &Pen<'_>, [cx, cy, across]: [f32; 3], [top, bottom]: [Color32; 2]) {
    let (c, r) = (pen.g.at(cx, cy), pen.g.px(across) / 2.0);
    let steps: u32 = if r > 60.0 { 96 } else { 56 };
    let mut mesh = Mesh::default();
    let mut point = |at: egui::Pos2, opacity: f32| {
        let share = ((at.y - c.y) / r / 2.0 + 0.5).clamp(0.0, 1.0);
        mesh.vertices.push(Vertex {
            pos: at,
            uv: WHITE_UV,
            color: top.lerp_to_gamma(bottom, share).gamma_multiply(opacity),
        });
    };
    // Around from the top.
    for step in 0..steps {
        let turn = std::f32::consts::TAU * step as f32 / steps as f32;
        let way = egui::vec2(turn.sin(), -turn.cos());
        point(c + way * (r - 0.5), 1.0);
        point(c + way * (r + 0.5), 0.0);
    }
    let at = |step: u32| 2 * (step % steps);
    // Bands from side to side: triangles that all meet in the middle leave gaps there.
    for step in 0..steps / 2 {
        let right = [at(step), at(step + 1)];
        let left = [at(steps - step), at(steps - step - 1)];
        mesh.add_triangle(right[0], right[1], left[1]);
        mesh.add_triangle(right[0], left[1], left[0]);
    }
    for step in 0..steps {
        let [a, b] = [at(step), at(step + 1)];
        mesh.add_triangle(a, a + 1, b);
        mesh.add_triangle(b, a + 1, b + 1);
    }
    pen.painter.add(Shape::mesh(mesh));
}

/// The digits of a number without the code of the country.
pub(super) fn number_key(number: &str) -> String {
    format::phone_digits(&format::phone_number(number))
}

/// The letter under which a name stands: `A` to `Z`, else `#`.
fn heading_of(name: &str) -> char {
    let first = name.trim_start().chars().next().unwrap_or('#');
    let plain = match first.to_lowercase().next().unwrap_or(first) {
        c @ 'a'..='z' => c,
        'à'..='æ' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'č' => 'c',
        'ď' | 'đ' | 'ð' => 'd',
        'è'..='ë' | 'ē' | 'ė' | 'ę' | 'ě' => 'e',
        'ğ' => 'g',
        'ì'..='ï' | 'ī' | 'į' | 'ı' => 'i',
        'ł' | 'ľ' => 'l',
        'ñ' | 'ń' | 'ň' => 'n',
        'ò'..='ö' | 'ø' | 'ō' | 'ő' | 'œ' => 'o',
        'ř' => 'r',
        'ś' | 'ş' | 'š' | 'ș' | 'ß' => 's',
        'ť' | 'ţ' | 'ț' | 'þ' => 't',
        'ù'..='ü' | 'ū' | 'ů' | 'ű' => 'u',
        'ý' | 'ÿ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        _ => '#',
    };
    plain.to_ascii_uppercase()
}

/// The names under one letter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Section {
    pub letter: char,
    /// The place of its first name in [`Book::order`].
    pub first: usize,
    /// Where its heading begins, from the top of the list.
    pub top: f32,
}

/// What the pages need of the whole phone book.
#[derive(Debug, Default)]
pub(crate) struct Book {
    key: Option<(u64, bool)>,
    /// The contacts in the order they are shown.
    pub(super) order: Vec<usize>,
    /// Empty while only some of the contacts are there.
    pub(super) sections: Vec<Section>,
    /// All names and headings below each other.
    pub(super) height: f32,
    /// By [`number_key`]: the contact, and which of its numbers it is.
    by_number: HashMap<String, (usize, usize)>,
    /// The names in small letters.
    folded: Vec<String>,
    /// Who has the name that is typed, and for which text that was worked out.
    found: Option<(String, Vec<usize>)>,
}

impl Book {
    /// Takes in the contacts, when they are others than before. With `all` of them
    /// they stand under letters; an answer to a search keeps its order.
    pub(super) fn follow(&mut self, contacts: &[Contact], all: bool) {
        let mut hasher = Steady::default();
        for contact in contacts {
            contact.name.hash(&mut hasher);
            for number in &contact.numbers {
                (&number.number, &number.label).hash(&mut hasher);
            }
        }
        let key = Some((hasher.finish(), all));
        if self.key == key {
            return;
        }
        *self = Self {
            key,
            folded: contacts.iter().map(|c| c.name.to_lowercase()).collect(),
            order: (0..contacts.len()).collect(),
            ..Self::default()
        };
        for (who, contact) in contacts.iter().enumerate() {
            for (which, number) in contact.numbers.iter().enumerate() {
                let key = number_key(&number.number);
                if !key.is_empty() {
                    self.by_number.entry(key).or_insert((who, which));
                }
            }
        }
        if all {
            let letters: Vec<char> = contacts.iter().map(|c| heading_of(&c.name)).collect();
            let folded = &self.folded;
            // What has no letter comes last, as on the phone.
            let place = |who: usize| {
                let letter = letters[who];
                (letter == '#', letter, folded[who].trim_start())
            };
            self.order.sort_by(|a, b| place(*a).cmp(&place(*b)));
            for (slot, who) in self.order.iter().enumerate() {
                let letter = letters[*who];
                if self.sections.last().is_none_or(|s| s.letter != letter) {
                    let above = self.sections.len() as f32 * LETTER_HIGH;
                    self.sections.push(Section {
                        letter,
                        first: slot,
                        top: above + slot as f32 * PERSON_ROW,
                    });
                }
            }
        }
        let headings = self.sections.len() as f32 * LETTER_HIGH;
        self.height = headings + contacts.len() as f32 * PERSON_ROW;
    }

    /// Where the row at `slot` begins, from the top of the list.
    pub(super) fn row_top(&self, slot: usize) -> f32 {
        let headings = self.sections.partition_point(|s| s.first <= slot);
        headings as f32 * LETTER_HIGH + slot as f32 * PERSON_ROW
    }

    /// The first row of which one sees something at `y` or below it.
    pub(super) fn slot_at(&self, y: f32) -> usize {
        let (mut low, mut high) = (0, self.order.len());
        while low < high {
            let middle = (low + high) / 2;
            if self.row_top(middle) + PERSON_ROW <= y {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    /// The section at `y`.
    pub(super) fn section_at(&self, y: f32) -> usize {
        let after = self.sections.partition_point(|s| s.top <= y);
        after.saturating_sub(1)
    }

    /// The section for a letter: its own, else the one before it.
    pub(super) fn section_of(&self, letter: char) -> usize {
        let place = |c: char| (c == '#', c);
        let before = |s: &Section| place(s.letter) <= place(letter);
        self.sections.partition_point(before).saturating_sub(1)
    }

    /// The contact with this number, and which of its numbers it is.
    pub(super) fn with_number(&self, number: &str) -> Option<(usize, usize)> {
        self.by_number.get(&number_key(number)).copied()
    }

    /// The contacts in whose name `filter` stands.
    pub(super) fn matches(&mut self, filter: &str) -> &[usize] {
        let known = self.found.as_ref().is_some_and(|(text, _)| text == filter);
        if !known {
            let wanted = filter.trim().to_lowercase();
            let has = |who: &usize| self.folded[*who].contains(&wanted);
            let found = self.order.iter().copied().filter(has).collect();
            self.found = Some((filter.to_owned(), found));
        }
        self.found.as_ref().map_or(&[], |(_, found)| found)
    }
}

/// The letters of the strip beside a long phone book, and their places among `A` to
/// `Z` and `#`. All of them would be too small to read: a dot stands for those between
/// two. The letters are equally far from each other.
pub(super) const STRIP: [(char, usize); 10] = [
    ('A', 0),
    ('D', 3),
    ('G', 6),
    ('J', 9),
    ('M', 12),
    ('P', 15),
    ('S', 18),
    ('V', 21),
    ('Y', 24),
    ('#', 26),
];

/// The letter at a share of the height of the strip.
pub(super) fn strip_letter(share: f32) -> char {
    let last = STRIP.len() - 1;
    let at = (share * STRIP.len() as f32 - 0.5).clamp(0.0, last as f32);
    let before = (at as usize).min(last - 1);
    let [from, to] = [STRIP[before].1 as f32, STRIP[before + 1].1 as f32];
    let place = from + (to - from) * (at - before as f32);
    match place.round() as u8 {
        place @ 0..26 => char::from(b'A' + place),
        _ => '#',
    }
}

/// What the strip lights for a letter: the sign with this index (`true`), or the dot
/// after it.
pub(super) fn strip_mark(letter: char) -> (usize, bool) {
    let place = match letter {
        'A'..='Z' => letter as usize - 'A' as usize,
        _ => STRIP[STRIP.len() - 1].1,
    };
    let after = STRIP.partition_point(|(_, at)| *at <= place);
    let index = after.saturating_sub(1);
    (index, STRIP[index].1 == place)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::contrast;
    use carlink_core::PhoneNumber;

    fn contact(name: &str, number: &str) -> Contact {
        Contact {
            name: name.into(),
            numbers: vec![PhoneNumber {
                label: "mobile".into(),
                number: number.into(),
            }],
            address: None,
        }
    }

    #[test]
    fn white_letters_stand_out_on_every_colour() {
        for ground in TINTS.iter().chain([&NOBODY]).flatten() {
            let clear = contrast(Color32::WHITE, *ground);
            assert!((4.5..=7.5).contains(&clear), "{ground:?} {clear}");
        }
    }

    #[test]
    fn the_letters_are_those_of_the_first_and_the_last_name() {
        for (name, letters) in [
            ("Ana Maria Lopez", "AL"),
            ("mom", "M"),
            ("", ""),
            ("+1 (512) 555", ""),
            ("Dr. B. Featherstone-Haugh", "BH"),
            ("Dr", "D"),
            ("Sam O'Demo", "SO"),
            ("Demo Person 12", "DP"),
            ("🎸 Élodie", "É"),
            ("Office", ""),
        ] {
            assert_eq!(initials(name), letters, "{name}");
        }
    }

    #[test]
    fn a_name_keeps_its_colour_and_names_share_the_palette() {
        assert_eq!(tint("Alex Demo"), tint(" alex demo "));
        let names = (0..80).map(|n| tint(&format!("Person {n}")));
        let used: std::collections::HashSet<_> = names.collect();
        assert!(used.len() >= 6, "{}", used.len());
    }

    #[test]
    fn the_names_stand_under_their_letters_and_each_place_is_found() {
        let names = ["1 Taxi", "bo", "Ana", "Élodie", "Ada", "Zed", "Ben"];
        let all: Vec<Contact> = names.iter().map(|n| contact(n, "5550100")).collect();
        let mut book = Book::default();
        book.follow(&all, true);
        let shown: Vec<&str> = book.order.iter().map(|i| names[*i]).collect();
        let sorted = ["Ada", "Ana", "Ben", "bo", "Élodie", "Zed", "1 Taxi"];
        assert_eq!(shown, sorted);
        let letters: String = book.sections.iter().map(|s| s.letter).collect();
        assert_eq!(letters, "ABEZ#");
        assert_eq!(book.height, 7.0 * PERSON_ROW + 5.0 * LETTER_HIGH);
        for slot in 0..names.len() {
            let top = book.row_top(slot);
            assert_eq!(book.slot_at(top + 1.0), slot);
            let section = book.sections[book.section_at(top)];
            assert!(section.first <= slot && section.top + LETTER_HIGH <= top);
        }
        assert_eq!(book.row_top(6) + PERSON_ROW, book.height);
        // A letter without a name leads to the one before it.
        for (letter, own) in [('A', 'A'), ('D', 'B'), ('Y', 'E'), ('Z', 'Z'), ('#', '#')] {
            assert_eq!(book.sections[book.section_of(letter)].letter, own);
        }
        // An answer to a search stays as it came.
        book.follow(&all, false);
        assert_eq!(book.order, [0, 1, 2, 3, 4, 5, 6]);
        assert!(book.sections.is_empty() && book.row_top(3) == 3.0 * PERSON_ROW);
    }

    #[test]
    fn a_number_finds_its_owner_also_after_a_change() {
        let mut all = vec![contact("Ana", "+1 512-555-0123"), contact("Bo", "")];
        let mut book = Book::default();
        book.follow(&all, true);
        assert_eq!(book.with_number("(512) 555-0123"), Some((0, 0)));
        assert_eq!(book.with_number(""), None);
        assert_eq!(book.matches("AN"), [0]);
        all[1].name = "Hannah".into();
        all[1].numbers[0].number = "5550199".into();
        book.follow(&all, true);
        assert_eq!(book.with_number("5550199"), Some((1, 0)));
        assert_eq!(book.matches("AN"), [0, 1]);
    }

    #[test]
    fn the_strip_goes_from_the_first_letter_to_the_last() {
        assert_eq!(strip_letter(-1.0), 'A');
        assert_eq!(strip_letter(2.0), '#');
        for (index, (letter, _)) in STRIP.into_iter().enumerate() {
            let share = (index as f32 + 0.5) / STRIP.len() as f32;
            assert_eq!(strip_letter(share), letter);
            assert_eq!(strip_mark(letter), (index, true));
        }
        // Every letter can be reached, one after the other.
        let mut all: Vec<char> = (0..=1_000).map(|n| strip_letter(n as f32 / 1e3)).collect();
        all.dedup();
        assert_eq!(String::from_iter(all), "ABCDEFGHIJKLMNOPQRSTUVWXYZ#");
        assert_eq!(strip_mark('K'), (3, false));
        assert_eq!(strip_mark('Z'), (8, false));
    }
}
