//! Buttons and the voice button, after the touch layer has passed them on.

use std::sync::Arc;

use carlink_core::{
    AppLauncher, Button, CoreEvent, EventBus, InputEvent, ServiceError, Shutdown, VoiceTrigger,
};
use tokio::sync::mpsc;

use crate::calls::Request;
use crate::media::Media;

/// Where button presses go.
pub struct Buttons {
    pub media: Media,
    pub launcher: Arc<dyn AppLauncher>,
    pub calls: mpsc::Sender<Request>,
    pub triggers: mpsc::Sender<VoiceTrigger>,
    pub events: EventBus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKey {
    Toggle,
    Play,
    Pause,
    Next,
    Previous,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Media(MediaKey),
    Call(Request),
    Home,
    Nothing,
}

fn action(button: Button) -> Action {
    match button {
        Button::PlayPause => Action::Media(MediaKey::Toggle),
        Button::Play => Action::Media(MediaKey::Play),
        Button::Pause => Action::Media(MediaKey::Pause),
        Button::Next => Action::Media(MediaKey::Next),
        Button::Previous => Action::Media(MediaKey::Previous),
        Button::PhoneAccept => Action::Call(Request::AcceptButton),
        Button::PhoneEnd => Action::Call(Request::EndButton),
        Button::PhoneMute => Action::Call(Request::MuteButton),
        Button::Home => Action::Home,
        // The touch layer already typed these as keys into the app in front;
        // acting on Back here too would go back twice.
        Button::Back
        | Button::Select
        | Button::Up
        | Button::Down
        | Button::Left
        | Button::Right
        // The decoder turns the voice button into `InputEvent::Voice`.
        | Button::Voice => Action::Nothing,
        Button::Other(page, usage) => {
            tracing::info!(page, usage, "the car sent a button without a meaning here");
            Action::Nothing
        }
    }
}

/// Passes on presses until shutdown.
pub async fn run(to: Buttons, mut input: mpsc::Receiver<InputEvent>, mut shutdown: Shutdown) {
    // Media keys run one after another on their own task: a player that hangs
    // must not hold up the voice button or the phone keys.
    let (keys, key_rx) = mpsc::channel::<MediaKey>(8);
    tokio::spawn(media_keys(to.media.clone(), key_rx));
    loop {
        let event = tokio::select! {
            () = shutdown.wait() => return,
            event = input.recv() => match event {
                Some(event) => event,
                None => return,
            },
        };
        match event {
            InputEvent::Voice { trigger } => {
                if to.triggers.try_send(trigger).is_err() {
                    tracing::warn!("the assistant is not taking voice presses");
                }
            }
            InputEvent::Knob(knob) => {
                to.events.publish(CoreEvent::Knob(knob));
            }
            InputEvent::Button(edge) => {
                to.events.publish(CoreEvent::Button(edge));
                if edge.pressed {
                    press(&to, &keys, action(edge.button));
                }
            }
            InputEvent::Touch(_) => {}
        }
    }
}

fn press(to: &Buttons, keys: &mpsc::Sender<MediaKey>, action: Action) {
    match action {
        Action::Media(key) => {
            if keys.try_send(key).is_err() {
                tracing::warn!(?key, "media key dropped: the player is busy");
            }
        }
        Action::Call(request) => {
            if to.calls.try_send(request).is_err() {
                tracing::warn!("phone button dropped: the phone is busy");
            }
        }
        Action::Home => {
            let launcher = to.launcher.clone();
            tokio::spawn(async move { log_failure("home button", launcher.go_home().await) });
        }
        Action::Nothing => {}
    }
}

async fn media_keys(media: Media, mut keys: mpsc::Receiver<MediaKey>) {
    while let Some(key) = keys.recv().await {
        let done = match key {
            MediaKey::Toggle => media.toggle().await,
            MediaKey::Play => media.resume().await,
            MediaKey::Pause => media.pause().await,
            MediaKey::Next => media.next().await,
            MediaKey::Previous => media.previous().await,
        };
        log_failure("media key", done);
    }
}

fn log_failure(what: &str, result: Result<(), ServiceError>) {
    if let Err(error) = result {
        tracing::warn!(%error, "{what} failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_button_has_one_effect() {
        assert_eq!(action(Button::Next), Action::Media(MediaKey::Next));
        assert_eq!(action(Button::PhoneEnd), Action::Call(Request::EndButton));
        assert_eq!(action(Button::Home), Action::Home);
        assert_eq!(action(Button::Back), Action::Nothing);
    }
}
