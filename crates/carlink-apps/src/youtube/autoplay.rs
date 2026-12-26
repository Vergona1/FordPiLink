//! The next Short comes by itself. The page does it (`full_screen.js`); here is what is
//! kept of the driver's choice, and when nothing may move.
//!
//! A tap on the switch in the page is seen with the next look at the page, and the page
//! hears with each look what is kept. So neither can miss the other, and a new page knows
//! it after half a second.

use std::sync::atomic::Ordering;

use carlink_core::ServiceResult;
use serde_json::Value;
use tokio::sync::watch;

use super::{Inner, YouTubePlayer};

impl YouTubePlayer {
    /// The choice, from the page or from the settings.
    pub fn shorts_autoplay(&self) -> watch::Receiver<bool> {
        self.autoplay.subscribe()
    }

    pub(super) fn keep_autoplay(&self, on: bool) {
        self.autoplay
            .send_if_modified(|kept| std::mem::replace(kept, on) != on);
    }

    /// A call, the assistant or the car itself has the sound: no Short comes by itself.
    pub(crate) fn hold(&self, held: bool) {
        self.held.store(held, Ordering::SeqCst);
    }

    /// The script that reads the page, with a word about autoplay.
    pub(super) fn with_autoplay(&self, status: &str) -> String {
        let (on, held) = (*self.autoplay.borrow(), self.held.load(Ordering::SeqCst));
        format!(
            "(() => {{ const s = {status}; \
             s.autoplay = window.__carlinkFull?.follow?.({on}, {held}) ?? null; return s; }})()"
        )
    }

    /// Takes what the driver chose on the page. `true` while a Short is on its way.
    pub(super) fn take_autoplay(&self, status: &Value) -> bool {
        let said = &status["autoplay"];
        if let Some(on) = said["chosen"].as_bool() {
            self.keep_autoplay(on);
        }
        said["going"] == true
    }

    /// Before a pause or a start: a Short that is just coming must not play into a call.
    pub(super) async fn hush(&self, inner: &mut Inner, on: bool) -> ServiceResult<()> {
        let js = format!("window.__carlinkFull?.hush?.({on}) ?? true");
        self.script(inner, &js).await.map(drop)
    }
}
