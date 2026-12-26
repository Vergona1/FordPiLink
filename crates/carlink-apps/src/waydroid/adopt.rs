//! An Android that runs although this daemon does not know its session: `waydroid`
//! has forgotten it, or the daemon was started anew. The driver's route may run in
//! it, so it is neither ended nor told another density without need.

use super::heal::is_too_old;
use super::{Waydroid, helper_detail, scale_for};
use crate::android_health::{Look, Phase};
use crate::android_size::Drawing;
use crate::sharpness::{FLOOR, STEP};
use carlink_core::config::MapQuality;

impl Waydroid {
    /// The session is one of our own, and its process still runs.
    fn own_session(&self) -> bool {
        let mut st = self.lock();
        let ours = st.session.as_mut();
        ours.is_some_and(|s| matches!(s.try_wait(), Ok(None)))
    }

    /// Our session was started and has not been ready yet.
    pub(super) fn still_starts(&self) -> bool {
        self.own_session() && !self.lock().was_ready
    }

    /// `waydroid` says that nothing runs. It says so too when its service was started
    /// anew, and Android runs on then. `true` when Android itself works, or was up
    /// and is there: whether that one is lost is for [`crate::android_health`].
    pub(super) async fn goes_on(&self) -> bool {
        let socket = self.socket();
        let (phase, same) = self.health(|h, _| (h.phase(), h.draws_on(socket)));
        if !same || matches!(phase, Phase::Restarting | Phase::GaveUp) {
            return false;
        }
        let was_up = phase != Phase::Off;
        let out = match self.help(&["android-state"]).await {
            Ok(out) if is_too_old(&out) => return false,
            Ok(out) if out.success => out,
            // Nothing follows from no answer.
            _ => return was_up,
        };
        if !out.stdout.contains("container=") {
            return false;
        }
        match Look::parse(&out.stdout) {
            Look::Runs(facts) if facts.booted && facts.works => true,
            Look::Runs(_) | Look::Unknown => {
                self.doubt();
                was_up
            }
            Look::Asleep | Look::Stopped => false,
        }
    }

    /// Ends what is left before a new session starts. Our own session goes first: its
    /// process does not notice that Android is gone, and no other starts beside it.
    pub(super) async fn make_room(&self) {
        if self.still_starts() {
            // A start that was broken off: it is only awaited again.
            return;
        }
        if self.own_session() {
            self.end_session().await;
        }
        self.clear_leftover().await;
    }

    /// The scale has to stay: apps may be open. In a session that somebody else
    /// started nobody knows.
    pub(super) fn scale_stays(&self) -> bool {
        let (opened, free) = {
            let st = self.lock();
            (st.opened, st.scale_is_free)
        };
        !free && (opened || !self.own_session())
    }

    /// The scale with which an Android from before this daemon draws. `Ok(None)` when
    /// it is none of ours, `Err` when Android does not answer yet.
    pub(super) async fn scale_from_before(
        &self,
        area: (u32, u32),
        zoom: u16,
    ) -> Result<Option<u16>, ()> {
        if self.own_session() {
            return Ok(None);
        }
        let out = match self.help(&["density"]).await {
            Ok(out) if out.success => out,
            Ok(out) if is_too_old(&out) => return Ok(None),
            Ok(out) => {
                let detail = helper_detail(&out.stderr);
                tracing::warn!(%detail, "Android did not tell its density");
                return Err(());
            }
            Err(e) => {
                tracing::warn!(error = %e, "Android did not tell its density");
                return Err(());
            }
        };
        let now = out.stdout.trim().strip_prefix("density=");
        let now = now.and_then(|d| d.parse::<u32>().ok());
        // Those of now first: two may round to the same density.
        let (usual, wide) = self.scales();
        let any = MapQuality::ALL.map(|q| self.scales_of(q));
        let any = any.into_iter().flat_map(|(usual, wide)| [usual, wide]);
        // "Automatic" may have had another one then.
        let steps = (FLOOR..=100).step_by(usize::from(STEP));
        let has = |s: &u16| Some(Drawing::of(area, zoom, *s).density) == now;
        Ok([usual, wide].into_iter().chain(any).chain(steps).find(has))
    }

    /// Android draws with another scale than the one of this part of the screen and of
    /// the chosen map quality, because apps were open when one of them changed.
    pub fn has_other_scale(&self) -> bool {
        let (usual, wide) = self.scales();
        let applied = self.lock().applied;
        applied.is_some_and(|(width, _, _, scale)| scale != scale_for(width, usual, wide))
    }

    /// Takes the scale that belongs to this part of the screen. Apps build their
    /// screen anew for it: only for when no route runs.
    pub async fn take_scale(&self) {
        self.lock().scale_is_free = true;
        self.fit_area().await;
        self.lock().scale_is_free = false;
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::Fakes;
    use super::*;

    const WORKS: &str = "container=RUNNING\nboot=1\npicture=over\ncomposer=running\n\
                         flinger=running\nstarts=1\nwindow=found\nactivity=found\n";
    const BROKEN: &str = "container=RUNNING\nboot=1\npicture=over\ncomposer=restarting\n\
                          window=missing\nactivity=missing\n";
    const LARGEST: Option<(u32, u32)> = Some((1920, 882));

    impl Fakes {
        fn put(&self, name: &str, text: &str) {
            std::fs::write(self.dir.path().join(name), text).unwrap();
        }
    }

    #[tokio::test]
    async fn an_android_that_waydroid_forgot_is_not_ended() {
        let f = Fakes::with_screen();
        f.put("wayland-test", "one");
        f.put("state", WORKS);
        f.android.launch("com.waze").await.unwrap();
        // The container service was started anew.
        f.flag("down");
        assert!(f.android.refresh().await);
        assert_eq!(*f.android.phase().borrow(), Phase::Up);
        f.android.launch("com.waze").await.unwrap();
        // One bad look is not for the tap to judge.
        f.put("state", BROKEN);
        assert!(f.android.refresh().await);
        f.android.ensure_ready().await.unwrap();
        for ends in ["android-stop", "session"] {
            assert!(f.calls(ends).is_empty(), "{ends}");
        }
        // Without its screen it is lost.
        f.put("wayland-test", "another");
        assert!(!f.android.goes_on().await);
    }

    #[tokio::test]
    async fn a_daemon_that_is_new_too_finds_the_android_that_works() {
        let f = Fakes::new();
        f.flag("down");
        f.put("state", WORKS);
        f.android.launch("com.waze").await.unwrap();
        assert!(f.calls("android-stop").is_empty() && f.calls("session").is_empty());
        // One that does not work is of no use.
        let f = Fakes::new();
        f.flag("down");
        f.put("state", BROKEN);
        assert!(!f.android.goes_on().await);
        f.android.ensure_ready().await.unwrap_err();
        assert_eq!(f.calls("android-stop").len(), 1);
    }

    #[tokio::test]
    async fn our_old_session_goes_before_a_new_one_starts() {
        let f = Fakes::new();
        f.flag("down");
        f.android.ensure_ready().await.unwrap();
        assert!(f.android.own_session());
        // Android is gone, and the process of its session does not notice.
        f.flag("deaf");
        f.flag("down");
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        assert!(!f.android.refresh().await);
        assert!(f.android.own_session());
        f.android.ensure_ready().await.unwrap();
        assert_eq!(f.calls("session start").len(), 2);
        assert_eq!(f.calls("session stop").len(), 1);
    }

    #[tokio::test]
    async fn a_new_daemon_keeps_the_density_of_an_android_that_runs() {
        for (density, width, scale) in [
            ("density=216\n", 1920, 80),
            ("density=189\n", 1334, 70),
            // A step that only "Automatic" has.
            ("density=176\n", 1920, 65),
            // None of ours: this Android has never had a size.
            ("density=240\n", 1920, 70),
        ] {
            let f = Fakes::new();
            f.put("density", density);
            // First the part it has, then the other one. Nothing was opened by this
            // daemon.
            let mut expected = Vec::new();
            for width in [width, 1920 + 1334 - width] {
                f.android.set_screen((width, 882), LARGEST);
                f.android.ensure_ready().await.unwrap();
                expected.push(format!("area {} 882 100 {scale}", width - 148));
            }
            assert_eq!(f.calls("area"), expected);
            assert_eq!(f.calls("density").len(), 1);
        }
    }

    #[tokio::test]
    async fn the_scale_of_the_other_part_is_taken_when_that_is_allowed() {
        let f = Fakes::new();
        f.android.set_screen((1334, 882), LARGEST);
        f.android.launch("com.waze").await.unwrap();
        assert!(!f.android.has_other_scale());
        f.android.set_screen((1920, 882), LARGEST);
        f.android.ensure_ready().await.unwrap();
        assert_eq!(f.calls("area").last().unwrap(), "area 1772 882 100 80");
        assert!(f.android.has_other_scale());
        f.android.take_scale().await;
        assert_eq!(f.calls("area").last().unwrap(), "area 1772 882 100 70");
        assert!(!f.android.has_other_scale() && f.android.scale_stays());
    }

    #[tokio::test]
    async fn the_map_quality_waits_for_an_open_app_and_not_for_a_later_start() {
        let f = Fakes::new();
        // Before the first app it counts at once.
        f.android.set_map_quality(MapQuality::Sharp).await;
        f.android.set_screen((1334, 882), LARGEST);
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(f.calls("area"), ["area 1186 882 100 90"]);
        let mut news = f.android.quality_news();
        news.borrow_and_update();
        f.android.set_map_quality(MapQuality::Smooth).await;
        assert!(f.android.has_other_scale());
        assert!(news.has_changed().unwrap());
        assert_eq!(f.calls("area").len(), 1, "a route may run");
        f.android.take_scale().await;
        assert_eq!(f.calls("area").last().unwrap(), "area 1186 882 100 70");
        let scales = |quality: MapQuality| quality.scales(80, 70);
        assert_eq!(scales(MapQuality::Sharp), (90, 75));
        assert_eq!(scales(MapQuality::Smooth), (70, 60));
        assert_eq!(MapQuality::Sharp.scales(100, 100), (100, 100));
        assert!(!f.android.has_other_scale());
        // The same again changes nothing.
        f.android.set_map_quality(MapQuality::Smooth).await;
        assert_eq!(f.calls("area").len(), 2);
    }

    #[tokio::test]
    async fn a_map_draws_anew_after_a_change_of_size() {
        for (package, on, times) in [
            ("com.waze", true, 1),
            ("com.waze", false, 0),
            ("com.example.game", true, 0),
        ] {
            let f = Fakes::with_config(|c| c.redraw_after_resize = on);
            f.put("redraws", "redrawn\n");
            f.android.set_screen((1334, 882), LARGEST);
            f.android.launch(package).await.unwrap();
            assert!(f.calls("redraw").is_empty(), "it draws for the first time");
            f.android.set_screen((1920, 882), LARGEST);
            f.android.ensure_ready().await.unwrap();
            assert_eq!(f.calls("redraw").len(), times, "{package} {on}");
            f.android.ensure_ready().await.unwrap();
            assert_eq!(f.calls("redraw").len(), times, "nothing changed");
            assert_eq!(f.calls("open").len(), 1, "it came back by itself");
        }
        assert!(!carlink_core::config::WaydroidConfig::default().redraw_after_resize);
    }

    #[tokio::test]
    async fn a_map_app_that_was_hidden_and_did_not_come_back_is_opened_again() {
        for (answer, opened) in [("hidden\n", 2), ("", 2), ("other\n", 1), ("redrawn\n", 1)] {
            let f = Fakes::with_config(|c| c.redraw_after_resize = true);
            f.put("redraws", answer);
            f.android.set_screen((1334, 882), LARGEST);
            f.android.launch("com.waze").await.unwrap();
            f.android.set_screen((1920, 882), LARGEST);
            f.android.ensure_ready().await.unwrap();
            assert_eq!(f.calls("open").len(), opened, "{answer:?}");
        }
    }
}
