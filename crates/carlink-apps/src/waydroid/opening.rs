//! What the car screen shows while an app of Android opens: which one it is, and
//! whether it has drawn anything yet. And the share of the Pi that Android gets.

use std::sync::Arc;
use std::time::Duration;

use carlink_core::{AndroidStatus, ServiceError};
use tokio::sync::watch;

use super::heal::is_too_old;
use super::{Waydroid, says};

/// The helper needs a little longer than the 10 s of its call into Android.
const DRAWN_LIMIT: Duration = Duration::from_secs(12);

/// An app that is on its way, with a number that tells it from the next.
pub(super) type Mark = Option<(u64, String)>;

/// Takes the mark away at the end, also when nobody waits for the app any more.
#[derive(Debug)]
pub(super) struct Announced {
    marks: watch::Sender<Mark>,
    number: u64,
}

impl Drop for Announced {
    fn drop(&mut self) {
        take_away(&self.marks, self.number);
    }
}

fn take_away(marks: &watch::Sender<Mark>, number: u64) {
    marks.send_if_modified(|mark| {
        let same = mark.as_ref().is_some_and(|(n, _)| *n == number);
        if same {
            *mark = None;
        }
        same
    });
}

impl Waydroid {
    fn number(&self) -> u64 {
        let mut st = self.lock();
        st.marks += 1;
        st.marks
    }

    /// Tells the screen that this app opens. Not when it is only brought back, which
    /// is fast, or gets a link behind another screen. Two who open the same app share
    /// the mark: it stays until nobody opens it any more.
    pub(super) fn announce(&self, package: &str) -> Option<Arc<Announced>> {
        let there = self.recently_ready() && self.lock().last.as_deref() == Some(package);
        if there {
            return None;
        }
        let told = |mark: &Mark| mark.as_ref().is_some_and(|(_, p)| p == package);
        if told(&self.opening.borrow())
            && let Some(announced) = self.lock().announced.upgrade()
        {
            return Some(announced);
        }
        let number = self.number();
        let announced = Arc::new(Announced {
            marks: self.opening.clone(),
            number,
        });
        self.lock().announced = Arc::downgrade(&announced);
        self.opening
            .send_replace(Some((number, package.to_owned())));
        Some(announced)
    }

    /// Notes what the car screen is told.
    pub(crate) fn note_shown(&self, status: AndroidStatus) {
        self.shown.send_replace(status);
    }

    /// The app is open, with this answer of the helper.
    pub(super) fn note_open(&self, package: &str, answer: &str) {
        self.lock().last = Some(package.to_owned());
        let cold = answer.lines().any(|l| l.trim() == "cold=1");
        let mark = cold.then(|| (self.number(), package.to_owned()));
        self.drawing.send_if_modified(|now| {
            // Opened a second time it may still have to draw.
            let same = now.as_ref().is_some_and(|(_, p)| p == package);
            !(mark.is_none() && same) && std::mem::replace(now, mark.clone()) != mark
        });
    }

    /// The package that is being opened.
    pub(crate) fn opening(&self) -> watch::Receiver<Mark> {
        self.opening.subscribe()
    }

    /// The package that was started from nothing and has not drawn yet.
    pub(crate) fn drawing(&self) -> watch::Receiver<Mark> {
        self.drawing.subscribe()
    }

    /// Asks Android when each app that was started has drawn. An app that runs already
    /// is never asked for. Without an answer nothing is waited for.
    pub(crate) async fn follow_drawing(&self) {
        let mut marks = self.drawing();
        loop {
            let mark = marks.borrow_and_update().clone();
            if let Some((number, package)) = mark {
                let args = ["drawn", package.as_str()];
                let asked = tokio::time::timeout(DRAWN_LIMIT, self.help(&args));
                tokio::select! {
                    changed = marks.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        continue;
                    }
                    answer = asked => {
                        let drawn = matches!(&answer, Ok(Ok(out)) if says(out, "drawn"));
                        tracing::info!(package, drawn, "the first picture of an app");
                        take_away(&self.drawing, number);
                    }
                }
            }
            if marks.changed().await.is_err() {
                return;
            }
        }
    }

    /// Gives Android a small share of the Pi, or its usual one. `false` when it has no
    /// container yet.
    pub(crate) async fn set_pace(&self, low: bool) -> Result<bool, ServiceError> {
        let out = self
            .help(&["pace", if low { "low" } else { "normal" }])
            .await?;
        Ok(out.success && says(&out, "set") || is_too_old(&out))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::Fakes;
    use super::*;

    fn package(marks: &watch::Receiver<Mark>) -> Option<String> {
        marks.borrow().as_ref().map(|(_, p)| p.clone())
    }

    #[tokio::test]
    async fn an_app_is_announced_until_it_is_open() {
        let f = Fakes::new();
        let opening = f.android.opening();
        // Android starts first.
        std::fs::write(f.dir.path().join("state"), "container=RUNNING\nboot=\n").unwrap();
        {
            let launch = f.android.launch("com.waze");
            let cut = tokio::time::timeout(Duration::from_millis(700), launch).await;
            assert!(cut.is_err());
        }
        assert_eq!(package(&opening), None, "nobody waits any more");
        let mut told = f.android.opening();
        f.unflag("state");
        let (opened, seen) = tokio::join!(f.android.launch("com.waze"), async {
            told.changed().await.unwrap();
            package(&told)
        });
        opened.unwrap();
        assert_eq!(seen.as_deref(), Some("com.waze"));
        assert_eq!(package(&opening), None);
        // Brought back, or a link for the app that is open.
        assert!(f.android.announce("com.waze").is_none());
        // Another app; the newer one stays when the older one is over.
        let first = f.android.announce("com.spotify.music").unwrap();
        let too = f.android.announce("com.spotify.music").unwrap();
        drop(first);
        assert_eq!(
            package(&opening).as_deref(),
            Some("com.spotify.music"),
            "one still opens it"
        );
        let second = f.android.announce("org.example.other").unwrap();
        drop(too);
        assert_eq!(package(&opening).as_deref(), Some("org.example.other"));
        drop(second);
        assert_eq!(package(&opening), None);
    }

    #[tokio::test]
    async fn an_app_behind_our_screens_is_not_announced() {
        let f = Fakes::new();
        let mut told = f.android.opening();
        f.android.launch_behind("com.waze").await.unwrap();
        assert!(!told.has_changed().unwrap());
        assert_eq!(f.calls("open"), ["open com.waze"]);
        // Another one that comes to the front is.
        f.android.launch("com.spotify.music").await.unwrap();
        assert!(told.has_changed().unwrap());
        assert_eq!(package(&told), None);
        told.borrow_and_update();
    }

    #[tokio::test]
    async fn only_an_app_that_starts_from_nothing_is_asked_for_its_picture() {
        let f = Fakes::new();
        let drawing = f.android.drawing();
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(package(&drawing), None, "it ran already");
        f.flag("cold");
        f.android.launch("com.spotify.music").await.unwrap();
        assert_eq!(package(&drawing).as_deref(), Some("com.spotify.music"));
        let android = f.android.clone();
        let task = tokio::spawn(async move { android.follow_drawing().await });
        let mut over = f.android.drawing();
        let limit = Duration::from_secs(10);
        let ended = tokio::time::timeout(limit, over.wait_for(Option::is_none));
        assert!(ended.await.is_ok());
        assert_eq!(f.calls("drawn"), ["drawn com.spotify.music"]);
        task.abort();
        // Started behind our screen and then opened: it still has to draw.
        f.android.launch_behind("com.waze").await.unwrap();
        f.unflag("cold");
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(package(&drawing).as_deref(), Some("com.waze"));
        f.flag("cold");
        // The next app takes the place of one that is still awaited.
        f.android.launch("com.waze").await.unwrap();
        f.unflag("cold");
        f.android.launch("com.spotify.music").await.unwrap();
        assert_eq!(package(&drawing), None);
    }

    #[tokio::test]
    async fn the_share_of_android_is_set_when_it_has_a_container() {
        let f = Fakes::new();
        assert!(!f.android.set_pace(true).await.unwrap());
        f.flag("group");
        assert!(f.android.set_pace(true).await.unwrap());
        assert!(f.android.set_pace(false).await.unwrap());
        assert_eq!(f.calls("pace"), ["pace low", "pace low", "pace normal"]);
    }
}
