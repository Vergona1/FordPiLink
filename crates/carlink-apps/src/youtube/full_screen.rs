//! The picture alone on the whole screen. The page does the work ([`FULL_SCREEN_JS`]).

use carlink_core::{ServiceError, ServiceResult};

use super::{Inner, YouTubePlayer};

/// Injected into every page of the site; runs once in each.
pub const FULL_SCREEN_JS: &str = include_str!("full_screen.js");

impl YouTubePlayer {
    /// The picture fills the screen now. Never starts a browser.
    pub(super) async fn fills(&self, inner: &mut Inner) -> bool {
        if inner.socket.is_none() {
            return false;
        }
        let full = self
            .script(inner, "window.__carlinkFull?.full?.() ?? false")
            .await;
        full.is_ok_and(|v| v == true)
    }

    pub(super) async fn enter_full_screen(&self, inner: &mut Inner) -> ServiceResult<()> {
        let js = "(() => { const f = window.__carlinkFull; return f ? f.enter() : 'refused'; })()";
        match self.script(inner, js).await?.as_str() {
            Some("full") => Ok(()),
            Some("none") => Err(ServiceError::not_found("Open a video first")),
            _ => {
                tracing::warn!("the YouTube page did not fill the screen");
                Err(ServiceError::backend("Full screen did not work. Try again"))
            }
        }
    }

    pub(super) async fn leave_full_screen(&self, inner: &mut Inner) -> ServiceResult<()> {
        let js = "(async () => { if (window.__carlinkFull) { await __carlinkFull.leave(); } \
                  else if (document.fullscreenElement) { await document.exitFullscreen(); } \
                  return true; })()";
        self.script(inner, js).await.map(drop)
    }
}
