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

use egui::{Align2, CornerRadius, Painter, Rect, Ui, pos2, vec2};

use carlink_core::ipc::CallCommand;
use carlink_core::{AssistantPhase, ShellCommand, ToastLevel, WaitingCall};

use crate::app::{ShellApp, UiAction, ringing_call};
use crate::dictation::Target;
use crate::icons::{self, IconKind};
use crate::layout::Layout;
use crate::screen::Screen;
use crate::sizes::{self, card, phone};
use crate::theme::Palette;
use crate::ui::widgets::{self, Look};

/// Most messages drawn at once.
pub const TOASTS_SHOWN: usize = 3;
/// Most lines of the assistant's card.
const ASSISTANT_LINES: usize = 2;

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
        self.draw_setup(ui, l, p, a, now_ms);
        if self.type_sheet.is_some() {
            self.draw_type_sheet(ui, l, p, screen, now_ms);
        }
        let card = (self.assistant_open && self.centre_is_ours())
            .then(|| self.draw_assistant(ui, l, p, a));
        if self.state.arrival.is_some() {
            self.draw_arrival(ui, l, p, a, now_ms);
        }
        if let Some((caller, second)) = ringing_call(&self.state.call) {
            self.draw_incoming_call(ui, l, p, a, &caller, second);
        }
        self.draw_toasts(ui, l, p, card);
    }

    /// The cover drawn instead of the whole UI while the daemon is away.
    pub(crate) fn draw_connecting(&self, ui: &Ui, l: &Layout, p: &Palette) {
        let screen = l.screen();
        let painter = ui.painter();
        painter.rect_filled(screen, egui::CornerRadius::ZERO, p.background);
        widgets::text(
            painter,
            screen.center() - vec2(0.0, l.body_text + l.title_text * 1.6),
            Align2::CENTER_CENTER,
            &self.config.shell.title,
            l.title_text,
            p.accent,
        );
        widgets::text(
            painter,
            screen.center() - vec2(0.0, l.body_text),
            Align2::CENTER_CENTER,
            "Connecting to the car service",
            l.title_text * 0.8,
            p.text,
        );
        // Second line: what the daemon last said about the car link, else why our
        // own link to the daemon went down (for example a protocol mismatch).
        let (note, colour) = connecting_note(
            self.state.link.detail.as_deref(),
            self.state.last_disconnect.as_deref(),
        );
        let colour = if colour { p.warning } else { p.text_dim };
        let chars = (screen.width() / (l.body_text * 0.85 * 0.55)).max(16.0) as usize;
        widgets::text(
            painter,
            screen.center() + vec2(0.0, l.body_text),
            Align2::CENTER_CENTER,
            &widgets::truncate(note, chars),
            l.body_text * 0.85,
            colour,
        );
    }

    /// The assistant's card: the last words, at most two lines, and a way to close
    /// it. Returns its place.
    fn draw_assistant(&self, ui: &Ui, l: &Layout, p: &Palette, a: &mut Vec<UiAction>) -> Rect {
        let painter = ui.painter();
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
        let left = l.px(32.0);
        let room = card_width(l) - left - close_w;
        let lines = widgets::last_lines(painter, words, size, room, ASSISTANT_LINES);
        let line_h = size * 1.3;
        let height = (line_h * lines.len() as f32 + l.px(44.0)).max(close_w);
        let rect = bottom_card(l, height, 0.0);
        let _ = widgets::hit(ui, rect, "assistant-card");
        paint_card(painter, rect, l, p);
        let top = rect.center().y - line_h * (lines.len() as f32 - 1.0) / 2.0;
        for (i, line) in lines.iter().enumerate() {
            let at = pos2(rect.left() + left, top + line_h * i as f32);
            widgets::text(painter, at, Align2::LEFT_CENTER, line, size, colour);
        }
        let hit = Rect::from_min_max(
            pos2(rect.right() - close_w, rect.center().y - close_w / 2.0),
            pos2(rect.right(), rect.center().y + close_w / 2.0),
        );
        let response = widgets::hit(ui, hit, "assistant-close");
        let side = l.px(60.0);
        let button = Rect::from_center_size(hit.center(), vec2(side, side));
        painter.circle_filled(button.center(), side / 2.0, p.raised);
        icons::paint(painter, IconKind::Close, button.shrink(side * 0.1), p.text);
        if response.is_pointer_button_down_on() {
            painter.circle_filled(button.center(), side / 2.0, p.pressed);
        }
        if response.clicked() {
            a.push(UiAction::Assistant(false));
        }
        rect
    }

    /// A destination the phone sent. Go starts guidance; Dismiss drops it. The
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
        let (yes, no) = if arrival.again {
            ("Continue", "Not now")
        } else {
            ("Go", "Dismiss")
        };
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
        caller: &WaitingCall,
        second: bool,
    ) {
        let question = Question::new(l, 1);
        let who = caller.name.as_deref().or(caller.number.as_deref());
        let below = if second {
            "Second call: Answer holds the first"
        } else {
            "Incoming call"
        };
        question.paint(ui, l, p, who.unwrap_or("Unknown caller"), below);
        let (answer, decline) = question.beside(l);
        let size = l.text(sizes::CONTROL);
        let icon = Some(IconKind::Phone);
        if widgets::pill(ui, answer, "Answer", icon, Look::Ok, p, size) {
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::Answer)));
        }
        let icon = Some(IconKind::HangUp);
        if widgets::pill(ui, decline, "Decline", icon, Look::Danger, p, size) {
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

    /// Short messages: the newest three, newest lowest, above the assistant's card
    /// and away from the keyboard. A tap dismisses one.
    fn draw_toasts(&mut self, ui: &Ui, l: &Layout, p: &Palette, card: Option<Rect>) {
        let painter = ui.painter();
        // Over an app only what must be seen.
        let news = self.centre_is_ours();
        let count = self.state.toasts.len();
        let mut place = Toasts::new(l, card, self.keyboard_shown(), self.question_height(l));
        let mut dismissed = None;
        for (index, toast) in self
            .state
            .toasts
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, toast)| news || toast.level != ToastLevel::Info)
            .take(TOASTS_SHOWN)
        {
            let rect = place.next(l);
            // The id counts from the oldest toast, so it stays with its toast when a
            // newer one arrives.
            if widgets::hit(ui, rect, ("toast", count - index, toast.at_ms)).clicked() {
                dismissed = Some(index);
            }
            paint_card(painter, rect, l, p);
            let mut left = rect.left() + l.px(32.0);
            let sign = match toast.level {
                ToastLevel::Info => None,
                ToastLevel::Warning => Some(p.warning),
                ToastLevel::Error => Some(p.danger),
            };
            if let Some(colour) = sign {
                let side = l.px(52.0);
                let at = pos2(left + side / 2.0, rect.center().y);
                let sign = Rect::from_center_size(at, vec2(side, side));
                icons::paint(painter, IconKind::Warning, sign, colour);
                left = sign.right() + l.px(16.0);
            }
            let size = l.text(card::TEXT);
            let room = rect.right() - l.px(28.0) - left;
            let line = widgets::fit_text(painter, &toast.text, size, room);
            let at = pos2(left, rect.center().y);
            widgets::text(painter, at, Align2::LEFT_CENTER, &line, size, p.text);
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
                    _ => false,
                })
    }

    /// Height of the question on the screen, 0 without one.
    fn question_height(&self, l: &Layout) -> f32 {
        if ringing_call(&self.state.call).is_some() {
            Question::new(l, 1).rect.height()
        } else if self.state.arrival.is_some() {
            Question::new(l, 2).rect.height()
        } else {
            0.0
        }
    }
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

/// The place of a card with buttons at the top: a call that rings or an arrival.
struct Question {
    rect: Rect,
    /// Where the buttons begin.
    buttons_top: f32,
}

impl Question {
    /// `rows` is how many buttons stand below each other.
    fn new(l: &Layout, rows: usize) -> Self {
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
    fn paint(&self, ui: &Ui, l: &Layout, p: &Palette, title: &str, below: &str) {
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
    fn stacked(&self, l: &Layout) -> [Rect; 2] {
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
    fn new(l: &Layout, card: Option<Rect>, keyboard: bool, question: f32) -> Self {
        let gap = l.px(12.0);
        if keyboard {
            let below = if question > 0.0 { question + gap } else { 0.0 };
            let next = l.origin.y + l.px(card::QUESTION_TOP) + below;
            Self { next, way: 1.0 }
        } else {
            let bottom = l.screen().bottom() - l.px(card::BOTTOM);
            let next = card.map_or(bottom, |card| card.top() - gap);
            Self { next, way: -1.0 }
        }
    }

    fn next(&mut self, l: &Layout) -> Rect {
        let height = l.touch(sizes::MIN_TOUCH);
        let top = if self.way > 0.0 {
            self.next
        } else {
            self.next - height
        };
        self.next += self.way * (height + l.px(12.0));
        Rect::from_min_size(pos2(card_left(l), top), vec2(card_width(l), height))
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

/// The second line of the "connecting" cover and whether it is a warning: the
/// daemon's link detail when it sent one, else a plain waiting note. Why the link to
/// the daemon went down is in the log; only two versions that cannot talk to each
/// other need the owner.
pub fn connecting_note<'a>(
    link_detail: Option<&'a str>,
    last_disconnect: Option<&'a str>,
) -> (&'a str, bool) {
    match (link_detail, last_disconnect) {
        (Some(detail), _) => (detail, true),
        (None, Some(reason)) if reason.contains("protocol") => (
            "The car software is only half updated. Restart the Pi.",
            true,
        ),
        (None, _) => ("Starting up. This can take a minute.", false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::testing::{demo, tap};
    use carlink_core::{CallState, CallStatus};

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
            let (answer, decline) = Question::new(&l, 1).beside(&l);
            for (rect, command) in [(answer, CallCommand::Answer), (decline, expected)] {
                let actions = tap(&l, rect.center(), |ui, a| {
                    app.draw_overlays(ui, &l, &palette, a, 0)
                });
                assert_eq!(actions, [UiAction::Send(ShellCommand::Call(command))]);
            }
        }
    }

    #[test]
    fn a_tap_on_an_overlay_never_reaches_the_icons_below() {
        /// Puts something over the launcher and says where to tap it.
        type Cover = fn(&mut ShellApp, &Layout) -> egui::Pos2;
        let icon: Cover = |_, l| l.home().icon_rect(1).center();
        let answer: Cover = |app, l| {
            app.state.call.status = CallStatus::Incoming;
            Question::new(l, 1).beside(l).0.center()
        };
        let decline: Cover = |app, l| {
            app.state.call.status = CallStatus::Incoming;
            Question::new(l, 1).beside(l).1.center()
        };
        let assistant: Cover = |app, l| {
            app.assistant_open = true;
            bottom_card(l, 80.0, 0.0).left_center() + vec2(30.0, 0.0)
        };
        let toast: Cover = |app, l| {
            app.state.push_toast(ToastLevel::Info, "x".into(), 0);
            Toasts::new(l, None, false, 0.0).next(l).center()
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
            app.opening = Some(crate::ui::home::Opening {
                app: carlink_core::AppId::Waze,
                since: 0,
                screen: Screen::Home,
                failures: 0,
                there: None,
            });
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
                    app.draw_opening(ui, &l, &palette, a, 0);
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
                    let rect = place.next(&l);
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
            assert_eq!((bottom.left(), bottom.width()), (160.0, 620.0));
            assert_eq!(bottom.bottom(), 882.0 - 24.0);
            for rows in [1, 2] {
                let question = Question::new(&l, rows);
                assert_eq!(question.rect.min, pos2(160.0, 16.0));
                let (answer, decline) = question.beside(&l);
                assert_eq!(answer.size(), phone::ANSWER);
                assert!(answer.right() < decline.left());
                let [go, dismiss] = question.stacked(&l);
                assert_eq!(go.height(), 87.0);
                assert!(go.bottom() < dismiss.top());
                let last = if rows == 1 { decline } else { dismiss };
                assert!(question.rect.contains_rect(last), "{rows}");
            }
        }
    }

    #[test]
    fn the_cover_shows_why_the_link_is_down() {
        assert_eq!(
            connecting_note(None, None),
            ("Starting up. This can take a minute.", false)
        );
        assert_eq!(
            connecting_note(None, Some("carlinkd speaks protocol 9, shell speaks 1")),
            (
                "The car software is only half updated. Restart the Pi.",
                true
            )
        );
        assert_eq!(
            connecting_note(Some("waiting for the car"), Some("closed by daemon")),
            ("waiting for the car", true)
        );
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
