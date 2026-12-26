//! What the driver reads when something failed: what did not work, and what helps.
//! The reason as the services put it is for the log.

use carlink_core::ServiceError;

/// Said of a command whose name says nothing of what was wanted.
const DID_NOT_WORK: &str = "That did not work";

/// Reasons that the driver can do something about, by a word in them, and how that is
/// said. The first one counts.
const HELP: [(&str, &str); 28] = [
    ("no internet", "There is no internet"),
    ("no phone", "Connect your iPhone first"),
    ("premium", "It needs Spotify Premium"),
    ("not signed in", "Sign in to Spotify in Settings"),
    ("client id", "See the setup page for Spotify"),
    ("still busy", "Try again in a moment"),
    ("asks to wait", "Try again in a moment"),
    ("starting", "It is still getting ready"),
    ("booting", "It is still getting ready"),
    ("did not start", "Try again in a moment"),
    ("turned off", "It is turned off"),
    ("disabled", "It is turned off"),
    ("while moving", "Not while driving"),
    ("not installed", "It is not installed"),
    ("nothing is playing", "Nothing is playing"),
    ("nothing to continue", "Pick some music first"),
    ("not a phone number", "That is no phone number"),
    ("already in progress", "There is a call already"),
    ("hold or swap", "Use your iPhone for that"),
    ("phone refused", "Your iPhone refused"),
    ("not heard here", "Mute it on your iPhone"),
    ("not opened call audio", "Choose the car on your iPhone"),
    ("not list its call", "Use your iPhone for that"),
    ("already ended", "The call is over"),
    ("no connected call", "The call is over"),
    ("no incoming call", "The call is over"),
    ("no waiting call", "The call is over"),
    ("text field first", "Tap a text field first"),
];

/// What the driver reads when a command failed. The daemon puts what was tried in
/// front of the reason, with a colon between them.
pub fn failure(error: &ServiceError) -> String {
    let message = error.message();
    let (tried, reason) = match message.split_once(": ") {
        Some((tried, reason)) if says_what(tried) => (tried, reason),
        _ => (DID_NOT_WORK, message),
    };
    format!("{tried}. {}", help(error, reason))
}

fn says_what(tried: &str) -> bool {
    ["Could not ", "Pairing ", "Setting ", DID_NOT_WORK]
        .iter()
        .any(|start| tried.starts_with(start))
}

fn help(error: &ServiceError, reason: &str) -> &'static str {
    let reason = reason.to_lowercase();
    let known = HELP.iter().find(|(word, _)| reason.contains(word));
    match (known, error) {
        (Some((_, help)), _) => help,
        (None, ServiceError::NotSupported(_)) => "It is not possible here",
        (None, ServiceError::NotFound(_)) => "It was not found",
        _ => "Try again",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_says_what_did_not_work_and_what_helps() {
        for (error, words) in [
            (
                ServiceError::timeout("Could not open the app: Android is still starting"),
                "Could not open the app. It is still getting ready",
            ),
            (
                ServiceError::unavailable("Could not place the call: no phone connected"),
                "Could not place the call. Connect your iPhone first",
            ),
            (
                ServiceError::denied("Could not play the music: Premium needed"),
                "Could not play the music. It needs Spotify Premium",
            ),
            (
                ServiceError::denied(
                    "Could not move the sound of the call: the phone has not opened call audio yet",
                ),
                "Could not move the sound of the call. Choose the car on your iPhone",
            ),
            (
                ServiceError::not_supported("Could not switch between the calls: n/a"),
                "Could not switch between the calls. It is not possible here",
            ),
            (
                ServiceError::invalid("Setting not saved: wrong value for shell.theme"),
                "Setting not saved. Try again",
            ),
            (
                ServiceError::backend("obexd: org.bluez.Error.Failed"),
                "That did not work. Try again",
            ),
        ] {
            assert_eq!(failure(&error), words);
        }
    }

    #[test]
    fn nothing_of_the_machinery_reaches_the_driver() {
        for reason in [
            "the helper app in Android is not connected",
            "Spotify answered 502",
            "waydroid: broken pipe",
            "bluetoothd was restarted",
            "browser session missing",
        ] {
            let error = ServiceError::unavailable(format!("Could not open the app: {reason}"));
            assert_eq!(failure(&error), "Could not open the app. Try again");
        }
    }
}
