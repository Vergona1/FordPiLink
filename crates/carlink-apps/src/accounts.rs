//! The two Spotify sign-ins as the Settings screen sees them.
//!
//! [`SpotifyAccounts::sign_in`] opens the sign-in page in a browser window on
//! the Pi and returns; how it goes on is published as [`CoreEvent::Spotify`].
//! There is one window, so there is one sign-in at a time: starting another
//! one, of either account, replaces it.
//!
//! The setup page starts them on the phone or computer it is open on: no window
//! opens, and the owner gives the address back that the phone ends on.

use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use carlink_core::apps::{AppId, SignInState, SpotifyAccount, SpotifyStatus};
use carlink_core::event::{CoreEvent, EventBus};
use carlink_core::services::AppLauncher;
use carlink_core::{ServiceError, ServiceResult};
use tokio::sync::{Mutex, oneshot, watch};
use tokio::task::JoinHandle;

/// How a started sign-in ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginEnd {
    /// The account is signed in.
    SignedIn,
    /// The owner refused, or the answer did not belong to this sign-in.
    Refused,
    /// The browser did not come back in time.
    TimedOut,
    /// Spotify or the storage failed; the text is for the owner.
    Failed(String),
}

/// A sign-in that waits for the browser.
#[derive(Debug)]
pub struct LoginStarted {
    /// The page to open in the browser on the Pi. Secret until it was used:
    /// never logged, never sent to the shell.
    pub url: String,
    /// Resolves when the sign-in ended; an error means it was cancelled.
    pub done: oneshot::Receiver<LoginEnd>,
}

/// One account that can be signed in.
#[async_trait]
pub trait SignIn: Send + Sync {
    /// Starts a sign-in; one that still waits is replaced.
    async fn begin(&self) -> ServiceResult<LoginStarted>;
    /// Stops a sign-in that still waits.
    async fn cancel(&self);
    /// `true` when a usable sign-in is stored.
    async fn signed_in(&self) -> bool;
    /// Why it cannot be used now, when that can change while the car runs.
    fn unavailable(&self) -> Option<&'static str> {
        None
    }
    /// Ends a waiting sign-in with the address the browser came back to.
    async fn give_address(&self, _address: &str) -> ServiceResult<()> {
        Err(ServiceError::not_supported(
            "this sign-in works on the car screen only",
        ))
    }
}

/// Where the owner signs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// In the browser window on the car screen.
    Screen,
    /// In the browser of the phone that shows the setup page.
    Phone,
}

/// An account, or why it cannot be used.
pub type Slot = Result<Arc<dyn SignIn>, &'static str>;

struct Inner {
    web_api: Slot,
    connect_device: Slot,
    launcher: Arc<dyn AppLauncher>,
    /// Whether the browser window is open.
    window: watch::Receiver<bool>,
    events: EventBus,
    status: StdMutex<SpotifyStatus>,
    /// The task that follows the current sign-in.
    current: Mutex<Option<JoinHandle<()>>>,
}

/// Both Spotify sign-ins. Cheap to clone.
#[derive(Clone)]
pub struct SpotifyAccounts {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for SpotifyAccounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpotifyAccounts")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl SpotifyAccounts {
    /// Reads the stored sign-ins and publishes the first status. `window`
    /// says whether the page `launcher` opened is still there.
    pub async fn new(
        web_api: Slot,
        connect_device: Slot,
        launcher: Arc<dyn AppLauncher>,
        window: watch::Receiver<bool>,
        events: EventBus,
    ) -> Self {
        let detail = why_not(&web_api)
            .or(why_not(&connect_device))
            .map(str::to_string);
        let accounts = Self {
            inner: Arc::new(Inner {
                web_api,
                connect_device,
                launcher,
                window,
                events,
                status: StdMutex::new(SpotifyStatus {
                    detail,
                    ..SpotifyStatus::default()
                }),
                current: Mutex::new(None),
            }),
        };
        accounts.refresh().await;
        accounts
    }

    /// Both sign-ins as they are now.
    pub fn status(&self) -> SpotifyStatus {
        self.inner
            .status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Opens the sign-in page of `account` on the car's screen and returns;
    /// progress arrives as [`CoreEvent::Spotify`]. A sign-in that is still
    /// waiting is replaced. The work runs on its own task: a caller that
    /// stops waiting does not leave a sign-in that nobody follows.
    pub async fn sign_in(&self, account: SpotifyAccount) -> ServiceResult<()> {
        self.start_at(account, Place::Screen).await.map(drop)
    }

    /// Starts a sign-in for the browser of the phone and returns the page to
    /// open there. [`Self::finish_on_phone`] ends it.
    pub async fn sign_in_on_phone(&self, account: SpotifyAccount) -> ServiceResult<String> {
        self.start_at(account, Place::Phone).await
    }

    /// Ends the sign-in with the address the phone's browser stopped at.
    pub async fn finish_on_phone(
        &self,
        account: SpotifyAccount,
        address: &str,
    ) -> ServiceResult<()> {
        self.usable(account)?.give_address(address).await
    }

    /// The service of an account that can be used now.
    fn usable(&self, account: SpotifyAccount) -> ServiceResult<Arc<dyn SignIn>> {
        let slot = self.slot(account);
        match (slot, why_not(slot)) {
            (Ok(service), None) => Ok(service.clone()),
            (_, why) => Err(ServiceError::unavailable(why.unwrap_or_default())),
        }
    }

    async fn start_at(&self, account: SpotifyAccount, place: Place) -> ServiceResult<String> {
        let service = self.usable(account)?;
        tokio::spawn(self.clone().start(account, service, place))
            .await
            .unwrap_or_else(|_| Err(ServiceError::backend("the sign-in was stopped")))
    }

    /// Ends whatever sign-in still waits. `current` is the lock on it.
    async fn stop_waiting(&self, current: &mut Option<JoinHandle<()>>) {
        if let Some(previous) = current.take() {
            previous.abort();
            let _ = previous.await;
        }
        for account in [SpotifyAccount::WebApi, SpotifyAccount::ConnectDevice] {
            if let Ok(service) = self.slot(account) {
                service.cancel().await;
            }
        }
    }

    async fn start(
        self,
        account: SpotifyAccount,
        service: Arc<dyn SignIn>,
        place: Place,
    ) -> ServiceResult<String> {
        let mut current = self.inner.current.lock().await;
        self.stop_waiting(&mut current).await;
        // The replaced one falls back to what is stored.
        self.refresh().await;
        let opened: ServiceResult<_> = async {
            let started = service.begin().await?;
            self.set(account, SignInState::InProgress, None);
            match place {
                Place::Screen => self.inner.launcher.open_sign_in_page(&started.url).await?,
                // The page of a replaced sign-in leads nowhere now.
                Place::Phone => self.close_window().await,
            }
            Ok(started)
        }
        .await;
        match opened {
            Ok(started) => {
                let follow = self.clone().follow(account, started.done, place);
                *current = Some(tokio::spawn(follow));
                Ok(started.url)
            }
            Err(e) => {
                service.cancel().await;
                self.settle(account, Some(e.message().to_string())).await;
                // The page of a replaced sign-in may still be there, and
                // nothing would close it any more.
                self.close_window().await;
                Err(e)
            }
        }
    }

    /// Waits for the end of a sign-in and shows it.
    async fn follow(
        self,
        account: SpotifyAccount,
        done: oneshot::Receiver<LoginEnd>,
        place: Place,
    ) {
        let mut window = self.inner.window.clone();
        let closed = async {
            match place {
                Place::Screen => drop(window.wait_for(|open| !*open).await),
                Place::Phone => std::future::pending().await,
            }
        };
        let detail = tokio::select! {
            // A finished sign-in counts even when the window closed with it.
            biased;
            end = done => match end {
                Ok(LoginEnd::SignedIn) => {
                    self.set(account, SignInState::SignedIn, None);
                    self.close_window().await;
                    return;
                }
                Ok(LoginEnd::Refused) => "The sign-in was refused".to_string(),
                Ok(LoginEnd::TimedOut) => "The sign-in was not finished in time".to_string(),
                Ok(LoginEnd::Failed(why)) => why,
                Err(_) => "The sign-in was stopped".to_string(),
            },
            () = closed => {
                if let Ok(service) = self.slot(account) {
                    service.cancel().await;
                }
                "The sign-in page was closed".to_string()
            }
        };
        self.settle(account, Some(detail)).await;
        self.close_window().await;
    }

    /// Closes the browser window when it is open; the launcher goes home when
    /// it was in front.
    async fn close_window(&self) {
        if !*self.inner.window.borrow() {
            return;
        }
        if let Err(e) = self.inner.launcher.close(AppId::Browser).await {
            tracing::warn!(kind = e.kind(), "the sign-in window did not close");
        }
    }

    fn slot(&self, account: SpotifyAccount) -> &Slot {
        match account {
            SpotifyAccount::WebApi => &self.inner.web_api,
            SpotifyAccount::ConnectDevice => &self.inner.connect_device,
        }
    }

    /// The state of an account that is not being signed in.
    async fn resting(&self, account: SpotifyAccount) -> SignInState {
        match self.slot(account) {
            Err(_) => SignInState::Unavailable,
            Ok(service) if service.unavailable().is_some() => SignInState::Unavailable,
            Ok(service) if service.signed_in().await => SignInState::SignedIn,
            Ok(_) => SignInState::SignedOut,
        }
    }

    /// Reads both accounts again (no sign-in may be running) and publishes.
    async fn refresh(&self) {
        let web_api = self.resting(SpotifyAccount::WebApi).await;
        let connect_device = self.resting(SpotifyAccount::ConnectDevice).await;
        self.change(|s| {
            s.web_api = web_api;
            s.connect_device = connect_device;
        });
    }

    /// Ends a sign-in that did not work: an earlier sign-in that is still
    /// stored counts, otherwise the account is signed out.
    async fn settle(&self, account: SpotifyAccount, detail: Option<String>) {
        let state = self.resting(account).await;
        self.set(account, state, detail);
    }

    /// The client ID changed: what was signed in with the old one is over.
    pub(crate) async fn web_client_changed(&self) {
        let mut current = self.inner.current.lock().await;
        self.stop_waiting(&mut current).await;
        self.close_window().await;
        self.refresh().await;
        let detail = why_not(self.slot(SpotifyAccount::WebApi)).map(str::to_string);
        self.change(|s| s.detail = detail);
    }

    /// The player on the Pi was signed in from a phone, or Spotify refused it.
    #[cfg(any(test, feature = "librespot"))]
    pub(crate) async fn device_changed(&self, signed_in: bool) {
        let account = SpotifyAccount::ConnectDevice;
        let mut current = self.inner.current.lock().await;
        if self.status().connect_device == SignInState::InProgress {
            if !signed_in {
                // An old refusal says nothing about the sign-in that waits.
                return;
            }
            // Done on the phone: the page on the car screen is not needed.
            self.stop_waiting(&mut current).await;
            self.close_window().await;
        }
        if signed_in {
            self.set(account, SignInState::SignedIn, None);
        } else {
            let why = "Spotify did not accept the sign-in of the player";
            self.settle(account, Some(why.into())).await;
        }
    }

    /// The stored Web API sign-in was refused by Spotify.
    pub(crate) fn web_api_lost(&self) {
        let waiting = self.status().web_api == SignInState::InProgress;
        if !waiting {
            self.set(
                SpotifyAccount::WebApi,
                SignInState::SignedOut,
                Some("Spotify no longer accepts the saved sign-in".into()),
            );
        }
    }

    fn set(&self, account: SpotifyAccount, state: SignInState, detail: Option<String>) {
        self.change(|s| {
            match account {
                SpotifyAccount::WebApi => s.web_api = state,
                SpotifyAccount::ConnectDevice => s.connect_device = state,
            }
            s.detail = detail;
        });
    }

    fn change(&self, edit: impl FnOnce(&mut SpotifyStatus)) {
        // Published under the lock, so events arrive in the order of changes.
        let mut status = self.inner.status.lock().unwrap_or_else(|p| p.into_inner());
        edit(&mut status);
        self.inner
            .events
            .publish(CoreEvent::Spotify(status.clone()));
    }
}

fn why_not(slot: &Slot) -> Option<&'static str> {
    match slot {
        Ok(service) => service.unavailable(),
        Err(why) => Some(why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::apps::AppInfo;
    use std::time::Duration;
    use tokio::sync::broadcast::Receiver;

    const URL: &str = "https://accounts.spotify.com/authorize?state=SECRET";

    /// An account whose sign-ins the test ends by hand.
    #[derive(Default)]
    struct FakeAccount {
        waiting: StdMutex<Option<oneshot::Sender<LoginEnd>>>,
        stored: StdMutex<bool>,
        /// Refuses to start, as when the callback port is taken.
        busy: bool,
        /// Lacks something the owner can add.
        lacking: StdMutex<Option<&'static str>>,
    }

    impl FakeAccount {
        fn end(&self, end: LoginEnd) {
            *self.stored.lock().unwrap() |= end == LoginEnd::SignedIn;
            let waiting = self.waiting.lock().unwrap().take().expect("a sign-in");
            waiting.send(end).unwrap();
        }

        fn is_waiting(&self) -> bool {
            self.waiting.lock().unwrap().is_some()
        }
    }

    #[async_trait]
    impl SignIn for FakeAccount {
        async fn begin(&self) -> ServiceResult<LoginStarted> {
            if self.busy {
                return Err(ServiceError::unavailable("callback port busy"));
            }
            let (tx, done) = oneshot::channel();
            *self.waiting.lock().unwrap() = Some(tx);
            Ok(LoginStarted {
                url: URL.into(),
                done,
            })
        }

        async fn cancel(&self) {
            self.waiting.lock().unwrap().take();
        }

        async fn signed_in(&self) -> bool {
            *self.stored.lock().unwrap()
        }

        fn unavailable(&self) -> Option<&'static str> {
            *self.lacking.lock().unwrap()
        }

        async fn give_address(&self, address: &str) -> ServiceResult<()> {
            if address != "good" {
                return Err(ServiceError::invalid("not that one"));
            }
            self.end(LoginEnd::SignedIn);
            Ok(())
        }
    }

    /// A launcher that only knows the sign-in window.
    struct FakeLauncher {
        window: watch::Sender<bool>,
        opened: StdMutex<Vec<String>>,
        broken: bool,
        /// How long the browser takes to open.
        slow: Duration,
    }

    #[async_trait]
    impl AppLauncher for FakeLauncher {
        async fn launch(&self, _: AppId) -> ServiceResult<()> {
            Ok(())
        }

        async fn close(&self, app: AppId) -> ServiceResult<()> {
            assert_eq!(app, AppId::Browser);
            self.window.send_replace(false);
            Ok(())
        }

        async fn go_home(&self) -> ServiceResult<()> {
            Ok(())
        }

        async fn foreground(&self) -> ServiceResult<AppId> {
            Ok(AppId::Home)
        }

        async fn list(&self) -> ServiceResult<Vec<AppInfo>> {
            Ok(Vec::new())
        }

        async fn open_sign_in_page(&self, url: &str) -> ServiceResult<()> {
            if self.broken {
                return Err(ServiceError::unavailable("no browser"));
            }
            tokio::time::sleep(self.slow).await;
            self.opened.lock().unwrap().push(url.to_string());
            self.window.send_replace(true);
            Ok(())
        }
    }

    struct Rig {
        accounts: SpotifyAccounts,
        web: Arc<FakeAccount>,
        device: Arc<FakeAccount>,
        launcher: Arc<FakeLauncher>,
        rx: Receiver<CoreEvent>,
    }

    async fn rig(broken: bool) -> Rig {
        rig_with(broken, Duration::ZERO, FakeAccount::default()).await
    }

    async fn rig_with(broken: bool, slow: Duration, device: FakeAccount) -> Rig {
        let events = EventBus::new(32);
        let rx = events.subscribe();
        let (window, window_rx) = watch::channel(false);
        let web = Arc::new(FakeAccount::default());
        let device = Arc::new(device);
        let launcher = Arc::new(FakeLauncher {
            window,
            opened: StdMutex::default(),
            broken,
            slow,
        });
        let accounts = SpotifyAccounts::new(
            Ok(web.clone()),
            Ok(device.clone()),
            launcher.clone(),
            window_rx,
            events,
        )
        .await;
        Rig {
            accounts,
            web,
            device,
            launcher,
            rx,
        }
    }

    impl Rig {
        async fn until(&mut self, wanted: impl Fn(&SpotifyStatus) -> bool) -> SpotifyStatus {
            loop {
                let event = tokio::time::timeout(Duration::from_secs(5), self.rx.recv())
                    .await
                    .expect("a status")
                    .unwrap();
                let CoreEvent::Spotify(status) = event else {
                    continue;
                };
                assert!(!format!("{status:?}").contains("SECRET"));
                if wanted(&status) {
                    return status;
                }
            }
        }
    }

    #[tokio::test]
    async fn a_sign_in_opens_the_page_and_ends_signed_in() {
        let mut rig = rig(false).await;
        assert_eq!(rig.accounts.status().web_api, SignInState::SignedOut);
        rig.accounts.sign_in(SpotifyAccount::WebApi).await.unwrap();
        assert_eq!(rig.accounts.status().web_api, SignInState::InProgress);
        assert_eq!(*rig.launcher.opened.lock().unwrap(), vec![URL.to_string()]);
        rig.web.end(LoginEnd::SignedIn);
        let status = rig.until(|s| s.web_api == SignInState::SignedIn).await;
        assert_eq!(status.detail, None);
        assert_eq!(status.connect_device, SignInState::SignedOut);
        // The window goes away with the sign-in.
        let mut window = rig.launcher.window.subscribe();
        tokio::time::timeout(Duration::from_secs(5), window.wait_for(|open| !*open))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn failures_say_why_and_keep_an_older_sign_in() {
        let mut rig = rig(false).await;
        rig.accounts.sign_in(SpotifyAccount::WebApi).await.unwrap();
        rig.web.end(LoginEnd::TimedOut);
        let status = rig.until(|s| s.detail.is_some()).await;
        assert_eq!(status.web_api, SignInState::SignedOut);

        *rig.device.stored.lock().unwrap() = true;
        rig.accounts
            .sign_in(SpotifyAccount::ConnectDevice)
            .await
            .unwrap();
        rig.device.end(LoginEnd::Failed("no network".into()));
        let status = rig
            .until(|s| s.detail.as_deref() == Some("no network"))
            .await;
        assert_eq!(status.connect_device, SignInState::SignedIn);
    }

    #[tokio::test]
    async fn a_sign_in_on_the_phone_opens_no_window() {
        let mut rig = rig(false).await;
        // One on the screen still waits; its page goes away.
        rig.accounts
            .sign_in(SpotifyAccount::ConnectDevice)
            .await
            .unwrap();
        assert_eq!(
            rig.accounts
                .sign_in_on_phone(SpotifyAccount::WebApi)
                .await
                .unwrap(),
            URL
        );
        assert!(!*rig.launcher.window.borrow());
        assert_eq!(rig.launcher.opened.lock().unwrap().len(), 1);
        assert_eq!(rig.accounts.status().web_api, SignInState::InProgress);
        // A wrong address does not end it.
        assert!(
            rig.accounts
                .finish_on_phone(SpotifyAccount::WebApi, "bad")
                .await
                .is_err()
        );
        assert!(rig.web.is_waiting());
        rig.accounts
            .finish_on_phone(SpotifyAccount::WebApi, "good")
            .await
            .unwrap();
        rig.until(|s| s.web_api == SignInState::SignedIn).await;
    }

    #[tokio::test]
    async fn the_player_can_be_signed_in_on_the_phone_too() {
        let mut rig = rig(false).await;
        let device = SpotifyAccount::ConnectDevice;
        assert_eq!(rig.accounts.sign_in_on_phone(device).await.unwrap(), URL);
        assert_eq!(
            rig.accounts.status().connect_device,
            SignInState::InProgress
        );
        assert!(rig.launcher.opened.lock().unwrap().is_empty());
        rig.accounts.finish_on_phone(device, "good").await.unwrap();
        rig.until(|s| s.connect_device == SignInState::SignedIn)
            .await;
        assert!(!rig.web.is_waiting());
    }

    #[tokio::test]
    async fn an_account_becomes_usable_when_the_owner_adds_what_it_lacks() {
        let rig = rig(false).await;
        *rig.web.lacking.lock().unwrap() = Some("no client ID");
        rig.accounts.web_client_changed().await;
        let status = rig.accounts.status();
        assert_eq!(status.web_api, SignInState::Unavailable);
        assert_eq!(status.detail.as_deref(), Some("no client ID"));
        assert!(
            rig.accounts
                .sign_in_on_phone(SpotifyAccount::WebApi)
                .await
                .is_err()
        );
        *rig.web.lacking.lock().unwrap() = None;
        rig.accounts.web_client_changed().await;
        assert_eq!(rig.accounts.status().web_api, SignInState::SignedOut);
        assert_eq!(rig.accounts.status().detail, None);
        rig.accounts
            .sign_in_on_phone(SpotifyAccount::WebApi)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_tap_in_the_spotify_app_ends_the_sign_in_on_the_screen() {
        let rig = rig(false).await;
        let device = SpotifyAccount::ConnectDevice;
        rig.accounts.sign_in(device).await.unwrap();
        rig.accounts.device_changed(false).await;
        assert!(rig.device.is_waiting(), "an old refusal changes nothing");
        *rig.device.stored.lock().unwrap() = true;
        rig.accounts.device_changed(true).await;
        assert!(!rig.device.is_waiting());
        assert!(!*rig.launcher.window.borrow());
        assert_eq!(rig.accounts.status().connect_device, SignInState::SignedIn);
        *rig.device.stored.lock().unwrap() = false;
        rig.accounts.device_changed(false).await;
        let status = rig.accounts.status();
        assert_eq!(status.connect_device, SignInState::SignedOut);
        assert!(status.detail.is_some());
    }

    #[tokio::test]
    async fn a_second_sign_in_replaces_the_first() {
        let rig = rig(false).await;
        rig.accounts.sign_in(SpotifyAccount::WebApi).await.unwrap();
        rig.accounts
            .sign_in(SpotifyAccount::ConnectDevice)
            .await
            .unwrap();
        assert!(!rig.web.is_waiting());
        assert!(rig.device.is_waiting());
        let status = rig.accounts.status();
        assert_eq!(status.web_api, SignInState::SignedOut);
        assert_eq!(status.connect_device, SignInState::InProgress);
    }

    #[tokio::test]
    async fn closing_the_page_ends_the_sign_in() {
        let mut rig = rig(false).await;
        rig.accounts.sign_in(SpotifyAccount::WebApi).await.unwrap();
        rig.launcher.close(AppId::Browser).await.unwrap();
        let status = rig.until(|s| s.detail.is_some()).await;
        assert_eq!(status.web_api, SignInState::SignedOut);
        assert!(!rig.web.is_waiting(), "the listener is stopped too");
    }

    #[tokio::test]
    async fn a_page_that_does_not_open_is_an_error() {
        let rig = rig(true).await;
        assert!(rig.accounts.sign_in(SpotifyAccount::WebApi).await.is_err());
        let status = rig.accounts.status();
        assert_eq!(status.web_api, SignInState::SignedOut);
        assert_eq!(status.detail.as_deref(), Some("no browser"));
        assert!(!rig.web.is_waiting());
    }

    #[tokio::test]
    async fn a_replacement_that_does_not_start_closes_the_old_page() {
        let busy = FakeAccount {
            busy: true,
            ..FakeAccount::default()
        };
        let rig = rig_with(false, Duration::ZERO, busy).await;
        rig.accounts.sign_in(SpotifyAccount::WebApi).await.unwrap();
        assert!(*rig.launcher.window.borrow());
        let second = rig.accounts.sign_in(SpotifyAccount::ConnectDevice).await;
        assert!(second.is_err());
        assert!(!rig.web.is_waiting());
        assert!(!*rig.launcher.window.borrow(), "a dead page was left open");
    }

    #[tokio::test]
    async fn a_caller_that_gives_up_does_not_strand_the_sign_in() {
        let slow = Duration::from_millis(100);
        let mut rig = rig_with(false, slow, FakeAccount::default()).await;
        let call = rig.accounts.sign_in(SpotifyAccount::WebApi);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), call)
                .await
                .is_err()
        );
        let mut window = rig.launcher.window.subscribe();
        tokio::time::timeout(Duration::from_secs(5), window.wait_for(|open| *open))
            .await
            .expect("the page still opens")
            .unwrap();
        rig.web.end(LoginEnd::SignedIn);
        rig.until(|s| s.web_api == SignInState::SignedIn).await;
    }

    #[tokio::test]
    async fn an_account_that_cannot_be_used_says_why() {
        let launcher = Arc::new(FakeLauncher {
            window: watch::channel(false).0,
            opened: StdMutex::default(),
            broken: false,
            slow: Duration::ZERO,
        });
        let accounts = SpotifyAccounts::new(
            Ok(Arc::new(FakeAccount::default())),
            Err("not in this build"),
            launcher.clone(),
            launcher.window.subscribe(),
            EventBus::new(4),
        )
        .await;
        let status = accounts.status();
        assert_eq!(status.connect_device, SignInState::Unavailable);
        assert_eq!(status.detail.as_deref(), Some("not in this build"));
        let err = accounts.sign_in(SpotifyAccount::ConnectDevice).await;
        assert!(matches!(err, Err(ServiceError::Unavailable(_))));
        assert!(launcher.opened.lock().unwrap().is_empty());
        accounts.web_api_lost();
        assert!(accounts.status().detail.unwrap().contains("no longer"));
    }
}
