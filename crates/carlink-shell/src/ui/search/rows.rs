//! What our screens share: the frame, rows in cards, and what is shown while there
//! is nothing to list.

use std::hash::Hash;
use std::time::Duration;

use egui::{Align2, Color32, CornerRadius, Pos2, Rect, Response, pos2, vec2};

use crate::icons::IconKind;
use crate::layout::{Layout, SearchGeometry};
use crate::screen::grid::{EDGE, Grid, Pen, area};
use crate::sizes::settings::GROUP_RADIUS;
use crate::sizes::{
    BODY, CONTROL, HERO, HERO_TWO_LINES, MAIN_TOUCH, SCALED_MIN_TOUCH, frame, lists, phone,
};
use crate::ui::roll::{Frame, Lying};
use crate::ui::widgets::{self, Look};

/// Free edge above a field and below a keyboard. A field of 100 then has the middle
/// of a title.
const FIELD_EDGE: f32 = 14.0;
/// Room of a sign at the right end of a row.
const SIGN_ROOM: f32 = 70.0;
/// The widest sentence of an empty screen.
const SENTENCE: f32 = 960.0;
/// Longest name that is measured, in characters.
const MAX_NAME: usize = 300;

/// Right end of the content.
pub(crate) fn right(g: &Grid) -> f32 {
    g.width - frame::RIGHT
}

/// The content of a screen that begins with a field, in window pixels.
pub(crate) fn content(l: &Layout) -> Rect {
    let g = Grid::new(l);
    g.rect(Rect::from_min_max(
        pos2(frame::LEFT, FIELD_EDGE),
        pos2(right(&g), g.height - FIELD_EDGE),
    ))
}

/// Field, chips, rows and keyboard inside the frame, in window pixels.
pub(crate) fn field_screen(l: &Layout) -> SearchGeometry {
    let g = Grid::new(l);
    let mut places = l.search(content(l));
    // What follows the field begins where the content of every screen does, if that
    // costs no row.
    let first = if places.has_chips() {
        places.chips.top()
    } else {
        places.suggestions.top()
    };
    let down = g.at(0.0, frame::TOP).y - first;
    let needed = places.row_h * places.max_rows as f32;
    if down > 0.0 && places.suggestions.height() - down >= needed {
        places.chips = places.chips.translate(vec2(0.0, down));
        places.suggestions.min.y += down;
    }
    places
}

/// One row of a card.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Row {
    pub rect: Rect,
    /// The first and the last one have the corners of the card.
    pub first: bool,
    /// See `first`.
    pub last: bool,
    /// The second line is a warning.
    pub warns: bool,
    /// The part that takes the tap, if any.
    pub reach: Option<Rect>,
}

impl Row {
    /// Row `index` of `count` in a card with this top left corner.
    pub(crate) fn of(card: Rect, height: f32, index: usize, count: usize) -> Self {
        let top = card.top() + height * index as f32;
        let rect = area(card.left(), top, card.width(), height);
        Self {
            rect,
            reach: Some(rect),
            first: index == 0,
            last: index + 1 >= count,
            warns: false,
        }
    }

    /// The same with a second line that is a warning, if `on`.
    pub(crate) fn warning(self, on: bool) -> Self {
        Self { warns: on, ..self }
    }

    /// The same in a list that moves: what is cut takes no tap.
    pub(crate) fn lying(self, list: &Lying) -> Self {
        let reach = list.reach(self.rect);
        Self { reach, ..self }
    }

    /// The line above it.
    pub(crate) fn line(&self, pen: &Pen<'_>) {
        if self.first {
            return;
        }
        let (r, inset) = (pen.g.rect(self.rect), pen.g.px(28.0));
        let line = Rect::from_min_size(
            pos2(r.left() + inset, r.top().round()),
            vec2(r.width() - inset, frame::LINE),
        );
        pen.painter.rect_filled(line, 0.0, pen.p.edge);
    }

    /// The finger on `part` of it.
    pub(crate) fn press(&self, pen: &Pen<'_>, part: Rect, response: &Response) {
        let round = |on| {
            if on { pen.g.px(GROUP_RADIUS) as u8 } else { 0 }
        };
        let left = part.left() <= self.rect.left();
        let right = part.right() >= self.rect.right();
        let corner = CornerRadius {
            nw: round(self.first && left),
            ne: round(self.first && right),
            sw: round(self.last && left),
            se: round(self.last && right),
        };
        let press = widgets::press(response);
        press.paint(&pen.painter, pen.g.rect(part), corner, pen.p.pressed);
    }

    /// A row with a name, a second line and perhaps a sign at its end.
    pub(crate) fn draw(
        &self,
        pen: &Pen<'_>,
        title: &str,
        detail: Option<&str>,
        colour: Color32,
        sign: Option<IconKind>,
        salt: impl Hash + std::fmt::Debug,
    ) -> bool {
        let response = self.reach.map(|part| pen.hit(part, salt));
        if let Some(response) = &response {
            self.press(pen, self.rect, response);
        }
        self.show(pen, title, detail, colour, sign);
        response.is_some_and(|r| r.clicked())
    }

    /// The same without the finger.
    pub(crate) fn show(
        &self,
        pen: &Pen<'_>,
        title: &str,
        detail: Option<&str>,
        colour: Color32,
        sign: Option<IconKind>,
    ) {
        self.line(pen);
        let mut words = self.rect;
        if let Some(sign) = sign {
            words.max.x -= SIGN_ROOM;
            let (cx, cy) = (words.right() + SIGN_ROOM / 2.0 - 8.0, words.center().y);
            pen.icon(sign, cx, cy, 48.0, colour);
        }
        let below = if self.warns {
            pen.p.warning
        } else {
            pen.p.text_dim
        };
        pen.row_text(words, title, detail, colour, below);
    }
}

/// The ground of rows, which are drawn on it.
pub(crate) fn card(pen: &Pen<'_>, left: f32, top: f32, width: f32, height: f32) -> Rect {
    let r = area(left, top, width, height);
    if r.is_positive() {
        pen.fill(r, GROUP_RADIUS, pen.p.raised);
    }
    r
}

/// Rows in two columns, a card for each. They run from left to right, like tiles.
/// Without arrows beside them they end at the right margin.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Columns {
    cards: [Rect; 2],
    count: usize,
    height: f32,
}

impl Columns {
    /// Draws the grounds of `count` rows. A `long` list has the arrows beside it.
    pub(crate) fn new(pen: &Pen<'_>, top: f32, height: f32, count: usize, long: bool) -> Self {
        let s = pen.g.sizes;
        let high = |n: usize| height * n as f32;
        let (second, width) = if long {
            (s.tile_x[1], s.tile_width)
        } else {
            let gap = s.tile_x[1] - s.tile_x[0] - s.tile_width;
            let width = (right(&pen.g) - s.tile_x[0] - gap) / 2.0;
            (s.tile_x[0] + width + gap, width)
        };
        let cards = [
            card(pen, s.tile_x[0], top, width, high(count.div_ceil(2))),
            card(pen, second, top, width, high(count / 2)),
        ];
        Self {
            cards,
            count,
            height,
        }
    }

    /// The row at `slot`: the even ones are on the left.
    pub(crate) fn row(&self, slot: usize) -> Row {
        let side = slot % 2;
        let count = (self.count + 1 - side) / 2;
        Row::of(self.cards[side], self.height, slot / 2, count)
    }
}

/// How many rows of the phone fit from `top` down, in both columns.
pub(crate) fn page_rows(g: &Grid, top: f32) -> usize {
    (((g.height - EDGE - top) / phone::ROW).floor().max(1.0)) as usize * 2
}

/// The room of `count` rows between a field and the keyboard and, when they do not
/// fit, the places of the arrows (see [`Pen::arrows_at`]). They stand at the right
/// edge of the screen as in every list, beside each other when the room is low.
pub(crate) fn beside_arrows(
    pen: &Pen<'_>,
    room: Rect,
    height: f32,
    count: usize,
) -> (Rect, Option<[Pos2; 2]>) {
    if !Frame::within(room).of(height, count).is_long() {
        return (room, None);
    }
    let hit = lists::ARROW_HIT.max(SCALED_MIN_TOUCH / pen.g.px(1.0));
    let (left, cy) = (pen.g.width - hit, room.center().y);
    let places = if room.height() < hit * 2.0 {
        [pos2(left - hit, cy), pos2(left, cy)]
    } else {
        let apart = (room.height() - hit) / 2.0;
        [pos2(left, cy - apart), pos2(left, cy + apart)]
    };
    (room.with_max_x(places[0].x - EDGE), Some(places))
}

/// What is shown in place of something that was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    /// It may be there in a moment.
    Nothing,
    /// Grey shapes, which do not move.
    Shapes,
    /// Words.
    Words,
    /// Words, and a button that helps.
    Button,
}

impl Wait {
    /// When each of them begins, ms.
    pub(crate) const FROM: [u64; 3] = [300, 3_000, 8_000];

    pub(crate) fn after(ms: u64) -> Self {
        match Self::FROM.iter().filter(|from| ms >= **from).count() {
            0 => Self::Nothing,
            1 => Self::Shapes,
            2 => Self::Words,
            _ => Self::Button,
        }
    }

    /// The same, and asks for the picture in which the next one begins.
    pub(crate) fn follow(ctx: &egui::Context, ms: u64) -> Self {
        if let Some(from) = Self::FROM.iter().find(|from| ms < **from) {
            ctx.request_repaint_after(Duration::from_millis(from - ms + 1));
        }
        Self::after(ms)
    }
}

/// Grey shapes in the places of what is still to come.
pub(crate) fn shapes(pen: &Pen<'_>, places: impl IntoIterator<Item = Rect>, radius: f32) {
    let grey = pen.p.text_dim.gamma_multiply(0.16);
    for r in places {
        pen.fill(r, radius, grey);
    }
}

/// Six rows of a list that is still to come.
pub(crate) fn row_shapes(pen: &Pen<'_>, top: f32) {
    let s = pen.g.sizes;
    let places = (0..6).map(|n| {
        let top = top + phone::ROW * (n / 2) as f32;
        area(s.tile_x[n % 2], top, s.tile_width, phone::ROW - 12.0)
    });
    shapes(pen, places, GROUP_RADIUS);
}

/// One sentence, and one button that helps. `true` when it is tapped.
pub(crate) fn notice(
    pen: &Pen<'_>,
    left: f32,
    top: f32,
    width: f32,
    sentence: &str,
    button: Option<&str>,
) -> bool {
    let width = width.min(SENTENCE);
    // Lines break before their end: a little more than the width counts.
    let lines = (pen.width(sentence, BODY) * 1.1 / width.max(1.0)).ceil();
    let high = BODY * 1.35 * lines.clamp(1.0, 4.0) + 2.0;
    let text = area(left, top + 8.0, width, high);
    pen.paragraph(text, sentence, BODY, pen.p.text);
    let Some(label) = button else {
        return false;
    };
    let wide = (pen.width(label, CONTROL) + 90.0).clamp(260.0, width.max(260.0));
    let r = area(left, text.bottom() + 24.0, wide, MAIN_TOUCH);
    pen.button(r, label, None, Look::Primary, true)
}

/// The one thing of a screen, in the middle of `cx`: one line at the height `one`,
/// or two at `two`. `true` when it took two.
pub(crate) fn hero(pen: &Pen<'_>, cx: f32, one: f32, two: [f32; 2], text: &str, room: f32) -> bool {
    let (middle, ink) = (Align2::CENTER_CENTER, pen.p.text);
    let text: String = text.chars().take(MAX_NAME).collect();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if pen.width_bold(&text, HERO) <= room {
        pen.bold(cx, one, middle, &text, HERO, ink, room);
        return false;
    }
    let (first, rest) = two_lines(pen, &text, HERO_TWO_LINES, room);
    if rest.is_empty() {
        pen.bold(cx, one, middle, first, HERO_TWO_LINES, ink, room);
        return false;
    }
    for (line, cy) in [first, rest].into_iter().zip(two) {
        pen.bold(cx, cy, middle, line, HERO_TWO_LINES, ink, room);
    }
    true
}

/// Splits `text`, whose words stand one space apart, after as many words as fit on
/// a line. A first word that is wider is cut.
pub(crate) fn two_lines<'t>(
    pen: &Pen<'_>,
    text: &'t str,
    size: f32,
    room: f32,
) -> (&'t str, &'t str) {
    split_line(text, |line| pen.width_bold(line, size) <= room)
}

/// The same for any kind of letters.
pub(crate) fn split_line(text: &str, fits: impl Fn(&str) -> bool) -> (&str, &str) {
    let fits = |end: usize| fits(&text[..end]);
    if fits(text.len()) {
        return (text, "");
    }
    let spaces = text.char_indices().filter(|(_, c)| *c == ' ');
    let word = spaces.map(|(at, _)| at).take_while(|at| fits(*at)).last();
    let end = word.unwrap_or_else(|| {
        let ends = text.char_indices().map(|(at, c)| at + c.len_utf8());
        ends.take_while(|end| fits(*end)).last().unwrap_or(0)
    });
    (&text[..end], text[end..].trim_start())
}

/// When a question was asked, kept from picture to picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Asked {
    id: Option<u64>,
    at_ms: u64,
}

/// Since when the answer to the request `id` is awaited, ms.
pub(crate) fn asked_ms(ctx: &egui::Context, what: &'static str, id: Option<u64>, now: u64) -> u64 {
    let key = egui::Id::unique(("asked", what));
    let known: Option<Asked> = ctx.data(|d| d.get_temp(key));
    match known {
        Some(asked) if asked.id == id => asked.at_ms,
        _ => {
            ctx.data_mut(|d| d.insert_temp(key, Asked { id, at_ms: now }));
            now
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Palette;

    /// Draws once with a pen on a screen of the car.
    fn with_pen(width: u32, mut draw: impl FnMut(&Pen<'_>)) {
        let l = Layout::new(width, 882, 0, 12.0, None);
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            draw(&Pen::new(ui, &l, &Palette::DARK));
        });
        out.textures_delta.clear();
    }

    #[test]
    fn waiting_starts_with_nothing_and_ends_with_a_button() {
        for (ms, wait) in [
            (0, Wait::Nothing),
            (299, Wait::Nothing),
            (300, Wait::Shapes),
            (2_999, Wait::Shapes),
            (3_000, Wait::Words),
            (8_000, Wait::Button),
            (60_000, Wait::Button),
        ] {
            assert_eq!(Wait::after(ms), wait, "{ms}");
        }
    }

    #[test]
    fn a_question_keeps_its_time_until_the_next_one() {
        let ctx = egui::Context::default();
        assert_eq!(asked_ms(&ctx, "a", Some(1), 100), 100);
        assert_eq!(asked_ms(&ctx, "a", Some(1), 900), 100);
        assert_eq!(asked_ms(&ctx, "b", Some(1), 900), 900);
        assert_eq!(asked_ms(&ctx, "a", Some(2), 950), 950);
    }

    #[test]
    fn the_rows_of_both_columns_touch_and_round_the_ends_of_their_card() {
        with_pen(1334, |pen| {
            let columns = Columns::new(pen, 136.0, 110.0, 5, true);
            let rows: Vec<Row> = (0..5).map(|n| columns.row(n)).collect();
            assert_eq!(rows[0].rect, area(168.0, 136.0, 516.0, 110.0));
            assert_eq!(rows[1].rect, area(708.0, 136.0, 516.0, 110.0));
            assert_eq!(rows[2].rect.top(), rows[0].rect.bottom());
            let ends: Vec<(bool, bool)> = rows.iter().map(|r| (r.first, r.last)).collect();
            let (top, middle, bottom) = ((true, false), (false, false), (false, true));
            assert_eq!(ends, [top, top, middle, bottom, bottom]);
        });
    }

    #[test]
    fn a_list_without_arrows_ends_at_the_right_margin() {
        for (width, each) in [(1334, 555.0), (1920, 848.0)] {
            with_pen(width, |pen| {
                let columns = Columns::new(pen, 136.0, 110.0, 4, false);
                let (first, second) = (columns.row(0).rect, columns.row(1).rect);
                assert_eq!((first.width(), second.width()), (each, each));
                assert_eq!(second.left() - first.right(), frame::TILE_GAP);
                assert_eq!(second.right(), width as f32 - frame::RIGHT);
            });
        }
    }

    #[test]
    fn a_long_name_takes_two_lines_that_fit() {
        with_pen(1334, |pen| {
            let size = HERO_TWO_LINES;
            assert_eq!(two_lines(pen, "Porch Light", size, 640.0).1, "");
            let long = "The very long name of a song that goes on and on";
            let (first, rest) = two_lines(pen, long, size, 640.0);
            assert_eq!(format!("{first} {rest}"), long);
            assert!(pen.width_bold(first, size) <= 640.0);
            for word in ["W".repeat(80), "👨\u{200D}👩".repeat(80)] {
                let (first, rest) = two_lines(pen, &word, size, 640.0);
                assert_eq!(format!("{first}{rest}"), word);
                assert!(!first.is_empty() && pen.width_bold(first, size) <= 640.0);
            }
            let two = |text: &str| hero(pen, 500.0, 240.0, [212.0, 272.0], text, 640.0);
            assert!(!two("Porch Light") && two(long) && !two(""));
        });
    }

    #[test]
    fn the_field_and_what_follows_stand_in_the_frame() {
        for width in [1334, 1920] {
            let l = Layout::new(width, 882, 0, 12.0, None);
            let places = field_screen(&l);
            assert_eq!(places.field.center().y, frame::TITLE_CY);
            assert_eq!(places.field.left(), frame::LEFT);
            assert_eq!(places.field.right(), width as f32 - frame::RIGHT);
            assert_eq!(places.chips.top(), frame::TOP);
            assert!(places.rows_in(places.suggestions) >= 2);
            assert!(places.suggestions.bottom() < places.keyboard.top());
        }
    }
}
