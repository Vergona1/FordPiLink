//! The databases of Waze after a power cut: when they are checked. What is done with
//! them is in the root helper (`carlink-intent heal-files`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use carlink_core::nav::NavApp;
use tokio::sync::watch;

use super::{Waydroid, heal, helper_detail};

/// The map of Waze, in the answers of the helper.
const TILES: &str = "tiles=";
/// A check without an answer (no time, or Waze has not ended yet) is made again, so often
/// for each start of Android or stop of Waze.
const TRIES: u32 = 3;
/// Pause between two of them while Android starts anyway.
const PAUSE: Duration = Duration::from_secs(1);

/// While the truck is parked, a file that has changed is copied so soon.
const KEEP_EVERY: Duration = Duration::from_secs(5);
/// After a copy that failed.
const KEEP_FAILED: Duration = Duration::from_secs(30);
/// A helper that does not know how to is not asked all the time.
const KEEP_NEVER: Duration = Duration::from_secs(3600);
/// It asks for no longer rest than this, in seconds.
const KEEP_REST: u64 = 300;

fn tiles(answer: &str) -> Option<&str> {
    answer.lines().find_map(|l| l.trim().strip_prefix(TILES))
}

/// Whether the answer says how the map is. Not while Waze still ran, or without time.
fn is_sure(answer: &str) -> bool {
    tiles(answer) != Some("unknown") && !answer.lines().any(|l| l.trim() == "busy")
}

/// What is worth a line in the log. One at each look would itself keep the card busy.
fn news(answer: &str) -> String {
    let dull = ["same", "ok", "changing", "missing"];
    let lines = answer.lines().filter_map(|l| l.trim().split_once('='));
    let lines = lines.filter(|(name, word)| *name != "rest" && !dull.contains(word));
    let lines: Vec<_> = lines.map(|(name, word)| format!("{name}={word}")).collect();
    lines.join(" ")
}

impl Waydroid {
    /// Checks the files side by side with this start of Android, before its first app, and
    /// again while it goes on. When Android runs already, only the first try is made here:
    /// other apps do not wait for the files of Waze.
    pub(super) async fn mend_beside<T>(&self, start: impl Future<Output = T>) -> T {
        let started = AtomicBool::new(false);
        let start = async {
            let done = start.await;
            started.store(true, Ordering::SeqCst);
            done
        };
        let mend = async {
            if self.lock().mend_tries > 0 && self.recently_ready() {
                return;
            }
            loop {
                self.mend_files().await;
                if started.load(Ordering::SeqCst) || !self.wants_mending() {
                    return;
                }
                tokio::time::sleep(PAUSE).await;
                if started.load(Ordering::SeqCst) {
                    return;
                }
            }
        };
        tokio::join!(start, mend).0
    }

    /// Waze is opened next: its files are checked now when nobody knows how they are.
    pub(super) async fn mend_before(&self, package: &str) {
        // One that runs has them open.
        if package == NavApp::Waze.package() && self.lock().waze_pid.is_none() {
            self.mend_files().await;
        }
    }

    /// Waze was stopped behind another app. Whoever opens it now waits for this.
    pub(crate) async fn mend_stopped(&self) {
        let _turn = self.starting.lock().await;
        while self.wants_mending() {
            self.mend_files().await;
        }
    }

    fn wants_mending(&self) -> bool {
        let st = self.lock();
        !st.mended && st.mend_tries < TRIES
    }

    /// One check. Bounded in time, and an app opens whatever comes of it.
    async fn mend_files(&self) {
        if !self.wants_mending() {
            return;
        }
        self.lock().mend_tries += 1;
        let began = Instant::now();
        let answer = self.help(&["heal-files", "waze"]).await;
        let took_ms = began.elapsed().as_millis();
        let answer = match answer {
            Ok(out) if out.success => out.stdout,
            Ok(out) if heal::is_too_old(&out) => {
                self.lock().mended = true;
                return;
            }
            Ok(out) => {
                let detail = helper_detail(&out.stderr);
                tracing::warn!(%detail, took_ms, "the files of Waze were not checked");
                return;
            }
            Err(e) => {
                tracing::warn!(error = %e, took_ms, "the files of Waze were not checked");
                return;
            }
        };
        if is_sure(&answer) {
            self.lock().mended = true;
        }
        let words = answer.split_whitespace().collect::<Vec<_>>().join(" ");
        let bad = ["cured", "restored", "damaged"];
        if bad.iter().any(|word| words.contains(word)) {
            tracing::warn!(words, took_ms, "files of Waze were damaged");
        } else {
            tracing::info!(words, took_ms, "the files of Waze");
        }
        if tiles(&answer) == Some("cured") {
            self.cures.send_modify(|n| *n += 1);
        }
    }

    /// See [`super::AndroidHost::keep_files`]. The app goes on running.
    pub(crate) async fn keep_files(&self, anew: bool) -> Duration {
        if anew {
            self.lock().kept_words.clear();
        }
        if !self.recently_ready() || !self.may_have_run(NavApp::Waze) {
            return KEEP_EVERY;
        }
        let began = Instant::now();
        let (words, rest) = match self.help(&["keep-files", "waze"]).await {
            Ok(out) if out.success => {
                let rest = out.stdout.lines().find_map(|l| l.strip_prefix("rest="));
                let rest = rest.and_then(|s| s.trim().parse().ok()).unwrap_or(0);
                let rest = Duration::from_secs(rest.min(KEEP_REST));
                (news(&out.stdout), rest.max(KEEP_EVERY))
            }
            Ok(out) if heal::is_too_old(&out) => return KEEP_NEVER,
            Ok(out) => (helper_detail(&out.stderr), KEEP_FAILED),
            Err(e) => (e.to_string(), KEEP_FAILED),
        };
        let took_ms = began.elapsed().as_millis();
        if !words.is_empty() && words != self.lock().kept_words {
            if words.split(' ').all(|w| w.ends_with("=saved")) {
                tracing::info!(words, took_ms, "good copies of the files of Waze");
            } else {
                tracing::warn!(words, took_ms, "good copies of the files of Waze");
            }
            self.lock().kept_words = words;
        }
        rest
    }

    /// Changes when a damaged map of Waze was removed.
    pub(crate) fn cures(&self) -> watch::Receiver<u32> {
        self.cures.subscribe()
    }

    /// Whether the map of a Waze that runs is damaged. `None` when that is not known.
    pub(crate) async fn map_is_damaged(&self) -> Option<bool> {
        if !self.recently_ready() || !self.may_have_run(NavApp::Waze) {
            return None;
        }
        let out = self.help(&["look-files", "waze"]).await.ok()?;
        match tiles(&out.stdout) {
            Some("damaged") => Some(true),
            Some("ok" | "missing") => Some(false),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::Fakes;
    use super::*;

    #[tokio::test]
    async fn the_files_are_checked_before_the_first_app_and_after_a_stop() {
        let f = Fakes::new();
        let cures = f.android.cures();
        std::fs::write(f.dir.path().join("files"), "tiles=cured\nuser=ok\n").unwrap();
        f.android.launch("com.waze").await.unwrap();
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(f.calls("heal-files"), ["heal-files waze"]);
        let all = f.calls("");
        let at = |start: &str| all.iter().position(|c| c.starts_with(start)).unwrap();
        assert!(at("heal-files") < at("open"));
        assert_eq!(*cures.borrow(), 1);
        // Another app that is stopped has nothing to do with it.
        f.android.force_stop("com.spotify.music").await.unwrap();
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(f.calls("heal-files").len(), 1);
        std::fs::write(f.dir.path().join("files"), "tiles=ok\n").unwrap();
        f.android.force_stop("com.waze").await.unwrap();
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(f.calls("heal-files").len(), 2);
        assert_eq!(*cures.borrow(), 1);
    }

    #[tokio::test]
    async fn a_check_without_an_answer_is_made_again_before_waze_opens() {
        assert!(is_sure("tiles=large\nuser=ok\n"), "it stays so");
        for said in ["busy\n", "tiles=unknown\nuser=ok\n"] {
            let f = Fakes::new();
            let files = f.dir.path().join("files");
            std::fs::write(&files, said).unwrap();
            f.android.ensure_ready().await.unwrap();
            let first = f.calls("heal-files").len();
            assert!((1..3).contains(&first), "{first}");
            // Another app does not wait for it.
            f.android.launch("com.spotify.music").await.unwrap();
            assert_eq!(f.calls("heal-files").len(), first);
            std::fs::write(&files, "tiles=cured\n").unwrap();
            f.android.launch("com.waze").await.unwrap();
            assert_eq!(f.calls("heal-files").len(), first + 1);
            assert_eq!(*f.android.cures().borrow(), 1);
            let all = f.calls("");
            let healed = all.iter().rposition(|c| c.starts_with("heal-files"));
            let opened = all.iter().position(|c| c == "open com.waze");
            assert!(healed < opened);
            f.android.launch("com.waze").await.unwrap();
            assert_eq!(f.calls("heal-files").len(), first + 1);
        }
    }

    #[tokio::test]
    async fn waze_that_was_stopped_is_mended_without_being_opened() {
        let f = Fakes::new();
        let files = f.dir.path().join("files");
        std::fs::write(&files, "tiles=ok\n").unwrap();
        f.android.launch("com.waze").await.unwrap();
        f.android.mend_stopped().await;
        assert_eq!(f.calls("heal-files").len(), 1, "it was not stopped");
        f.android.force_stop("com.waze").await.unwrap();
        std::fs::write(&files, "tiles=cured\n").unwrap();
        f.android.mend_stopped().await;
        assert_eq!(*f.android.cures().borrow(), 1);
        assert_eq!(f.calls("open").len(), 1);
        // It does not end, and is not waited for without end.
        f.android.force_stop("com.waze").await.unwrap();
        std::fs::write(&files, "busy\n").unwrap();
        f.android.mend_stopped().await;
        assert_eq!(f.calls("heal-files").len(), 2 + TRIES as usize);
        assert_eq!(*f.android.cures().borrow(), 1);
    }

    #[tokio::test]
    async fn good_copies_are_made_while_waze_runs_and_no_app_is_touched() {
        let f = Fakes::new();
        let files = f.dir.path().join("files");
        assert_eq!(f.android.keep_files(true).await, KEEP_EVERY);
        assert!(f.calls("keep-files").is_empty(), "Android does not run");
        f.android.launch("com.waze").await.unwrap();
        let before = f.calls("").len();
        for (said, pause) in [
            ("user=saved\n", KEEP_EVERY),
            ("user=same\n", KEEP_EVERY),
            ("user=saved\nrest=2\n", KEEP_EVERY),
            ("user=saved\nrest=40\n", Duration::from_secs(40)),
            ("rest=99999\n", Duration::from_secs(KEEP_REST)),
            ("rest=x\n", KEEP_EVERY),
            ("busy\n", KEEP_EVERY),
        ] {
            std::fs::write(&files, said).unwrap();
            assert_eq!(f.android.keep_files(false).await, pause, "{said}");
        }
        assert_eq!(f.calls("keep-files waze").len(), 7);
        assert_eq!(f.calls("").len(), before + 7, "nothing else was called");
        f.flag("blind");
        assert_eq!(f.android.keep_files(false).await, KEEP_NEVER);
    }

    #[test]
    fn only_news_of_the_copies_goes_to_the_log() {
        assert_eq!(news("user=same\nconfig=missing\nrest=30\n"), "");
        assert_eq!(news("busy\n"), "");
        let said = "user=saved\nuser-2=missing\nconfig=poorer\nrest=4\n";
        assert_eq!(news(said), "user=saved config=poorer");
    }

    #[tokio::test]
    async fn a_check_that_fails_keeps_no_app_from_opening() {
        let f = Fakes::new();
        f.flag("blind");
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(f.calls("open").len(), 1);
        assert_eq!(f.android.map_is_damaged().await, None);
        f.unflag("blind");
        for (said, means) in [
            ("tiles=damaged\n", Some(true)),
            ("tiles=ok\n", Some(false)),
            ("tiles=changing\n", None),
            ("", None),
        ] {
            std::fs::write(f.dir.path().join("files"), said).unwrap();
            assert_eq!(f.android.map_is_damaged().await, means, "{said}");
        }
    }
}
