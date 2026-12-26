//! The browser window over the whole screen, without the Fullscreen API: with it Chromium
//! lays "to exit full screen, press Esc" over the picture. The page asks through
//! [`BINDING`], and asks again until it is so; the same command is not announced in a
//! browser that runs with `--kiosk`. That one starts over the whole screen, and the page
//! asks at once for the usual place beside the side bar.

use std::time::Duration;

use serde_json::json;
use tokio::task::JoinHandle;

use crate::cdp::{CdpError, CdpSocket};

/// What a page calls, with `full` or `page`. Our script takes it out of the site's sight.
const BINDING: &str = "__carlinkWindow";

/// How long one command to the browser may take.
const BUDGET: Duration = Duration::from_secs(3);

/// Between two looks at a window that is on its way.
const PAUSE: Duration = Duration::from_millis(60);

/// Listens to the page in its own session, for as long as it exists.
#[derive(Debug)]
pub(super) struct WindowKeeper(JoinHandle<()>);

impl Drop for WindowKeeper {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl WindowKeeper {
    pub(super) async fn start(ws: &str) -> Result<Self, CdpError> {
        let mut socket = CdpSocket::connect(ws).await?;
        socket.call("Page.enable", json!({}), BUDGET).await?;
        bind(&mut socket).await?;
        Ok(Self(tokio::spawn(async move {
            while let Ok(event) = socket.next_event().await {
                let params = &event.params;
                match event.method.as_str() {
                    "Page.frameNavigated" if params["frame"]["parentId"].is_null() => {}
                    "Runtime.bindingCalled" if params["name"] == BINDING => {
                        let full = params["payload"] == "full";
                        match place(&mut socket, full).await {
                            Ok(()) => {
                                let js = format!("window.__carlinkFull?.placed?.({full})");
                                let told = json!({"expression": js});
                                if socket.send("Runtime.evaluate", told).await.is_err() {
                                    return;
                                }
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, full, "the YouTube window did not change");
                            }
                        }
                    }
                    _ => continue,
                }
                // Also after a move, during which a new page may have come unseen.
                if bind(&mut socket).await.is_err() {
                    return;
                }
            }
        })))
    }
}

/// Gives the page that is there its way to us. Only `Runtime.enable` would do that for
/// every page by itself, and a site can notice that one. Nothing is waited for: no event
/// may be missed meanwhile.
async fn bind(socket: &mut CdpSocket) -> Result<(), CdpError> {
    let name = json!({"name": BINDING});
    socket.send("Runtime.removeBinding", name.clone()).await?;
    socket.send("Runtime.addBinding", name).await
}

/// The state a window is asked for next, on its way to the whole screen or back beside
/// the side bar. `None`: it is there, or the browser does not say.
fn next_state(now: Option<&str>, full: bool) -> Option<&'static str> {
    match (now?, full) {
        ("fullscreen", true) | ("maximized", false) => None,
        // Only a usual window can become a maximised one.
        ("fullscreen", false) | ("minimized", _) => Some("normal"),
        (_, true) => Some("fullscreen"),
        (_, false) => Some("maximized"),
    }
}

/// The compositor takes a moment for each step, and may change the window by itself.
async fn place(socket: &mut CdpSocket, full: bool) -> Result<(), CdpError> {
    for _ in 0..20 {
        let window = socket
            .call("Browser.getWindowForTarget", json!({}), BUDGET)
            .await?;
        let now = window["bounds"]["windowState"].as_str();
        let Some(next) = next_state(now, full) else {
            return Ok(());
        };
        let bounds = json!({"windowId": window["windowId"], "bounds": {"windowState": next}});
        match socket.call("Browser.setWindowBounds", bounds, BUDGET).await {
            // An error: the window was in another state by then. Look again.
            Ok(_) | Err(CdpError::Protocol(_)) => {}
            Err(e) => return Err(e),
        }
        tokio::time::sleep(PAUSE).await;
    }
    Err(CdpError::Timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_comes_back_beside_the_side_bar() {
        for (now, full, next) in [
            ("maximized", true, Some("fullscreen")),
            ("normal", true, Some("fullscreen")),
            ("fullscreen", true, None),
            ("fullscreen", false, Some("normal")),
            ("normal", false, Some("maximized")),
            ("maximized", false, None),
            ("minimized", true, Some("normal")),
        ] {
            assert_eq!(next_state(Some(now), full), next, "{now} {full}");
        }
        assert_eq!(next_state(None, true), None);
    }
}
