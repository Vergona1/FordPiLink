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

use crate::icons::{self, IconKind};
use crate::keyboard::{Key, KeyOutcome, KeyRepeat, Keyboard};
use crate::layout::Layout;
use crate::theme::{CALL, Palette};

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

pub(crate) fn colours(look: Look, p: &Palette) -> (Color32, Color32) {
    match look {
        Look::Normal => (p.surface, p.text),
        Look::Primary => (p.accent, p.on_accent),
        Look::Selected => (p.accent, p.on_accent),
        Look::Danger => (p.danger, Color32::WHITE),
        Look::Ok => (CALL, Color32::WHITE),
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
    pressed: bool,
) {
    let (mut fill, mut fg) = colours(look, p);
    if !enabled {
        // Greyed out whatever its colour was: a pale green still looks like "go".
        (fill, fg) = (p.surface.gamma_multiply(0.6), p.text_dim);
    }
    painter.rect_filled(rect, corner(rect.height()), fill);
    paint_label(painter, rect, label, icon, text_size, fg);
    if pressed && enabled {
        painter.rect_filled(rect, corner(rect.height()), p.pressed);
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
    let response = hit(ui, rect, ("pill", label));
    let painter = ui.painter();
    let (fill, fg) = colours(look, p);
    let fill = if look == Look::Normal {
        p.surface_hi
    } else {
        fill
    };
    let round = CornerRadius::same((rect.height() / 2.0).min(255.0) as u8);
    painter.rect_filled(rect, round, fill);
    paint_label(painter, rect, label, icon, text_size, fg);
    if response.is_pointer_button_down_on() {
        painter.rect_filled(rect, round, p.pressed);
    }
    response.clicked()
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
    let pressed = response.is_pointer_button_down_on();
    paint_button(
        ui.painter(),
        rect,
        label,
        icon,
        look,
        p,
        text_size,
        enabled,
        pressed,
    );
    enabled && response.clicked()
}

/// What a settings row shows at its right end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowEnd<'a> {
    /// A switch, on or off.
    Switch(bool),
    /// The value that holds now.
    Value(&'a str),
}

/// A row of the settings: its name on the left, a switch or a value on the right.
/// The whole row is the target. Returns `true` on the frame it is tapped.
#[allow(clippy::too_many_arguments)]
pub fn setting_row(
    ui: &Ui,
    rect: Rect,
    label: &str,
    end: RowEnd<'_>,
    enabled: bool,
    p: &Palette,
    text_size: f32,
) -> bool {
    let salt = ("setting", label, rect.min.x as i32, rect.min.y as i32);
    let response = hit(ui, rect, salt);
    let pressed = enabled && response.is_pointer_button_down_on();
    let painter = ui.painter();
    painter.rect_filled(rect, corner(rect.height()), p.surface);
    if pressed {
        painter.rect_filled(rect, corner(rect.height()), p.pressed);
    }
    let quiet = if pressed { p.text } else { p.text_dim };
    let inset = rect.height() * 0.3;
    let y = rect.center().y;
    let left = match end {
        RowEnd::Switch(on) => {
            let track = Rect::from_center_size(
                pos2(rect.right() - inset - rect.height() * 0.42, y),
                vec2(rect.height() * 0.84, rect.height() * 0.46),
            );
            let radius = track.height() / 2.0;
            let round = CornerRadius::same(radius as u8);
            let knob = radius * 0.72;
            // On is filled with its knob at the right, off an outline.
            if on {
                painter.rect_filled(track, round, p.accent);
                let at = pos2(track.right() - radius, y);
                painter.circle_filled(at, knob, p.on_accent);
            } else {
                let line = Stroke::new((rect.height() * 0.035).max(2.0), quiet);
                painter.rect_stroke(track, round, line, egui::StrokeKind::Inside);
                painter.circle_filled(pos2(track.left() + radius, y), knob * 0.8, quiet);
            }
            track.left()
        }
        RowEnd::Value(value) => {
            let room = rect.width() * 0.5;
            let shown = fit_text(painter, value, text_size, room);
            let at = pos2(rect.right() - inset, y);
            text(painter, at, Align2::RIGHT_CENTER, &shown, text_size, quiet);
            at.x - width_of(painter, &shown, text_size)
        }
    };
    let at = pos2(rect.left() + inset, y);
    let label = fit_text(painter, label, text_size, left - inset * 0.5 - at.x);
    text(painter, at, Align2::LEFT_CENTER, &label, text_size, p.text);
    enabled && response.clicked()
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
fn fit_tail(painter: &Painter, value: &str, size: f32, max_w: f32) -> String {
    let count = value.chars().count().min(MAX_LINE);
    let line = one_line(tail_chars(value, count).chars());
    let tail = |keep: usize| tail_chars(&line, keep);
    tail(most(count, |n| width_of(painter, tail(n), size) <= max_w)).to_owned()
}

/// Longest line that is measured, in characters: names come from a phone or the
/// internet and can have any length.
const MAX_LINE: usize = 300;

/// A line without line breaks and other control characters.
fn one_line(chars: impl Iterator<Item = char>) -> String {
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

/// Previous / next buttons for a list. Changes `offset` when tapped.
pub fn pager(
    ui: &Ui,
    rect: Rect,
    offset: &mut usize,
    count: usize,
    capacity: usize,
    p: &Palette,
    text_size: f32,
) {
    if count <= capacity {
        return;
    }
    let half = (rect.width() - rect.height() * 0.2) / 2.0;
    let up = Rect::from_min_size(rect.left_top(), vec2(half, rect.height()));
    let down = Rect::from_min_size(
        pos2(up.right() + rect.height() * 0.2, rect.top()),
        vec2(half, rect.height()),
    );
    if button(
        ui,
        up,
        "",
        Some(IconKind::Previous),
        Look::Normal,
        *offset > 0,
        p,
        text_size,
    ) {
        *offset = offset.saturating_sub(capacity);
    }
    let more = *offset + capacity < count;
    if button(
        ui,
        down,
        "",
        Some(IconKind::Next),
        Look::Normal,
        more,
        p,
        text_size,
    ) && more
    {
        *offset += capacity;
    }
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
    let mut pressed_key: Option<Key> = None;
    for (i, (key, key_rect)) in keys.iter().enumerate() {
        // The gap around a key belongs to it, so no tap falls between two keys.
        let target = key_rect.expand(layout.gap / 2.0);
        let response = hit(ui, target, ("key", i));
        let mut down = response.is_pointer_button_down_on();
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
        if down {
            pressed_key = Some(*key);
        }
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
        } else if released_on(&response, target) {
            record(kb.press(*key, text), &mut out);
            pressed_key = Some(*key);
        }
    }

    for (key, key_rect) in &keys {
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
        let label = if *key == Key::Backspace {
            ""
        } else {
            label.as_str()
        };
        let held = repeat.held_key() == Some(*key) || pressed_key == Some(*key);
        paint_button(
            ui.painter(),
            *key_rect,
            label,
            icon,
            look,
            p,
            size,
            true,
            held,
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

/// The last `count` lines of a text that is wrapped at `width`.
pub fn last_lines(
    painter: &Painter,
    value: &str,
    size: f32,
    width: f32,
    count: usize,
) -> Vec<String> {
    let words = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let font = FontId::proportional(size.max(1.0));
    let galley = painter.layout(words, font, Color32::PLACEHOLDER, width.max(1.0));
    let skip = galley.rows.len().saturating_sub(count);
    let rows = galley.rows.iter().skip(skip);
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
                // The buttons of a call are large and white, as people know them.
                let call = matches!(look, Look::Danger | Look::Ok);
                let least = if call { 3.0 } else { 4.5 };
                assert!(crate::theme::contrast(text, fill) >= least, "{look:?}");
            }
            assert!(crate::theme::contrast(p.text, p.surface_hi) >= 4.5);
            assert!(crate::theme::contrast(p.text, p.surface.blend(p.pressed)) >= 4.5);
        }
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
