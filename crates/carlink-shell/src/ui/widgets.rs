//! Drawing and hit-testing helpers shared by the screens. Everything is placed at
//! absolute window coordinates from [`crate::layout::Layout`]; a widget is a painted
//! rectangle plus an `interact` on the same rectangle.

use std::hash::Hash;
use std::ops::Range;
use std::time::Duration;

use egui::{
    Align2, Color32, CornerRadius, FontId, Painter, Pos2, Rect, Response, Sense, Stroke, Ui, pos2,
    vec2,
};

use carlink_core::AppId;

use crate::icons::{self, IconKind};
use crate::keyboard::{Key, KeyOutcome, KeyRepeat, Keyboard};
use crate::layout::Layout;
use crate::motion::{Motion, STEP};
use crate::screen::grid::{Pen, area, around};
use crate::sizes::{lists, press as pressing};
use crate::theme::{self, ANSWER, Palette};

/// Visual role of a button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    /// Ordinary surface.
    Normal,
    /// Main action (accent).
    Primary,
    /// Selected toggle.
    Selected,
    /// Destructive action.
    Danger,
    /// Positive action (call, go).
    Ok,
    /// Quiet, for keyboard helper keys and Close.
    Ghost,
}

/// Hit-test rectangle with a stable id from `salt`. It senses drags as well as
/// clicks: a press on something that only senses clicks also goes to whatever
/// senses drags underneath, such as the launcher's icons. The keyboard's keys need
/// it too, to follow a press that wanders or lasts too long for a click to its
/// release (see [`released_on`]).
pub fn hit(ui: &Ui, rect: Rect, salt: impl Hash + std::fmt::Debug) -> Response {
    #[cfg(test)]
    crate::ui::testing::note_target(rect, &salt);
    ui.interact(rect, ui.scope_id().with(salt), Sense::click_and_drag())
}

/// `true` on the frame a press that began on this key ends on it: an ordinary
/// click, or a press that moved or lasted past the click limits and was lifted
/// inside `rect`. A finger that slides off the key before lifting types nothing.
fn released_on(response: &Response, rect: Rect) -> bool {
    if response.clicked() {
        return true;
    }
    response.drag_stopped()
        && response
            .interact_pointer_pos()
            .is_some_and(|pos| rect.contains(pos))
}

/// How strongly a control shows the finger: 1 is pressed, 0 is normal.
///
/// Every control uses it. A press is there in the picture that hears of the finger,
/// stays for at least [`pressing::LEAST_S`] and then fades. A finger that may no
/// longer tap leaves the control normal at once.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Press(f32);

/// What is remembered of the last finger on a control. Times in s.
#[derive(Debug, Clone, Copy)]
enum Touch {
    /// On it since a time; the pass that saw it last.
    Down { since: f64, pass: u64 },
    /// Lifted at a time; it stays pressed until the other.
    Up { at: f64, until: f64 },
}

/// The press of an ordinary control.
pub fn press(response: &Response) -> Press {
    let ctx = &response.ctx;
    let taps = ctx.input(|i| i.pointer.could_any_button_be_click());
    let down = response.is_pointer_button_down_on() && taps;
    press_state(ctx, response.id, down, response.clicked())
}

/// The press of a control that follows its finger itself: whether lifting it now
/// would act, and whether it acted in this pass. Call it in every pass.
pub(crate) fn press_state(ctx: &egui::Context, id: egui::Id, down: bool, tapped: bool) -> Press {
    let id = id.with("press");
    let (now, pass) = (ctx.input(|i| i.time), ctx.cumulative_pass_nr());
    let before: Option<Touch> = ctx.data(|d| d.get_temp(id));
    let touch = match before {
        // Asked for twice in one pass.
        Some(Touch::Up { at, .. }) if tapped && at == now => before,
        _ if tapped => {
            let since = match before {
                Some(Touch::Down { since, pass: seen }) if pass <= seen + 1 => since,
                _ => now,
            };
            let until = now.max(since + pressing::LEAST_S);
            Some(Touch::Up { at: now, until })
        }
        Some(Touch::Down { since, pass: seen }) if down && pass <= seen + 1 => {
            Some(Touch::Down { since, pass })
        }
        _ if down => Some(Touch::Down { since: now, pass }),
        Some(Touch::Down { .. }) => None,
        up => up,
    };
    let (touch, strength) = match touch {
        None => (None, 0.0),
        Some(Touch::Down { .. }) => (touch, 1.0),
        Some(Touch::Up { until, .. }) => {
            let left = until + pressing::FADE_S - now;
            if left <= 0.0 {
                (None, 0.0)
            } else {
                let next = if now < until {
                    until - now
                } else {
                    left.min(STEP.as_secs_f64())
                };
                ctx.request_repaint_after(Duration::from_secs_f64(next.max(0.001)));
                (touch, (left / pressing::FADE_S).min(1.0) as f32)
            }
        }
    };
    match touch {
        Some(touch) => {
            ctx.data_mut(|d| d.insert_temp(id, touch));
        }
        None if before.is_some() => ctx.data_mut(|d| d.remove::<Touch>(id)),
        None => {}
    }
    Press(strength)
}

impl Press {
    /// No finger.
    pub const NONE: Press = Press(0.0);

    /// 0 to 1.
    pub fn strength(self) -> f32 {
        self.0
    }

    /// Lays `wash` over the control: [`Palette::pressed`] on a plain ground, else
    /// what [`Palette::pressed_on`] says.
    pub fn paint(
        self,
        painter: &Painter,
        rect: Rect,
        radius: impl Into<CornerRadius>,
        wash: Color32,
    ) {
        if self.0 > 0.0 {
            painter.rect_filled(rect, radius, wash.gamma_multiply(self.0));
        }
    }

    /// The circle around a sign that has no tile. Draw it before the sign.
    pub fn paint_sign(self, painter: &Painter, centre: Pos2, diameter: f32, p: &Palette) {
        if self.0 > 0.0 {
            let wash = p.pressed.gamma_multiply(self.0);
            painter.circle_filled(centre, diameter / 2.0, wash);
        }
    }

    /// Over the icon of an app.
    pub(crate) fn paint_app(self, painter: &Painter, app: &AppId, rect: Rect) {
        if self.0 > 0.0 {
            let own = crate::app_icons::get(painter.ctx(), app);
            let ground = own.map_or(theme::app_colours(app).0, |own| own.edge);
            let wash = theme::pressed_tile(app, ground).gamma_multiply(self.0);
            icons::paint_wash(painter, rect, wash);
        }
    }

    /// The place of an icon while it is pressed.
    pub fn shrink(self, rect: Rect) -> Rect {
        let size = 1.0 - (1.0 - pressing::SHRINK) * self.0;
        Rect::from_center_size(rect.center(), rect.size() * size)
    }
}

pub(crate) fn colours(look: Look, p: &Palette) -> (Color32, Color32) {
    match look {
        Look::Normal => (p.key, p.text),
        Look::Primary => (p.accent, p.on_accent),
        Look::Selected => (p.accent, p.on_accent),
        Look::Danger => (p.danger_fill, Color32::WHITE),
        Look::Ok => (ANSWER, Color32::WHITE),
        // Unlike a letter key, and never the colour of the screen behind it.
        Look::Ghost => (p.surface_hi, p.text),
    }
}

fn corner(height: f32) -> CornerRadius {
    CornerRadius::same((height * 0.2).clamp(4.0, 40.0) as u8)
}

/// Paints a button without hit-testing (used by the keyboard, which tests its keys
/// once for all of them).
#[allow(clippy::too_many_arguments)]
pub fn paint_button(
    painter: &Painter,
    rect: Rect,
    label: &str,
    icon: Option<IconKind>,
    look: Look,
    p: &Palette,
    text_size: f32,
    enabled: bool,
    press: Press,
) {
    let (mut fill, mut fg) = colours(look, p);
    if !enabled {
        // Greyed out whatever its colour was: a pale green still looks like "go".
        (fill, fg) = (p.surface.gamma_multiply(0.6), p.text_dim);
    }
    let radius = corner(rect.height());
    painter.rect_filled(rect, radius, fill);
    if look == Look::Normal {
        let edge = Stroke::new(1.0, p.edge);
        painter.rect_stroke(rect, radius, edge, egui::StrokeKind::Inside);
    }
    paint_label(painter, rect, label, icon, text_size, fg);
    if enabled {
        press.paint(painter, rect, radius, p.pressed_on(fill));
    }
}

/// The sign and the words of a button, in its middle. Words that do not fit are
/// cut, never made smaller.
fn paint_label(
    painter: &Painter,
    rect: Rect,
    label: &str,
    icon: Option<IconKind>,
    text_size: f32,
    fg: Color32,
) {
    let icon_size = (rect.height() * 0.5).min(text_size * 1.3);
    match (icon, label.is_empty()) {
        (Some(kind), true) => {
            let s = (rect.width().min(rect.height()) * 0.5).max(8.0);
            icons::paint(
                painter,
                kind,
                Rect::from_center_size(rect.center(), vec2(s, s)),
                fg,
            );
        }
        (Some(kind), false) => {
            // The icon stands beside its words, and both together in the middle.
            let space = rect.height() * 0.2;
            let room = rect.width() - rect.height() * 0.4 - icon_size - space;
            let label = fit_text(painter, label, text_size, room);
            let words = width_of(painter, &label, text_size).min(room.max(0.0));
            let left = rect.center().x - (icon_size + space + words) / 2.0;
            let icon_rect = Rect::from_center_size(
                pos2(left + icon_size / 2.0, rect.center().y),
                vec2(icon_size, icon_size),
            );
            icons::paint(painter, kind, icon_rect, fg);
            painter.text(
                pos2(icon_rect.right() + space, rect.center().y),
                Align2::LEFT_CENTER,
                label,
                FontId::proportional(text_size),
                fg,
            );
        }
        (None, _) => {
            let room = rect.width() - rect.height() * 0.2;
            let label = fit_text(painter, label, text_size, room);
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                label,
                FontId::proportional(text_size),
                fg,
            );
        }
    }
}

/// A tappable button with round ends. Returns `true` on the frame it is clicked.
pub fn pill(
    ui: &Ui,
    rect: Rect,
    label: &str,
    icon: Option<IconKind>,
    look: Look,
    p: &Palette,
    text_size: f32,
) -> bool {
    pill_in(ui, rect, rect, label, icon, look, true, p, text_size)
}

/// A button with round ends that also takes the taps around it, inside `target`.
#[allow(clippy::too_many_arguments)]
pub fn pill_in(
    ui: &Ui,
    rect: Rect,
    target: Rect,
    label: &str,
    icon: Option<IconKind>,
    look: Look,
    enabled: bool,
    p: &Palette,
    text_size: f32,
) -> bool {
    let response = hit(ui, target, ("pill", label));
    let painter = ui.painter();
    let (fill, fg) = colours(look, p);
    let (fill, fg) = match look {
        _ if !enabled => (p.surface_hi.gamma_multiply(0.4), p.text_dim),
        Look::Normal => (p.surface_hi, fg),
        _ => (fill, fg),
    };
    let round = CornerRadius::same((rect.height() / 2.0).min(255.0) as u8);
    painter.rect_filled(rect, round, fill);
    paint_label(painter, rect, label, icon, text_size, fg);
    if enabled {
        press(&response).paint(painter, rect, round, p.pressed_on(fill));
    }
    enabled && response.clicked()
}

/// A tappable button. Returns `true` on the frame it is clicked.
#[allow(clippy::too_many_arguments)]
pub fn button(
    ui: &Ui,
    rect: Rect,
    label: &str,
    icon: Option<IconKind>,
    look: Look,
    enabled: bool,
    p: &Palette,
    text_size: f32,
) -> bool {
    button_in(ui, rect, rect, label, icon, look, enabled, p, text_size)
}

/// A button that also takes the taps around it, inside `target`.
#[allow(clippy::too_many_arguments)]
pub fn button_in(
    ui: &Ui,
    rect: Rect,
    target: Rect,
    label: &str,
    icon: Option<IconKind>,
    look: Look,
    enabled: bool,
    p: &Palette,
    text_size: f32,
) -> bool {
    let salt = ("btn", label, rect.min.x as i32, rect.min.y as i32);
    let response = hit(ui, target, salt);
    let press = press(&response);
    paint_button(
        ui.painter(),
        rect,
        label,
        icon,
        look,
        p,
        text_size,
        enabled,
        press,
    );
    enabled && response.clicked()
}

/// The tabs of a screen. The pill of the chosen one comes from the side of the one
/// before. `name` tells these tabs from others.
pub(crate) fn tabs(
    pen: &Pen<'_>,
    motion: &mut Motion,
    name: &str,
    names: &[&str],
    chosen: Option<usize>,
    width: f32,
) -> Option<usize> {
    let min = lists::TABS_MIN;
    pen.glass(
        area(min.x, min.y, width, lists::TABS_HEIGHT),
        lists::TABS_HEIGHT / 2.0,
    );
    if let Some(chosen) = chosen {
        let each = width / names.len().max(1) as f32;
        let place = area(min.x, min.y, each, lists::TABS_HEIGHT);
        let c = place.center() + vec2(each * chosen as f32, 0.0);
        let (off, share) = motion.tab(name, pen.g.at(c.x, c.y));
        let pill = around(c.x, c.y, each - 12.0, lists::TAB.y);
        let pill = pill.translate(off / pen.g.px(1.0));
        let fill = pen.p.surface_hi.gamma_multiply(share);
        pen.fill(pill, lists::TAB.y / 2.0, fill);
    }
    pen.tab_words(names, width)
}

/// Draws text at a position. A size worked out from too little room is raised to one
/// pixel: egui panics on a size that is not positive.
pub fn text(painter: &Painter, pos: Pos2, align: Align2, value: &str, size: f32, color: Color32) {
    let size = size.max(1.0);
    painter.text(pos, align, value, FontId::proportional(size), color);
}

/// `size`, or the smaller text size at which `value` is no wider than `max_w`. Never
/// below 55 percent, where the text could no longer be read at arm's length.
pub fn fit_size(painter: &Painter, value: &str, size: f32, max_w: f32) -> f32 {
    let width = width_of(painter, value, size);
    if width <= max_w || width <= 0.0 {
        size
    } else {
        // Glyph widths are rounded, so leave a little room.
        (size * max_w / width * 0.98).max(size * 0.55)
    }
}

/// `value` on one line, cut with an ellipsis where it would be wider than `max_w`.
pub fn fit_text(painter: &Painter, value: &str, size: f32, max_w: f32) -> String {
    fit_in(painter, value, &FontId::proportional(size.max(1.0)), max_w)
}

/// One line without the signs no font has, such as flags, which would show as
/// boxes.
fn drawable(painter: &Painter, value: &str, font: &FontId) -> String {
    let line = one_line(value.chars());
    if line.is_ascii() {
        return line;
    }
    let known: String = painter.fonts_mut(|fonts| {
        let mut has = |c: &char| *c == ' ' || *c == '\u{200D}' || fonts.has_glyph(font, *c);
        line.chars().filter(&mut has).collect()
    });
    let known = known.trim();
    if known.is_empty() {
        line
    } else {
        known.to_owned()
    }
}

fn fit_in(painter: &Painter, value: &str, font: &FontId, max_w: f32) -> String {
    let line = drawable(painter, value, font);
    if width_in(painter, &line, font) <= max_w {
        return line;
    }
    let count = line.chars().count();
    let cut = |keep: usize| {
        let kept: String = line.chars().take(keep).collect();
        format!("{}…", kept.trim_end_matches([' ', '\u{200D}']))
    };
    cut(most(count, |n| width_in(painter, &cut(n), font) <= max_w))
}

/// The bold font, or the usual one where there is none.
pub fn bold_font(painter: &Painter, size: f32) -> FontId {
    let family = egui::FontFamily::Name(crate::theme::BOLD.into());
    let there = painter.fonts(|f| f.definitions().families.contains_key(&family));
    if there {
        FontId::new(size.max(1.0), family)
    } else {
        FontId::proportional(size.max(1.0))
    }
}

/// Width of a bold line.
pub fn width_bold(painter: &Painter, value: &str, size: f32) -> f32 {
    width_in(painter, value, &bold_font(painter, size))
}

/// `value` with every figure in a cell as wide as the widest one, so that a clock
/// does not shiver, and its width.
fn figures_job(
    painter: &Painter,
    value: &str,
    font: &FontId,
    color: Color32,
) -> (egui::text::LayoutJob, f32) {
    let width = |c: char| width_in(painter, c.encode_utf8(&mut [0; 4]), font);
    let cell = ('0'..='9').map(width).fold(0.0, f32::max);
    let format = egui::TextFormat::simple(font.clone(), color);
    let mut job = egui::text::LayoutJob::default();
    let (mut after, mut all) = (0.0, 0.0);
    for c in value.chars() {
        let own = width(c);
        let side = if c.is_ascii_digit() {
            (cell - own) / 2.0
        } else {
            0.0
        };
        job.append(c.encode_utf8(&mut [0; 4]), after + side, format.clone());
        after = side;
        all += own + side * 2.0;
    }
    (job, all)
}

/// Width of [`figures`].
pub fn figures_width(painter: &Painter, value: &str, font: &FontId) -> f32 {
    figures_job(painter, value, font, Color32::PLACEHOLDER).1
}

/// Draws a clock or a running time, its figures in cells of one width.
pub fn figures(
    painter: &Painter,
    pos: Pos2,
    align: Align2,
    value: &str,
    font: &FontId,
    color: Color32,
) {
    let (job, width) = figures_job(painter, value, font, color);
    let galley = painter.layout_job(job);
    let place = align.anchor_size(pos, vec2(width, galley.size().y));
    painter.galley(place.min, galley, color);
}

/// Draws a bold line, cut to fit `max_w`.
pub fn bold(
    painter: &Painter,
    pos: Pos2,
    align: Align2,
    value: &str,
    size: f32,
    color: Color32,
    max_w: f32,
) {
    let font = bold_font(painter, size);
    let line = fit_in(painter, value, &font, max_w);
    painter.text(pos, align, line, font, color);
}

/// Draws bold text on at most two lines, in the middle of the height of `rect`.
pub fn bold_lines(painter: &Painter, rect: Rect, value: &str, size: f32, color: Color32) {
    let font = bold_font(painter, size);
    let value = drawable(painter, value, &font);
    let mut job = egui::text::LayoutJob::simple(value, font, color, rect.width());
    job.wrap.max_rows = 2;
    let galley = painter.layout_job(job);
    let at = pos2(rect.left(), rect.center().y - galley.size().y / 2.0);
    painter.galley(at, galley, color);
}

/// The end of `value` that is no wider than `max_w`.
pub(crate) fn fit_tail(painter: &Painter, value: &str, size: f32, max_w: f32) -> String {
    let count = value.chars().count().min(MAX_LINE);
    let line = one_line(tail_chars(value, count).chars());
    let tail = |keep: usize| tail_chars(&line, keep);
    tail(most(count, |n| width_of(painter, tail(n), size) <= max_w)).to_owned()
}

/// Longest line that is measured, in characters: names come from a phone or the
/// internet and can have any length.
const MAX_LINE: usize = 300;

/// A line without line breaks and other control characters.
pub(crate) fn one_line(chars: impl Iterator<Item = char>) -> String {
    let clean = |c: char| if c.is_control() { ' ' } else { c };
    chars.take(MAX_LINE).map(clean).collect()
}

/// The largest number up to `count` for which `fits` holds, 0 if there is none.
fn most(count: usize, fits: impl Fn(usize) -> bool) -> usize {
    let (mut low, mut high) = (0, count);
    while low < high {
        let middle = (low + high).div_ceil(2);
        if fits(middle) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    low
}

pub(crate) fn width_of(painter: &Painter, value: &str, size: f32) -> f32 {
    width_in(painter, value, &FontId::proportional(size.max(1.0)))
}

fn width_in(painter: &Painter, value: &str, font: &FontId) -> f32 {
    painter
        .layout_no_wrap(value.to_owned(), font.clone(), Color32::PLACEHOLDER)
        .size()
        .x
}

/// Draws a card (a plain rounded rectangle).
pub fn card(painter: &Painter, rect: Rect, fill: Color32) {
    let radius = (rect.height().min(rect.width()) * 0.2).clamp(4.0, 24.0);
    painter.rect_filled(rect, CornerRadius::same(radius as u8), fill);
}

/// Draws a text field: the text (or the placeholder) with a caret when `caret` is set.
pub fn text_field(
    painter: &Painter,
    rect: Rect,
    value: &str,
    placeholder: &str,
    p: &Palette,
    size: f32,
    caret: bool,
) {
    painter.rect_filled(rect, corner(rect.height()), p.surface);
    let x = rect.left() + rect.height() * 0.3;
    let y = rect.center().y;
    let (shown, color) = if value.is_empty() {
        (placeholder, p.text_dim)
    } else {
        (value, p.text)
    };
    let tail = fit_tail(painter, shown, size, rect.width() - rect.height() * 1.2);
    let drawn = painter.text(
        pos2(x, y),
        Align2::LEFT_CENTER,
        tail,
        FontId::proportional(size),
        color,
    );
    if caret && !value.is_empty() {
        let cx = drawn.right() + 2.0;
        painter.line_segment(
            [pos2(cx, y - size * 0.5), pos2(cx, y + size * 0.5)],
            Stroke::new(2.0, p.accent),
        );
    }
}

/// The last `max` characters of `s` (the end of a long text stays visible).
pub fn tail_chars(s: &str, max: usize) -> &str {
    let count = s.chars().count();
    if count <= max {
        return s;
    }
    let skip = count - max;
    match s.char_indices().nth(skip) {
        Some((idx, _)) => &s[idx..],
        None => "",
    }
}

/// Shortens `s` to `max` characters with an ellipsis.
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let keep: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{keep}…")
}

/// The index range of a scrolled list that shows `capacity` rows of `count`.
pub fn window(offset: usize, count: usize, capacity: usize) -> Range<usize> {
    let start = offset.min(count.saturating_sub(capacity));
    start..(start + capacity).min(count)
}

/// Tap-and-hold keyboard. Edits `text` in place and returns what happened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyboardOutput {
    /// The text changed.
    pub edited: bool,
    /// Go was pressed.
    pub submit: bool,
}

/// Draws the keyboard inside `rect` and processes its presses.
#[allow(clippy::too_many_arguments)]
pub fn keyboard(
    ui: &Ui,
    rect: Rect,
    layout: &Layout,
    p: &Palette,
    kb: &mut Keyboard,
    repeat: &mut KeyRepeat,
    text: &mut String,
    now_ms: u64,
) -> KeyboardOutput {
    let cells: Vec<_> = kb.rows().concat();
    let keys = layout.keyboard_keys(rect, &cells);
    let mut out = KeyboardOutput::default();
    let size = layout.text(crate::sizes::search::LETTER);

    // Keys fire when the finger lifts over the key it went down on, however far it
    // moved inside the key and however long it stayed: in a moving car a press is
    // rarely still enough, or short enough, for a strict click.
    let mut presses = Vec::with_capacity(keys.len());
    for (i, (key, key_rect)) in keys.iter().enumerate() {
        // The gap around a key belongs to it, so no tap falls between two keys.
        let target = key_rect.expand(layout.gap / 2.0);
        let response = hit(ui, target, ("key", i));
        // Lifting it here would type.
        let mut down = response.is_pointer_button_down_on()
            && ui.input(|i| {
                let inside = i.pointer.latest_pos().is_some_and(|at| target.contains(at));
                inside || i.pointer.could_any_button_be_click()
            });
        if *key == Key::Backspace {
            // egui gives a finger that rests for long to nobody; one that slid off
            // the key must not go on deleting.
            let held = down || repeat.held_key() == Some(Key::Backspace);
            down = held
                && ui.input(|i| {
                    i.pointer.primary_down()
                        && i.pointer
                            .latest_pos()
                            .is_some_and(|at| target.expand(layout.tap_slop()).contains(at))
                });
        }
        let usable = *key != Key::Go || kb.ready;
        let down = down && usable;
        let typed = usable && released_on(&response, target);
        presses.push(press_state(ui.ctx(), response.id, down, typed));
        if *key == Key::Backspace {
            if down {
                if repeat.held_key() != Some(Key::Backspace) {
                    repeat.press(Key::Backspace, now_ms);
                    record(kb.press(Key::Backspace, text), &mut out);
                } else if repeat.tick(now_ms) {
                    record(kb.press(Key::Backspace, text), &mut out);
                }
                ui.ctx().request_repaint_after(Duration::from_millis(40));
            } else if repeat.held_key() == Some(Key::Backspace) {
                repeat.release();
            } else if response.clicked() {
                // The whole tap fell between two frames.
                record(kb.press(Key::Backspace, text), &mut out);
            }
        } else if typed {
            record(kb.press(*key, text), &mut out);
        }
    }

    for ((key, key_rect), press) in keys.iter().zip(presses) {
        let label = key.label(kb.layer(), kb.shifted());
        let (look, icon) = match key {
            Key::Go => (Look::Primary, None),
            Key::Backspace => (Look::Ghost, Some(IconKind::Backspace)),
            Key::Shift => (
                if kb.shifted() {
                    Look::Selected
                } else {
                    Look::Ghost
                },
                None,
            ),
            Key::Space | Key::Layer => (Look::Ghost, None),
            Key::Char(_) => (Look::Normal, None),
        };
        let label = match key {
            Key::Backspace => "",
            Key::Go => kb.confirm,
            _ => label.as_str(),
        };
        paint_button(
            ui.painter(),
            *key_rect,
            label,
            icon,
            look,
            p,
            size,
            *key != Key::Go || kb.ready,
            press,
        );
    }
    out
}

/// The keyboard, or the "off while driving" card when the motion gate is closed.
/// Every screen with a keyboard goes through here, so the gate cannot be skipped by
/// one of them. With the gate closed nothing is drawn as input and `text` is
/// untouched.
#[allow(clippy::too_many_arguments)]
pub fn gated_keyboard(
    ui: &Ui,
    rect: Rect,
    layout: &Layout,
    p: &Palette,
    keyboard_allowed: bool,
    kb: &mut Keyboard,
    repeat: &mut KeyRepeat,
    text: &mut String,
    now_ms: u64,
) -> KeyboardOutput {
    if keyboard_allowed {
        return keyboard(ui, rect, layout, p, kb, repeat, text, now_ms);
    }
    let painter = ui.painter();
    card(painter, rect, p.surface);
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        "Keyboard is off while driving",
        FontId::proportional(layout.body_text),
        p.warning,
    );
    KeyboardOutput::default()
}

fn record(outcome: KeyOutcome, out: &mut KeyboardOutput) {
    match outcome {
        KeyOutcome::Edited => out.edited = true,
        KeyOutcome::Submit => out.submit = true,
        KeyOutcome::Layout | KeyOutcome::Nothing => {}
    }
}

/// Splits `s` into lines of at most `width` characters at word boundaries.
pub fn wrap_text(s: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in s.split_whitespace() {
        let word_len = word.chars().count();
        if !line.is_empty() && line.chars().count() + 1 + word_len > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        if word_len > width {
            // A word longer than the line is cut.
            for chunk in word.chars().collect::<Vec<_>>().chunks(width) {
                if !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                }
                lines.push(chunk.iter().collect());
            }
        } else {
            line.push_str(word);
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// The last `count` lines of a text that is wrapped at `width`. Without its beginning
/// it starts with an ellipsis, at a word.
pub fn last_lines(
    painter: &Painter,
    value: &str,
    size: f32,
    width: f32,
    count: usize,
) -> Vec<String> {
    let wrap = |words: String| -> Vec<String> {
        let font = FontId::proportional(size.max(1.0));
        let galley = painter.layout(words, font, Color32::PLACEHOLDER, width.max(1.0));
        let rows = galley.rows.iter();
        rows.map(|row| row.text().trim().to_owned()).collect()
    };
    let words: Vec<&str> = value.split_whitespace().collect();
    let all = wrap(words.join(" "));
    if all.len() <= count {
        return all;
    }
    // What the last lines hold, less a word at a time until the sign fits too.
    let kept: usize = all[all.len() - count..]
        .iter()
        .map(|line| line.split_whitespace().count())
        .sum();
    for keep in (1..=kept.min(words.len())).rev() {
        let lines = wrap(format!("…{}", words[words.len() - keep..].join(" ")));
        if lines.len() <= count {
            return lines;
        }
    }
    all[all.len() - count..].to_vec()
}

/// The first `count` lines of a text that is wrapped at `width`. What is left out ends
/// in an ellipsis.
pub fn first_lines(
    painter: &Painter,
    value: &str,
    size: f32,
    width: f32,
    count: usize,
) -> Vec<String> {
    let font = FontId::proportional(size.max(1.0));
    let words = drawable(painter, value, &font);
    let mut job = egui::text::LayoutJob::simple(words, font, Color32::PLACEHOLDER, width.max(1.0));
    job.wrap.max_rows = count.max(1);
    let galley = painter.layout_job(job);
    let rows = galley.rows.iter();
    rows.map(|row| row.text().trim().to_owned()).collect()
}

/// Draws wrapped text inside `rect`, top-down, at most as many lines as fit.
pub fn paragraph(painter: &Painter, rect: Rect, s: &str, size: f32, color: Color32) {
    let words = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let font = FontId::proportional(size.max(1.0));
    let line_h = size * 1.35;
    let mut job = egui::text::LayoutJob::simple(words, font, color, rect.width().max(1.0));
    job.wrap.max_rows = (rect.height() / line_h).floor().max(1.0) as usize;
    for section in &mut job.sections {
        section.format.line_height = Some(line_h);
    }
    let galley = painter.layout_job(job);
    painter.galley(rect.min, galley, color);
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, PointerButton, RawInput};

    /// Runs one frame of the keyboard with `events` at time `t`.
    fn key_frame(
        ctx: &egui::Context,
        layout: &Layout,
        rect: Rect,
        state: &mut (Keyboard, KeyRepeat, String),
        events: Vec<Event>,
        t: f64,
    ) -> KeyboardOutput {
        let palette = Palette::DARK;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 480.0))),
            time: Some(t),
            events,
            ..RawInput::default()
        };
        let mut out = KeyboardOutput::default();
        let mut full = ctx.run_ui(input, |ui| {
            let (kb, repeat, text) = &mut *state;
            out = keyboard(
                ui,
                rect,
                layout,
                &palette,
                kb,
                repeat,
                text,
                (t * 1000.0) as u64,
            );
        });
        // The font upload is not needed here; it must still be consumed before drop.
        full.textures_delta.clear();
        out
    }

    fn button(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Presses at `down`, moves to `up` and lifts there, one event per frame, with
    /// `hold_s` seconds between press and lift. Returns the text typed.
    fn press_move_release(
        down_at: impl Fn(Rect) -> Pos2,
        up_at: impl Fn(Rect) -> Pos2,
        hold_s: f64,
    ) -> String {
        let ctx = egui::Context::default();
        let layout = Layout::new(800, 480, 0, 12.0, None);
        let rect = layout.search(layout.content_rect()).keyboard;
        let keys = layout.keyboard_keys(rect, &Keyboard::new().rows().concat());
        let key_rect = keys
            .iter()
            .find(|(key, _)| *key == Key::Char('g'))
            .map(|(_, r)| *r)
            .expect("the g key");
        assert!(key_rect.width() > 40.0 && key_rect.height() > 40.0);
        let (down, up) = (down_at(key_rect), up_at(key_rect));
        let mut state = (Keyboard::new(), KeyRepeat::default(), String::new());

        let mut edits = 0;
        let frames: Vec<(Vec<Event>, f64)> = vec![
            (vec![], 0.0),
            (vec![Event::PointerMoved(down)], 0.1),
            (vec![button(down, true)], 0.2),
            (vec![Event::PointerMoved(up)], 0.2 + hold_s / 2.0),
            (vec![], 0.2 + hold_s * 0.75),
            // A touch screen lifts and removes the pointer in the same frame.
            (vec![button(up, false), Event::PointerGone], 0.2 + hold_s),
            (vec![], 0.3 + hold_s),
            (vec![], 0.4 + hold_s),
        ];
        for (events, t) in frames {
            if key_frame(&ctx, &layout, rect, &mut state, events, t).edited {
                edits += 1;
            }
        }
        assert!(edits <= 1, "one press types at most one character");
        state.2
    }

    #[test]
    fn a_key_types_when_the_finger_moves_15_px_inside_it() {
        // egui's own limits here are the defaults (6 px, 0.8 s): the keys must not
        // depend on them.
        let typed = press_move_release(
            |r| r.center() - vec2(8.0, 0.0),
            |r| r.center() + vec2(7.0, 0.0),
            0.2,
        );
        assert_eq!(typed, "g");
    }

    #[test]
    fn a_key_types_on_a_plain_tap_and_on_a_long_press() {
        assert_eq!(press_move_release(|r| r.center(), |r| r.center(), 0.1), "g");
        assert_eq!(
            press_move_release(|r| r.center(), |r| r.center() + vec2(2.0, 1.0), 3.0),
            "g",
            "held well past egui's click time"
        );
    }

    #[test]
    fn a_finger_that_slides_off_the_key_types_nothing() {
        let typed = press_move_release(
            |r| r.center(),
            |r| r.center() + vec2(r.width() * 3.0, 0.0),
            0.2,
        );
        assert_eq!(typed, "");
    }

    #[test]
    fn text_that_is_too_wide_gets_smaller() {
        let ctx = egui::Context::default();
        let mut full = ctx.run_ui(RawInput::default(), |ui| {
            let painter = ui.painter();
            let width = |size| {
                painter
                    .layout_no_wrap("10:12 PM".into(), FontId::proportional(size), Color32::RED)
                    .size()
                    .x
            };
            // The dock clock on the 8 inch panel.
            assert!(width(29.6) > 73.0);
            let size = fit_size(painter, "10:12 PM", 29.6, 73.0);
            assert!(size < 29.6 && width(size) <= 73.0, "{size}");
            assert_eq!(fit_size(painter, "10:12 PM", 29.6, 500.0), 29.6);
            assert_eq!(fit_size(painter, "", 20.0, 0.0), 20.0);
        });
        full.textures_delta.clear();
    }

    #[test]
    fn every_look_is_readable_also_while_pressed() {
        for p in [Palette::DARK, Palette::LIGHT] {
            for look in [
                Look::Normal,
                Look::Primary,
                Look::Selected,
                Look::Danger,
                Look::Ok,
                Look::Ghost,
            ] {
                let (fill, text) = colours(look, &p);
                assert!(theme::contrast(text, fill) >= 4.5, "{look:?}");
                let wash = p.pressed_on(fill);
                let (under, words) = (fill.blend(wash), text.blend(wash));
                assert!(theme::contrast(fill, under) >= theme::PRESS_CONTRAST);
                assert!(theme::contrast(words, under) >= 3.0, "{look:?} pressed");
            }
            assert!(crate::theme::contrast(p.text, p.surface_hi) >= 4.5);
            assert!(crate::theme::contrast(p.text, p.surface.blend(p.pressed)) >= 4.5);
        }
    }

    /// Passes over one button at (100, 100): at each time the events, and what came
    /// of them: the strength of the press, a tap, and the wait for the next picture.
    fn on_a_button(passes: &[(f64, Vec<Event>)]) -> Vec<(f32, bool, Duration)> {
        let ctx = egui::Context::default();
        let rect = Rect::from_center_size(pos2(100.0, 100.0), vec2(120.0, 100.0));
        let warm_up = [(0.0, vec![]), (0.1, vec![]), (0.2, vec![])];
        let mut seen = Vec::new();
        for (t, events) in warm_up.iter().chain(passes) {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 300.0))),
                time: Some(*t),
                events: events.clone(),
                ..RawInput::default()
            };
            let mut now = (0.0, false);
            let mut full = ctx.run_ui(input, |ui| {
                let response = hit(ui, rect, "a button");
                let strength = press(&response).strength();
                assert_eq!(press(&response).strength(), strength, "asked again");
                now = (strength, response.clicked());
            });
            full.textures_delta.clear();
            let wait = full.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            seen.push((now.0, now.1, wait));
        }
        seen.split_off(warm_up.len())
    }

    const ON_IT: Pos2 = pos2(100.0, 100.0);

    fn touch_down() -> Vec<Event> {
        vec![Event::PointerMoved(ON_IT), button(ON_IT, true)]
    }

    fn lift(at: Pos2) -> Vec<Event> {
        vec![button(at, false), Event::PointerGone]
    }

    #[test]
    fn a_tap_within_one_picture_is_shown_for_a_tenth_of_a_second_and_acts_once() {
        let both = [touch_down(), lift(ON_IT)].concat();
        let seen = on_a_button(&[
            (1.0, both),
            (1.05, vec![]),
            (1.09, vec![]),
            (1.16, vec![]),
            (1.24, vec![]),
        ]);
        let strengths: Vec<f32> = seen.iter().map(|s| s.0).collect();
        assert_eq!(strengths[..3], [1.0, 1.0, 1.0]);
        assert!((0.4..0.7).contains(&strengths[3]), "{strengths:?}");
        assert_eq!(strengths[4], 0.0);
        assert_eq!(seen.iter().filter(|s| s.1).count(), 1);
        assert!(seen[0].1, "it acts at once");
    }

    #[test]
    fn a_press_shows_with_the_finger_and_ends_in_time() {
        let seen = on_a_button(&[
            (1.0, touch_down()),
            (1.5, vec![]),
            (1.6, lift(ON_IT)),
            (1.63, vec![]),
            (1.7, vec![]),
            (1.74, vec![]),
            (1.78, vec![]),
            (1.8, vec![]),
        ]);
        let strengths: Vec<f32> = seen.iter().map(|s| s.0).collect();
        assert_eq!(strengths[..3], [1.0, 1.0, 1.0]);
        assert!(strengths[3] < 1.0 && strengths[3] > strengths[4]);
        assert!(strengths[4] > 0.0);
        assert_eq!(strengths[5..], [0.0, 0.0, 0.0]);
        assert_eq!(seen.iter().filter(|s| s.1).count(), 1);
        // It asks for pictures while it fades, and for none 200 ms after the finger.
        assert!(seen[3].2 <= Duration::from_millis(34), "{:?}", seen[3].2);
        assert!(seen[7].2 > Duration::from_secs(1), "{:?}", seen[7].2);
    }

    #[test]
    fn a_finger_that_slides_off_leaves_at_once_and_does_nothing() {
        let away = ON_IT + vec2(150.0, 0.0);
        let seen = on_a_button(&[
            (1.0, touch_down()),
            (1.02, vec![Event::PointerMoved(away)]),
            (1.04, vec![]),
            (1.06, lift(away)),
            (1.08, vec![]),
        ]);
        let strengths: Vec<f32> = seen.iter().map(|s| s.0).collect();
        assert_eq!(strengths, [1.0, 0.0, 0.0, 0.0, 0.0]);
        assert!(!seen.iter().any(|s| s.1));
    }

    #[test]
    fn the_figures_of_a_clock_stand_in_cells_of_one_width() {
        let ctx = egui::Context::default();
        let mut full = ctx.run_ui(RawInput::default(), |ui| {
            let painter = ui.painter();
            let font = bold_font(painter, crate::sizes::bar::CLOCK_TEXT);
            let wide = figures_width(painter, "12:59", &font);
            assert!(wide <= crate::sizes::bar::CLOCK_ROOM, "{wide}");
            // The colon and the middle of each figure stay where they are.
            let places = |value: &str| {
                let (job, width) = figures_job(painter, value, &font, Color32::RED);
                assert!((width - wide).abs() < 0.01, "{value}");
                let galley = painter.layout_job(job);
                assert_eq!(galley.text(), value);
                let glyphs = galley.rows[0].glyphs.iter();
                let middles = glyphs.map(|g| g.pos.x + g.advance_width / 2.0);
                middles.collect::<Vec<f32>>()
            };
            let first = places("00:00");
            for value in ["11:11", "12:59", "20:47"] {
                for (a, b) in places(value).into_iter().zip(&first) {
                    assert!((a - b).abs() <= 1.0, "{value}: {a} {b}");
                }
            }
        });
        full.textures_delta.clear();
    }

    #[test]
    fn a_line_is_cut_where_its_room_ends() {
        let ctx = egui::Context::default();
        let mut full = ctx.run_ui(RawInput::default(), |ui| {
            let painter = ui.painter();
            let long = "W👨\u{200D}👩\u{200D}👧".repeat(2_000);
            for value in [
                "Sam",
                "WWWWWWWWWWWW",
                "iiiiiiiiiiiiiiiiiiiiii",
                long.as_str(),
            ] {
                for room in [0.0, 30.0, 100.0] {
                    let line = fit_text(painter, value, 20.0, room);
                    let end = fit_tail(painter, value, 20.0, room);
                    let width = |s: &str| width_of(painter, s, 20.0);
                    assert!(line == "…" || width(&line) <= room, "{line:?}");
                    assert!(width(&end) <= room, "{end:?}");
                    assert!(value.ends_with(&end));
                }
            }
            assert_eq!(fit_text(painter, "Sam", 20.0, 100.0), "Sam");
            assert_eq!(fit_text(painter, "a\nb", 20.0, 100.0), "a b");
        });
        full.textures_delta.clear();
    }

    #[test]
    fn of_a_long_answer_the_last_lines_are_shown() {
        let ctx = egui::Context::default();
        let mut full = ctx.run_ui(RawInput::default(), |ui| {
            let painter = ui.painter();
            let long = "one two three four five six seven eight nine ten".repeat(30);
            let lines = last_lines(painter, &long, 36.0, 400.0, 2);
            assert_eq!(lines.len(), 2);
            assert!(lines.join(" ").ends_with("eight nine ten"), "{lines:?}");
            assert!(lines[0].starts_with('…'), "{lines:?}");
            for line in &lines {
                assert!(width_of(painter, line, 36.0) <= 401.0, "{line}");
            }
            assert_eq!(last_lines(painter, "Yes", 36.0, 400.0, 2), ["Yes"]);
        });
        full.textures_delta.clear();
    }

    #[test]
    fn window_clamps_to_the_list() {
        assert_eq!(window(0, 10, 4), 0..4);
        assert_eq!(
            window(8, 10, 4),
            6..10,
            "offset is pulled back so the last page is full"
        );
        assert_eq!(window(0, 2, 4), 0..2);
        assert_eq!(window(0, 0, 4), 0..0);
    }

    #[test]
    fn wrapping_respects_width_and_words() {
        assert_eq!(wrap_text("one two three", 7), vec!["one two", "three"]);
        assert_eq!(wrap_text("", 5), Vec::<String>::new());
        assert_eq!(wrap_text("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        for line in wrap_text("the quick brown fox jumps over the lazy dog", 9) {
            assert!(line.chars().count() <= 9, "{line:?}");
        }
    }

    #[test]
    fn truncation_and_tails() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("a very long label", 6), "a ver…");
        assert_eq!(tail_chars("abcdef", 3), "def");
        assert_eq!(tail_chars("ab", 5), "ab");
        assert_eq!(tail_chars("ab", 0), "");
        assert_eq!(tail_chars("héllo", 2), "lo");
    }
}
