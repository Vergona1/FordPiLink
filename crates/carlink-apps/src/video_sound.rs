//! Music pauses as soon as a YouTube video is heard, however it was started: a
//! tap on the page, a Short, the next video, or sound that is turned on.
//!
//! The page itself tells it. A second DevTools session, beside the one that
//! carries the commands, puts a small script into a world of its own on the page
//! and gives it one function to call. A page that does not report is followed by
//! the status that is asked for anyway.
//!
//! Only a start counts. While a video goes on, music that starts wins and pauses
//! it ([`crate::focus`]); a paused video says that it stopped, which starts
//! nothing. So the two never take turns by themselves.

use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use carlink_core::Shutdown;
use carlink_core::config::YouTubeConfig;
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::services::MusicPlayer;
use serde_json::json;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::cdp::{self, CdpError, CdpSocket};
use crate::focus::{Wishes, music_plays};
use crate::waydroid::AndroidHost;
use crate::youtube::{YouTubePlayer, is_our_page};

/// Runs in every document of the page.
const SCRIPT: &str = include_str!("video_sound.js");
/// The function the script calls, and the world that has it.
const BINDING: &str = "carlinkVideoSound";
const WORLD: &str = "carlink";

/// How often a page is looked for while there is no session with one.
const LOOK: Duration = Duration::from_secs(1);
/// Longest answer of the browser while the session is set up.
const BUDGET: Duration = Duration::from_secs(3);
/// A sound has to last this long: a preview may be muted just after it began.
const SETTLE: Duration = Duration::from_millis(150);
/// Pauses before a music player that failed to stop is asked again.
const RETRIES: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(2)];

/// Pauses the music whenever a video starts to be heard.
#[derive(Clone)]
pub struct VideoSound {
    /// Where the browser answers, and which sites are ours.
    pub cfg: YouTubeConfig,
    /// The player that shows the page.
    pub video: Arc<YouTubePlayer>,
    /// The music that has to stop.
    pub music: Arc<dyn MusicPlayer>,
    /// Its Spotify app plays without telling anybody.
    pub android: Arc<dyn AndroidHost>,
    /// A video that starts is a wish: no music goes on by itself over it.
    pub wishes: Wishes,
    /// Says what the page plays while the page itself does not.
    pub events: EventBus,
}

impl std::fmt::Debug for VideoSound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoSound").finish_non_exhaustive()
    }
}

impl VideoSound {
    /// Follows the page until shutdown.
    pub async fn run(self, mut stop: Shutdown) {
        if !self.cfg.enabled {
            return;
        }
        let (told, reports) = mpsc::channel(16);
        let events = self.events.subscribe();
        tokio::select! {
            () = stop.wait() => {}
            () = self.listen(told) => {}
            () = self.decide(reports, events) => {}
        }
    }

    /// Passes on what the page says; `None` when nobody listens to it any more.
    async fn listen(&self, told: mpsc::Sender<Option<bool>>) {
        loop {
            if let Some(ws) = self.page().await {
                if let Err(error) = follow(&ws, &self.cfg.allowed_hosts, &told).await {
                    tracing::debug!(%error, "the YouTube page is not listened to any more");
                }
                if told.send(None).await.is_err() {
                    return;
                }
            }
            tokio::time::sleep(LOOK).await;
        }
    }

    /// The page of YouTube, if a browser runs. Never one of another site.
    async fn page(&self) -> Option<String> {
        let list = cdp::http_get(self.cfg.devtools_port, "/json/list", BUDGET).await;
        let mut pages = cdp::parse_targets(&list.ok()?);
        pages.retain(|page| is_our_page(&page.url, &self.cfg.allowed_hosts));
        cdp::pick_page(&pages, |_| true)
    }

    async fn decide(
        &self,
        mut reports: mpsc::Receiver<Option<bool>>,
        mut events: Receiver<CoreEvent>,
    ) {
        // What the page said last; `None` while it says nothing.
        let mut page: Option<bool> = None;
        let mut heard = false;
        let mut starts_at: Option<Instant> = None;
        loop {
            let settled = async {
                match starts_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => pending().await,
                }
            };
            tokio::select! {
                // On a busy machine the end of a sound can be there together with
                // the end of the wait. What the page said comes first.
                biased;
                report = reports.recv() => {
                    let Some(report) = report else { return };
                    page = report;
                    if page != Some(true) {
                        starts_at = None;
                    } else if !heard {
                        starts_at.get_or_insert_with(|| Instant::now() + SETTLE);
                    }
                    if page == Some(false) && std::mem::take(&mut heard) {
                        self.announce(false);
                    }
                }
                () = settled => {
                    starts_at = None;
                    heard = true;
                    self.announce(true);
                    self.pause_music();
                }
                event = events.recv() => match event {
                    Ok(CoreEvent::Video(status)) if page.is_none() => {
                        let was = std::mem::replace(&mut heard, status.is_heard());
                        if heard && !was {
                            self.pause_music();
                        }
                    }
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                },
            }
        }
    }

    /// Tells the rest of the car at once. The phone gives way to a video by
    /// this, and may play again after it.
    fn announce(&self, heard: bool) {
        let video = self.video.clone();
        tokio::spawn(async move { video.announce(heard).await });
    }

    /// In a task of its own: Spotify can take seconds, and a call that is cut off
    /// could lose a renewed sign-in.
    fn pause_music(&self) {
        self.wishes.note();
        let (music, wishes) = (self.music.clone(), self.wishes.clone());
        let wish = wishes.count();
        let (android, chosen) = (self.android.clone(), self.wishes.clone());
        tokio::spawn(async move {
            if android.is_ready().await
                && chosen.count() == wish
                && let Err(e) = android.pause_music().await
            {
                tracing::debug!(kind = e.kind(), "Android's music was not stopped");
            }
        });
        tokio::spawn(async move {
            let mut retries = RETRIES.into_iter();
            // Whoever is chosen meanwhile plays.
            while wishes.count() == wish {
                let done = match music_plays(music.as_ref()).await {
                    Ok(true) if wishes.count() == wish => music.pause().await,
                    Ok(_) => return,
                    Err(e) => Err(e),
                };
                let Err(e) = done else {
                    tracing::info!("the music is paused: a video plays");
                    return;
                };
                tracing::debug!(kind = e.kind(), "the music did not pause for the video");
                match retries.next() {
                    Some(wait) if e.is_retryable() => tokio::time::sleep(wait).await,
                    _ => return,
                }
            }
        });
    }
}

/// Opens a session with the page, lets the script run in it, now and in every
/// document that follows, and passes on what it says until the session ends. A
/// sign-in page or another foreign site is left alone.
async fn follow(
    ws: &str,
    allowed: &[String],
    told: &mpsc::Sender<Option<bool>>,
) -> Result<(), CdpError> {
    let mut page = CdpSocket::connect(ws).await?;
    // The script below only runs while the first is on, and a new document only
    // gets the function while the second is.
    page.call("Page.enable", json!({}), BUDGET).await?;
    page.call("Runtime.enable", json!({}), BUDGET).await?;
    let binding = json!({"name": BINDING, "executionContextName": WORLD});
    page.call("Runtime.addBinding", binding, BUDGET).await?;
    // Not waited for: the first report may come before the answer.
    let script = json!({"source": SCRIPT, "worldName": WORLD, "runImmediately": true});
    page.send("Page.addScriptToEvaluateOnNewDocument", script)
        .await?;
    loop {
        let event = page.next_event().await?;
        if is_elsewhere(&event, allowed) {
            return Ok(());
        }
        if let Some(on) = report(&event)
            && told.send(Some(on)).await.is_err()
        {
            return Ok(());
        }
    }
}

/// Whether the page went to a site that is not ours.
fn is_elsewhere(event: &cdp::Event, allowed: &[String]) -> bool {
    let frame = &event.params["frame"];
    event.method == "Page.frameNavigated"
        && frame["parentId"].is_null()
        && frame["url"]
            .as_str()
            .is_some_and(|url| !is_our_page(url, allowed))
}

/// Whether a video is heard, if the event says that.
fn report(event: &cdp::Event) -> Option<bool> {
    if event.method != "Runtime.bindingCalled" || event.params["name"] != BINDING {
        return None;
    }
    match event.params["payload"].as_str()? {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
