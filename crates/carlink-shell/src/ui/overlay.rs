//! Things drawn over the screen: the assistant panel with its live transcript, the
//! arrival banner (Go or Dismiss), the incoming-call card, the type-into-app sheet,
//! toasts, and the "connecting" cover while the daemon is away.
//!
//! Every overlay first registers a hit rectangle over its whole area, so a tap on
//! it never reaches the dock or the screen underneath (both are drawn first and are
//! interactive in the same frame).
//!
//! Overlays sit above the app slot, not instead of it (spec 06 section 6.4). While
//! an external app (Waze, Maps, the YouTube window) owns the centre, the centre
//! stays transparent and only the overlay is painted: the incoming-call card and
//! the arrival banner as they are, the assistant as a compact bar along the
//! bottom, so the map stays visible during a voice turn.

use egui::{Align2, Rect, Ui, pos2, vec2};

use carlink_core::ipc::CallCommand;
use carlink_core::{AssistantPhase, ShellCommand, ToastLevel, WaitingCall};

use crate::app::{ShellApp, UiAction, ringing_call};
use crate::dictation::Target;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::theme::Palette;
use crate::ui::widgets::{self, Look};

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
        if self.assistant_open {
            if self.centre_is_ours() {
                self.draw_assistant(ui, l, p, a, screen);
            } else {
                self.draw_assistant_bar(ui, l, p, a);
            }
        }
        if self.state.arrival.is_some() {
            self.draw_arrival(ui, l, p, a, screen, now_ms);
        }
        if let Some((caller, second)) = ringing_call(&self.state.call) {
            self.draw_incoming_call(ui, l, p, a, screen, &caller, second);
        }
        self.draw_toasts(ui, l, p, screen, now_ms);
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

    /// The assistant over an external app: a bar along the bottom of the content
    /// area with one status line, the last transcript line, Stop (or Speak) and
    /// Close. The map above it stays visible and the cancel target stays on screen
    /// for the whole turn.
    fn draw_assistant_bar(&mut self, ui: &mut Ui, l: &Layout, p: &Palette, a: &mut Vec<UiAction>) {
        let bar = assistant_bar_rect(l);
        let painter = ui.painter().clone();
        let _ = widgets::hit(ui, bar, "assistant-bar");
        widgets::card(&painter, bar, p.surface);

        let assistant = self.state.assistant.clone();
        let active = assistant_active(assistant.phase);
        let button_h = (bar.height() - l.gap * 2.0).min(l.touch_px);
        let close_w = l.touch_px * 1.5;
        let stop_w = l.touch_px * 2.2;
        let y = bar.center().y - button_h / 2.0;
        let close = Rect::from_min_size(
            pos2(bar.right() - l.gap - close_w, y),
            vec2(close_w, button_h),
        );
        let stop = Rect::from_min_size(
            pos2(close.left() - l.gap - stop_w, y),
            vec2(stop_w, button_h),
        );

        let left = bar.left() + l.gap * 2.0;
        let text_w = (stop.left() - l.gap - left).max(0.0);
        let mut status = phase_text(assistant.phase).to_owned();
        if let Some(tool) = assistant.active_tool.as_deref() {
            status = tool_words(tool).to_owned();
        } else if let Some(detail) = assistant.detail.as_deref() {
            status.push_str(" · ");
            status.push_str(detail);
        }
        let status_size = l.body_text;
        let line_size = l.body_text * 0.9;
        let status_chars = (text_w / (status_size * 0.55)).max(4.0) as usize;
        let line_chars = (text_w / (line_size * 0.55)).max(4.0) as usize;
        widgets::text(
            &painter,
            pos2(left, bar.top() + bar.height() * 0.3),
            Align2::LEFT_CENTER,
            &widgets::truncate(&status, status_chars),
            status_size,
            p.text,
        );
        // The newest words: the answer once there is one, else what was heard.
        let (words, colour) = if assistant.assistant_text.trim().is_empty() {
            (assistant.user_text.as_str(), p.text_dim)
        } else {
            (assistant.assistant_text.as_str(), p.text)
        };
        if let Some(last) = widgets::wrap_text(words, line_chars).pop() {
            widgets::text(
                &painter,
                pos2(left, bar.top() + bar.height() * 0.7),
                Align2::LEFT_CENTER,
                &last,
                line_size,
                colour,
            );
        }
        // Listening level along the top edge of the bar.
        if assistant.phase == AssistantPhase::Listening {
            let level = assistant.mic_level.clamp(0.0, 1.0);
            let track = Rect::from_min_size(
                pos2(left, bar.top() + 2.0),
                vec2(text_w * level, (l.gap * 0.4).max(3.0)),
            );
            painter.rect_filled(track, egui::CornerRadius::same(2), p.accent);
        }

        let (label, icon, look) = if active {
            ("Stop", IconKind::Close, Look::Danger)
        } else {
            ("Speak", IconKind::Mic, Look::Primary)
        };
        if widgets::button(ui, stop, label, Some(icon), look, true, p, l.body_text) {
            a.push(UiAction::Send(ShellCommand::Assistant { start: !active }));
        }
        if widgets::button(
            ui,
            close,
            "Close",
            None,
            Look::Ghost,
            true,
            p,
            l.body_text * 0.9,
        ) {
            a.push(UiAction::Assistant(false));
        }
    }

    /// The assistant panel: status, transcript, listening level, and Speak or Stop.
    fn draw_assistant(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        screen: Rect,
    ) {
        let panel = Rect::from_min_max(
            pos2(screen.left() + l.dock_w, screen.top() + l.gap),
            pos2(screen.right() - l.gap, screen.bottom() - l.gap),
        );
        let painter = ui.painter().clone();
        let _ = widgets::hit(ui, panel, "assistant-backdrop");
        painter.rect_filled(
            panel,
            egui::CornerRadius::same((l.touch_px * 0.3) as u8),
            p.surface,
        );

        let assistant = self.state.assistant.clone();
        let phase = phase_text(assistant.phase);
        let left = panel.left() + l.gap * 2.0;
        widgets::text(
            &painter,
            pos2(left, panel.top() + l.gap * 2.0),
            Align2::LEFT_TOP,
            phase,
            l.title_text * 0.8,
            p.text,
        );
        let close = Rect::from_min_size(
            pos2(
                panel.right() - l.touch_px * 1.4 - l.gap,
                panel.top() + l.gap,
            ),
            vec2(l.touch_px * 1.4, l.touch_px),
        );
        // What is happening now: the tool in use and the daemon's detail line.
        let mut status: Vec<String> = Vec::new();
        if let Some(tool) = assistant.active_tool.as_deref() {
            status.push(tool_words(tool).to_owned());
        }
        if let Some(detail) = assistant.detail.as_deref() {
            status.push(detail.to_owned());
        }
        if !status.is_empty() {
            widgets::text(
                &painter,
                pos2(left, panel.top() + l.gap * 2.0 + l.title_text * 0.95),
                Align2::LEFT_TOP,
                &widgets::fit_text(
                    &painter,
                    &status.join(" · "),
                    l.body_text * 0.85,
                    close.left() - left - l.gap,
                ),
                l.body_text * 0.85,
                p.text_dim,
            );
        }

        let transcript_top = close.bottom() + l.gap * 1.5;
        let controls_top = panel.bottom() - l.touch_px * 1.4;

        // Listening level: a bar that follows the microphone.
        if matches!(assistant.phase, AssistantPhase::Listening) {
            let level = assistant.mic_level.clamp(0.0, 1.0);
            let full = panel.width() - l.gap * 4.0;
            let track = Rect::from_min_size(
                pos2(left, transcript_top - l.gap),
                vec2(full, (l.gap * 0.6).max(3.0)),
            );
            painter.rect_filled(track, egui::CornerRadius::same(2), p.surface_hi);
            let fill = Rect::from_min_size(track.left_top(), vec2(full * level, track.height()));
            painter.rect_filled(fill, egui::CornerRadius::same(2), p.accent);
        }

        if widgets::button(
            ui,
            close,
            "Close",
            None,
            Look::Ghost,
            true,
            p,
            l.body_text * 0.9,
        ) {
            a.push(UiAction::Assistant(false));
        }

        // Transcript: the user's words and the answer, newest at the bottom.
        let transcript = Rect::from_min_max(
            pos2(left, transcript_top),
            pos2(panel.right() - l.gap * 2.0, controls_top - l.gap),
        );
        let mut lines = Vec::new();
        if !assistant.user_text.is_empty() {
            lines.push((assistant.user_text.clone(), p.text_dim));
        }
        if !assistant.assistant_text.is_empty() {
            lines.push((assistant.assistant_text.clone(), p.text));
        }
        if lines.is_empty() {
            let hint = match assistant.phase {
                AssistantPhase::Error => "The assistant could not answer. Try again.",
                _ => "Press Speak and ask, for example, for the next fuel stop.",
            };
            widgets::paragraph(&painter, transcript, hint, l.body_text, p.text_dim);
        } else {
            let mut y = transcript.top();
            let max_lines = (transcript.height() / (l.body_text * 1.35)).floor() as usize;
            let chars = (transcript.width() / (l.body_text * 0.55)).max(10.0) as usize;
            let all: Vec<(String, egui::Color32)> = lines
                .iter()
                .flat_map(|(text, colour)| {
                    widgets::wrap_text(text, chars)
                        .into_iter()
                        .map(move |line| (line, *colour))
                })
                .collect();
            let skip = all.len().saturating_sub(max_lines);
            for (line, colour) in all.into_iter().skip(skip) {
                widgets::text(
                    &painter,
                    pos2(left, y),
                    Align2::LEFT_TOP,
                    &line,
                    l.body_text,
                    colour,
                );
                y += l.body_text * 1.35;
            }
        }

        // Control: the daemon's assistant command opens (start) or closes (stop) a turn,
        // which also stops listening or cancels a running answer.
        let listening = matches!(assistant.phase, AssistantPhase::Listening);
        let busy = matches!(
            assistant.phase,
            AssistantPhase::Opening | AssistantPhase::Thinking | AssistantPhase::Speaking
        );
        let mic_w = l.touch_px * 2.4;
        let mic = Rect::from_min_size(pos2(left, controls_top), vec2(mic_w, l.touch_px));
        let (mic_label, mic_icon, mic_look) = if listening || busy {
            ("Stop", IconKind::Close, Look::Danger)
        } else {
            ("Speak", IconKind::Mic, Look::Primary)
        };
        if widgets::button(
            ui,
            mic,
            mic_label,
            Some(mic_icon),
            mic_look,
            true,
            p,
            l.body_text,
        ) {
            let start = !(listening || busy);
            a.push(UiAction::Send(ShellCommand::Assistant { start }));
        }
    }

    /// The arrival banner: a destination the phone sent. Go starts guidance; Dismiss
    /// drops it. The countdown clears it without an answer (see `ShellApp::pump`).
    fn draw_arrival(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        screen: Rect,
        now_ms: u64,
    ) {
        let Some(arrival) = self.state.arrival.clone() else {
            return;
        };
        let Some(remaining) = self.state.arrival_remaining_s(now_ms) else {
            return;
        };
        let banner = Rect::from_min_size(
            pos2(screen.left() + l.dock_w + l.gap, screen.top() + l.gap),
            vec2(screen.width() - l.dock_w - l.gap * 2.0, banner_height(l)),
        );
        let painter = ui.painter().clone();
        let _ = widgets::hit(ui, banner, "arrival-backdrop");
        widgets::card(&painter, banner, p.surface_hi);
        let left = paint_mark(&painter, banner, l, IconKind::Flag, p.ok);

        let inner = banner.shrink(l.gap / 2.0);
        let go_w = l.touch_px * 1.6;
        let dismiss_w = l.touch_px * 2.2;
        let dismiss = Rect::from_min_max(
            pos2(inner.right() - dismiss_w, inner.top()),
            inner.right_bottom(),
        );
        let go = Rect::from_min_max(
            pos2(dismiss.left() - l.gap - go_w, inner.top()),
            pos2(dismiss.left() - l.gap, inner.bottom()),
        );
        let sender = arrival
            .destination
            .sender
            .clone()
            .unwrap_or_else(|| "phone".to_owned());
        let text = format!(
            "{} from {} · {}s",
            arrival.destination.label, sender, remaining
        );
        widgets::text(
            &painter,
            pos2(left, banner.center().y),
            Align2::LEFT_CENTER,
            &widgets::fit_text(&painter, &text, l.body_text, go.left() - left - l.gap),
            l.body_text,
            p.text,
        );
        if widgets::button(ui, go, "Go", None, Look::Primary, true, p, l.body_text) {
            a.push(UiAction::ResolveArrival { accept: true });
        }
        if widgets::button(
            ui,
            dismiss,
            "Dismiss",
            None,
            Look::Normal,
            true,
            p,
            l.body_text * 0.9,
        ) {
            a.push(UiAction::ResolveArrival { accept: false });
        }
    }

    /// The incoming-call card. It is drawn over any screen, including an external
    /// app: the window is full size while it rings, and over an external app the
    /// card is all that is painted in the centre (no backdrop), so the map stays
    /// visible around it.
    ///
    /// The same card shows a call that waits while another one is up (`second`).
    /// Decline then rejects only the waiting call.
    #[allow(clippy::too_many_arguments)]
    fn draw_incoming_call(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
        screen: Rect,
        caller: &WaitingCall,
        second: bool,
    ) {
        let card = call_card_rect(l, screen);
        let painter = ui.painter().clone();
        let _ = widgets::hit(ui, card, "call-backdrop");
        widgets::card(&painter, card, p.surface_hi);

        let who = caller
            .name
            .clone()
            .or_else(|| caller.number.clone())
            .unwrap_or_else(|| "Unknown caller".to_owned());
        widgets::text(
            &painter,
            pos2(card.center().x, card.top() + l.gap * 2.0),
            Align2::CENTER_TOP,
            &widgets::fit_text(
                &painter,
                &who,
                l.title_text * 0.8,
                card.width() - l.gap * 2.0,
            ),
            l.title_text * 0.8,
            p.text,
        );
        widgets::text(
            &painter,
            pos2(card.center().x, card.top() + l.gap * 2.0 + l.title_text),
            Align2::CENTER_TOP,
            if second {
                "Second incoming call"
            } else {
                "Incoming call"
            },
            l.body_text,
            p.text,
        );
        let (answer, decline) = call_card_buttons(l, card);
        if widgets::button(
            ui,
            answer,
            if second { "Hold & answer" } else { "Answer" },
            Some(IconKind::Phone),
            Look::Ok,
            true,
            p,
            l.body_text,
        ) {
            a.push(UiAction::Send(ShellCommand::Call(CallCommand::Answer)));
        }
        if widgets::button(
            ui,
            decline,
            "Decline",
            Some(IconKind::HangUp),
            Look::Danger,
            true,
            p,
            l.body_text,
        ) {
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

        let close_w = l.touch_px * 1.6;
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
        widgets::text_field(&painter, field, &shown, hint, p, l.body_text * 1.1, true);
        let close = Rect::from_min_max(
            pos2(geometry.field.right() - close_w, geometry.field.top()),
            geometry.field.right_bottom(),
        );
        let closed = widgets::button(
            ui,
            close,
            "Close",
            None,
            Look::Ghost,
            true,
            p,
            l.body_text * 0.9,
        );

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

    /// Toasts: the newest three, at the top of the content area (under the arrival
    /// banner when there is one), newest first, stacking downward. They never sit
    /// on the keyboard at the bottom, and a tap dismisses one.
    fn draw_toasts(&mut self, ui: &mut Ui, l: &Layout, p: &Palette, screen: Rect, now_ms: u64) {
        let painter = ui.painter().clone();
        let banner = self.state.arrival_remaining_s(now_ms).is_some();
        let count = self.state.toasts.len();
        let shown: Vec<(usize, crate::state::Toast)> = self
            .state
            .toasts
            .iter()
            .cloned()
            .enumerate()
            .rev()
            .take(TOASTS_SHOWN)
            .collect();
        let mut dismissed = None;
        for (slot, (index, toast)) in shown.iter().enumerate() {
            let rect = toast_rect(l, screen, banner, slot);
            // A tap dismisses the toast and does not reach what is underneath. The id
            // counts from the oldest toast, so it stays with its toast when a newer
            // one arrives.
            let target = rect.expand2(vec2(0.0, l.gap / 2.0));
            if widgets::hit(ui, target, ("toast", count - index, toast.at_ms)).clicked() {
                dismissed = Some(*index);
            }
            // A calm card with a mark, not a bright bar across a dark cabin.
            widgets::card(&painter, rect, p.surface_hi);
            let left = match toast.level {
                ToastLevel::Info => rect.left() + l.gap * 2.0,
                ToastLevel::Warning => paint_mark(&painter, rect, l, IconKind::Warning, p.warning),
                ToastLevel::Error => paint_mark(&painter, rect, l, IconKind::Warning, p.danger),
            };
            widgets::text(
                &painter,
                pos2(left, rect.center().y),
                Align2::LEFT_CENTER,
                &widgets::fit_text(
                    &painter,
                    &toast.text,
                    l.body_text,
                    rect.right() - l.gap * 2.0 - left,
                ),
                l.body_text,
                p.text,
            );
        }
        if let Some(index) = dismissed {
            self.state.dismiss_toast(index);
        }
    }
}

/// The incoming-call card, centred in the area right of the dock.
fn call_card_rect(l: &Layout, screen: Rect) -> Rect {
    let area = Rect::from_min_max(
        pos2(screen.left() + l.dock_w + l.gap, screen.top() + l.gap),
        pos2(screen.right() - l.gap, screen.bottom() - l.gap),
    );
    let width = (area.width() * 0.6).clamp(l.touch_px * 4.0, area.width().max(l.touch_px * 4.0));
    Rect::from_center_size(area.center(), vec2(width, l.touch_px * 3.4))
}

/// Answer and Decline on the incoming-call card.
fn call_card_buttons(l: &Layout, card: Rect) -> (Rect, Rect) {
    let button_h = l.touch_px;
    let w = (card.width() - l.gap * 3.0) / 2.0;
    let y = card.bottom() - l.gap - button_h;
    let answer = Rect::from_min_size(pos2(card.left() + l.gap, y), vec2(w, button_h));
    let decline = answer.translate(vec2(w + l.gap, 0.0));
    (answer, decline)
}

/// The mark at the left end of a banner or toast: an icon in the colour of its
/// meaning, on a dark or light plate it can be told from. Returns where the text starts.
fn paint_mark(
    painter: &egui::Painter,
    card: Rect,
    l: &Layout,
    icon: IconKind,
    colour: egui::Color32,
) -> f32 {
    let side = (l.touch_px * 0.55).min(card.height() * 0.8);
    let at = pos2(card.left() + l.gap * 1.5 + side / 2.0, card.center().y);
    crate::icons::paint(
        painter,
        icon,
        Rect::from_center_size(at, vec2(side, side)),
        colour,
    );
    at.x + side / 2.0 + l.gap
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

/// Most toasts drawn at once.
pub const TOASTS_SHOWN: usize = 3;

/// The words for an assistant phase.
fn phase_text(phase: AssistantPhase) -> &'static str {
    match phase {
        AssistantPhase::Idle => "Ready",
        AssistantPhase::Opening => "Connecting",
        AssistantPhase::Listening => "Listening",
        AssistantPhase::Thinking => "Thinking",
        AssistantPhase::Speaking => "Speaking",
        AssistantPhase::Error => "Something went wrong",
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

/// The assistant bar drawn over an external app: along the bottom of the content
/// area, 1.6 touch targets high (the limit is about 2.2).
pub fn assistant_bar_rect(l: &Layout) -> Rect {
    let content = l.content_rect();
    let height = (l.touch_px * 1.6).min(content.height());
    Rect::from_min_max(
        pos2(content.left(), content.bottom() - height),
        content.right_bottom(),
    )
}

/// Height of the arrival banner: its buttons and half a gap around them.
fn banner_height(l: &Layout) -> f32 {
    l.touch_px + l.gap
}

/// The rectangle of toast `slot` (0 is the newest, at the top). With the arrival
/// banner showing, the toasts start below it.
pub fn toast_rect(l: &Layout, screen: Rect, banner: bool, slot: usize) -> Rect {
    // With the gap around it, which a tap may hit too, a full touch target.
    let height = l.touch_px - l.gap;
    let mut top = screen.top() + l.gap;
    if banner {
        top += banner_height(l) + l.gap;
    }
    top += (height + l.gap) * slot as f32;
    Rect::from_min_max(
        pos2(screen.left() + l.dock_w + l.gap, top),
        pos2(screen.right() - l.gap, top + height),
    )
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
            let (answer, decline) = call_card_buttons(&l, call_card_rect(&l, l.screen()));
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
        let icon: Cover = |_, l| l.home(l.content_rect(), false, 1).icon_rect(1).center();
        let answer: Cover = |app, l| {
            app.state.call.status = CallStatus::Incoming;
            let (answer, _) = call_card_buttons(l, call_card_rect(l, l.screen()));
            answer.center()
        };
        let decline: Cover = |app, l| {
            app.state.call.status = CallStatus::Incoming;
            let (_, decline) = call_card_buttons(l, call_card_rect(l, l.screen()));
            decline.center()
        };
        let speak: Cover = |app, l| {
            app.assistant_open = true;
            l.content_rect().left_bottom() + vec2(l.touch_px, -l.touch_px)
        };
        let toast: Cover = |app, l| {
            app.state.push_toast(ToastLevel::Info, "x".into(), 0);
            toast_rect(l, l.screen(), false, 0).center()
        };
        let arrival: Cover = |app, l| {
            app.state.arrival = Some(crate::state::Arrival {
                destination: carlink_core::Destination::from_query(
                    "coffee",
                    carlink_core::DestinationSource::Shortcut,
                ),
                timeout_s: 20,
                at_ms: 0,
            });
            toast_rect(l, l.screen(), false, 0).center()
        };
        let opening: Cover = |app, l| {
            app.opening = Some(crate::ui::home::Opening {
                app: carlink_core::AppId::Waze,
                from: None,
                since: 0,
                screen: crate::screen::Screen::Home,
                failures: 0,
            });
            l.home(l.content_rect(), false, 1).icon_rect(1).center()
        };
        for (w, h) in [(1920, 720), (800, 480)] {
            for (name, cover, opens) in [
                ("nothing", icon, true),
                ("answer", answer, false),
                ("decline", decline, false),
                ("speak", speak, false),
                ("toast", toast, false),
                ("arrival", arrival, false),
                ("opening", opening, false),
            ] {
                let mut app = demo();
                let l = app.layout(w, h);
                let palette = app.palette();
                let at = cover(&mut app, &l);
                let grid = l.home(l.content_rect(), false, 1).grid;
                assert!(grid.contains(at), "{name} {w}x{h} is over the icons");
                let actions = tap(&l, at, |ui, a| {
                    app.draw_screen(ui, &l, &palette, a, 0);
                    app.draw_opening(ui, &l, &palette, a, 0);
                    app.draw_overlays(ui, &l, &palette, a, 0);
                });
                let opened = actions
                    .iter()
                    .any(|a| matches!(a, UiAction::OpenApp { .. }));
                assert_eq!(opened, opens, "{name} {w}x{h}: {actions:?}");
            }
        }
    }

    #[test]
    fn toasts_stack_down_from_the_top_and_stay_off_the_keyboard() {
        for (w, h, mm) in [(800, 480, 0), (1920, 720, 288)] {
            let l = Layout::new(w, h, mm, 12.0, None);
            let screen = l.screen();
            let keyboard = l.search(l.content_rect()).keyboard;
            let mut last_bottom = screen.top();
            for slot in 0..TOASTS_SHOWN {
                let rect = toast_rect(&l, screen, false, slot);
                assert!(
                    rect.top() > last_bottom,
                    "slot {slot} is below the one before"
                );
                assert!(
                    rect.bottom() < keyboard.top(),
                    "{w}x{h} slot {slot}: {rect:?} reaches the keyboard at {}",
                    keyboard.top()
                );
                assert!(rect.left() >= screen.left() + l.dock_w);
                last_bottom = rect.bottom();
            }
            // Below the arrival banner when one shows.
            let banner_bottom = screen.top() + l.gap + banner_height(&l);
            assert!(toast_rect(&l, screen, true, 0).top() > banner_bottom);
        }
    }

    #[test]
    fn the_assistant_bar_is_compact_and_at_the_bottom() {
        for (w, h, mm) in [(800, 480, 0), (1920, 720, 288)] {
            let l = Layout::new(w, h, mm, 12.0, None);
            let content = l.content_rect();
            let bar = assistant_bar_rect(&l);
            assert!(bar.height() <= l.touch_px * 2.2);
            assert!(bar.height() >= l.touch_px, "room for a full touch target");
            assert_eq!(bar.bottom(), content.bottom());
            assert!(
                bar.height() < content.height() * 0.4,
                "most of the map stays visible"
            );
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
