//! What the setup page can see and do: keys, the Spotify sign-ins, the state of
//! the car link and the paired browsers.
//!
//! `http.rs` checks who asks and opens the sealed message; this module gets the
//! text inside. Key values go from there into their files and nowhere else:
//! they are never logged, never sent back and not kept in memory.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::apps::SpotifyAccount;
use carlink_core::config::Config;
use carlink_core::nav::NavApp;
use carlink_core::secret::Secret;
use carlink_core::{ServiceError, ServiceResult, fsutil};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::accounts::SpotifyAccounts;
use crate::pairing::PairingManager;
use crate::spotify::SpotifyPlayer;

/// Longest wait for the key test. More than for a place search: somebody waits
/// for this answer, and a satellite link can be slow.
const KEY_TEST_WAIT: Duration = Duration::from_secs(15);

/// The keys the page can set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyName {
    /// The assistant.
    Openai,
    /// Google Places.
    Google,
    /// Mapbox Search.
    Mapbox,
}

const KEYS: [KeyName; 3] = [KeyName::Openai, KeyName::Google, KeyName::Mapbox];

impl KeyName {
    fn file(self, cfg: &Config) -> &Path {
        match self {
            Self::Openai => &cfg.assistant.api_key_file,
            Self::Google => &cfg.nav.geocoder.google_key_file,
            Self::Mapbox => &cfg.nav.geocoder.mapbox_key_file,
        }
    }

    /// Checks the shape, so a mistyped or swapped key is refused with a reason
    /// and nothing odd gets into a request header.
    fn check(self, value: &str) -> Result<(), &'static str> {
        let token = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
        if !value.chars().all(token) {
            return Err("That is not a key: it has spaces or other signs in it");
        }
        let (starts, longest, wrong) = match self {
            Self::Openai => (&["sk-"][..], 400, "An OpenAI key starts with sk-"),
            Self::Google => (&[""][..], 200, "That is not a Google key"),
            Self::Mapbox => (
                &["pk.", "sk."][..],
                400,
                "A Mapbox token starts with pk. or sk.",
            ),
        };
        if !starts.iter().any(|s| value.starts_with(s)) {
            return Err(wrong);
        }
        if !(20..=longest).contains(&value.len()) {
            return Err("That key has the wrong length: copy all of it");
        }
        Ok(())
    }
}

/// A phone in the middle of Bluetooth pairing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PhoneAsks {
    /// The name the phone gives itself.
    pub name: String,
    /// The six digits that the phone shows too.
    pub code: String,
}

/// The car as the page shows it.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CarStatus {
    /// The link to the car, in words.
    pub link: String,
    /// The connected phone.
    pub phone: Option<String>,
    /// The Wi-Fi network.
    pub wifi: Option<String>,
    /// Whether the internet can be reached.
    pub online: bool,
    /// Software version.
    pub version: String,
    /// Temperature of the Pi, degrees Celsius.
    pub temperature_c: Option<f32>,
    /// `true` when the supply voltage is or was too low.
    pub low_voltage: bool,
    /// Whether a phone can be paired over Bluetooth right now.
    pub pairing_phone: bool,
    /// The phone that waits for its code to be approved.
    pub phone_asks: Option<PhoneAsks>,
    /// The last warnings that were shown on the car screen, newest first.
    pub hints: Vec<String>,
}

/// What the setup page needs from the rest of the daemon.
#[async_trait]
pub trait SetupHost: Send + Sync {
    /// The car right now. Called every few seconds while a page is open.
    async fn status(&self) -> CarStatus;
    /// Makes the Pi visible for a new phone, as the button in Settings does.
    async fn pair_phone(&self) -> ServiceResult<()>;
    /// Approves or refuses the phone that shows `code`. Fails when that phone
    /// no longer waits, so an old page cannot approve another one.
    async fn answer_phone(&self, code: &str, accept: bool) -> ServiceResult<()>;
    /// The car screen as a PNG picture.
    async fn screen(&self) -> ServiceResult<Vec<u8>>;
    /// A finger on the car screen, from one place to another; both in shares of
    /// its width and height.
    async fn touch(&self, from: (f32, f32), to: (f32, f32)) -> ServiceResult<()>;
    /// Types into the app in front. The text may be a password: it is never
    /// logged.
    async fn type_text(&self, text: &str) -> ServiceResult<()>;
    /// Presses a key in the app in front.
    async fn press(&self, key: ScreenKey) -> ServiceResult<()>;
    /// A key was stored or removed.
    fn keys_changed(&self);
    /// The navigation app chosen in Settings.
    fn default_nav_app(&self) -> NavApp;
}

/// The keys and places beside the picture of the car screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenKey {
    /// Sends what was typed.
    Enter,
    /// Deletes a character.
    Backspace,
    /// The home screen of the car.
    Home,
    /// Google Play.
    Store,
}

/// What the page can ask for. The text is JSON inside a sealed message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Store or remove a key.
    Key,
    /// Ask OpenAI whether it accepts the stored key.
    KeyTest,
    /// Store or remove the Spotify client ID.
    ClientId,
    /// Start a Spotify sign-in on the phone.
    SpotifyStart,
    /// End it with the address the phone stopped at.
    SpotifyFinish,
    /// Forget a paired browser.
    Forget,
    /// Pair a phone over Bluetooth.
    PairPhone,
    /// Approve or refuse the phone that wants to pair.
    AnswerPhone,
    /// Touch the car screen.
    ScreenTouch,
    /// Type into the app in front.
    ScreenText,
    /// Press a key there.
    ScreenKey,
}

impl Action {
    /// The action of `POST /api/v1/setup/<name>`; the name is also the purpose
    /// the message is sealed for.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "key" => Self::Key,
            "key-test" => Self::KeyTest,
            "client-id" => Self::ClientId,
            "spotify-start" => Self::SpotifyStart,
            "spotify-finish" => Self::SpotifyFinish,
            "forget" => Self::Forget,
            "pair-phone" => Self::PairPhone,
            "answer-phone" => Self::AnswerPhone,
            "screen-touch" => Self::ScreenTouch,
            "screen-text" => Self::ScreenText,
            "screen-key" => Self::ScreenKey,
            _ => return None,
        })
    }
}

// No Debug: these hold keys and addresses with codes.
#[derive(Deserialize)]
struct KeyText {
    name: KeyName,
    /// `None` removes the key.
    value: Option<String>,
}

#[derive(Deserialize)]
struct ClientIdText {
    value: Option<String>,
}

#[derive(Deserialize)]
struct AccountText {
    account: SpotifyAccount,
}

#[derive(Deserialize)]
struct AddressText {
    account: SpotifyAccount,
    address: String,
}

#[derive(Deserialize)]
struct AnswerText {
    code: String,
    accept: bool,
}

#[derive(Deserialize)]
struct TouchText {
    from: (f32, f32),
    to: (f32, f32),
}

#[derive(Deserialize)]
struct TypedText {
    text: String,
}

#[derive(Deserialize)]
struct PressText {
    key: ScreenKey,
}

#[derive(Deserialize)]
struct ForgetText {
    device_id: String,
}

fn read<'a, T: Deserialize<'a>>(text: &'a [u8]) -> ServiceResult<T> {
    // The error of serde may quote the text: it is not passed on.
    serde_json::from_slice(text).map_err(|_| ServiceError::invalid("the page sent something odd"))
}

struct Inner {
    cfg: Arc<Config>,
    client: reqwest::Client,
    pairing: PairingManager,
    player: Arc<SpotifyPlayer>,
    accounts: SpotifyAccounts,
    host: OnceLock<Arc<dyn SetupHost>>,
    /// Where OpenAI lists its models; `None` when the configured address may
    /// not be used with the key.
    models_url: Option<String>,
    /// One change of the key files at a time.
    writing: Mutex<()>,
}

/// The setup page's side of the daemon. Cheap to clone.
#[derive(Clone)]
pub struct Setup {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Setup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Setup").finish_non_exhaustive()
    }
}

/// The model list of the API the assistant uses, when the assistant itself
/// would send its key there: https, and one of the allowed hosts.
fn models_url(cfg: &Config) -> Option<String> {
    let url = url::Url::parse(&cfg.assistant.responses.url).ok()?;
    let host = url.host_str()?;
    let allowed = cfg
        .assistant
        .allowed_hosts
        .iter()
        .any(|h| h.eq_ignore_ascii_case(host));
    (url.scheme() == "https" && allowed)
        .then(|| url.join("/v1/models").ok())
        .flatten()
        .map(String::from)
}

impl Setup {
    /// Builds the service. The car side is attached later.
    pub fn new(
        cfg: Arc<Config>,
        client: reqwest::Client,
        pairing: PairingManager,
        player: Arc<SpotifyPlayer>,
        accounts: SpotifyAccounts,
    ) -> Self {
        let models_url = models_url(&cfg);
        Self::with_models_url(cfg, client, pairing, player, accounts, models_url)
    }

    fn with_models_url(
        cfg: Arc<Config>,
        client: reqwest::Client,
        pairing: PairingManager,
        player: Arc<SpotifyPlayer>,
        accounts: SpotifyAccounts,
        models_url: Option<String>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                cfg,
                client,
                pairing,
                player,
                accounts,
                host: OnceLock::new(),
                models_url,
                writing: Mutex::new(()),
            }),
        }
    }

    /// Gives the page the car's state. Only the first host counts.
    pub fn attach(&self, host: Arc<dyn SetupHost>) {
        let _ = self.inner.host.set(host);
    }

    /// The navigation app chosen in Settings; `None` while the car is starting.
    pub(crate) fn default_nav_app(&self) -> Option<NavApp> {
        self.inner.host.get().map(|host| host.default_nav_app())
    }

    fn path(&self, name: KeyName) -> PathBuf {
        self.inner
            .cfg
            .resolve_secret_path(name.file(&self.inner.cfg))
    }

    /// Everything the page shows, for the browser `device_id`.
    pub async fn state(&self, device_id: &str) -> Value {
        let this = self.clone();
        let keys = tokio::task::spawn_blocking(move || {
            KEYS.map(|name| {
                let cfg = &this.inner.cfg;
                let hint = cfg.load_secret(name.file(cfg)).ok().map(|k| k.hint());
                json!({"name": name, "stored": hint.is_some(), "hint": hint})
            })
        })
        .await
        .map(|keys| json!(keys))
        .unwrap_or_default();
        let status = self.inner.accounts.status();
        let car = match self.inner.host.get() {
            Some(host) => Some(host.status().await),
            None => None,
        };
        let browsers = self.inner.pairing.devices().await;
        json!({
            "can_change": self.inner.pairing.has_key(device_id),
            "device_id": device_id,
            "keys": keys,
            "spotify": {
                "web_api": status.web_api,
                "connect_device": status.connect_device,
                "detail": status.detail,
                "client_id": self.inner.player.client_id(),
                "redirect_uri": self.inner.cfg.apps.spotify.redirect_uri,
                "device_name": self.inner.cfg.apps.spotify.device_name,
            },
            "car": car,
            "browsers": browsers,
        })
    }

    /// Does what an opened message asks for.
    pub async fn run(&self, action: Action, text: &[u8]) -> ServiceResult<Value> {
        let done = json!({"ok": true});
        match action {
            Action::Key => {
                let key: KeyText = read(text)?;
                self.store_key(key.name, key.value).await?;
                Ok(done)
            }
            Action::KeyTest => Ok(self.test_openai().await),
            Action::ClientId => {
                let id: ClientIdText = read(text)?;
                self.inner.player.set_client_id(id.value.as_deref()).await?;
                self.inner.accounts.web_client_changed().await;
                Ok(done)
            }
            Action::SpotifyStart => {
                let text: AccountText = read(text)?;
                let url = self.inner.accounts.sign_in_on_phone(text.account).await?;
                Ok(json!({"url": url}))
            }
            Action::SpotifyFinish => {
                let text: AddressText = read(text)?;
                self.inner
                    .accounts
                    .finish_on_phone(text.account, &text.address)
                    .await?;
                Ok(done)
            }
            Action::Forget => {
                let text: ForgetText = read(text)?;
                self.inner.pairing.revoke(&text.device_id).await?;
                Ok(done)
            }
            Action::PairPhone => {
                self.host()?.pair_phone().await?;
                Ok(done)
            }
            Action::AnswerPhone => {
                let text: AnswerText = read(text)?;
                self.host()?.answer_phone(&text.code, text.accept).await?;
                Ok(done)
            }
            Action::ScreenTouch => {
                let text: TouchText = read(text)?;
                let inside =
                    |(x, y): (f32, f32)| (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y);
                if !inside(text.from) || !inside(text.to) {
                    return Err(ServiceError::invalid("that is beside the screen"));
                }
                self.host()?.touch(text.from, text.to).await?;
                Ok(done)
            }
            Action::ScreenText => {
                let text: TypedText = read(text)?;
                self.host()?.type_text(&text.text).await?;
                Ok(done)
            }
            Action::ScreenKey => {
                let text: PressText = read(text)?;
                self.host()?.press(text.key).await?;
                Ok(done)
            }
        }
    }

    /// The car screen, for a browser that may change things here.
    pub(crate) async fn screen(&self, device_id: &str) -> ServiceResult<Vec<u8>> {
        if !self.inner.pairing.has_key(device_id) {
            return Err(ServiceError::denied(
                "This phone can only look at the settings",
            ));
        }
        self.host()?.screen().await
    }

    fn host(&self) -> ServiceResult<&Arc<dyn SetupHost>> {
        self.inner
            .host
            .get()
            .ok_or_else(|| ServiceError::unavailable("The car is still starting"))
    }

    async fn store_key(&self, name: KeyName, value: Option<String>) -> ServiceResult<()> {
        let value = value.map(Secret::new);
        if let Some(value) = &value {
            name.check(value.expose()).map_err(ServiceError::invalid)?;
        }
        let path = self.path(name);
        let gate = self.inner.writing.lock().await;
        let removed = value.is_none();
        let written = tokio::task::spawn_blocking(move || match value {
            Some(value) => fsutil::write_atomic_private(&path, value.expose().as_bytes())
                .map_err(|e| e.to_string()),
            None => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            },
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        drop(gate);
        written.map_err(|e| {
            tracing::error!(?name, error = %e, "could not change a key file");
            ServiceError::backend("The Pi could not save that")
        })?;
        tracing::info!(?name, removed, "a key was changed on the setup page");
        if let Some(host) = self.inner.host.get() {
            host.keys_changed();
        }
        Ok(())
    }

    /// One request that costs nothing: the list of models.
    async fn test_openai(&self) -> Value {
        let answer = |result: &str, message: &str| json!({"result": result, "message": message});
        let cfg = self.inner.cfg.clone();
        let key = tokio::task::spawn_blocking(move || cfg.load_openai_key().ok())
            .await
            .ok()
            .flatten();
        let Some(key) = key else {
            return answer("missing", "No OpenAI key is stored.");
        };
        let Some(url) = &self.inner.models_url else {
            return answer(
                "unknown",
                "The assistant is set to an address where the key may not go.",
            );
        };
        let sent = self
            .inner
            .client
            .get(url)
            .bearer_auth(key.expose())
            .timeout(KEY_TEST_WAIT)
            .send()
            .await;
        match sent.map(|r| r.status().as_u16()) {
            Ok(200) => answer(
                "ok",
                "OpenAI accepts the key. The account also needs credit.",
            ),
            Ok(401) => answer("rejected", "OpenAI does not accept the key."),
            Ok(403) => answer(
                "limited",
                "OpenAI knows the key, but it may not use everything. The assistant may still work.",
            ),
            Ok(429) => answer(
                "limited",
                "OpenAI says that the limit of the key is reached.",
            ),
            Ok(code) => answer("unknown", &format!("OpenAI answered with error {code}.")),
            Err(e) if e.is_timeout() => answer("slow", "OpenAI did not answer in time. Try again."),
            Err(_) => answer("offline", "The car cannot reach OpenAI: no internet."),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testkit;
    use carlink_core::event::EventBus;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Counts what the setup page asked of the daemon.
    #[derive(Default)]
    pub(crate) struct FakeHost {
        pub(crate) pairings: AtomicUsize,
        pub(crate) answers: std::sync::Mutex<Vec<bool>>,
        pub(crate) key_changes: AtomicUsize,
        pub(crate) nav_app: std::sync::Mutex<Option<NavApp>>,
        pub(crate) on_screen: std::sync::Mutex<Vec<String>>,
    }

    impl FakeHost {
        fn note(&self, what: String) {
            self.on_screen.lock().unwrap().push(what);
        }
    }

    #[async_trait]
    impl SetupHost for FakeHost {
        async fn status(&self) -> CarStatus {
            CarStatus {
                link: "Connected".into(),
                hints: vec!["a hint".into()],
                ..CarStatus::default()
            }
        }

        async fn pair_phone(&self) -> ServiceResult<()> {
            self.pairings.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn answer_phone(&self, code: &str, accept: bool) -> ServiceResult<()> {
            if code != "001234" {
                return Err(ServiceError::not_found("no such phone"));
            }
            self.answers.lock().unwrap().push(accept);
            Ok(())
        }

        async fn screen(&self) -> ServiceResult<Vec<u8>> {
            Ok(b"\x89PNG".to_vec())
        }

        async fn touch(&self, from: (f32, f32), to: (f32, f32)) -> ServiceResult<()> {
            self.note(format!("touch {from:?} {to:?}"));
            Ok(())
        }

        async fn type_text(&self, text: &str) -> ServiceResult<()> {
            self.note(format!("type {text}"));
            Ok(())
        }

        async fn press(&self, key: ScreenKey) -> ServiceResult<()> {
            self.note(format!("press {key:?}"));
            Ok(())
        }

        fn keys_changed(&self) {
            self.key_changes.fetch_add(1, Ordering::SeqCst);
        }

        fn default_nav_app(&self) -> NavApp {
            self.nav_app.lock().unwrap().unwrap_or(NavApp::Waze)
        }
    }

    /// A made-up key of the right shape.
    pub(crate) const FAKE_KEY: &str = "sk-made-up-for-the-tests-0000abcd";

    pub(crate) async fn setup(
        cfg: Arc<Config>,
        pairing: PairingManager,
        models_url: Option<String>,
    ) -> Setup {
        crate::install_test_crypto();
        let client = crate::geocode::build_client(Duration::from_secs(5)).unwrap();
        let events = EventBus::new(16);
        let player = Arc::new(SpotifyPlayer::new(
            cfg.clone(),
            client.clone(),
            events.clone(),
        ));
        let accounts = SpotifyAccounts::new(
            Ok(Arc::new(player.clone())),
            Err("not in this test"),
            Arc::new(testkit::NoLauncher),
            tokio::sync::watch::channel(false).1,
            events,
        )
        .await;
        Setup::with_models_url(cfg, client, pairing, player, accounts, models_url)
    }

    fn config(dir: &Path) -> Arc<Config> {
        let mut cfg = testkit::config_in(dir);
        cfg.general.secrets_dir = dir.join("secrets");
        cfg.general.data_dir = dir.join("data");
        cfg.general.enforce_secret_permissions = false;
        cfg.http.tokens_path = dir.join("phones.json");
        cfg.apps.spotify.enabled = true;
        cfg.apps.spotify.client_id = String::new();
        Arc::new(cfg)
    }

    async fn rig(dir: &Path) -> (Setup, Arc<Config>, Arc<FakeHost>) {
        let cfg = config(dir);
        let pairing = PairingManager::load(cfg.http.clone());
        let setup = setup(cfg.clone(), pairing, None).await;
        let host = Arc::new(FakeHost::default());
        setup.attach(host.clone());
        (setup, cfg, host)
    }

    fn put(name: &str, value: Option<&str>) -> Vec<u8> {
        serde_json::to_vec(&json!({"name": name, "value": value})).unwrap()
    }

    #[tokio::test]
    async fn keys_are_stored_shown_only_as_a_hint_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let (setup, cfg, host) = rig(dir.path()).await;
        let before = setup.state("d").await;
        assert_eq!(before["keys"][0]["stored"], false);
        assert_eq!(before["car"]["link"], "Connected");

        let text = put("openai", Some(&format!("  {FAKE_KEY}\n")));
        setup.run(Action::Key, &text).await.unwrap();
        assert_eq!(cfg.load_openai_key().unwrap().expose(), FAKE_KEY);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = cfg.resolve_secret_path(&cfg.assistant.api_key_file);
            let mode = std::fs::metadata(file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let state = setup.state("d").await;
        assert_eq!(state["keys"][0]["stored"], true);
        assert!(state["keys"][0]["hint"].as_str().unwrap().contains("abcd"));
        assert!(!state.to_string().contains(FAKE_KEY));

        setup.run(Action::Key, &put("openai", None)).await.unwrap();
        assert!(cfg.load_openai_key().is_err());
        // Twice is fine.
        setup.run(Action::Key, &put("openai", None)).await.unwrap();
        assert_eq!(host.key_changes.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn text_that_is_no_key_is_refused_and_not_repeated() {
        let dir = tempfile::tempdir().unwrap();
        let (setup, cfg, _host) = rig(dir.path()).await;
        let long = format!("sk-{}", "x".repeat(400));
        for (name, value) in [
            ("openai", "sk-short"),
            ("openai", "not-an-openai-key-at-all-000"),
            ("openai", "sk-with a space in the middle"),
            ("openai", "sk-with\r\nX-Header: injected-0000"),
            ("openai", &long),
            ("mapbox", FAKE_KEY),
            ("google", "too-short"),
            ("other", FAKE_KEY),
        ] {
            let e = setup
                .run(Action::Key, &put(name, Some(value)))
                .await
                .unwrap_err();
            assert!(!e.message().contains(value), "{name}");
        }
        assert!(cfg.load_openai_key().is_err());
        for (name, value) in [
            ("google", "AIza-made-up_0000000000000000"),
            ("mapbox", "pk.made-up.0000000000000000"),
        ] {
            setup
                .run(Action::Key, &put(name, Some(value)))
                .await
                .unwrap();
        }
    }

    /// An HTTP server that answers every request with `status` and records it.
    async fn answers(status: &'static str) -> (String, Arc<std::sync::Mutex<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/models", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                log.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        (url, seen)
    }

    #[tokio::test]
    async fn the_openai_test_says_what_happened() {
        for (status, want) in [
            ("200 OK", "ok"),
            ("401 Unauthorized", "rejected"),
            ("403 Forbidden", "limited"),
            ("500 Oops", "unknown"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let cfg = config(dir.path());
            let (url, seen) = answers(status).await;
            let pairing = PairingManager::load(cfg.http.clone());
            let setup = setup(cfg, pairing, Some(url)).await;
            let none = setup.run(Action::KeyTest, b"{}").await.unwrap();
            assert_eq!(none["result"], "missing");
            assert!(seen.lock().unwrap().is_empty());
            setup
                .run(Action::Key, &put("openai", Some(FAKE_KEY)))
                .await
                .unwrap();
            let got = setup.run(Action::KeyTest, b"{}").await.unwrap();
            assert_eq!(got["result"], want);
            assert!(!got.to_string().contains(FAKE_KEY));
            let seen = seen.lock().unwrap().to_lowercase();
            assert!(seen.starts_with("get /v1/models "));
            assert!(seen.contains(&format!("authorization: bearer {FAKE_KEY}")));
        }
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let pairing = PairingManager::load(cfg.http.clone());
        let setup = setup(cfg, pairing, Some("http://127.0.0.1:1/v1/models".into())).await;
        setup
            .run(Action::Key, &put("openai", Some(FAKE_KEY)))
            .await
            .unwrap();
        let got = setup.run(Action::KeyTest, b"{}").await.unwrap();
        assert_eq!(got["result"], "offline");
    }

    #[test]
    fn the_key_is_tested_only_where_the_assistant_may_send_it() {
        let mut cfg = Config::default();
        assert_eq!(
            models_url(&cfg).as_deref(),
            Some("https://api.openai.com/v1/models")
        );
        cfg.assistant.responses.url = "http://api.openai.com/v1/responses".into();
        assert_eq!(models_url(&cfg), None);
        cfg.assistant.responses.url = "https://evil.example/v1/responses".into();
        assert_eq!(models_url(&cfg), None);
    }

    #[tokio::test]
    async fn a_phone_is_approved_by_the_code_it_shows() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Arc::new(testkit::config_in(dir.path()));
        let pairing = PairingManager::load(cfg.http.clone());
        let setup = setup(cfg, pairing, None).await;
        let answer = Action::from_name("answer-phone").unwrap();
        let yes = br#"{"code":"001234","accept":true}"#;
        assert!(setup.run(answer, yes).await.is_err(), "still starting");
        let host = Arc::new(FakeHost::default());
        setup.attach(host.clone());
        let old = br#"{"code":"999999","accept":true}"#;
        assert!(setup.run(answer, old).await.is_err());
        assert!(setup.run(answer, b"{}").await.is_err());
        setup.run(answer, yes).await.unwrap();
        assert_eq!(*host.answers.lock().unwrap(), [true]);
    }

    #[tokio::test]
    async fn the_client_id_makes_the_web_sign_in_usable() {
        let dir = tempfile::tempdir().unwrap();
        let (setup, _cfg, host) = rig(dir.path()).await;
        assert_eq!(setup.state("d").await["spotify"]["web_api"], "unavailable");
        assert!(setup.run(Action::SpotifyStart, b"{}").await.is_err());
        let web = br#"{"account":"web_api"}"#;
        assert!(setup.run(Action::SpotifyStart, web).await.is_err());
        let id = "0123456789abcdef0123456789abcdef";
        let text = json!({"value": id}).to_string();
        setup.run(Action::ClientId, text.as_bytes()).await.unwrap();
        let spotify = &setup.state("d").await["spotify"];
        assert_eq!(spotify["web_api"], "signed_out");
        assert_eq!(spotify["client_id"], id);
        setup.run(Action::PairPhone, b"{}").await.unwrap();
        assert_eq!(host.pairings.load(Ordering::SeqCst), 1);
        assert!(setup.run(Action::Forget, b"not json").await.is_err());
    }
}
