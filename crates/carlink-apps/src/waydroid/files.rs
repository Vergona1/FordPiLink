//! The databases of Waze after a power cut: when they are checked. What is done with
//! them is in the root helper (`carlink-intent heal-files`).

use std::time::Instant;

use carlink_core::nav::NavApp;
use tokio::sync::watch;

use super::{Waydroid, heal, helper_detail};

/// The map of Waze, in the answers of the helper.
const TILES: &str = "tiles=";

fn tiles(answer: &str) -> Option<&str> {
    answer.lines().find_map(|l| l.trim().strip_prefix(TILES))
}

impl Waydroid {
    /// Checks the files once before the first app of a start of Android, side by side
    /// with that start, and again after Waze was stopped. Bounded in time, and an app
    /// opens whatever comes of it.
    pub(super) async fn mend_files(&self) {
        if self.lock().mended {
            return;
        }
        let began = Instant::now();
        let answer = self.help(&["heal-files", "waze"]).await;
        let took_ms = began.elapsed().as_millis();
        self.lock().mended = true;
        let answer = match answer {
            Ok(out) if out.success => out.stdout,
            Ok(out) if heal::is_too_old(&out) => return,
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
