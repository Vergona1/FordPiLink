//! [`DestinationRouter`]: one entry point for destinations that come from the
//! phone (HTTP API, Share Sheet) and the keyboard fallback.
//!
//! Arrival policy (spec 09 section 5.2): with no guidance running and
//! `nav.auto_start` set, a fresh destination starts at once. Otherwise it waits
//! for a tap. A destination older than `nav.stale_after_hours` is only stored.

use std::sync::Arc;

use carlink_core::config::Config;
use carlink_core::event::EventBus;
use carlink_core::nav::{
    Destination, DestinationSource, GeoPoint, NavAction, NavApp, NavDelivery, NavOutcome,
    NavRequest, Passthrough,
};
use carlink_core::services::Navigator;
use carlink_core::time::unix_ms;
use carlink_core::{ServiceError, ServiceResult, ToastLevel};

use crate::links;
use crate::navigation::NavigationService;
use crate::uri::parse_input;
use crate::waydroid::{AndroidHost, AndroidKey};

/// A destination as submitted by a phone (HTTP `POST /api/v1/destination`).
#[derive(Debug, Clone, PartialEq)]
pub struct Submission {
    /// Text or URL as shared.
    pub input: String,
    /// Coordinates the phone already knows (override parsing when both given).
    pub lat: Option<f64>,
    /// See `lat`.
    pub lon: Option<f64>,
    /// Label the phone already knows.
    pub label: Option<String>,
    /// Target app; the configured default when `None`.
    pub app: Option<NavApp>,
    /// What to do.
    pub action: NavAction,
    /// When the phone sent it, ms since the Unix epoch.
    pub sent_at_unix_ms: Option<u64>,
    /// Name of the sending phone, for banners.
    pub sender: Option<String>,
    /// Where it came from (Share Sheet shortcut or the web page).
    pub source: DestinationSource,
}

/// Routes destinations to the navigation service. Cheap to clone.
#[derive(Clone)]
pub struct DestinationRouter {
    cfg: Arc<Config>,
    nav: Arc<NavigationService>,
    events: EventBus,
    host: Arc<dyn AndroidHost>,
    http: reqwest::Client,
}

impl std::fmt::Debug for DestinationRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DestinationRouter").finish_non_exhaustive()
    }
}

impl DestinationRouter {
    /// Creates the router.
    pub fn new(
        cfg: Arc<Config>,
        nav: Arc<NavigationService>,
        events: EventBus,
        host: Arc<dyn AndroidHost>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            cfg,
            nav,
            events,
            host,
            http,
        }
    }

    /// Handles a destination from the phone: parse, expand short links, apply
    /// the arrival policy.
    pub async fn submit(&self, submission: Submission) -> ServiceResult<NavOutcome> {
        if submission.input.chars().count() > self.cfg.http.max_input_chars {
            return Err(ServiceError::invalid("input is too long"));
        }
        let mut dest = self.build_destination(&submission).await?;
        let app = submission.app.unwrap_or(self.cfg.nav.default_app);

        if submission.action == NavAction::Save || self.is_stale(&submission) {
            self.nav.remember(&dest)?;
            return Ok(outcome(NavDelivery::Saved, dest, app));
        }
        if submission.action == NavAction::Preview {
            let req = NavRequest {
                destination: dest,
                app: Some(app),
                action: NavAction::Preview,
                replace_active: false,
            };
            return self.nav.navigate(req).await;
        }
        let auto = self.cfg.nav.auto_start && !self.nav.is_navigating();
        if auto {
            let out = self
                .nav
                .navigate(NavRequest {
                    destination: dest,
                    app: Some(app),
                    action: NavAction::Navigate,
                    replace_active: false,
                })
                .await?;
            self.announce(&submission, &out);
            return Ok(out);
        }
        // Keep the sender name for the banner.
        dest.sender = submission.sender.clone();
        self.nav.park(dest.clone(), app, NavAction::Navigate);
        Ok(outcome(NavDelivery::PendingConfirm, dest, app))
    }

    /// The Go / Dismiss answer of the arrival banner.
    pub async fn resolve_arrival(&self, id: uuid::Uuid, accept: bool) -> ServiceResult<NavOutcome> {
        let pending = self
            .nav
            .take_pending(id)
            .ok_or_else(|| ServiceError::not_found("that destination is no longer waiting"))?;
        if pending.again && accept {
            return self.nav.go_on(pending.destination, pending.app).await;
        }
        if !accept {
            self.nav.remember(&pending.destination)?;
            return Ok(outcome(
                NavDelivery::Saved,
                pending.destination,
                pending.app,
            ));
        }
        // A tap on the banner is the confirmation that replaces the route.
        self.nav
            .navigate(NavRequest {
                destination: pending.destination,
                app: Some(pending.app),
                action: pending.action,
                replace_active: true,
            })
            .await
    }

    /// Asks on the screen whether the route of the last drive goes on (see
    /// [`NavigationService::offer_again`]). The answer comes to
    /// [`DestinationRouter::resolve_arrival`].
    pub async fn offer_again(&self, destination: Destination, app: NavApp) -> bool {
        self.nav.offer_again(destination, app).await
    }

    /// See [`NavigationService::is_under_way`].
    pub fn is_under_way(&self) -> bool {
        self.nav.is_under_way()
    }

    /// Types text into the focused Android field (keyboard fallback).
    pub async fn type_text(&self, text: &str) -> ServiceResult<()> {
        self.host.type_text(text).await
    }

    /// Presses Enter or Backspace in the focused Android field.
    pub async fn type_key(&self, key: AndroidKey) -> ServiceResult<()> {
        self.host.press(key).await
    }

    /// The bus the router publishes to (tests listen on it).
    #[cfg(test)]
    pub(crate) fn events_for_test(&self) -> &EventBus {
        &self.events
    }

    /// Tells the screen that a phone destination started (phone sources only).
    fn announce(&self, submission: &Submission, out: &NavOutcome) {
        if !matches!(out.status, NavDelivery::Started | NavDelivery::NeedsTap) {
            return;
        }
        self.events.toast(
            ToastLevel::Info,
            match submission
                .sender
                .as_deref()
                .and_then(clean_label)
                .as_deref()
            {
                Some(s) => format!("Navigating to {} (from {s})", out.destination.label),
                None => format!("Navigating to {}", out.destination.label),
            },
        );
    }

    fn is_stale(&self, submission: &Submission) -> bool {
        let Some(sent) = submission.sent_at_unix_ms else {
            return false;
        };
        let max_age_ms = u64::from(self.cfg.nav.stale_after_hours) * 3_600_000;
        unix_ms().saturating_sub(sent) > max_age_ms
    }

    async fn build_destination(&self, submission: &Submission) -> ServiceResult<Destination> {
        let mut parsed = parse_input(&submission.input);
        if let Some(url) = parsed.needs_expansion.clone() {
            // Keep what the shared text said before the expansion: the label
            // and the share URL still identify the place if the re-parse does not.
            let label_before = parsed.label.clone();
            let passthrough_before = parsed.passthrough.clone();
            match links::expand(&self.http, &self.cfg.nav.link_expansion, &url).await {
                Ok(final_url) => {
                    let mut again = parse_input(&final_url);
                    if again.label.is_none() {
                        again.label = label_before;
                    }
                    if again.passthrough.is_none() {
                        again.passthrough = passthrough_before;
                    }
                    parsed = again;
                }
                Err(e) => {
                    tracing::info!(kind = e.kind(), "short link not expanded");
                }
            }
        }
        let coords = explicit_coords(submission).or(parsed.coords);
        let query = parsed.query.clone();
        let passthrough: Option<Passthrough> = parsed.passthrough.clone();
        if coords.is_none() && query.is_none() && passthrough.is_none() {
            return Err(ServiceError::invalid(
                "could not read a destination from the input",
            ));
        }
        // The label comes from the phone and ends up in toasts, banners and
        // the recents file: one printable line of bounded length.
        let label = [
            submission.label.as_deref(),
            parsed.label.as_deref(),
            query.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find_map(clean_label)
        .unwrap_or_else(|| "Destination".to_string());
        let dest = Destination {
            id: uuid::Uuid::new_v4(),
            label,
            coords,
            query,
            passthrough,
            source: submission.source,
            sender: submission.sender.clone(),
            received_unix_ms: unix_ms(),
        };
        if let Some(c) = coords
            && !c.is_valid()
        {
            return Err(ServiceError::invalid("coordinates out of range"));
        }
        // A passthrough-only share keeps no query: the label is a placeholder
        // and must not be searched for in another app.
        Ok(dest)
    }
}

/// Longest label kept, characters.
pub const MAX_LABEL_CHARS: usize = 120;

/// A display label from untrusted text: control characters (newlines, tabs,
/// escapes, bidi-neutral C0/C1 codes) are removed before the length cap.
/// `None` when nothing printable is left.
pub fn clean_label(text: &str) -> Option<String> {
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_LABEL_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn explicit_coords(submission: &Submission) -> Option<GeoPoint> {
    match (submission.lat, submission.lon) {
        (Some(lat), Some(lon)) => {
            let p = GeoPoint::new(lat, lon);
            p.is_valid().then_some(p)
        }
        _ => None,
    }
}

fn outcome(status: NavDelivery, destination: Destination, app: NavApp) -> NavOutcome {
    NavOutcome {
        status,
        destination,
        app,
        candidates: Vec::new(),
        reason: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{RecordingHost, router_for};
    use carlink_core::nav::DestinationSource as Src;

    fn base(input: &str) -> Submission {
        Submission {
            input: input.into(),
            lat: None,
            lon: None,
            label: None,
            app: None,
            action: NavAction::Navigate,
            sent_at_unix_ms: None,
            sender: Some("Dan's iPhone".into()),
            source: Src::Shortcut,
        }
    }

    #[test]
    fn explicit_coordinates_need_both_and_a_valid_range() {
        let base = Submission {
            lat: Some(30.0),
            ..base("x")
        };
        assert!(explicit_coords(&base).is_none());
        let both = Submission {
            lon: Some(-97.0),
            ..base.clone()
        };
        assert_eq!(explicit_coords(&both), Some(GeoPoint::new(30.0, -97.0)));
        let bad = Submission {
            lat: Some(200.0),
            lon: Some(0.5),
            ..base
        };
        assert!(explicit_coords(&bad).is_none());
    }

    #[test]
    fn labels_lose_control_characters_before_the_cap() {
        assert_eq!(
            clean_label("Franklin\u{1b}[2J BBQ\r\n\u{7}").as_deref(),
            Some("Franklin[2J BBQ")
        );
        assert_eq!(clean_label("\n\t\u{0}"), None);
        // Control characters do not use up the 120 characters.
        let noisy = format!("{}{}", "\u{1}".repeat(500), "x".repeat(300));
        assert_eq!(
            clean_label(&noisy).unwrap().chars().count(),
            MAX_LABEL_CHARS
        );
    }

    #[tokio::test]
    async fn phone_label_reaches_the_destination_as_one_clean_line() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost::ready());
        let router = router_for(dir.path(), host);
        let sub = Submission {
            lat: Some(30.2672),
            lon: Some(-97.7431),
            label: Some("Home\nNavigating to Evil\u{1b}[31m".into()),
            action: NavAction::Save,
            ..base("x")
        };
        let out = router.submit(sub).await.unwrap();
        assert_eq!(out.destination.label, "HomeNavigating to Evil[31m");
        assert!(!out.destination.label.chars().any(char::is_control));
        // A label with nothing printable falls back to the next source.
        let sub = Submission {
            lat: Some(30.2672),
            lon: Some(-97.7431),
            label: Some("\u{0}\r\n".into()),
            action: NavAction::Save,
            ..base("Franklin Barbecue")
        };
        let out = router.submit(sub).await.unwrap();
        assert_eq!(out.destination.label, "Franklin Barbecue");
    }

    #[test]
    fn submissions_without_a_place_are_refused_by_parsing() {
        assert_eq!(parse_input("   ").kind, crate::uri::InputKind::Empty);
    }

    #[tokio::test]
    async fn fresh_destination_with_auto_start_starts_and_fires() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost::ready());
        let router = router_for(dir.path(), host.clone());
        let sub = Submission {
            lat: Some(30.2672),
            lon: Some(-97.7431),
            label: Some("Franklin BBQ".into()),
            app: Some(NavApp::Waze),
            ..base("Franklin BBQ")
        };
        let out = router.submit(sub).await.unwrap();
        assert_eq!(out.status, NavDelivery::Started);
        assert_eq!(
            host.fired()[0],
            (
                NavApp::Waze,
                "https://waze.com/ul?ll=30.267200%2C-97.743100&navigate=yes".to_string()
            )
        );
    }

    #[tokio::test]
    async fn while_navigating_a_new_destination_waits_for_a_tap() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost::ready());
        let router = router_for(dir.path(), host.clone());
        let first = Submission {
            lat: Some(30.0),
            lon: Some(-97.0),
            label: Some("First".into()),
            app: Some(NavApp::Waze),
            ..base("First")
        };
        router.submit(first).await.unwrap();
        let second = Submission {
            lat: Some(31.0),
            lon: Some(-98.0),
            label: Some("Second".into()),
            app: Some(NavApp::Waze),
            ..base("Second")
        };
        let mut events = router.events_for_test().subscribe();
        let out = router.submit(second).await.unwrap();
        assert_eq!(out.status, NavDelivery::PendingConfirm);
        assert_eq!(host.fired().len(), 1, "nothing fired without a tap");
        let mut saw_arrival = false;
        while let Ok(ev) = events.try_recv() {
            if matches!(ev, carlink_core::event::CoreEvent::DestinationArrived(_)) {
                saw_arrival = true;
            }
        }
        assert!(saw_arrival);
    }

    #[tokio::test]
    async fn accepting_the_banner_replaces_the_route() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost::ready());
        let router = router_for(dir.path(), host.clone());
        router
            .submit(Submission {
                lat: Some(30.0),
                lon: Some(-97.0),
                label: Some("First".into()),
                app: Some(NavApp::Waze),
                ..base("First")
            })
            .await
            .unwrap();
        let waiting = router
            .submit(Submission {
                lat: Some(31.0),
                lon: Some(-98.0),
                label: Some("Second".into()),
                app: Some(NavApp::Waze),
                ..base("Second")
            })
            .await
            .unwrap();
        let out = router
            .resolve_arrival(waiting.destination.id, true)
            .await
            .unwrap();
        assert_eq!(out.status, NavDelivery::Started);
        assert_eq!(host.fired().len(), 2);
        assert!(host.fired()[1].1.contains("31.000000"));
    }

    #[tokio::test]
    async fn stale_destination_is_saved_not_started() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost::ready());
        let router = router_for(dir.path(), host.clone());
        let two_days_ago = unix_ms() - 2 * 24 * 3_600_000;
        let out = router
            .submit(Submission {
                lat: Some(30.0),
                lon: Some(-97.0),
                label: Some("Old".into()),
                app: Some(NavApp::Waze),
                sent_at_unix_ms: Some(two_days_ago),
                ..base("Old")
            })
            .await
            .unwrap();
        assert_eq!(out.status, NavDelivery::Saved);
        assert!(host.fired().is_empty());
    }

    #[tokio::test]
    async fn waze_text_needs_a_tap_in_waze() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost::ready());
        let router = router_for(dir.path(), host);
        let out = router
            .submit(Submission {
                app: Some(NavApp::Waze),
                ..base("66 Acacia Avenue")
            })
            .await
            .unwrap();
        assert_eq!(out.status, NavDelivery::NeedsTap);
    }

    #[tokio::test]
    async fn passthrough_only_share_keeps_no_query_from_the_label() {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RecordingHost::ready());
        let router = router_for(dir.path(), host);
        // No expansion (offline), so only the share URL is known.
        let sub = Submission {
            app: Some(NavApp::GoogleMaps),
            ..base("https://maps.app.goo.gl/AbCdEf")
        };
        let dest = router.build_destination(&sub).await.unwrap();
        assert!(dest.query.is_none());
        assert!(dest.coords.is_none());
        assert_eq!(dest.label, "Destination");
        assert_eq!(dest.passthrough.unwrap().app, NavApp::GoogleMaps);
    }
}
