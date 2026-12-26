//! Things drawn over the screen: the assistant's card, the question about a
//! destination from the phone, the incoming call, the sheet that types into an app,
//! short messages, and the "connecting" cover while the daemon is away.
//!
//! Every overlay first registers a hit rectangle over its whole area, so a tap on
//! it never reaches the screen underneath (which is drawn first and is interactive
//! in the same frame).
//!
//! Over an external app (Waze, Maps, the YouTube window) the assistant shows only
//! in the side bar, so that the app stays visible and takes its touches. A question
//! or a warning may cover a part of it until it is answered or gone.

use egui::{Align2, Color32, CornerRadius, Painter, Rect, Ui, pos2, vec2};

use carlink_core::ipc::CallCommand;
use carlink_core::{AssistantPhase, CallStatus, ShellCommand, ToastLevel};

use crate::app::{ShellApp, UiAction, ringing_call};
use crate::dictation::Target;
use crate::format;
use crate::icons::{self, IconKind};
use crate::layout::Layout;
use crate::motion::{self, CardKey, Edge};
use crate::screen::{Screen, SettingsPage};
use crate::sizes::{self, card, phone};
use crate::theme::Palette;
use crate::ui::search::rows;
use crate::ui::widgets::{self, Look};

/// Most messages drawn at once.
pub const TOASTS_SHOWN: usize = 2;
/// Most lines of a message.
const TOAST_LINES: usize = 2;
/// Most lines of the assistant's card, and of the one over the buttons of a call.
const ASSISTANT_LINES: usize = 3;
const ASSISTANT_LINES_IN_CALL: usize = 2;
/// From one of its lines to the next, in text sizes.
const LINE_HEIGHT: f32 = 1.3;
/// From the left edge of a card to its words.
const CARD_INSET: f32 = 32.0;
/// Edge of the sign of a message that warns.
const TOAST_SIGN: f32 = 52.0;

impl ShellApp {
    /// Draws everything that sits above the current screen (not the cover).
    pub(crate) fn draw_overlays(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let screen = l.screen();
        self.card_rects.clear();
        if self.setup.is_some() {
            // Nothing of the settings may show or take taps around the sheet.
            let area = l.beside_dock();
            let _ = widgets::hit(ui, area, "setup-backdrop");
            ui.painter().rect_filled(area, 0.0, p.background);
            let mark = motion::mark(ui);
            self.draw_setup(ui, l, p, a, now_ms);
            self.motion.enter(ui, mark);
        }
        if self.type_sheet.is_some() {
            self.draw_type_sheet(ui, l, p, screen, now_ms);
        }
        // Nothing moves over a map.
        let still = !self.centre_is_ours();
        let leaving = self.motion.begin_cards(ui);
        let card = self.assistant_card(ui.painter(), l, p);
        if let Some(card) = &card {
            let mark = motion::mark(ui);
            self.draw_assistant(ui, l, p, a, card);
            let key = CardKey::Assistant;
            self.motion.card(ui, key, Edge::Bottom, mark, still);
            self.card_rects.push(card.rect);
        }
        self.card_rects.extend(self.arrival_card(l));
        if self.state.arrival.is_some() {
            let mark = motion::mark(ui);
            self.draw_arrival(ui, l, p, a, now_ms);
            let key = CardKey::Arrival;
            self.motion.card(ui, key, Edge::Top, mark, still);
        }
        if let Some(card) = self.place_card_rect(l) {
            let mark = motion::mark(ui);
            self.draw_place_card(ui, l, p, a, now_ms);
            self.motion.card(ui, CardKey::Place, Edge::Top, mark, still);
            self.card_rects.push(card);
        }
        if let Some(card) = self.call_card(l) {
            let mark = motion::mark(ui);
            self.draw_incoming_call(ui, l, p, a, &card);
            self.motion.card(ui, CardKey::Call, Edge::Top, mark, still);
            self.card_rects.push(card.rect);
        }
        self.draw_toasts(ui, l, p, card.map(|card| card.rect), still);
        self.motion.end_cards(ui, leaving, still);
    }

    /// The cover drawn instead of the whole UI while the daemon is away: our picture
    /// and one calm line, and a second one when it takes long (`slow`).
    pub(crate) fn draw_connecting(&mut self, ui: &Ui, l: &Layout, p: &Palette, slow: bool) {
        let screen = l.screen();
        let painter = ui.painter();
        self.home.wallpaper.paint(painter, screen, p);
        let (words, below) = cover_words(self.state.last_disconnect.as_deref(), slow);
        let room = screen.width() - l.px(120.0);
        let line = |text: &str, down: f32, size: f32, ink: Color32| {
            let text = widgets::fit_text(painter, text, size, room);
            let at = screen.center() + vec2(0.0, l.px(down));
            widgets::text(painter, at, Align2::CENTER_CENTER, &text, size, ink);
        };
        line(words, -28.0, l.text(sizes::HEADING), p.text);
        if let Some(below) = below {
            line(below, 28.0, l.text(sizes::BODY), p.text_dim);
        }
    }

    /// The assistant's card while it is up: the last words, on a few lines.
    pub(crate) fn assistant_card(
        &self,
        painter: &Painter,
        l: &Layout,
        p: &Palette,
    ) -> Option<AssistantCard> {
        if !self.assistant_open || !self.centre_is_ours() {
            return None;
        }
        let size = l.text(card::TEXT);
        let close_w = l.touch(card::CLOSE_HIT);
        let assistant = &self.state.assistant;
        // The newest words: the answer once there is one, else what was heard.
        let (words, colour) = if !assistant.assistant_text.trim().is_empty() {
            (assistant.assistant_text.as_str(), p.text)
        } else if !assistant.user_text.trim().is_empty() {
            (assistant.user_text.as_str(), p.text_dim)
        } else {
            let tool = assistant.active_tool.as_deref().map(tool_words);
            (tool.unwrap_or(phase_text(assistant.phase)), p.text_dim)
        };
        let width = content_right(l) - card_left(l);
        let room = width - l.px(CARD_INSET) - close_w;
        let most = if self.call_on_phone_screen() {
            ASSISTANT_LINES_IN_CALL
        } else {
            ASSISTANT_LINES
        };
        let lines = widgets::last_lines(painter, words, size, room, most);
        let height = (size * LINE_HEIGHT * lines.len() as f32 + l.px(44.0)).max(close_w);
        let mut rect = bottom_card(l, height, 0.0);
        rect.max.x = rect.left() + width;
        Some(AssistantCard {
            rect,
            lines,
            colour,
        })
    }

    /// Draws that card, with a way to close it.
    fn draw_assistant(
        &self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        card: &AssistantCard,
    ) {
        let (painter, rect, lines) = (ui.painter(), card.rect, &card.lines);
        let size = l.text(card::TEXT);
        let (line_h, left) = (size * LINE_HEIGHT, l.px(CARD_INSET));
        let close_w = l.touch(card::CLOSE_HIT);
        let _ = widgets::hit(ui, rect, "assistant-card");
        paint_card(painter, rect, l, p);
        let top = rect.center().y - line_h * (lines.len() as f32 - 1.0) / 2.0;
        for (i, line) in lines.iter().enumerate() {
            let at = pos2(rect.left() + left, top + line_h * i as f32);
            widgets::text(painter, at, Align2::LEFT_CENTER, line, size, card.colour);
        }
        let hit = Rect::from_min_max(
            pos2(rect.right() - close_w, rect.center().y - close_w / 2.0),
            pos2(rect.right(), rect.center().y + close_w / 2.0),
        );
        let response = widgets::hit(ui, hit, "assistant-close");
        let side = l.px(60.0);
        let button = Rect::from_center_size(hit.center(), vec2(side, side));
        painter.circle_filled(button.center(), side / 2.0, p.surface_hi);
        icons::paint(painter, IconKind::Close, button.shrink(side * 0.1), p.text);
        widgets::press(&response).paint(painter, button, side / 2.0, p.pressed);
        if response.clicked() {
            a.push(UiAction::Assistant(false));
        }
    }

    /// A destination the phone sent. Go starts guidance; Not now drops it. The
    /// countdown clears it without an answer (see `ShellApp::pump`).
    fn draw_arrival(&self, ui: &Ui, l: &Layout, p: &Palette, a: &mut Vec<UiAction>, now_ms: u64) {
        let Some(arrival) = &self.state.arrival else {
            return;
        };
        let Some(remaining) = self.state.arrival_remaining_s(now_ms) else {
            return;
        };
        let question = Question::new(l, 2);
        let label = &arrival.destination.label;
        if arrival.again {
            let title = format!("Continue to {label}?");
            question.paint(ui, l, p, &title, "The route of your last drive");
        } else {
            let sender = arrival.destination.sender.as_deref().unwrap_or("phone");
            let below = format!("From {sender} · {remaining} s");
            question.paint(ui, l, p, label, &below);
        }
        let yes = if arrival.again { "Continue" } else { "Go" };
        let no = "Not now";
        let size = l.text(sizes::CONTROL);
        let choices = [(yes, Look::Primary, true), (no, Look::Normal, false)];
        for ((label, look, accept), rect) in choices.into_iter().zip(question.stacked(l)) {
            if widgets::pill(ui, rect, label, None, look, p, size) {
                a.push(UiAction::ResolveArrival { accept });
            }
        }
    }

    /// The incoming-call card. It is drawn over any screen, including an external
    /// app: the window is full size while it rings, and over an external app the
    /// card is all that is painted in the centre, so the map stays visible.
    ///
    /// The same card shows a call that waits while another one is up (`second`).
    /// Decline then rejects only the waiting call.
    fn draw_incoming_call(
        &self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        card: &CallCard,
    ) {
        let Some((caller, second)) = ringing_call(&self.state.call) else {
            return;
        };
        let number = || caller.number.as_deref().map(format::phone_number);
        let who = caller.name.clone().or_else(number);
        card.paint(ui, l, p, who.as_deref().unwrap_or("Unknown caller"), second);
        let (answer, decline) = (card.answer, card.decline);
        let size = l.text(sizes::CONTROL);
        let icon = Some(IconKind::Phone);
        // One answer is enough, however long the phone takes.
        let open = !self.guard.answered(self.motion.now());
        if widgets::pill(ui, answer, "Answer", icon, Look::Ok, p, size) && open {
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::Answer)));
        }
        let icon = Some(IconKind::HangUp);
        if widgets::pill(ui, decline, "Decline", icon, Look::Danger, p, size) && open {
            // HangUp would end the call that is up, not the one that waits.
            let command = if second {
                CallCommand::RejectWaiting
            } else {
                CallCommand::HangUp
            };
            a.push(UiAction::Send(ShellCommand::Call(command)));
        }
    }

    /// The keyboard fallback for Android text fields: a text field, the shared
    /// keyboard, Go (types the text into the focused field) and Close.
    fn draw_type_sheet(&mut self, ui: &mut Ui, l: &Layout, p: &Palette, screen: Rect, now_ms: u64) {
        if !self.state.gates.keyboard_allowed {
            self.close_type_sheet();
            return;
        }
        let Some(mut text) = self.type_sheet.take() else {
            return;
        };
        let area = Rect::from_min_max(
            pos2(screen.left() + l.dock_w + l.gap, screen.top() + l.gap),
            pos2(screen.right() - l.gap, screen.bottom() - l.gap),
        );
        let geometry = l.search(area);
        // A password may begin with a space or hold two in a row.
        self.keyboard.verbatim = self.sheet_field == Some(true);
        let painter = ui.painter().clone();
        let _ = widgets::hit(ui, area, "type-backdrop");
        widgets::card(&painter, area, p.surface);

        let close_w = l.px(170.0).max(l.touch_px * 1.6);
        let mut field = Rect::from_min_max(
            geometry.field.left_top(),
            pos2(
                geometry.field.right() - close_w - l.gap,
                geometry.field.bottom(),
            ),
        );
        // A password is shown as dots and is never dictated.
        let secret = self.sheet_field == Some(true);
        if self.sheet_takes_speech() {
            self.draw_mic(ui, l, p, &mut field, Target::Sheet, &text, now_ms);
        }
        let shown = if secret {
            "*".repeat(text.chars().count())
        } else {
            text.clone()
        };
        let hint = match self.sheet_field {
            Some(true) => "Password",
            _ if self.mic_on(Target::Sheet) => "Listening",
            Some(false) => "Type or speak, then Go",
            None => "Type into the app, then Go",
        };
        self.keyboard.confirm = "Go";
        let size = l.text(sizes::CONTROL);
        widgets::text_field(&painter, field, &shown, hint, p, size, true);
        let close = Rect::from_min_max(
            pos2(geometry.field.right() - close_w, geometry.field.top()),
            geometry.field.right_bottom(),
        );
        let closed = widgets::button(ui, close, "Close", None, Look::Ghost, true, p, size);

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
        self.keyboard.verbatim = false;
        if closed {
            self.close_type_sheet();
            return;
        }
        self.type_sheet = Some(text);
        if out.submit {
            self.go_type_sheet();
        }
    }

    /// Sends the sheet's text to the daemon for typing, then clears the field. The
    /// text is never logged.
    pub(crate) fn go_type_sheet(&mut self) {
        let typed = match self.type_sheet.as_mut() {
            Some(text) => std::mem::take(text),
            None => return,
        };
        if typed.trim().is_empty() {
            if let Some(text) = self.type_sheet.as_mut() {
                *text = typed;
            }
            return;
        }
        self.send(ShellCommand::TypeText { text: typed });
        // The page shows the answer. `seen_field` stays until the page has let go
        // of its field, so the sheet does not open again by itself.
        if self.sheet_field.take().is_some() {
            self.type_sheet = None;
        }
    }

    /// Short messages: the newest two, newest lowest, above the assistant's card
    /// and away from the keyboard. A tap dismisses one. The phone screen with a call
    /// has its buttons there: one message then, and above it all when the assistant
    /// has the lower edge.
    fn draw_toasts(&mut self, ui: &Ui, l: &Layout, p: &Palette, card: Option<Rect>, still: bool) {
        let painter = ui.painter();
        // Over an app only what must be seen.
        let news = self.centre_is_ours();
        let count = self.state.toasts.len();
        let call = self.call_on_phone_screen();
        let above = self.keyboard_shown() || (call && card.is_some());
        let most = if call { 1 } else { TOASTS_SHOWN };
        let mut place = Toasts::new(l, card, above, self.question_height(l));
        // Over an app they stay small, for the map.
        let right = if news {
            content_right(l)
        } else {
            card_left(l) + card_width(l)
        };
        let edge = if above { Edge::Top } else { Edge::Bottom };
        let mut dismissed = None;
        let toasts = &self.state.toasts;
        for (index, toast) in toasts
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, toast)| news || toast.level != ToastLevel::Info)
            .take(most)
        {
            let sign = match toast.level {
                ToastLevel::Info => None,
                ToastLevel::Warning => Some(p.warning),
                ToastLevel::Error => Some(p.danger),
            };
            let side = l.px(TOAST_SIGN);
            let sign_left = card_left(l) + l.px(CARD_INSET);
            let left = sign_left + sign.map_or(0.0, |_| side + l.px(16.0));
            let size = l.text(card::TEXT);
            let room = right - l.px(28.0) - left;
            let lines = widgets::first_lines(painter, &toast.text, size, room, TOAST_LINES);
            let rect = place.next(l, right, lines.len());
            self.card_rects.push(rect);
            let mark = motion::mark(ui);
            // The id counts from the oldest toast, so it stays with its toast when a
            // newer one arrives.
            if widgets::hit(ui, rect, ("toast", count - index, toast.at_ms)).clicked() {
                dismissed = Some(index);
            }
            paint_card(painter, rect, l, p);
            if let Some(colour) = sign {
                let at = pos2(sign_left + side / 2.0, rect.center().y);
                let sign = Rect::from_center_size(at, vec2(side, side));
                icons::paint(painter, IconKind::Warning, sign, colour);
            }
            let line_h = size * LINE_HEIGHT;
            let top = rect.center().y - line_h * (lines.len() as f32 - 1.0) / 2.0;
            for (i, line) in lines.iter().enumerate() {
                let at = pos2(left, top + line_h * i as f32);
                widgets::text(painter, at, Align2::LEFT_CENTER, line, size, p.text);
            }
            let peers = toasts.iter().take(index);
            let same = peers.filter(|t| t.at_ms == toast.at_ms).count();
            let key = CardKey::Toast(toast.at_ms, same);
            self.motion.card(ui, key, edge, mark, still);
        }
        if let Some(index) = dismissed {
            self.state.dismiss_toast(index);
        }
    }

    /// A keyboard takes the lower part of the screen.
    fn keyboard_shown(&self) -> bool {
        self.type_sheet.is_some()
            || (self.centre_is_ours()
                && match self.stack.current() {
                    Screen::Search | Screen::Video => true,
                    Screen::NowPlaying => self.music.typing(),
                    Screen::Phone => self.contact_filter_open,
                    Screen::Wifi => self.wifi.typing(),
                    Screen::Settings => self.stack.page() == SettingsPage::PlaceName,
                    _ => false,
                })
    }

    /// The phone screen is what the driver sees, with nothing in its place.
    pub(crate) fn phone_screen_visible(&self) -> bool {
        self.stack.current() == Screen::Phone
            && self.centre_is_ours()
            && self.opening.is_none()
            && !self.state.video_gate_closed()
    }

    /// The phone screen shows the buttons of a call.
    fn call_on_phone_screen(&self) -> bool {
        self.phone_screen_visible()
            && !self.contact_filter_open
            && !self.adding_call
            && self.state.call.status != CallStatus::Idle
    }

    /// The card of the call that rings. The phone screen answers a first call itself.
    pub(crate) fn call_card(&self, l: &Layout) -> Option<CallCard> {
        let (_, second) = ringing_call(&self.state.call)?;
        let phone = self.phone_screen_visible() && !self.contact_filter_open;
        (second || !phone).then(|| CallCard::new(l, self.centre_is_ours(), second))
    }

    /// The card that asks about a destination.
    pub(crate) fn arrival_card(&self, l: &Layout) -> Option<Rect> {
        self.state.arrival.as_ref()?;
        Some(Question::new(l, 2).rect)
    }

    /// Height of the question on the screen, 0 without one.
    fn question_height(&self, l: &Layout) -> f32 {
        let call = self.call_card(l).map(|card| card.rect);
        let card = call.or_else(|| self.arrival_card(l));
        let card = card.or_else(|| self.place_card_rect(l));
        card.map_or(0.0, |card| card.height())
    }
}

/// Right end of what our screens show.
fn content_right(l: &Layout) -> f32 {
    l.screen().right() - l.px(sizes::frame::RIGHT)
}

fn card_left(l: &Layout) -> f32 {
    l.origin.x + l.dock_w + l.px(card::LEFT - sizes::bar::WIDTH)
}

fn card_width(l: &Layout) -> f32 {
    let room = l.screen().right() - card_left(l) - l.px(12.0);
    l.px(card::WIDTH).min(room)
}

/// A card at the bottom, `up` px above its usual place.
fn bottom_card(l: &Layout, height: f32, up: f32) -> Rect {
    let bottom = l.screen().bottom() - l.px(card::BOTTOM) - up;
    Rect::from_min_size(
        pos2(card_left(l), bottom - height),
        vec2(card_width(l), height),
    )
}

fn paint_card(painter: &Painter, rect: Rect, l: &Layout, p: &Palette) {
    let radius = CornerRadius::same(l.px(card::RADIUS) as u8);
    painter.rect_filled(rect, radius, p.surface);
    // An edge, because it may lie on a map of the same colour.
    let line = egui::Stroke::new(1.0, p.surface_hi);
    painter.rect_stroke(rect, radius, line, egui::StrokeKind::Inside);
}

/// The assistant's card: its place and the words on it.
pub(crate) struct AssistantCard {
    pub rect: Rect,
    lines: Vec<String>,
    colour: Color32,
}

/// The card of a call that rings.
pub(crate) struct CallCard {
    pub rect: Rect,
    pub answer: Rect,
    pub decline: Rect,
    /// The words and the buttons stand beside each other.
    flat: bool,
}

impl CallCard {
    /// `ours` for one of our own screens below it: the card is as wide as the content
    /// there. Over a map it is small, with the buttons below the words. The card of a
    /// `second` call has room for a line more.
    fn new(l: &Layout, ours: bool, second: bool) -> Self {
        let place = card::CALL;
        let flat = ours && l.width >= l.px(sizes::SMALL_WIDTH) - 1.0;
        if !flat {
            let question = Question::new(l, 1);
            let (decline, answer) = question.beside(l);
            return Self {
                rect: question.rect,
                answer,
                decline,
                flat,
            };
        }
        let height = if second {
            card::CALL_HIGH
        } else {
            place.height()
        };
        let top = l.screen().top() + l.px(place.top());
        let rect = Rect::from_min_max(
            pos2(card_left(l), top),
            pos2(content_right(l), top + l.px(height)),
        );
        let size = vec2(l.px(card::CALL_BUTTON.x), l.touch(card::CALL_BUTTON.y));
        let edge = l.px(place.right() - card::CALL_BUTTONS_RIGHT);
        let last = pos2(rect.right() - edge - size.x / 2.0, rect.center().y);
        // Red at the left, as on the phone screen.
        let answer = Rect::from_center_size(last, size);
        let decline = answer.translate(vec2(-size.x - l.px(sizes::TOUCH_GAP), 0.0));
        Self {
            rect,
            answer,
            decline,
            flat,
        }
    }

    /// The card with who calls. A long name takes the place of what goes without
    /// saying; what Answer does to a first call is always there.
    fn paint(&self, ui: &Ui, l: &Layout, p: &Palette, who: &str, second: bool) {
        let below = if second {
            "Answer holds the first call"
        } else {
            "Incoming call"
        };
        if !self.flat {
            return Question::new(l, 1).paint(ui, l, p, who, below);
        }
        let _ = widgets::hit(ui, self.rect, "question");
        let painter = ui.painter();
        paint_card(painter, self.rect, l, p);
        let left = self.rect.left() + l.px(card::CALL_NAME_X - card::CALL.left());
        let room = self.decline.left() - l.px(CARD_INSET) - left;
        let middle = self.rect.center().y;
        let at = |y: f32| pos2(left, middle + l.px(y));
        let side = Align2::LEFT_CENTER;
        let who = widgets::one_line(who.chars());
        let (hero, two) = (l.text(sizes::HERO), l.text(card::CALL_NAME_TWO_LINES));
        let fits = |line: &str, size: f32| widgets::width_bold(painter, line, size) <= room;
        let mut below_y = Some(40.0);
        if fits(&who, hero) {
            widgets::bold(painter, at(-22.0), side, &who, hero, p.text, room);
        } else {
            let (first, rest) = rows::split_line(&who, |line| fits(line, two));
            let up = if second { 20.0 } else { 0.0 };
            let ys = if rest.is_empty() {
                [-22.0, 0.0]
            } else {
                below_y = second.then_some(64.0);
                [-27.0 - up, 27.0 - up]
            };
            for (line, y) in [first, rest].into_iter().zip(ys) {
                if line.is_empty() {
                    continue;
                }
                widgets::bold(painter, at(y), side, line, two, p.text, room);
            }
        }
        if let Some(y) = below_y {
            let size = l.text(sizes::SMALL_TEXT);
            let below = widgets::fit_text(painter, below, size, room);
            widgets::text(painter, at(y), side, &below, size, p.text_dim);
        }
    }
}

/// The place of a card with buttons at the top: a call over a map or an arrival.
pub(super) struct Question {
    pub(super) rect: Rect,
    /// Where the buttons begin.
    buttons_top: f32,
}

impl Question {
    /// `rows` is how many buttons stand below each other.
    pub(super) fn new(l: &Layout, rows: usize) -> Self {
        let top = l.origin.y + l.px(card::QUESTION_TOP);
        let buttons_top = top + l.px(138.0);
        let row = if rows > 1 {
            l.touch(card::BUTTON_HEIGHT)
        } else {
            l.touch(phone::ANSWER.y)
        };
        let gap = l.px(16.0);
        let height = buttons_top - top + (row + gap) * rows as f32 + gap * 0.5;
        Self {
            rect: Rect::from_min_size(pos2(card_left(l), top), vec2(card_width(l), height)),
            buttons_top,
        }
    }

    /// The card with its two lines of text.
    pub(super) fn paint(&self, ui: &Ui, l: &Layout, p: &Palette, title: &str, below: &str) {
        let _ = widgets::hit(ui, self.rect, "question");
        let painter = ui.painter();
        paint_card(painter, self.rect, l, p);
        let left = self.rect.left() + l.px(32.0);
        let room = self.rect.width() - l.px(64.0);
        let at = |y: f32| pos2(left, self.rect.top() + l.px(y));
        let size = l.text(sizes::HEADING);
        let side = Align2::LEFT_CENTER;
        widgets::bold(painter, at(48.0), side, title, size, p.text, room);
        let size = l.text(sizes::SMALL_TEXT);
        let below = widgets::fit_text(painter, below, size, room);
        widgets::text(painter, at(100.0), side, &below, size, p.text_dim);
    }

    /// Two buttons over the whole width, below each other.
    pub(super) fn stacked(&self, l: &Layout) -> [Rect; 2] {
        let gap = l.px(16.0);
        let size = vec2(self.rect.width() - gap * 2.0, l.touch(card::BUTTON_HEIGHT));
        let first = Rect::from_min_size(pos2(self.rect.left() + gap, self.buttons_top), size);
        [first, first.translate(vec2(0.0, size.y + gap))]
    }

    /// Two buttons beside each other.
    fn beside(&self, l: &Layout) -> (Rect, Rect) {
        let gap = l.px(24.0);
        let width = l
            .px(phone::ANSWER.x)
            .min((self.rect.width() - gap * 3.0) / 2.0);
        let size = vec2(width, l.touch(phone::ANSWER.y));
        let edge = (self.rect.width() - width * 2.0) / 3.0;
        let left = Rect::from_min_size(pos2(self.rect.left() + edge, self.buttons_top), size);
        (left, left.translate(vec2(width + edge, 0.0)))
    }
}

/// Where the next message goes.
struct Toasts {
    next: f32,
    /// 1 when they stack downwards, -1 upwards.
    way: f32,
}

impl Toasts {
    /// From the top edge down when the lower part is `taken`, by a keyboard or the
    /// buttons of a call.
    fn new(l: &Layout, card: Option<Rect>, taken: bool, question: f32) -> Self {
        let gap = l.px(12.0);
        if taken {
            let below = if question > 0.0 { question + gap } else { 0.0 };
            let next = l.origin.y + l.px(card::QUESTION_TOP) + below;
            Self { next, way: 1.0 }
        } else {
            let bottom = l.screen().bottom() - l.px(card::BOTTOM);
            let next = card.map_or(bottom, |card| card.top() - gap);
            Self { next, way: -1.0 }
        }
    }

    /// The place of a message of so many lines, up to `right`.
    fn next(&mut self, l: &Layout, right: f32, lines: usize) -> Rect {
        let words = l.text(card::TEXT) * LINE_HEIGHT * lines as f32 + l.px(36.0);
        let height = l.touch(sizes::MIN_TOUCH).max(words);
        let top = if self.way > 0.0 {
            self.next
        } else {
            self.next - height
        };
        self.next += self.way * (height + l.px(12.0));
        Rect::from_min_max(pos2(card_left(l), top), pos2(right, top + height))
    }
}

/// What the assistant is doing, in words, for the name of a tool.
fn tool_words(tool: &str) -> &'static str {
    match tool {
        "find_fuel" => "Finding fuel nearby",
        "search_places" | "navigate" => "Finding the place",
        t if t.starts_with("spotify") => "Working on the music",
        t if t.starts_with("youtube") => "Working on the video",
        t if t.starts_with("phone") => "Working on the call",
        _ => "Working on it",
    }
}

/// The words for an assistant phase.
fn phase_text(phase: AssistantPhase) -> &'static str {
    match phase {
        AssistantPhase::Idle => "Tap the clock and speak",
        AssistantPhase::Opening => "Connecting",
        AssistantPhase::Listening => "Listening",
        AssistantPhase::Thinking => "Thinking",
        AssistantPhase::Speaking => "Speaking",
        AssistantPhase::Error => "That did not work. Try again.",
    }
}

/// A turn is under way (there is something to stop).
pub(crate) fn assistant_active(phase: AssistantPhase) -> bool {
    !matches!(phase, AssistantPhase::Idle | AssistantPhase::Error)
}

/// The words of the cover. Why the link to the daemon went down is in the log; only
/// two versions that cannot talk to each other need the owner.
fn cover_words(last_disconnect: Option<&str>, slow: bool) -> (&'static str, Option<&'static str>) {
    if last_disconnect.is_some_and(|reason| reason.contains("protocol")) {
        return (
            "The car software is only half updated",
            Some("Restart the Pi"),
        );
    }
    ("Starting up", slow.then_some("This can take a minute"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::testing::{demo, demo_sized, tap};
    use carlink_core::{CallState, WaitingCall};

    #[test]
    fn decline_rejects_the_call_that_rings_not_the_one_that_is_up() {
        let waiting = Some(WaitingCall {
            number: Some("2".into()),
            ..WaitingCall::default()
        });
        for (status, waiting, expected) in [
            (CallStatus::Incoming, None, CallCommand::HangUp),
            (CallStatus::Active, waiting, CallCommand::RejectWaiting),
        ] {
            let mut app = demo();
            app.state.call = CallState {
                status,
                waiting,
                ..CallState::default()
            };
            let l = app.layout(800, 480);
            let palette = app.palette();
            let card = app.call_card(&l).expect("a card");
            let (answer, decline) = (card.answer, card.decline);
            for (rect, command) in [(answer, CallCommand::Answer), (decline, expected)] {
                let actions = tap(&l, rect.center(), |ui, a| {
                    app.draw_overlays(ui, &l, &palette, a, 0)
                });
                assert_eq!(actions, [UiAction::Send(ShellCommand::Call(command))]);
            }
        }
    }

    #[test]
    fn the_phone_screen_answers_a_first_call_itself() {
        let mut app = demo();
        let l = app.layout(1334, 882);
        app.state.call.status = CallStatus::Incoming;
        assert!(app.call_card(&l).is_some());
        app.open(Screen::Phone);
        assert!(app.call_card(&l).is_none());
        // The keyboard hides its buttons, and so does an app.
        app.contact_filter_open = true;
        assert!(app.call_card(&l).is_some());
        app.contact_filter_open = false;
        app.state.foreground = Some(carlink_core::AppId::Waze);
        assert!(app.call_card(&l).is_some());
        // And so does the notice in place of a video while the car moves.
        app.state.foreground = Some(carlink_core::AppId::YouTube);
        app.state.gates.video_allowed = false;
        assert!(app.centre_is_ours() && app.call_card(&l).is_some());
        // A second call has no other place.
        app.state.foreground = None;
        app.state.call.status = CallStatus::Active;
        app.state.call.waiting = Some(WaitingCall::default());
        assert!(app.call_card(&l).is_some());
    }

    #[test]
    fn a_tap_on_an_overlay_never_reaches_the_icons_below() {
        /// Puts something over the launcher and says where to tap it.
        type Cover = fn(&mut ShellApp, &Layout) -> egui::Pos2;
        let icon: Cover = |_, l| l.home().icon_rect(1).center();
        let answer: Cover = |app, l| {
            app.state.call.status = CallStatus::Incoming;
            app.call_card(l).expect("a card").answer.center()
        };
        let decline: Cover = |app, l| {
            app.state.call.status = CallStatus::Incoming;
            app.call_card(l).expect("a card").decline.center()
        };
        let assistant: Cover = |app, l| {
            app.assistant_open = true;
            bottom_card(l, 80.0, 0.0).left_center() + vec2(30.0, 0.0)
        };
        let toast: Cover = |app, l| {
            app.state.push_toast(ToastLevel::Info, "x".into(), 0);
            let right = content_right(l);
            Toasts::new(l, None, false, 0.0).next(l, right, 1).center()
        };
        let arrival: Cover = |app, l| {
            app.state.arrival = Some(crate::state::Arrival {
                destination: carlink_core::Destination::from_query(
                    "coffee",
                    carlink_core::DestinationSource::Shortcut,
                ),
                timeout_s: 20,
                at_ms: 0,
                again: false,
            });
            Question::new(l, 2).rect.center()
        };
        let opening: Cover = |app, l| {
            let waze = carlink_core::AppId::Waze;
            let opening = crate::ui::opening::Opening::new(waze, 0, Screen::Home, &app.state);
            app.opening = Some(opening);
            l.home().icon_rect(1).center()
        };
        for (w, h) in [(1334, 882), (1920, 882), (1920, 720), (800, 480)] {
            for (name, cover, opens) in [
                ("nothing", icon, true),
                ("answer", answer, false),
                ("decline", decline, false),
                ("assistant", assistant, false),
                ("toast", toast, false),
                ("arrival", arrival, false),
                ("opening", opening, false),
            ] {
                let mut app = demo();
                let l = app.layout(w, h);
                let palette = app.palette();
                let at = cover(&mut app, &l);
                assert!(l.beside_dock().contains(at), "{name} {w}x{h}");
                let actions = tap(&l, at, |ui, a| {
                    app.draw_screen(ui, &l, &palette, a, 0);
                    app.draw_opening(ui, &l, a, 0);
                    app.draw_overlays(ui, &l, &palette, a, 0);
                });
                let opened = actions.iter().any(|a| matches!(a, UiAction::OpenApp(_)));
                assert_eq!(opened, opens, "{name} {w}x{h}: {actions:?}");
            }
        }
    }

    #[test]
    fn messages_stay_off_the_keyboard_the_questions_and_each_other() {
        for (w, h) in [(1334, 882), (1920, 882), (1920, 720), (800, 480)] {
            let l = Layout::new(w, h, 0, 12.0, None);
            let keyboard = l.search(l.content_rect()).keyboard;
            let card = bottom_card(&l, l.px(140.0), 0.0);
            for (card, typing, question) in [
                (None, true, 0.0),
                (Some(card), false, 0.0),
                (None, false, Question::new(&l, 2).rect.height()),
            ] {
                let mut place = Toasts::new(&l, card, typing, question);
                let mut others: Vec<Rect> = card.into_iter().collect();
                if question > 0.0 {
                    others.push(Question::new(&l, 2).rect);
                }
                for slot in 0..TOASTS_SHOWN {
                    let rect = place.next(&l, content_right(&l), TOAST_LINES);
                    assert!(l.beside_dock().contains_rect(rect), "{w}x{h} {slot}");
                    if typing && slot == 0 {
                        assert!(rect.bottom() < keyboard.top());
                    }
                    if slot == 0 {
                        let free = |other: &Rect| !other.intersects(rect);
                        assert!(others.iter().all(free), "{w}x{h}: {rect:?} {others:?}");
                    }
                    others.push(rect);
                }
            }
        }
    }

    #[test]
    fn the_cards_have_the_place_and_size_of_the_design() {
        for w in [1334, 1920] {
            let l = Layout::new(w, 882, 0, 12.0, None);
            let bottom = bottom_card(&l, 140.0, 0.0);
            assert_eq!((bottom.left(), bottom.width()), (168.0, 620.0));
            assert_eq!(bottom.bottom(), 882.0 - 24.0);
            for rows in [1, 2] {
                let question = Question::new(&l, rows);
                assert_eq!(question.rect.min, pos2(168.0, 16.0));
                let (decline, answer) = question.beside(&l);
                assert_eq!(answer.size(), phone::ANSWER);
                assert!(decline.right() < answer.left());
                let [go, dismiss] = question.stacked(&l);
                assert_eq!(go.height(), sizes::MIN_TOUCH);
                assert!(go.bottom() < dismiss.top());
                let last = if rows == 1 { answer } else { dismiss };
                assert!(question.rect.contains_rect(last), "{rows}");
            }
        }
    }

    #[test]
    fn nothing_covers_the_buttons_of_a_call_on_the_phone_screen() {
        for (w, h) in [(1334, 882), (1920, 882)] {
            for (assistant, news) in [(true, 3), (false, 3), (true, 0)] {
                let mut app = demo_sized(&format!("{w}x{h}"));
                app.open(Screen::Phone);
                app.state.call.status = CallStatus::Incoming;
                app.assistant_open = assistant;
                app.state.assistant.assistant_text = "Lakeside Park is close. ".repeat(30);
                for n in 0..news {
                    app.state
                        .push_toast(ToastLevel::Error, format!("News {n}"), 0);
                }
                let l = app.layout(w, h);
                let palette = app.palette();
                let draw = |app: &mut ShellApp, at| {
                    crate::ui::testing::take_targets();
                    tap(&l, at, |ui, a| {
                        app.draw_screen(ui, &l, &palette, a, 0);
                        app.draw_overlays(ui, &l, &palette, a, 0);
                    })
                };
                draw(&mut app, pos2(-9.0, -9.0));
                let targets = crate::ui::testing::take_targets();
                for (name, command) in [
                    ("Answer", CallCommand::Answer),
                    ("Decline", CallCommand::HangUp),
                ] {
                    let found = targets.iter().find(|(_, what)| what.contains(name));
                    let button = found.expect("a button").0;
                    for at in [button.center(), button.center_bottom() - vec2(0.0, 4.0)] {
                        let actions = draw(&mut app, at);
                        let want = UiAction::Send(ShellCommand::Call(command.clone()));
                        assert_eq!(actions, [want], "{w} {name} {assistant} {news}");
                    }
                }
            }
        }
    }

    /// The words of the call card with this caller, with their sizes.
    fn call_words(w: u32, who: &str, second: bool) -> Vec<String> {
        let mut app = demo_sized(&format!("{w}x882"));
        let caller = Some(who.to_owned());
        if second {
            app.state.call.status = CallStatus::Active;
            app.state.call.waiting = Some(WaitingCall {
                name: caller,
                ..WaitingCall::default()
            });
        } else {
            app.state.call.status = CallStatus::Incoming;
            app.state.call.name = caller;
        }
        let l = app.layout(w, 882);
        let card = app.call_card(&l).expect("a card");
        let ctx = egui::Context::default();
        let palette = app.palette();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            app.draw_overlays(ui, &l, &palette, &mut Vec::new(), 0);
        });
        out.textures_delta.clear();
        let mut words = Vec::new();
        for shape in &out.shapes {
            if let egui::Shape::Text(text) = &shape.shape {
                let place = text.visual_bounding_rect();
                assert!(card.rect.contains_rect(place), "{:?}", text.galley.text());
                words.push(text.galley.text().to_owned());
            }
        }
        words
    }

    #[test]
    fn a_long_name_of_a_caller_keeps_its_surname() {
        let long = "Dr. Bartholomew Featherstonehaugh";
        for w in [1334, 1920] {
            for second in [false, true] {
                let hint = "Answer holds the first call".to_owned();
                let words = call_words(w, "Alex Demo", second);
                assert!(words.contains(&"Alex Demo".to_owned()), "{words:?}");
                assert_eq!(words.contains(&hint), second);
                let words = call_words(w, long, second);
                let whole = words.join(" ");
                assert!(whole.contains(long), "{w}: {words:?}");
                assert_eq!(words.contains(&hint), second, "{words:?}");
            }
        }
        let words = call_words(1334, long, false);
        assert!(!words.contains(&"Incoming call".to_owned()), "{words:?}");
    }

    #[test]
    fn a_long_answer_begins_with_an_ellipsis_on_three_lines() {
        for w in [1334, 1920] {
            let mut app = demo_sized(&format!("{w}x882"));
            app.assistant_open = true;
            app.state.assistant.assistant_text = "Lakeside Park is close. ".repeat(40);
            let l = app.layout(w, 882);
            let palette = app.palette();
            let ctx = egui::Context::default();
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                let card = app.assistant_card(ui.painter(), &l, &palette);
                let card = card.expect("a card");
                assert_eq!(card.rect.right(), w as f32 - sizes::frame::RIGHT);
                assert_eq!(card.lines.len(), 3);
                let first = card.lines[0].strip_prefix('…').expect("an ellipsis");
                let word = first.split_whitespace().next().unwrap_or_default();
                assert!(
                    ["Lakeside", "Park", "is", "close."].contains(&word),
                    "{first}"
                );
            });
            out.textures_delta.clear();
        }
    }

    #[test]
    fn a_call_over_our_screens_is_as_wide_as_they_are() {
        let l = Layout::new(1334, 882, 0, 12.0, None);
        let card = CallCard::new(&l, true, false);
        let near = |a: Rect, b: Rect| a.min.distance(b.min) < 0.1 && a.max.distance(b.max) < 0.1;
        assert!(near(card.rect, card::CALL), "{:?}", card.rect);
        for button in [card.answer, card.decline] {
            assert_eq!(button.size(), card::CALL_BUTTON);
            assert!(card.rect.contains_rect(button));
        }
        assert_eq!(card.answer.left() - card.decline.right(), sizes::TOUCH_GAP);
        assert_eq!(card.answer.right(), card::CALL_BUTTONS_RIGHT);
        let wide = Layout::new(1920, 882, 0, 12.0, None);
        let high = CallCard::new(&wide, true, true);
        assert_eq!((high.rect.left(), high.rect.right()), (168.0, 1888.0));
        assert!((high.rect.height() - card::CALL_HIGH).abs() < 0.1);
        // Over a map it stays small.
        for l in [&l, &wide] {
            let card = CallCard::new(l, false, false);
            assert_eq!(card.rect.width(), card::WIDTH);
            assert!(card.answer.top() > card.rect.top() + 100.0);
        }
    }

    #[test]
    fn the_cover_is_calm_and_says_only_what_the_owner_can_help() {
        let starting = |below| ("Starting up", below);
        assert_eq!(cover_words(None, false), starting(None));
        let slow = starting(Some("This can take a minute"));
        assert_eq!(cover_words(Some("closed by daemon"), true), slow);
        let update = cover_words(Some("carlinkd speaks protocol 9, shell speaks 1"), false);
        assert_eq!(update.1, Some("Restart the Pi"));
        // What the daemon last said about the car is never on it.
        let mut app = demo_sized("1334x882");
        app.state.link.detail = Some("usb.power.supply".into());
        let l = app.layout(1334, 882);
        let palette = app.palette();
        let words = words_of(|ui| app.draw_connecting(ui, &l, &palette, true));
        assert_eq!(words, ["Starting up", "This can take a minute"]);
    }

    /// The words that `draw` puts on the screen.
    fn words_of(mut draw: impl FnMut(&mut Ui)) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| draw(ui));
        out.textures_delta.clear();
        let words = out.shapes.iter().filter_map(|s| match &s.shape {
            egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
            _ => None,
        });
        words.collect()
    }

    fn message(w: u32, over_app: bool, level: ToastLevel, text: &str) -> String {
        let mut app = demo_sized(&format!("{w}x882"));
        if over_app {
            app.state.foreground = Some(carlink_core::AppId::Waze);
        }
        app.state.push_toast(level, text.to_owned(), 0);
        let l = app.layout(w, 882);
        let palette = app.palette();
        words_of(|ui| app.draw_toasts(ui, &l, &palette, None, true)).join(" ")
    }

    #[test]
    fn every_message_of_the_daemon_is_there_as_a_whole() {
        // Those that may lie over an app have the least room.
        let over_an_app = [
            "Apps can't start. Tap one to try again",
            "Waze is getting ready. It opens by itself",
            "No route in Google Maps. Choose a destination",
            "The route has ended. Choose a destination",
            "Google Maps did not take the destination",
            "Waze may ask about the new route",
            "The call is still in the car. Move it on the phone",
            "The car took the call audio",
            "No call sound here. Tap Sound to phone",
            "The sound of the call is not coming through here",
            "Your iPhone refuses calls here. See Settings, iPhone",
            crate::ui::guard::LOST_NOTE,
            "Car power dropped. Reconnecting",
            "Spotify sign-in could not be saved",
            "Spotify needs Premium. The sign-in was not kept",
            "Spotify is not signed in: open Settings",
            "Too little power. Use a stronger 5 V supply",
            "Pair Demo iPhone again in Settings",
            "Memory card almost full. Remove downloads",
            "The call came first. Ask again for the rest",
            "Could not open the app. It is still getting ready",
            "Could not start the navigation. Try again",
            "Could not type the text. Tap a text field first",
            "Could not change the size. Try again soon",
            "No internet for music. Tap play on your phone",
            "The map follows the car. Still north up? Tap Fix",
            "Waze turns the map with the car",
            "Waze opens its settings for a moment",
            "In Waze's Map display, turn off Keep map north up",
            "Waze's map was damaged. It loads again",
            "Waze starts again to repair its map",
            "Waze's map is damaged. Restart Waze in Settings",
        ];
        for w in [1334, 1920] {
            for text in over_an_app {
                assert_eq!(message(w, true, ToastLevel::Warning, text), text, "{w}");
            }
            let text = "Spotify: open the Spotify app on your phone and pick \"Bronco\" as \
                        the device";
            assert_eq!(message(w, false, ToastLevel::Info, text), text);
            let cut = message(w, true, ToastLevel::Error, &"Lakeside Park ".repeat(20));
            assert!(cut.ends_with('…'), "{cut}");
        }
    }

    #[test]
    fn a_turn_is_active_in_every_phase_but_idle_and_error() {
        assert!(!assistant_active(AssistantPhase::Idle));
        assert!(!assistant_active(AssistantPhase::Error));
        for phase in [
            AssistantPhase::Opening,
            AssistantPhase::Listening,
            AssistantPhase::Thinking,
            AssistantPhase::Speaking,
        ] {
            assert!(assistant_active(phase));
        }
    }
}
