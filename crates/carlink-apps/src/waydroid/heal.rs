//! Waits until Android can really open apps, prepares it for them, and starts it
//! again when it was lost. What is decided is in [`crate::android_health`].

use std::path::PathBuf;
use std::time::{Duration, Instant};

use carlink_core::ServiceError;
use tokio::sync::watch;

use super::{LAUNCH, Waydroid, helper_detail};
use crate::android_health::{Look, Phase, Seen, Socket};
use crate::process::{self, CmdOutput};

/// A start waits for a restart that is due within this time.
const WORTH_WAITING: Duration = Duration::from_secs(30);
/// How long a compositor that went away may take to come back.
const SCREEN_LIMIT: Duration = Duration::from_secs(30);
/// Its socket has to be there this long: Android draws on it at once.
const SCREEN_STEADY: Duration = Duration::from_secs(3);
/// The helper ends Android within 40 s.
const STOP_LIMIT: Duration = Duration::from_secs(45);
/// `waydroid session stop` first asks Android to shut down.
pub(super) const SESSION_STOP: Duration = Duration::from_secs(20);
/// How often the settings of a start are tried.
pub(super) const PREPARE_TRIES: u32 = 5;
/// While Android starts, looks begin this far apart ...
const LOOK_PAUSE: Duration = Duration::from_secs(1);
/// ... and one that waited inside Android is followed by the next after this.
const LOOK_BREATH: Duration = Duration::from_millis(200);

/// The helper is older than this daemon.
pub(super) fn is_too_old(out: &CmdOutput) -> bool {
    !out.success && out.stderr.contains("usage:")
}

/// What a test without a helper gets: nothing, and no error.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn no_answer() -> CmdOutput {
    CmdOutput {
        success: true,
        stdout: String::new(),
        stderr: String::new(),
    }
}

impl Waydroid {
    /// How far Android is. Follows every change.
    pub fn phase(&self) -> watch::Receiver<Phase> {
        self.phase.subscribe()
    }

    /// `true` unless Android is known to start, or to be lost.
    pub(super) fn may_be_up(&self) -> bool {
        matches!(*self.phase.borrow(), Phase::Off | Phase::Up)
    }

    /// Reads or changes what is known of Android, and tells a new phase.
    pub(super) fn health<T>(
        &self,
        work: impl FnOnce(&mut crate::android_health::Health, Instant) -> T,
    ) -> T {
        let mut health = self.health.lock().unwrap_or_else(|p| p.into_inner());
        let before = health.phase();
        let result = work(&mut health, Instant::now());
        let phase = health.phase();
        if phase != before {
            tracing::info!(?before, ?phase, "Android");
            self.phase.send_replace(phase);
        }
        result
    }

    /// Which compositor runs; `None` without one.
    pub(super) fn socket(&self) -> Option<Socket> {
        let of = |name: &str| self.env.pairs().find(|(n, _)| *n == name).map(|(_, v)| v);
        let display = of("WAYLAND_DISPLAY")?;
        let dir = of("XDG_RUNTIME_DIR").map(PathBuf::from);
        let dir = dir.or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from))?;
        let file = std::fs::metadata(dir.join(display)).ok()?;
        #[cfg(unix)]
        let number = std::os::unix::fs::MetadataExt::ino(&file);
        #[cfg(not(unix))]
        let number = file.len();
        let since = file.modified().ok()?;
        let since = since.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some((number, u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)))
    }

    /// Asks Android how it is.
    async fn look(&self) {
        let look = match self.help(&["android-state"]).await {
            Ok(out) if out.success => Look::parse(&out.stdout),
            Ok(out) if is_too_old(&out) => Look::parse(""),
            _ => Look::Unknown,
        };
        self.take_look(&look);
    }

    /// The same, but the answer comes as soon as Android has started. `false` when the
    /// helper cannot wait: then nothing was seen.
    async fn look_when_started(&self) -> bool {
        let look = match self.help(&["android-state", "wait"]).await {
            Ok(out) if out.success => Look::parse(&out.stdout),
            Ok(out) if is_too_old(&out) => return false,
            _ => Look::Unknown,
        };
        self.take_look(&look);
        true
    }

    fn take_look(&self, look: &Look) {
        let seen = self.health(|h, now| h.see(look, now));
        match seen {
            Seen::Same => {}
            Seen::Up => tracing::info!("Android can open apps"),
            Seen::Anew => {
                tracing::warn!("Android's system has started anew");
                self.forget_settings();
            }
            Seen::Lost => tracing::warn!(?look, "Android does not work any more"),
        }
    }

    /// Android has lost what it was told since its start.
    fn forget_settings(&self) {
        let mut st = self.lock();
        (st.fitted, st.applied, st.kept) = (false, None, false);
        (st.prepared, st.prepare_tries) = (false, 0);
        (st.quieted, st.quiet_tries) = (false, 0);
        (st.mended, st.mend_tries) = (false, 0);
        (st.apps, st.waze_pid, st.last) = (None, None, None);
    }

    /// The driver wants an app now.
    pub(super) fn hurry(&self) {
        self.health(|h, now| h.hurry(now));
    }

    /// An app did not open: Android is looked at soon.
    pub(super) fn doubt(&self) {
        self.health(|h, _| h.doubt());
    }

    /// Android runs or is started, again if it was lost. The caller holds `starting`
    /// and calls [`Self::prepare`] before the first app.
    pub(super) async fn get_up(&self) -> Result<(), ServiceError> {
        loop {
            while let Some((_, pause)) = self.health(|h, now| h.due(now)) {
                if pause > WORTH_WAITING {
                    return Err(ServiceError::unavailable(
                        "Android had a problem. It starts again in a few minutes",
                    ));
                }
                if pause.is_zero() {
                    self.end_lost().await?;
                    break;
                }
                // In small steps: a tap makes the pause shorter.
                tokio::time::sleep(pause.min(Duration::from_secs(1))).await;
            }
            if *self.phase.borrow() == Phase::GaveUp {
                return Err(ServiceError::unavailable(
                    "Android does not start. It may need a restart of the Pi",
                ));
            }
            // Before the first app runs, and while Android takes its time.
            let up = self.mend_beside(self.bring_up()).await;
            match up {
                Ok(()) => break,
                Err(e) if self.health(|h, now| h.due(now)).is_none() => return Err(e),
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// Ends what is left of a lost Android, and waits for the compositor.
    async fn end_lost(&self) -> Result<(), ServiceError> {
        tracing::warn!("Android is started again");
        self.health(|h, _| h.trying());
        self.mark_not_ready();
        self.end_session().await;
        if !self.clear_leftover().await {
            self.health(|h, now| h.failed(now));
            return Err(ServiceError::backend(
                "Android does not end. It may need a restart of the Pi",
            ));
        }
        if self.has_screen().await {
            return Ok(());
        }
        self.health(|h, now| h.failed(now));
        Err(ServiceError::unavailable("There is no screen for Android"))
    }

    /// Makes sure that no Android is there any more. Its session may be over long
    /// before, and a new one would find the old Android without a screen.
    pub(super) async fn clear_leftover(&self) -> bool {
        match self.help_within(&["android-stop"], STOP_LIMIT).await {
            Ok(out) if out.success || is_too_old(&out) => true,
            Ok(out) => {
                let detail = helper_detail(&out.stderr);
                tracing::warn!(%detail, "an old Android did not end");
                false
            }
            Err(e) => {
                tracing::warn!(error = %e, "an old Android did not end");
                false
            }
        }
    }

    /// Before a session starts: without a screen Android would start in vain. With one
    /// nothing is waited for.
    pub(super) async fn need_screen(&self) -> Result<(), ServiceError> {
        if self.socket().is_some() || self.has_screen().await {
            return Ok(());
        }
        Err(ServiceError::unavailable("There is no screen for Android"))
    }

    /// Waits for a compositor that stays. `true` when it is not known where its
    /// socket is.
    async fn has_screen(&self) -> bool {
        if !self.env.pairs().any(|(name, _)| name == "WAYLAND_DISPLAY") {
            return true;
        }
        let until = Instant::now() + SCREEN_LIMIT;
        let (mut seen, mut since) = (None, Instant::now());
        while Instant::now() < until {
            let now = self.socket();
            if now != seen {
                (seen, since) = (now, Instant::now());
            }
            if seen.is_some() && since.elapsed() >= SCREEN_STEADY {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        false
    }

    /// The container runs. Waits until Android in it can open apps.
    pub(super) async fn wait_up(&self) -> Result<(), ServiceError> {
        let socket = self.socket();
        self.health(|h, now| match h.phase() {
            Phase::Booting | Phase::Up => {}
            _ => h.started(socket, now),
        });
        let limit = 2 * u64::from(self.cfg.ready_timeout_s);
        let deadline = Instant::now() + Duration::from_secs(limit);
        let mut waits = true;
        loop {
            match *self.phase.borrow() {
                Phase::Up => return Ok(()),
                Phase::Booting => {}
                _ => return Err(ServiceError::unavailable("Android had a problem")),
            }
            let asked = Instant::now();
            waits = waits && self.look_when_started().await;
            if !waits {
                self.look().await;
            }
            let socket = self.socket();
            self.health(|h, now| h.see_socket(socket, now));
            if *self.phase.borrow() != Phase::Booting {
                continue;
            }
            if Instant::now() >= deadline {
                return Err(ServiceError::timeout("Android did not start. Try again"));
            }
            let left = LOOK_PAUSE.saturating_sub(asked.elapsed());
            tokio::time::sleep(left.max(LOOK_BREATH)).await;
        }
    }

    /// `waydroid` says that nothing runs. When the compositor is still the same,
    /// somebody ended the session, and it is not started again before it is needed.
    pub(super) fn note_ended(&self) {
        // Not while it is being started.
        let Ok(_turn) = self.starting.try_lock() else {
            return;
        };
        let socket = self.socket();
        self.health(|h, _| {
            if h.draws_on(socket) {
                h.ended();
            }
        });
    }

    /// What Android has to be told before the first app of each start: a quiet
    /// status bar. One that is refused does not hold up an app.
    pub(super) async fn prepare(&self) {
        {
            let mut st = self.lock();
            if st.prepared || st.prepare_tries >= PREPARE_TRIES {
                return;
            }
            st.prepare_tries += 1;
        }
        let done = self.help(&["quiet-bar"]).await;
        self.lock().prepared = told(&done, "the status bar");
    }

    fn wants_preparing(&self) -> bool {
        let st = self.lock();
        !st.prepared && st.prepare_tries < PREPARE_TRIES
    }

    /// Looks after Android: called every second, with `slow` every tenth time.
    /// While somebody starts Android there is nothing to do.
    pub async fn watch(&self, slow: bool) {
        {
            let Ok(_turn) = self.starting.try_lock() else {
                return;
            };
            let socket = self.socket();
            if self.recently_ready() {
                self.health(|h, now| h.found(socket, now));
            }
            if self.health(|h, now| h.see_socket(socket, now)) == Seen::Lost {
                tracing::warn!("the screen was started anew: Android has to follow");
            }
            if self.health(|h, now| h.wants_look(now)) {
                self.look().await;
            }
        }
        let due = self.health(|h, now| h.due(now));
        let restart = due.is_some_and(|(_, pause)| pause.is_zero());
        let settings = slow && *self.phase.borrow() == Phase::Up && self.wants_preparing();
        if (restart || settings)
            && let Err(e) = self.ensure_ready().await
        {
            tracing::warn!(error = %e, "Android is not back yet");
        }
    }

    async fn help_within(&self, args: &[&str], limit: Duration) -> Result<CmdOutput, ServiceError> {
        debug_assert!(limit > LAUNCH);
        let (program, args) = self.helper_call(args);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        match program {
            Some(program) => process::run(&program, &args, &self.helper_env, None, limit).await,
            None => Ok(no_answer()),
        }
    }
}

/// Logs what came of a setting. `true` when it is done.
pub(super) fn told(answer: &Result<CmdOutput, ServiceError>, what: &str) -> bool {
    match answer {
        Ok(out) if out.success => {
            let answer = out.stdout.trim();
            tracing::info!(what, answer, "Android has its setting");
            true
        }
        // It will not learn it.
        Ok(out) if is_too_old(out) => true,
        Ok(out) => {
            let detail = helper_detail(&out.stderr);
            tracing::info!(what, %detail, "Android did not take a setting yet");
            false
        }
        Err(e) => {
            tracing::info!(what, error = %e, "Android did not take a setting yet");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::Fakes;
    use super::*;

    const DEAD: &str = "container=RUNNING\nboot=1\npicture=over\ncomposer=restarting\n\
                        window=missing\nactivity=missing\n";
    const STARTS: &str = "container=RUNNING\nboot=\ncomposer=running\n";
    const GOOD: &str = "container=RUNNING\nboot=1\npicture=over\ncomposer=running\n\
                        flinger=running\nstarts=1\nwindow=found\nactivity=found\n";

    impl Fakes {
        fn state(&self, text: &str) {
            std::fs::write(self.dir.path().join("state"), text).unwrap();
        }

        fn screen(&self, text: &str) {
            std::fs::write(self.dir.path().join("wayland-test"), text).unwrap();
        }

        fn phase(&self) -> Phase {
            *self.android.phase.borrow()
        }
    }

    #[tokio::test]
    async fn an_app_waits_until_android_is_really_up() {
        let f = Fakes::new();
        f.state(STARTS);
        let launch = f.android.launch("com.waze");
        tokio::pin!(launch);
        let early = tokio::time::timeout(Duration::from_millis(1500), &mut launch).await;
        assert!(early.is_err());
        assert!(!f.android.recently_ready(), "it only starts");
        assert!(f.calls("open").is_empty());
        f.state(GOOD);
        launch.await.unwrap();
        assert_eq!(f.calls("open").len(), 1);
        assert_eq!(f.phase(), Phase::Up);
        // The settings came first, and once.
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(f.calls("quiet-bar").len(), 1);
        let all = f.calls("");
        let at = |start: &str| all.iter().position(|c| c.starts_with(start)).unwrap();
        assert!(at("quiet-bar") < at("open"));
    }

    #[tokio::test]
    async fn a_helper_that_cannot_wait_is_asked_the_old_way() {
        let f = Fakes::new();
        f.flag("old");
        f.state(STARTS);
        let launch = f.android.launch("com.waze");
        tokio::pin!(launch);
        let early = tokio::time::timeout(Duration::from_millis(2500), &mut launch).await;
        assert!(early.is_err());
        f.state(GOOD);
        launch.await.unwrap();
        assert_eq!(f.calls("android-state wait").len(), 1, "it says so once");
        assert!(f.calls("android-state").len() >= 3);
        assert_eq!(f.calls("open").len(), 1);
    }

    #[tokio::test]
    async fn an_app_waits_for_the_user_of_android() {
        let f = Fakes::new();
        f.state(&format!("{GOOD}user=locked\n"));
        let launch = f.android.launch("com.waze");
        tokio::pin!(launch);
        let early = tokio::time::timeout(Duration::from_millis(1500), &mut launch).await;
        assert!(early.is_err() && f.calls("open").is_empty());
        f.state(GOOD);
        launch.await.unwrap();
        assert_eq!(f.calls("open").len(), 1);
    }

    #[tokio::test]
    async fn settings_that_were_refused_do_not_hold_up_an_app() {
        let f = Fakes::new();
        f.flag("loud");
        f.android.launch("com.waze").await.unwrap();
        f.android.watch(false).await;
        assert_eq!(f.calls("quiet-bar").len(), 1);
        f.unflag("loud");
        f.android.watch(true).await;
        f.android.watch(true).await;
        assert_eq!(f.calls("quiet-bar").len(), 2);
    }

    #[tokio::test]
    async fn a_new_compositor_starts_android_again() {
        let f = Fakes::with_screen();
        f.screen("one");
        f.flag("down");
        f.android.ensure_ready().await.unwrap();
        f.android.launch("com.waze").await.unwrap();
        f.android.watch(false).await;
        assert!(f.calls("session stop").is_empty());
        f.screen("another");
        f.android.watch(false).await;
        assert_eq!(f.phase(), Phase::Up, "it may still change");
        tokio::time::sleep(Duration::from_millis(3100)).await;
        f.android.watch(false).await;
        assert_eq!(f.phase(), Phase::Up);
        assert_eq!(f.calls("session stop").len(), 1);
        assert_eq!(f.calls("session start").len(), 2);
        // Before the first start and before this one.
        assert!(f.calls("android-stop").len() >= 2);
        assert_eq!(f.calls("quiet-bar").len(), 2);
        assert!(!f.android.lock().opened);
    }

    #[tokio::test]
    async fn a_dead_android_that_is_found_is_no_android_to_open_apps_in() {
        let f = Fakes::new();
        f.state(DEAD);
        assert!(f.android.refresh().await, "waydroid says it runs");
        f.android.watch(false).await;
        assert_eq!(f.phase(), Phase::Booting);
        assert!(!f.android.recently_ready());
        // Its limit of time is tested with the decision itself.
        assert!(f.calls("session stop").is_empty());
    }

    #[tokio::test]
    async fn an_android_that_does_not_end_is_not_started_twice() {
        let f = Fakes::with_screen();
        f.screen("one");
        f.android.ensure_ready().await.unwrap();
        f.flag("undead");
        f.screen("another");
        f.android.watch(false).await;
        tokio::time::sleep(Duration::from_millis(3100)).await;
        f.android.watch(false).await;
        assert_eq!(f.phase(), Phase::Restarting);
        assert!(f.calls("session start").is_empty());
        let next = f.android.health(|h, now| h.due(now)).unwrap().1;
        assert!(next > Duration::from_secs(5));
        // A tap does not wait for it.
        f.unflag("undead");
        f.android.launch("com.waze").await.unwrap();
        assert_eq!(f.phase(), Phase::Up);
    }

    #[tokio::test]
    async fn a_restart_that_was_broken_off_is_taken_up_again() {
        let f = Fakes::with_screen();
        f.screen("one");
        f.android.ensure_ready().await.unwrap();
        f.screen("another");
        f.android.watch(false).await;
        tokio::time::sleep(Duration::from_millis(3100)).await;
        // Home is tapped while the launch has only begun to start Android again.
        let cut = f.android.watch(false);
        let _ = tokio::time::timeout(Duration::from_millis(300), cut).await;
        assert_eq!(f.phase(), Phase::Restarting);
        f.android.watch(false).await;
        assert_eq!(f.phase(), Phase::Up);
    }

    #[tokio::test]
    async fn a_first_start_waits_for_the_compositor() {
        let f = Fakes::with_screen();
        f.flag("down");
        {
            let start = f.android.ensure_ready();
            let early = tokio::time::timeout(Duration::from_millis(800), start).await;
            assert!(early.is_err());
        }
        assert!(f.calls("session start").is_empty());
        f.screen("one");
        f.android.ensure_ready().await.unwrap();
        assert_eq!(f.calls("session start").len(), 1);
    }

    #[tokio::test]
    async fn a_session_that_the_owner_ended_is_left_alone() {
        let f = Fakes::with_screen();
        f.screen("one");
        f.android.ensure_ready().await.unwrap();
        f.flag("down");
        assert!(!f.android.refresh().await);
        assert_eq!(f.phase(), Phase::Off);
        f.android.watch(true).await;
        assert!(f.calls("session start").is_empty());
    }

    #[tokio::test]
    async fn a_session_that_went_with_the_compositor_is_not_left_alone() {
        let f = Fakes::with_screen();
        f.screen("one");
        f.android.ensure_ready().await.unwrap();
        f.screen("another");
        f.flag("down");
        assert!(!f.android.refresh().await);
        assert_eq!(f.phase(), Phase::Up, "the next looks decide");
        f.android.watch(false).await;
        tokio::time::sleep(Duration::from_millis(3100)).await;
        f.android.watch(false).await;
        assert_eq!(f.calls("session start").len(), 1);
        assert_eq!(f.phase(), Phase::Up);
    }
}
