//! What an Android app shows, and how to press it.
//!
//! Our own app inside Android (`android/location-helper`) has an accessibility
//! service that reads the screens of Waze and Google Maps and presses their
//! buttons for [`crate::waze`]; the link to it is [`crate::app_link`]. Only our
//! own code limits it to these two (`ScreenControl.java`, `Look.java`): Android
//! limits the events it gets, not what it can read. Android's own `uiautomator dump` is no use here: it
//! waits for a quiet screen, and a moving map never is.

use std::fmt;

use async_trait::async_trait;
use carlink_core::error::ServiceError;
use carlink_core::nav::NavApp;
use serde::{Deserialize, Serialize};

/// One element of a screen.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Node {
    /// Its number in this [`Screen`].
    pub id: u32,
    /// The element that contains it.
    pub parent: Option<u32>,
    /// Visible text.
    pub text: String,
    /// Text for screen readers.
    pub desc: String,
    /// Resource name without the package ("reportButton").
    pub res: String,
    /// Class name without the package ("Button").
    pub class: String,
    /// It takes a press.
    pub clickable: bool,
    /// It can be used now.
    pub enabled: bool,
    /// It is a switch or a choice that is on.
    pub checked: bool,
    /// It is a text field.
    pub editable: bool,
    /// It scrolls.
    pub scrollable: bool,
    /// Left, top, right, bottom, px.
    pub bounds: [i32; 4],
}

/// One look at an app: its elements in reading order.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Screen {
    /// Grows with every look; an [`Action`] names the look it is based on.
    pub look: u64,
    /// The elements.
    pub nodes: Vec<Node>,
}

/// Screens hold addresses and names, so only their size reaches a log.
impl fmt::Debug for Screen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Screen {{ look: {}, nodes: {} }}",
            self.look,
            self.nodes.len()
        )
    }
}

/// What to do on a screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Action {
    /// Press an element, or the nearest element around it that takes a press.
    Press {
        /// [`Node::id`].
        node: u32,
    },
    /// Replace the text of a field.
    SetText {
        /// [`Node::id`].
        node: u32,
        /// The new text.
        text: String,
    },
    /// Scroll a list on by one page.
    Scroll {
        /// [`Node::id`].
        node: u32,
    },
    /// Android's Back.
    Back,
}

/// Reads and presses the navigation apps.
#[async_trait]
pub trait AppScreen: Send + Sync + fmt::Debug {
    /// The app can be read now.
    fn is_ready(&self) -> bool;
    /// Looks at the app. `NotFound` when it is not in front.
    async fn look(&self, app: NavApp) -> Result<Screen, ServiceError>;
    /// Does one thing, waits until the app has reacted (at most about a
    /// second) and looks again. `look` is [`Screen::look`] of the screen the
    /// decision was based on: when the element is gone or has changed since,
    /// nothing is pressed and the answer is `NotFound`.
    async fn act(&self, app: NavApp, look: u64, action: Action) -> Result<Screen, ServiceError>;
    /// The lines of the app's running guidance notification, if there is one.
    async fn guidance(&self, app: NavApp) -> Result<Vec<String>, ServiceError>;
}
