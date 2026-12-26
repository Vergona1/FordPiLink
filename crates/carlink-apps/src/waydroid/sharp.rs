//! The scale of the map quality "Automatic", and how a new scale comes to the screen.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use carlink_core::config::MapQuality;
use carlink_core::nav::NavApp;
use tokio::sync::watch;

use super::Waydroid;
use super::opening::{Announced, Mark};
use crate::android_size::is_wide;
use crate::sharpness::{Decision, Key, Look, Memory, Sharpness};

/// The shell covers the app before its picture breaks off ...
const COVER_FIRST: Duration = Duration::from_millis(300);
/// ... and for so long after Android has its new scale. How long an app needs to build
/// its screen anew was never measured: this is a guess.
const COVER_AFTER: Duration = Duration::from_millis(1500);

/// What has to be written, and the turn to write. The card can take seconds, so nobody
/// waits for it, and the newest is what stays.
#[derive(Debug, Default)]
pub(super) struct Unsaved {
    memory: Mutex<Option<Memory>>,
    turn: Mutex<()>,
}

impl Unsaved {
    fn write(&self, file: &std::path::Path) {
        let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        let waiting = self.memory.lock();
        // That lock is gone before the card is asked.
        let memory = waiting.unwrap_or_else(PoisonError::into_inner).take();
        if let Some(memory) = memory
            && let Err(error) = memory.store(file)
        {
            tracing::warn!(%error, "the found map sharpness was not stored");
        }
    }
}

impl Waydroid {
    fn sharp(&self) -> MutexGuard<'_, Sharpness> {
        self.sharpness
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads what the drives before have found, and stores there what this one finds.
    /// `app` is the map that is expected first. Once, before Android starts.
    pub(crate) fn remember_scales_in(&self, file: PathBuf, app: NavApp) {
        let (usual, wide) = (self.cfg.render_scale_pct, self.cfg.render_scale_wide_pct);
        *self.sharp() = Sharpness::new(Memory::load(&file), usual, wide);
        let mut st = self.lock();
        st.scales_file = Some(file);
        st.map.get_or_insert(app);
    }

    fn store_scales(&self, memory: Option<Memory>) {
        let file = self.lock().scales_file.clone();
        let (Some(memory), Some(file)) = (memory, file) else {
            return;
        };
        let unsaved: Arc<Unsaved> = self.unsaved_scales.clone();
        *unsaved
            .memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(memory);
        tokio::task::spawn_blocking(move || unsaved.write(&file));
    }

    /// Waits until the file has the newest.
    #[cfg(test)]
    async fn scales_stored(&self) {
        let (unsaved, file) = (self.unsaved_scales.clone(), self.lock().scales_file.clone());
        let write = move || unsaved.write(&file.unwrap());
        tokio::task::spawn_blocking(write).await.unwrap();
    }

    /// The usual and the wide scale of the map that was opened last.
    pub(super) fn found_scales(&self) -> (u16, u16) {
        let app = self.lock().map.unwrap_or_default();
        let sharp = self.sharp();
        let of = |wide| sharp.wanted(Key { app, wide });
        (of(false), of(true))
    }

    /// The driver chose "Automatic" after another quality.
    pub(super) fn find_scales_anew(&self) {
        let changes = {
            let mut sharp = self.sharp();
            sharp.forget();
            sharp.take_changes()
        };
        self.store_scales(changes);
    }

    pub(crate) fn is_automatic(&self) -> bool {
        self.lock().quality == Some(MapQuality::Automatic)
    }

    /// How fine Android draws, per cent.
    pub fn map_scale(&self) -> Option<u16> {
        self.lock().applied.map(|(_, _, _, scale)| scale)
    }

    /// Android shows its picture in the wide part of the screen.
    pub(crate) fn is_wide(&self) -> bool {
        let applied = self.lock().applied;
        applied.is_some_and(|(width, ..)| is_wide(width))
    }

    /// One second of the map in front, see [`Sharpness::tick`].
    pub(crate) fn judge(&self, look: &Look) -> Option<Decision> {
        self.judge_at(Instant::now(), look)
    }

    fn judge_at(&self, now: Instant, look: &Look) -> Option<Decision> {
        let (decision, changes) = {
            let mut sharp = self.sharp();
            (sharp.tick(now, look), sharp.take_changes())
        };
        if changes.is_some() {
            self.store_scales(changes);
        }
        if decision.is_some_and(|d| d.from != d.to) {
            self.scale_news.send_modify(|n| *n += 1);
        }
        decision
    }

    /// Changes when "Automatic" may want another scale, by itself or for another app.
    pub(crate) fn scale_news(&self) -> watch::Receiver<u64> {
        self.scale_news.subscribe()
    }

    pub(crate) fn loses_route(&self, app: NavApp) -> bool {
        self.sharp().loses_route(app)
    }

    pub(crate) fn note_lost_route(&self, app: NavApp) {
        let changes = {
            let mut sharp = self.sharp();
            sharp.note_lost_route(app);
            sharp.take_changes()
        };
        self.store_scales(changes);
    }

    /// The app that builds its screen anew for a new scale.
    pub(crate) fn refitting(&self) -> watch::Receiver<Mark> {
        self.refitting.subscribe()
    }

    /// An app is open: a map may have another scale than the one before it.
    pub(super) fn note_front_changed(&self) {
        if self.is_automatic() {
            self.scale_news.send_modify(|n| *n += 1);
        }
    }

    /// [`Self::take_scale`] under the opening picture of the app in front, so that the
    /// driver does not see how the app builds its screen anew.
    pub(crate) async fn take_scale_covered(&self) {
        // One that Android refused is tried again and again: not under a cover each time.
        let package = {
            let st = self.lock();
            st.last.clone().filter(|_| !st.scale_refused)
        };
        let Some(package) = package else {
            self.take_scale().await;
            let refused = self.has_other_scale();
            self.lock().scale_refused &= refused;
            return;
        };
        let number = self.number();
        self.refitting.send_replace(Some((number, package)));
        let _cover = Announced {
            marks: self.refitting.clone(),
            number,
        };
        tokio::time::sleep(COVER_FIRST).await;
        self.take_scale().await;
        let refused = self.has_other_scale();
        self.lock().scale_refused = refused;
        if !refused {
            tokio::time::sleep(COVER_AFTER).await;
        }
    }

    /// This app comes next. Before the first one the scale can still follow it.
    pub(super) async fn expect(&self, package: &str) {
        let maps = [NavApp::Waze, NavApp::GoogleMaps];
        let Some(app) = maps.into_iter().find(|app| app.package() == package) else {
            return;
        };
        self.lock().map = Some(app);
        if self.is_automatic() && !self.scale_stays() {
            self.fit_area().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::Fakes;
    use super::*;

    const LARGEST: Option<(u32, u32)> = Some((1920, 882));

    fn found(f: &Fakes, text: &str) {
        let file = f.dir.path().join("sharp.json");
        std::fs::write(&file, text).unwrap();
        f.android.remember_scales_in(file, NavApp::Waze);
    }

    #[tokio::test]
    async fn the_first_map_opens_with_the_scale_that_was_found_for_it() {
        let f = Fakes::new();
        found(
            &f,
            r#"{"found":{"waze wide":{"scale":65},"google_maps wide":{"scale":75}}}"#,
        );
        f.android.set_map_quality(MapQuality::Automatic).await;
        f.android.set_screen((1920, 882), LARGEST);
        // Android starts before anybody knows which app comes.
        f.flag("down");
        f.android.ensure_ready().await.unwrap();
        f.android
            .launch("com.google.android.apps.maps")
            .await
            .unwrap();
        let areas = f.calls("area");
        assert_eq!(areas.last().unwrap(), "area 1772 882 100 75");
        assert_eq!(f.android.map_scale(), Some(75));
        assert!(f.android.is_wide() && !f.android.has_other_scale());
        // The other map keeps it for now: a route may run.
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(f.calls("area").len(), areas.len());
        assert!(f.android.has_other_scale());
        f.android.take_scale().await;
        assert_eq!(f.calls("area").last().unwrap(), "area 1772 882 100 65");
        // An app without a map changes nothing.
        f.android.launch("com.spotify.music").await.unwrap();
        assert!(!f.android.has_other_scale());
    }

    #[tokio::test]
    async fn a_new_scale_comes_under_the_picture_of_the_app() {
        let f = Fakes::new();
        found(&f, "{}");
        f.android.set_map_quality(MapQuality::Automatic).await;
        f.android.set_screen((1920, 882), LARGEST);
        f.android.launch("com.waze").await.unwrap();
        f.android.set_map_quality(MapQuality::Smooth).await;
        let before = f.calls("area").len();
        let mut marks = f.android.refitting();
        let (android, seen) = (f.android.clone(), async {
            marks.changed().await.unwrap();
            let (_, package) = marks.borrow_and_update().clone().unwrap();
            assert_eq!(package, "com.waze");
            assert_eq!(f.calls("area").len(), before, "the cover is first");
            marks.changed().await.unwrap();
            assert!(marks.borrow().is_none());
            assert_eq!(f.calls("area").len(), before + 1);
        });
        tokio::join!(android.take_scale_covered(), seen);
        assert_eq!(f.android.map_scale(), Some(60));
    }

    #[tokio::test]
    async fn a_scale_that_android_refuses_covers_the_map_only_once() {
        let f = Fakes::new();
        f.android.set_map_quality(MapQuality::Automatic).await;
        f.android.set_screen((1920, 882), LARGEST);
        f.android.launch("com.waze").await.unwrap();
        f.android.set_map_quality(MapQuality::Smooth).await;
        f.flag("refuse");
        let mut marks = f.android.refitting();
        f.android.take_scale_covered().await;
        assert!(marks.has_changed().unwrap());
        marks.borrow_and_update();
        f.android.take_scale_covered().await;
        assert!(!marks.has_changed().unwrap());
        // It works again, and the next change is covered.
        f.unflag("refuse");
        f.android.take_scale_covered().await;
        assert_eq!(f.android.map_scale(), Some(60));
        assert!(!marks.has_changed().unwrap());
        f.android.set_map_quality(MapQuality::Sharp).await;
        f.android.take_scale_covered().await;
        assert!(marks.has_changed().unwrap());
    }

    #[tokio::test]
    async fn a_decision_is_told_and_kept() {
        use carlink_core::pictures::Pictures;

        let f = Fakes::new();
        found(
            &f,
            r#"{"found":{"waze wide":{"scale":70}},"cpu_khz":2400000}"#,
        );
        f.android.set_map_quality(MapQuality::Automatic).await;
        f.android.set_screen((1920, 882), LARGEST);
        f.android.launch("com.waze").await.unwrap();
        let mut news = f.android.scale_news();
        news.borrow_and_update();
        let look = Look {
            key: Some(Key {
                app: NavApp::Waze,
                wide: true,
            }),
            scale: f.android.map_scale(),
            calm: true,
            driving: true,
            cpu_khz: Some(2_400_000),
            pictures: Pictures {
                moving: Duration::from_secs(1),
                drawn: 14,
                ..Pictures::default()
            },
            ..Look::default()
        };
        let start = Instant::now();
        let mut at = (0..).map(|n| start + Duration::from_secs(n));
        let decision = loop {
            let decision = f.android.judge_at(at.next().unwrap(), &look);
            if let Some(decision) = decision {
                break decision;
            }
            assert!(!news.has_changed().unwrap());
        };
        assert_eq!((decision.from, decision.to), (70, 60));
        assert!(news.has_changed().unwrap() && f.android.has_other_scale());
        f.android.scales_stored().await;
        let kept = Memory::load(&f.dir.path().join("sharp.json"));
        let key = decision.key;
        assert_eq!(Sharpness::new(kept, 80, 70).wanted(key), 60);
    }

    #[tokio::test]
    async fn choosing_automatic_again_forgets_what_was_found() {
        let f = Fakes::new();
        let text = r#"{"found":{"waze usual":{"scale":60,"stuck":true}},"loses_route":["waze"]}"#;
        found(&f, text);
        // The choice of the start is not one of the driver.
        f.android.set_map_quality(MapQuality::Automatic).await;
        assert_eq!(f.android.found_scales(), (60, 75));
        f.android.set_map_quality(MapQuality::Sharp).await;
        f.android.set_map_quality(MapQuality::Automatic).await;
        assert_eq!(f.android.found_scales(), (90, 75));
        assert!(f.android.loses_route(NavApp::Waze));
        f.android.scales_stored().await;
        let kept = Memory::load(&f.dir.path().join("sharp.json"));
        assert_eq!(
            Sharpness::new(kept, 80, 70).wanted(Key {
                app: NavApp::Waze,
                wide: false
            }),
            90
        );
    }
}
