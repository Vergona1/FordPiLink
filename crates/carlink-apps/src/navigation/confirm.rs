//! Looks whether guidance began after a link. An app that has only just started may
//! take the link, show its map and forget the route. Then the link is sent once more,
//! and never while a route runs or when the driver does something in the app.
//!
//! This needs the link to our app in Android. Without it nobody can look, and
//! nothing is sent again.

use super::*;
use crate::app_screen::Screen;
use crate::waydroid::transport_b_uri;

/// Pause between two looks.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// The app shows its map without a route in this many looks in a row: it is ready,
/// and has had time to work out a route.
const PLAIN_LOOKS: u32 = 5;
/// How long the app is watched after each of the two links.
const WATCHED: Duration = Duration::from_secs(60);

/// What one look at a navigation app shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shown {
    /// A route runs.
    Route,
    /// The map without a route.
    Plain,
    /// Another page, a question, or it still loads.
    Other,
    /// It is not in front, or nobody can look now.
    Nothing,
}

/// What follows from the looks so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Wait,
    Began,
    /// The app is ready and has no route. `again`: the link may be sent again.
    Lost {
        again: bool,
    },
}

#[derive(Debug, Default)]
struct Looks {
    /// Plain maps in a row.
    plain: u32,
    /// The map was there at least once.
    ready: bool,
    /// Something came after it: the app has reacted, or the driver has.
    touched: bool,
}

impl Looks {
    fn see(&mut self, shown: Shown) -> Verdict {
        match shown {
            Shown::Route => return Verdict::Began,
            Shown::Plain => {
                self.ready = true;
                self.plain += 1;
            }
            Shown::Other => {
                self.touched |= self.ready;
                self.plain = 0;
            }
            Shown::Nothing => self.plain = 0,
        }
        if self.plain >= PLAIN_LOOKS {
            Verdict::Lost {
                again: !self.touched,
            }
        } else {
            Verdict::Wait
        }
    }
}

/// A link that should have started a route.
pub(super) struct Link {
    pub app: NavApp,
    pub uri: String,
    /// The destination it is for.
    pub to: Uuid,
    /// The number of [`NavigationService::overtake`].
    pub mine: u64,
}

/// What is needed beside the service, which the task may outlive.
struct Watch {
    control: NavControl,
    turn: Arc<AsyncMutex<()>>,
    host: Arc<dyn AndroidHost>,
    link: Link,
}

impl NavigationService {
    /// Watches in the background whether the route of `link` runs. Another
    /// destination or a cancel ends that.
    pub(super) fn confirm_guidance(&self, link: Link, sent: Sent) {
        let Some(control) = self.control.clone() else {
            return;
        };
        let mut overtaken = self.overtaken.subscribe();
        let (events, status) = (self.events.clone(), self.status.clone());
        let (app, to, mine) = (link.app, link.to, link.mine);
        let watch = Watch {
            control,
            turn: self.turn.clone(),
            host: self.host.clone(),
            link,
        };
        tokio::spawn(async move {
            let missing = tokio::select! {
                biased;
                _ = overtaken.wait_for(|n| *n != mine) => return,
                missing = watch.run(sent) => missing,
            };
            if !missing {
                return;
            }
            let now = {
                let mut s = lock(&status);
                if !s.navigating || s.destination.as_ref().is_none_or(|d| d.id != to) {
                    return;
                }
                s.navigating = false;
                s.clone()
            };
            events.publish(CoreEvent::Nav(now));
            let name = app.display_name();
            events.toast(
                ToastLevel::Warning,
                format!("{name} did not start the route. Choose the destination again"),
            );
        });
    }
}

impl Watch {
    /// `true` when the app surely has no route in the end.
    async fn run(&self, sent: Sent) -> bool {
        let app = self.link.app;
        if !sent.arrives(Some(&self.control.shared_screen()), app).await {
            // That was told already.
            return false;
        }
        for last in [false, true] {
            // The turn is kept from the last look until the link is there, so that
            // nothing changes in the app in between.
            let Some((again, _turn)) = self.lost().await else {
                return false;
            };
            if last || !again {
                tracing::info!(app = app.display_name(), last, "the route did not start");
                return true;
            }
            tracing::info!(
                app = app.display_name(),
                "the app lost the destination; it is sent once more"
            );
            // Seen to work in Waze at the second try: `waze://`, not its web link.
            let uri = transport_b_uri(app, &self.link.uri);
            let uri = uri.unwrap_or_else(|_| self.link.uri.clone());
            match self.host.send_link(app, &uri).await {
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(kind = e.kind(), "the destination was not taken again");
                    return true;
                }
            }
        }
        true
    }

    /// Looks until the app surely has no route. `None` when guidance began, or when
    /// that cannot be told.
    async fn lost(&self) -> Option<(bool, OwnedMutexGuard<()>)> {
        let mut looks = Looks::default();
        let until = tokio::time::Instant::now() + WATCHED;
        while tokio::time::Instant::now() < until {
            sleep(LOOK_EVERY).await;
            // Not while the app is operated.
            let Ok(turn) = self.turn.clone().try_lock_owned() else {
                looks.plain = 0;
                continue;
            };
            match looks.see(look_at(&self.control, self.link.app).await) {
                Verdict::Wait => {}
                Verdict::Began => {
                    tracing::info!(app = self.link.app.display_name(), "guidance has begun");
                    return None;
                }
                Verdict::Lost { again } => return Some((again, turn)),
            }
        }
        None
    }
}

/// One look at an app that should be in front.
pub(super) async fn look_at(control: &NavControl, app: NavApp) -> Shown {
    if !control.is_ready() {
        return Shown::Nothing;
    }
    match app {
        NavApp::Waze => match control.waze().shows().await {
            Some(Shows::Drive) => Shown::Route,
            Some(Shows::Map) => Shown::Plain,
            Some(Shows::Other) => Shown::Other,
            None => Shown::Nothing,
        },
        NavApp::GoogleMaps => {
            let screen = control.screen();
            let seen = timeout(CHECK, async {
                let lines = screen.guidance(app).await?;
                let screen = screen.look(app).await?;
                ServiceResult::Ok((lines, screen))
            });
            match seen.await {
                Ok(Ok((lines, screen))) => shown_in_maps(&lines, &screen),
                _ => Shown::Nothing,
            }
        }
    }
}

fn shown_in_maps(lines: &[String], screen: &Screen) -> Shown {
    if read_notification(lines).is_some() || read_screen(screen).is_some() {
        Shown::Route
    } else if has_search_box(screen) {
        Shown::Plain
    } else {
        Shown::Other
    }
}

/// The box "Search here" is on the map only while no route runs. UNCONFIRMED on the
/// Pi. When it is not found nothing is sent again.
fn has_search_box(screen: &Screen) -> bool {
    screen.nodes.iter().any(|n| {
        let named = [&n.text, &n.desc]
            .iter()
            .any(|t| t.trim().eq_ignore_ascii_case("search here"));
        named || n.res.starts_with("search_omnibox")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_screen::Node;

    fn verdict(shown: &[Shown]) -> Verdict {
        let mut looks = Looks::default();
        let mut last = Verdict::Wait;
        for s in shown {
            last = looks.see(*s);
        }
        last
    }

    #[test]
    fn only_a_map_that_stays_plain_has_lost_the_link() {
        use Shown::{Nothing, Other, Plain, Route};
        let lost = |again| Verdict::Lost { again };
        assert_eq!(verdict(&[Other, Nothing, Other, Route]), Verdict::Began);
        assert_eq!(verdict(&[Plain; 4]), Verdict::Wait);
        assert_eq!(verdict(&[Plain; 5]), lost(true));
        // It still loads, or did not answer once.
        let slow = [Other, Other, Plain, Nothing, Plain, Plain, Plain, Plain];
        assert_eq!(verdict(&slow), Verdict::Wait);
        assert_eq!(verdict(&[&slow[..], &[Plain]].concat()), lost(true));
        // A page after the map: the driver may have said no to the route.
        let no = [Plain, Other, Plain, Plain, Plain, Plain, Plain];
        assert_eq!(verdict(&no), lost(false));
    }

    #[test]
    fn google_maps_is_read_from_its_notification_and_its_screen() {
        let screen = |texts: &[&str]| Screen {
            look: 1,
            nodes: texts
                .iter()
                .map(|t| Node {
                    text: (*t).into(),
                    ..Node::default()
                })
                .collect(),
        };
        let start = screen(&["Search here", "Restaurants"]);
        assert_eq!(shown_in_maps(&[], &start), Shown::Plain);
        let lines = [
            "0.5 mi",
            "Haymarket / A4",
            "15 min \u{b7} 2.4 mi \u{b7} 9:14 AM ETA",
        ];
        let lines = lines.map(str::to_owned);
        assert_eq!(shown_in_maps(&lines, &start), Shown::Route);
        assert_eq!(shown_in_maps(&[], &screen(&["Start"])), Shown::Other);
    }
}
