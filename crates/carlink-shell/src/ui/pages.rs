//! What the pages of the phone share: the tabs, a row for a person, and what is shown
//! while there is nobody to show.

use egui::text::LayoutJob;
use egui::{Align, Align2, Color32, FontId, Rect, Response, pos2, vec2};

use crate::icons::IconKind;
use crate::motion::Motion;
use crate::screen::PhoneTab;
use crate::screen::grid::{EDGE, Pen, area, around};
use crate::sizes::phone::{FACE, FACE_CELL, LEFT, PERSON, PERSON_ROW};
use crate::sizes::{BODY, CONTROL, HEADING, MAIN_TOUCH, SMALL_TEXT, frame, lists};
use crate::ui::people::monogram;
use crate::ui::search::rows;
use crate::ui::widgets::Look;

/// The tabs in their order.
const TABS: [(PhoneTab, &str, IconKind); 4] = [
    (PhoneTab::Favourites, "Favorites", IconKind::Star),
    (PhoneTab::Recents, "Recents", IconKind::Clock),
    (PhoneTab::Contacts, "Contacts", IconKind::Artist),
    (PhoneTab::Keypad, "Keypad", IconKind::Keypad),
];
/// Around the pill of the chosen tab.
const TAB_EDGE: f32 = (lists::TABS_HEIGHT - lists::TAB.y) / 2.0;
/// A tab from this width on has its sign.
const WITH_SIGN: f32 = 240.0;

/// Where the words of a row begin.
pub(super) const WORDS: f32 = LEFT + PERSON + 24.0;
/// How far the finger on a row is seen beyond its ends.
const BEYOND: f32 = EDGE;
/// Corners of a row under the finger.
const ROW_RADIUS: f32 = 22.0;
/// The middle of what is said on an empty page.
const BLANK_CY: f32 = 474.0;
/// The widest line there.
const SENTENCE: f32 = 900.0;

/// The tabs over `width`. Returns the one that was tapped.
pub(super) fn tabs(
    pen: &Pen<'_>,
    motion: &mut Motion,
    chosen: PhoneTab,
    width: f32,
) -> Option<PhoneTab> {
    let min = lists::TABS_MIN;
    let whole = area(min.x, min.y, width, lists::TABS_HEIGHT);
    pen.glass(whole, lists::TABS_HEIGHT / 2.0);
    let each = (width - TAB_EDGE * 2.0) / TABS.len() as f32;
    let place = |n: usize| {
        let x = min.x + TAB_EDGE + each * n as f32;
        area(x, min.y + TAB_EDGE, each, lists::TAB.y)
    };
    if let Some(n) = TABS.iter().position(|(tab, ..)| *tab == chosen) {
        let c = place(n).center();
        let (off, share) = motion.tab("phone", pen.g.at(c.x, c.y));
        let pill = place(n).translate(off / pen.g.px(1.0));
        pen.fill(
            pill,
            lists::TAB.y / 2.0,
            pen.p.surface_hi.gamma_multiply(share),
        );
    }
    let mut tapped = None;
    for (n, (tab, name, sign)) in TABS.into_iter().enumerate() {
        let pill = place(n);
        // The room around the pills belongs to them.
        let mut hit = pill.expand2(vec2(0.0, TAB_EDGE));
        if n == 0 {
            hit.min.x = whole.left();
        }
        if n + 1 == TABS.len() {
            hit.max.x = whole.right();
        }
        let response = pen.hit(hit, ("tab", name));
        pen.press(pill, lists::TAB.y / 2.0, &response);
        let ink = if tab == chosen {
            pen.p.text
        } else {
            pen.p.text_dim
        };
        let (side, gap) = if each >= WITH_SIGN {
            (36.0, 14.0)
        } else {
            (0.0, 0.0)
        };
        let (c, room) = (pill.center(), each - side - gap - 12.0);
        let words = pen.width(name, CONTROL).min(room);
        let left = c.x - (side + gap + words) / 2.0;
        if side > 0.0 {
            pen.icon(sign, left + side / 2.0, c.y, side, ink);
        }
        let (x, align) = (left + side + gap, Align2::LEFT_CENTER);
        // The width was measured, so a hair of room keeps its last letter.
        pen.text(x, c.y, align, name, CONTROL, ink, words + 2.0);
        if response.clicked() {
            tapped = Some(tab);
        }
    }
    tapped
}

/// Somebody in a list.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Person<'a> {
    pub name: &'a str,
    /// Whose letters are in the picture; `None` for a mere number.
    pub letters: Option<&'a str>,
    /// Stands after the name, also when that is cut.
    pub count: usize,
    pub missed: bool,
    /// The second line: a sign and a word.
    pub below: Option<(Option<IconKind>, &'a str)>,
    /// At the right end.
    pub end: &'a str,
    /// It leads to another page.
    pub leads_on: bool,
}

/// Draws a row. The line above it begins where the words do, and is left out below a
/// heading (`line`).
pub(super) fn person(
    pen: &Pen<'_>,
    r: Rect,
    line: bool,
    who: &Person<'_>,
    response: Option<&Response>,
) {
    let p = &pen.p;
    if let Some(response) = response {
        let whole = r.expand2(vec2(BEYOND, 0.0));
        pen.press(whole, ROW_RADIUS, response);
    }
    if line {
        hairline(pen, WORDS, r.right(), r.top());
    }
    let cy = r.center().y;
    let across = PERSON.min(r.height() - 16.0);
    monogram(
        pen,
        [r.left() + PERSON / 2.0, cy, across],
        who.letters,
        None,
    );

    let mut right = r.right() - 4.0;
    if who.leads_on {
        pen.leads_on(right - 10.0, cy, p.text_dim);
        right -= 40.0;
    }
    if !who.end.is_empty() {
        let words = pen.width(who.end, SMALL_TEXT).min((right - WORDS) * 0.5);
        let align = Align2::RIGHT_CENTER;
        pen.text(
            right,
            cy,
            align,
            who.end,
            SMALL_TEXT,
            p.text_dim,
            words + 2.0,
        );
        right -= words + 28.0;
    }
    let (left, ink) = (
        Align2::LEFT_CENTER,
        if who.missed { p.danger } else { p.text },
    );
    let (name_cy, below_cy) = match who.below {
        Some(_) => (cy - 19.0, cy + 23.0),
        None => (cy, cy),
    };
    let count = if who.count > 1 {
        format!(" ({})", who.count)
    } else {
        String::new()
    };
    let after = if count.is_empty() {
        0.0
    } else {
        pen.width(&count, CONTROL) + 2.0
    };
    let room = right - WORDS - after;
    pen.text(WORDS, name_cy, left, who.name, CONTROL, ink, room);
    if !count.is_empty() {
        // The space before it is not measured at the end of a line.
        let x = WORDS + pen.width(who.name, CONTROL).min(room);
        pen.text(x, name_cy, left, &count, CONTROL, ink, after + 2.0);
    }
    if let Some((sign, word)) = who.below {
        let mut x = WORDS;
        if let Some(sign) = sign {
            let ink = if who.missed { p.danger } else { p.text_dim };
            pen.icon(sign, x + 14.0, below_cy, 28.0, ink);
            x += 38.0;
        }
        let room = right - x;
        pen.text(x, below_cy, left, word, SMALL_TEXT, p.text_dim, room);
    }
}

/// The thin line between two rows.
pub(super) fn hairline(pen: &Pen<'_>, left: f32, right: f32, y: f32) {
    let from = pen.g.at(left, y);
    let line = Rect::from_min_size(
        pos2(from.x, from.y.round()),
        vec2(pen.g.px(right - left), frame::LINE),
    );
    pen.painter.rect_filled(line, 0.0, pen.p.edge);
}

/// What an empty page says, and what helps.
#[derive(Debug, Clone, Copy)]
pub(super) struct Blank<'a> {
    pub sign: IconKind,
    pub title: &'a str,
    pub sentence: &'a str,
    pub button: Option<&'a str>,
}

/// Without an iPhone there is none of `what`.
pub(super) fn not_connected(what: &str) -> Blank<'static> {
    Blank {
        sign: IconKind::Smartphone,
        title: "No iPhone connected",
        sentence: if what == "contacts" {
            "Connect it to see your contacts."
        } else {
            "Connect it to see your favorites and calls."
        },
        button: Some("Connect a phone"),
    }
}

impl Blank<'_> {
    /// Draws it in the middle of the page. `true` when its button is tapped.
    pub(super) fn draw(&self, pen: &Pen<'_>) -> bool {
        const SIGN: f32 = 108.0;
        let p = &pen.p;
        let cx = (LEFT + rows::right(&pen.g)) / 2.0;
        let room = (rows::right(&pen.g) - LEFT).min(SENTENCE);
        let font = FontId::proportional(pen.g.text(BODY));
        let text = self.sentence.to_owned();
        let mut job = LayoutJob::simple(text, font, p.text_dim, pen.g.px(room));
        job.halign = Align::Center;
        for section in &mut job.sections {
            section.format.line_height = Some(pen.g.px(BODY * 1.35));
        }
        let lines = pen.painter.layout_job(job);
        let words = lines.size().y / pen.g.px(1.0);
        let button = if self.button.is_some() {
            40.0 + MAIN_TOUCH
        } else {
            0.0
        };
        let high = SIGN + 34.0 + 48.0 + 14.0 + words + button;
        let mut y = (BLANK_CY - high / 2.0).max(frame::TOP);
        let faint = p.text_dim.gamma_multiply(0.75);
        pen.icon(self.sign, cx, y + SIGN / 2.0, SIGN, faint);
        y += SIGN + 34.0;
        let middle = Align2::CENTER_CENTER;
        let wide = rows::right(&pen.g) - LEFT;
        pen.bold(cx, y + 24.0, middle, self.title, HEADING, p.text, wide);
        y += 48.0 + 14.0;
        pen.painter.galley(pen.g.at(cx, y), lines, p.text_dim);
        y += words + 40.0;
        self.button.is_some_and(|label| {
            let wide = (pen.width(label, CONTROL) + 110.0).max(300.0);
            let r = around(cx, y + MAIN_TOUCH / 2.0, wide, MAIN_TOUCH);
            pen.button(r, label, None, Look::Primary, true)
        })
    }
}

fn grey(pen: &Pen<'_>) -> Color32 {
    pen.p.text_dim.gamma_multiply(0.16)
}

/// Pale shapes in the places of rows that are still to come, of one line or of two.
pub(super) fn row_shapes(pen: &Pen<'_>, top: f32, two: bool) {
    let grey = grey(pen);
    let count = ((pen.g.height - top) / PERSON_ROW).ceil() as usize;
    // Names are not all of one length.
    let long = [250.0, 330.0, 210.0, 290.0, 370.0, 230.0];
    for n in 0..count {
        let cy = top + PERSON_ROW * (n as f32 + 0.5);
        pen.fill(
            around(LEFT + PERSON / 2.0, cy, PERSON, PERSON),
            PERSON / 2.0,
            grey,
        );
        let line = |y: f32, wide: f32, high: f32| {
            pen.fill(area(WORDS, y - high / 2.0, wide, high), high / 2.0, grey);
        };
        if two {
            line(cy - 19.0, long[n % long.len()], 24.0);
            line(cy + 23.0, 130.0, 18.0);
        } else {
            line(cy, long[n % long.len()], 24.0);
        }
    }
}

/// The favourites in rows: how many beside each other, and how wide each is.
pub(super) fn face_columns(pen: &Pen<'_>) -> (usize, f32) {
    let width = rows::right(&pen.g) - LEFT;
    let count = (width / FACE_CELL.x).floor().max(1.0);
    (count as usize, width / count)
}

/// Pale shapes in the places of two rows of favourites.
pub(super) fn face_shapes(pen: &Pen<'_>, top: f32) {
    let (columns, wide) = face_columns(pen);
    let grey = grey(pen);
    for n in 0..columns * 2 {
        let cx = LEFT + wide * ((n % columns) as f32 + 0.5);
        let y = top + FACE_CELL.y * (n / columns) as f32;
        pen.fill(around(cx, y + FACE / 2.0, FACE, FACE), FACE / 2.0, grey);
        pen.fill(around(cx, y + FACE + 40.0, 180.0, 24.0), 12.0, grey);
        pen.fill(around(cx, y + FACE + 80.0, 100.0, 18.0), 9.0, grey);
    }
}
