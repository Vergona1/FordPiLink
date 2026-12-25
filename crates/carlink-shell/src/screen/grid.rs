//! Draws with the numbers of [`crate::sizes`] on a screen of any size.
//!
//! Every place and size given to a [`Pen`] is a pixel of the picture that is
//! 882 px high. The pen moves it to the usable area and scales it, and keeps text
//! and hit areas from getting too small.

use egui::epaint::RectShape;
use egui::layers::ShapeIdx;
use egui::{
    Align2, Color32, CornerRadius, FontId, Painter, Pos2, Rect, Response, Stroke, Ui, pos2, vec2,
};

use crate::icons::{self, IconKind};
use crate::layout::Layout;
use crate::motion::SPOKES;
use crate::sizes::{self, Sizes, lists, playing};
use crate::theme::Palette;
use crate::ui::widgets::{self, Look};

/// The free edge at the right and at the bottom.
pub(crate) const EDGE: f32 = 12.0;

/// Two lines in a row below this height would touch its edges.
const LOW_ROW: f32 = 94.0;

/// Where a design pixel is on the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Grid {
    origin: Pos2,
    /// Screen pixels per design pixel.
    scale: f32,
    /// The usable area in design pixels.
    pub width: f32,
    /// See `width`.
    pub height: f32,
    /// The places that depend on the width.
    pub sizes: Sizes,
}

impl Grid {
    pub(crate) fn new(l: &Layout) -> Self {
        // A narrow screen gets everything smaller rather than cut.
        let scale = l.px(1.0).min(l.width / sizes::SMALL_WIDTH);
        let scale = scale.max(0.01);
        let (width, height) = (l.width / scale, l.height / scale);
        let wide = width >= sizes::WIDE_FROM;
        let (mut s, extra) = if wide {
            (sizes::WIDE, width - sizes::WIDE_WIDTH)
        } else {
            (sizes::SMALL, (width - sizes::SMALL_WIDTH).max(0.0))
        };
        // The cover and the right column keep their distance to the right edge.
        s.cover = s.cover.translate(vec2(extra, 0.0));
        s.text_cx += extra / 2.0;
        for cx in &mut s.transport_cx {
            *cx += extra / 2.0;
        }
        s.bar_x[1] += extra;
        s.tile_width += extra / 2.0;
        s.tile_x[1] += extra / 2.0;
        Self {
            origin: l.origin,
            scale,
            width,
            height,
            sizes: s,
        }
    }

    /// A length on the screen.
    pub(crate) fn px(&self, v: f32) -> f32 {
        v * self.scale
    }

    /// A text size on the screen.
    pub(crate) fn text(&self, size: f32) -> f32 {
        self.px(size).max(sizes::SCALED_MIN_TEXT)
    }

    pub(crate) fn at(&self, x: f32, y: f32) -> Pos2 {
        self.origin + vec2(self.px(x), self.px(y))
    }

    pub(crate) fn rect(&self, r: Rect) -> Rect {
        Rect::from_min_max(self.at(r.min.x, r.min.y), self.at(r.max.x, r.max.y))
    }

    /// The design place of something on the screen.
    pub(crate) fn back(&self, r: Rect) -> Rect {
        let to = |p: Pos2| ((p - self.origin) / self.scale).to_pos2();
        Rect::from_min_max(to(r.min), to(r.max))
    }
}

/// The layout for the shared keyboard, with letters of our size.
pub(crate) fn letters(l: &Layout) -> Layout {
    let mut l = *l;
    l.body_text = l.text(sizes::search::LETTER);
    l
}

/// `x, y, width, height`.
pub(crate) fn area(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect::from_min_size(pos2(x, y), vec2(w.max(0.0), h.max(0.0)))
}

/// Around a centre.
pub(crate) fn around(cx: f32, cy: f32, w: f32, h: f32) -> Rect {
    Rect::from_center_size(pos2(cx, cy), vec2(w, h))
}

/// Draws and takes taps in design pixels.
pub(crate) struct Pen<'a> {
    pub ui: &'a Ui,
    pub painter: Painter,
    pub g: Grid,
    pub p: Palette,
}

impl<'a> Pen<'a> {
    pub(crate) fn new(ui: &'a Ui, l: &Layout, p: &Palette) -> Self {
        Self {
            ui,
            painter: ui.painter().clone(),
            g: Grid::new(l),
            p: *p,
        }
    }

    /// The same pen that draws only inside `r`.
    pub(crate) fn clipped(&self, r: Rect) -> Self {
        Self {
            painter: self.painter.with_clip_rect(self.g.rect(r)),
            ui: self.ui,
            g: self.g,
            p: self.p,
        }
    }

    /// One line, cut with an ellipsis at `room`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn text(
        &self,
        x: f32,
        y: f32,
        align: Align2,
        text: &str,
        size: f32,
        colour: Color32,
        room: f32,
    ) {
        if text.is_empty() {
            return;
        }
        let size = self.g.text(size);
        let text = widgets::fit_text(&self.painter, text, size, self.g.px(room));
        widgets::text(&self.painter, self.g.at(x, y), align, &text, size, colour);
    }

    /// One bold line, cut with an ellipsis at `room`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn bold(
        &self,
        x: f32,
        y: f32,
        align: Align2,
        text: &str,
        size: f32,
        colour: Color32,
        room: f32,
    ) {
        if text.is_empty() {
            return;
        }
        let (at, size) = (self.g.at(x, y), self.g.text(size));
        let room = self.g.px(room);
        widgets::bold(&self.painter, at, align, text, size, colour, room);
    }

    /// Lines that wrap inside `r`, from its top.
    pub(crate) fn paragraph(&self, r: Rect, text: &str, size: f32, colour: Color32) {
        let r = self.g.rect(r);
        widgets::paragraph(&self.painter, r, text, self.g.text(size), colour);
    }

    /// Width of a line in design pixels.
    pub(crate) fn width(&self, text: &str, size: f32) -> f32 {
        widgets::width_of(&self.painter, text, self.g.text(size)) / self.g.px(1.0)
    }

    /// Width of a bold line in design pixels.
    pub(crate) fn width_bold(&self, text: &str, size: f32) -> f32 {
        widgets::width_bold(&self.painter, text, self.g.text(size)) / self.g.px(1.0)
    }

    pub(crate) fn icon(&self, kind: IconKind, cx: f32, cy: f32, side: f32, colour: Color32) {
        let r = self.g.rect(around(cx, cy, side, side));
        icons::paint(&self.painter, kind, r, colour);
    }

    fn corner(&self, r: Rect, radius: f32) -> CornerRadius {
        let radius = radius.min(r.height() / 2.0).min(r.width() / 2.0);
        CornerRadius::same(self.g.px(radius).clamp(0.0, 255.0) as u8)
    }

    pub(crate) fn fill(&self, r: Rect, radius: f32, colour: Color32) {
        let corner = self.corner(r, radius);
        self.painter.rect_filled(self.g.rect(r), corner, colour);
    }

    /// A flat translucent fill with a thin edge.
    pub(crate) fn glass(&self, r: Rect, radius: f32) {
        self.fill(r, radius, self.p.raised);
        self.edge(r, radius);
    }

    /// The thin edge of a key or of glass.
    pub(crate) fn edge(&self, r: Rect, radius: f32) {
        self.painter.rect_stroke(
            self.g.rect(r),
            self.corner(r, radius),
            Stroke::new(1.0, self.p.edge),
            egui::StrokeKind::Inside,
        );
    }

    /// Shows a finger on a plain ground: a row, a card, a key.
    pub(crate) fn press(&self, r: Rect, radius: f32, response: &Response) {
        self.press_on(r, radius, response, self.p.raised);
    }

    /// Shows a finger on a ground of any colour.
    pub(crate) fn press_on(&self, r: Rect, radius: f32, response: &Response, ground: Color32) {
        let (corner, wash) = (self.corner(r, radius), self.p.pressed_on(ground));
        widgets::press(response).paint(&self.painter, self.g.rect(r), corner, wash);
    }

    /// Shows a finger on a sign without a tile. Call it before the sign is drawn.
    pub(crate) fn press_sign(&self, cx: f32, cy: f32, response: &Response) {
        let size = self.g.px(sizes::press::SIGN);
        let press = widgets::press(response);
        press.paint_sign(&self.painter, self.g.at(cx, cy), size, &self.p);
    }

    /// A running time: its figures do not shiver.
    pub(crate) fn figures(
        &self,
        x: f32,
        y: f32,
        align: Align2,
        text: &str,
        size: f32,
        colour: Color32,
    ) {
        let font = FontId::proportional(self.g.text(size));
        widgets::figures(&self.painter, self.g.at(x, y), align, text, &font, colour);
    }

    /// Takes the taps of `r`, which is raised to the smallest target.
    pub(crate) fn hit(&self, r: Rect, salt: impl std::hash::Hash + std::fmt::Debug) -> Response {
        let r = self.g.rect(r);
        let least = sizes::SCALED_MIN_TOUCH;
        let size = vec2(r.width().max(least), r.height().max(least));
        widgets::hit(self.ui, Rect::from_center_size(r.center(), size), salt)
    }

    /// A pill with words, an icon or both. One that is off shows it and does
    /// nothing.
    pub(crate) fn button(
        &self,
        r: Rect,
        text: &str,
        icon: Option<IconKind>,
        look: Look,
        enabled: bool,
    ) -> bool {
        let response = self.hit(r, ("btn", text, r.min.x as i32, r.min.y as i32));
        let (mut fill, mut ink) = widgets::colours(look, &self.p);
        if !enabled {
            (fill, ink) = (self.p.raised.gamma_multiply(0.5), self.p.text_dim);
        } else if look == Look::Ghost {
            fill = self.p.key;
        }
        let radius = r.height() / 2.0;
        self.fill(r, radius, fill);
        if enabled {
            if fill == self.p.key {
                self.edge(r, radius);
            }
            self.press_on(r, radius, &response, fill);
        }
        let c = r.center();
        if text.is_empty() {
            if let Some(kind) = icon {
                self.icon(kind, c.x, c.y, r.height() * 0.5, ink);
            }
            return enabled && response.clicked();
        }
        let (side, space) = if icon.is_some() {
            (46.0, 14.0)
        } else {
            (0.0, 0.0)
        };
        let room = r.width() - 40.0 - side - space;
        let words = self.width(text, sizes::CONTROL).min(room);
        let left = c.x - (side + space + words) / 2.0;
        if let Some(kind) = icon {
            self.icon(kind, left + side / 2.0, c.y, side, ink);
        }
        // The width was measured, so a hair of room keeps its last letter.
        let (x, align) = (left + side + space, Align2::LEFT_CENTER);
        self.text(x, c.y, align, text, sizes::CONTROL, ink, room + 2.0);
        enabled && response.clicked()
    }

    /// The circle that leads one step back.
    pub(crate) fn back_circle(&self) -> bool {
        let c = playing::BACK_C;
        let (r, radius) = (
            around(c.x, c.y, playing::BACK, playing::BACK),
            playing::BACK / 2.0,
        );
        let response = self.hit(r, "back-circle");
        self.glass(r, radius);
        self.press(r, radius, &response);
        self.icon(IconKind::Back, c.x, c.y, 60.0, self.p.text);
        response.clicked()
    }

    /// The title beside the back circle, or at the left edge without one.
    pub(crate) fn title(&self, text: &str, beside_circle: bool, right: f32) {
        let x = if beside_circle {
            playing::BACK_C.x + playing::BACK / 2.0 + 24.0
        } else {
            sizes::settings::LEFT
        };
        let (y, align) = (playing::BACK_C.y, Align2::LEFT_CENTER);
        self.bold(x, y, align, text, sizes::TITLE, self.p.text, right - x);
    }

    /// The words of the tabs at the top left in `width`, with the finger on them. Their
    /// ground and the pill are drawn before. Returns the one that was tapped.
    pub(crate) fn tab_words(&self, names: &[&str], width: f32) -> Option<usize> {
        let min = lists::TABS_MIN;
        let mut tapped = None;
        let each = width / names.len().max(1) as f32;
        for (i, name) in names.iter().enumerate() {
            let place = area(min.x + each * i as f32, min.y, each, lists::TABS_HEIGHT);
            let response = self.hit(place, ("tab", *name));
            let c = place.center();
            let pill = around(c.x, c.y, each - 12.0, lists::TAB.y);
            let radius = lists::TAB.y / 2.0;
            self.press(pill, radius, &response);
            let (align, colour) = (Align2::CENTER_CENTER, self.p.text);
            self.bold(c.x, c.y, align, name, sizes::CONTROL, colour, each - 16.0);
            if response.clicked() {
                tapped = Some(i);
            }
        }
        tapped
    }

    /// A chevron: down for `turn` 1, up for -1.
    fn chevron(&self, cx: f32, cy: f32, turn: f32, ink: Color32) {
        let half = vec2(lists::ARROW / 2.0, lists::ARROW / 4.0 * turn);
        let points = vec![
            self.g.at(cx - half.x, cy - half.y),
            self.g.at(cx, cy + half.y),
            self.g.at(cx + half.x, cy - half.y),
        ];
        let line = Stroke::new(self.g.px(7.0).max(2.0), ink);
        self.painter.add(egui::Shape::line(points, line));
    }

    /// The small chevron that says a row leads on.
    pub(crate) fn leads_on(&self, x: f32, y: f32, ink: Color32) {
        let points = vec![
            self.g.at(x - 7.0, y - 14.0),
            self.g.at(x + 7.0, y),
            self.g.at(x - 7.0, y + 14.0),
        ];
        let line = Stroke::new(self.g.px(5.0).max(2.0), ink);
        self.painter.add(egui::Shape::line(points, line));
    }

    /// The sign that something takes a while: spokes in a circle, of which one after the
    /// other is the brightest. See [`crate::motion::Motion::spoke`].
    pub(crate) fn waiting(&self, cx: f32, cy: f32, side: f32, brightest: u32) {
        for spoke in 0..SPOKES {
            let turn = std::f32::consts::TAU * spoke as f32 / SPOKES as f32;
            let way = vec2(turn.sin(), -turn.cos()) * (side / 2.0);
            let age = (brightest + SPOKES - spoke) % SPOKES;
            let share = 1.0 - 0.8 * age as f32 / (SPOKES - 1) as f32;
            let ink = self.p.text.gamma_multiply(share);
            let line = Stroke::new(self.g.px(side * 0.11).max(1.5), ink);
            let at = |by: f32| self.g.at(cx + way.x * by, cy + way.y * by);
            self.painter.line_segment([at(0.45), at(0.95)], line);
        }
    }

    /// Keeps the place of a ground whose size is known only after what stands on it.
    pub(crate) fn fill_later(&self) -> ShapeIdx {
        self.painter.add(egui::Shape::Noop)
    }

    /// Fills the place that [`Self::fill_later`] kept.
    pub(crate) fn fill_kept(&self, kept: ShapeIdx, r: Rect, radius: f32, colour: Color32) {
        let shape = RectShape::filled(self.g.rect(r), self.corner(r, radius), colour);
        self.painter.set(kept, shape);
    }

    /// The arrows at the right edge that move a list by a page: -1 for up, 1 for
    /// down. A list that fits has none.
    pub(crate) fn arrows(&self, up: bool, down: bool) -> i32 {
        let left = self.g.width - lists::ARROW_HIT;
        self.arrows_at(lists::ARROW_CY.map(|cy| pos2(left, cy)), up, down)
    }

    /// The same arrows somewhere else: the left edge and the middle of the height of
    /// both targets.
    pub(crate) fn arrows_at(&self, places: [Pos2; 2], up: bool, down: bool) -> i32 {
        if !up && !down {
            return 0;
        }
        let hit = lists::ARROW_HIT;
        let mut by = 0;
        for (at, turn, on, name) in [
            (places[0], -1.0, up, "list-up"),
            (places[1], 1.0, down, "list-down"),
        ] {
            let r = area(at.x, at.y - hit / 2.0, hit, hit);
            let (cx, cy) = (at.x + hit - lists::ARROW_RIGHT, at.y);
            let response = self.hit(r, name);
            if on {
                self.press_sign(cx, cy, &response);
                self.chevron(cx, cy, turn, self.p.text);
            } else {
                self.chevron(cx, cy, turn, self.p.text_dim.gamma_multiply(0.4));
            }
            if on && response.clicked() {
                by = turn as i32;
            }
        }
        by
    }

    /// The words of a row: below each other, or in a low row beside each other.
    pub(crate) fn row_text(
        &self,
        r: Rect,
        title: &str,
        detail: Option<&str>,
        colour: Color32,
        detail_colour: Color32,
    ) {
        let (x, mut room) = (r.left() + 28.0, r.width() - 56.0);
        let (left, y) = (Align2::LEFT_CENTER, r.center().y);
        let Some(detail) = detail.filter(|d| !d.trim().is_empty()) else {
            return self.text(x, y, left, title, sizes::CONTROL, colour, room);
        };
        if r.height() < LOW_ROW {
            let (right, size) = (Align2::RIGHT_CENTER, sizes::SMALL_TEXT);
            let words = self.width(detail, size).min(room * 0.5);
            let end = r.right() - 28.0;
            self.text(end, y, right, detail, size, detail_colour, words + 2.0);
            room -= words + 32.0;
            return self.text(x, y, left, title, sizes::CONTROL, colour, room);
        }
        let part = (r.height() * 0.23).min(22.0);
        self.text(x, y - part, left, title, sizes::CONTROL, colour, room);
        let size = sizes::SMALL_TEXT;
        self.text(x, y + part, left, detail, size, detail_colour, room);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_pictures_of_the_car_use_the_numbers_as_they_are() {
        for (w, h, sizes) in [(1334, 882, sizes::SMALL), (1920, 882, sizes::WIDE)] {
            let g = Grid::new(&Layout::new(w, h, 0, 12.0, None));
            assert_eq!((g.width, g.height), (w as f32, 882.0));
            assert_eq!(g.sizes.cover, sizes.cover);
            assert_eq!(g.sizes.transport_cx, sizes.transport_cx);
            assert_eq!(g.at(200.0, 64.0), pos2(200.0, 64.0));
        }
    }

    #[test]
    fn other_screens_scale_but_stay_readable_and_inside() {
        for (w, h) in [
            (800, 480),
            (1280, 720),
            (1920, 720),
            (320, 320),
            (4096, 320),
        ] {
            let l = Layout::new(w, h, 0, 12.0, None);
            let g = Grid::new(&l);
            assert!(g.text(sizes::MIN_TEXT) >= sizes::SCALED_MIN_TEXT);
            let s = g.sizes;
            assert!(l.screen().expand(0.5).contains_rect(g.rect(s.cover)), "{w}");
            let right = s.tile_x[1] + s.tile_width;
            assert!(right <= g.width - 80.0, "{w}: {right}");
            let whole = Rect::from_min_size(Pos2::ZERO, vec2(g.width, g.height));
            let round = g.back(g.rect(whole));
            assert!((round.max - whole.max).length() < 0.1);
        }
    }
}
