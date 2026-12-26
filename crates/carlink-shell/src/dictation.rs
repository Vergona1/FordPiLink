//! The microphone button beside a text field: speech becomes text in that field.
//!
//! The daemon only sends text ([`DictationState`]); it goes into the field the
//! button belongs to and stays there for the user to change, use or delete. It
//! is never submitted by itself. Typing on the keyboard, closing the field or
//! leaving the screen ends the dictation.

use carlink_core::ShellCommand;
use carlink_core::ipc::DictationCommand;
use carlink_core::{AppId, DictationPhase, DictationState, ToastLevel};
use egui::{Rect, Stroke, Ui, pos2};

use crate::app::ShellApp;
use crate::icons::IconKind;
use crate::layout::Layout;
use crate::screen::Screen;
use crate::theme::Palette;
use crate::ui::roll::List;
use crate::ui::widgets::{self, Look};

/// How long the daemon may take to say that the microphone is opening, ms.
const START_WAIT_MS: u64 = 3_000;

/// A text field of the shell that can be dictated to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// The sheet that types into the app in front.
    Sheet,
    /// Destination search.
    Search,
    /// Spotify search.
    Music,
    /// The contact filter.
    Contacts,
}

/// A dictation this shell started.
#[derive(Clone, PartialEq, Eq)]
pub struct Dictation {
    target: Target,
    /// The field's text before.
    base: String,
    /// What the dictation last wrote. Anything else in the field was typed.
    written: String,
    /// `ShellState::dictations` when the button was pressed.
    seen: u64,
    started_ms: u64,
}

impl std::fmt::Debug for Dictation {
    /// Never prints the user's text.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dictation")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

/// `base` followed by the spoken words, with one space between.
fn joined(base: &str, spoken: &str) -> String {
    let spoken = spoken.trim();
    if spoken.is_empty() {
        base.to_owned()
    } else if base.is_empty() || base.ends_with(char::is_whitespace) {
        format!("{base}{spoken}")
    } else {
        format!("{base} {spoken}")
    }
}

impl ShellApp {
    /// The field's text, or `None` when the field is not on screen.
    fn dictation_text(&self, target: Target) -> Option<String> {
        let on = |screen| self.stack.current() == screen && !self.state.external_foreground();
        match target {
            Target::Sheet => self
                .type_sheet
                .clone()
                .filter(|_| self.sheet_takes_speech()),
            Target::Search => on(Screen::Search).then(|| self.search.text().to_owned()),
            Target::Music => {
                (on(Screen::NowPlaying) && self.music.typing()).then(|| self.music_query.clone())
            }
            Target::Contacts => {
                (on(Screen::Phone) && self.contact_filter_open).then(|| self.contact_filter.clone())
            }
        }
    }

    /// The sheet may be dictated to: never for a password, nor on a web page
    /// to sign in on whose field is not known.
    pub(crate) fn sheet_takes_speech(&self) -> bool {
        match self.sheet_field {
            Some(secret) => !secret,
            None => {
                let front = self.state.foreground.as_ref();
                !front.is_some_and(AppId::is_web_page)
            }
        }
    }

    fn write_dictation(&mut self, target: Target, text: String, now_ms: u64) {
        match target {
            Target::Sheet => self.type_sheet = Some(text),
            Target::Search => {
                if text != self.search.text() {
                    self.list = List::default();
                }
                self.search.set_text(text, now_ms);
            }
            Target::Music => self.music_query = text,
            Target::Contacts => {
                if text != self.contact_filter {
                    self.list = List::default();
                }
                self.contact_filter = text;
            }
        }
    }

    /// The microphone is on for this field.
    pub(crate) fn mic_on(&self, target: Target) -> bool {
        self.mic.as_ref().is_some_and(|m| m.target == target)
    }

    /// The button was pressed: start, or stop and keep the text.
    pub(crate) fn press_mic(&mut self, target: Target, text: &str, now_ms: u64) {
        if self.mic_on(target) {
            self.send(ShellCommand::Dictate {
                op: DictationCommand::Stop,
            });
            return;
        }
        self.mic = Some(Dictation {
            target,
            base: text.to_owned(),
            written: text.to_owned(),
            seen: self.state.dictations,
            started_ms: now_ms,
        });
        self.send(ShellCommand::Dictate {
            op: DictationCommand::Start,
        });
    }

    /// Moves what was heard into the field, and ends a dictation whose field is gone
    /// or was typed in.
    pub(crate) fn watch_dictation(&mut self, now_ms: u64) {
        let Some(mic) = self.mic.clone() else { return };
        if !self.state.connected {
            self.mic = None;
            return;
        }
        if self.dictation_text(mic.target).as_ref() != Some(&mic.written) {
            self.mic = None;
            self.send(ShellCommand::Dictate {
                op: DictationCommand::Cancel,
            });
            return;
        }
        if self.state.dictations == mic.seen {
            if now_ms.saturating_sub(mic.started_ms) >= START_WAIT_MS {
                self.mic = None;
                self.state.push_toast(
                    ToastLevel::Warning,
                    "The microphone is busy. Try again.".into(),
                    now_ms,
                );
            }
            return;
        }
        let DictationState { phase, text, .. } = &self.state.dictation;
        let done = *phase == DictationPhase::Idle;
        let text = joined(&mic.base, text);
        if text != mic.written {
            self.write_dictation(mic.target, text, now_ms);
        }
        // Read back: a field may change what is put into it.
        self.mic = match self.dictation_text(mic.target) {
            Some(written) if !done => Some(Dictation { written, ..mic }),
            _ => None,
        };
    }

    /// Draws the button at the right end of `field` and makes the field shorter.
    /// `text` is what the field holds. While listening, a ring follows the voice.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_mic(
        &mut self,
        ui: &Ui,
        l: &Layout,
        p: &Palette,
        field: &mut Rect,
        target: Target,
        text: &str,
        now_ms: u64,
    ) {
        if !self.state.gates.keyboard_allowed {
            return;
        }
        let rect = Rect::from_min_max(
            pos2(field.right() - field.height(), field.top()),
            field.right_bottom(),
        );
        field.max.x = rect.left() - l.gap;
        let on = self.mic_on(target);
        let look = if on { Look::Selected } else { Look::Normal };
        let mic = Some(IconKind::Mic);
        let pressed = widgets::button(ui, rect, "", mic, look, true, p, l.body_text);
        if on {
            let level = self.state.dictation.mic_level.clamp(0.0, 1.0).sqrt();
            let radius = rect.height() * (0.34 + 0.14 * level);
            ui.painter()
                .circle_stroke(rect.center(), radius, Stroke::new(3.0, p.on_accent));
        }
        if pressed {
            self.press_mic(target, text, now_ms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spoken_words_follow_what_was_typed() {
        assert_eq!(joined("", " trail videos "), "trail videos");
        assert_eq!(joined("bronco", "trail"), "bronco trail");
        assert_eq!(joined("bronco ", "trail"), "bronco trail");
        assert_eq!(joined("bronco", ""), "bronco");
    }
}
