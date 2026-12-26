//! Settings the driver changes on the car screen.
//!
//! The configuration file belongs to the owner and is never rewritten. What
//! the Settings screen changes goes to `<data_dir>/settings.json` and is laid
//! over the file at every start. A change counts at once for whoever reads it
//! through [`Settings::watch`] or [`Settings::current`]: the car screen, the
//! assistant and the phone page.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use carlink_core::config::{CurrentConfig, Units};
use carlink_core::{Config, HomeLayout, ServiceError, ServiceResult};
use serde_json::Value;
use tokio::sync::watch;

/// The next Short comes by itself. The driver changes it on the page of YouTube as well.
pub const SHORTS_AUTOPLAY: &str = "apps.youtube.shorts_autoplay";

type Saved = BTreeMap<String, Value>;

fn path_of(cfg: &Config) -> PathBuf {
    cfg.general.data_dir.join("settings.json")
}

fn typed<T: serde::de::DeserializeOwned>(key: &str, value: &Value) -> ServiceResult<T> {
    serde_json::from_value(value.clone())
        .map_err(|_| ServiceError::invalid(format!("wrong value for {key}")))
}

/// Changes one key. Only the settings of the Settings screen are accepted.
fn apply(cfg: &mut Config, key: &str, value: &Value) -> ServiceResult<()> {
    match key {
        "safety.allow_video_in_motion" => cfg.safety.allow_video_in_motion = typed(key, value)?,
        "safety.allow_keyboard_in_motion" => {
            cfg.safety.allow_keyboard_in_motion = typed(key, value)?;
        }
        "general.pick_up" => cfg.general.pick_up = typed(key, value)?,
        "general.play_at_start" => cfg.general.play_at_start = typed(key, value)?,
        "nav.suggest_places" => cfg.nav.suggest_places = typed(key, value)?,
        "nav.look_up_streets" => cfg.nav.look_up_streets = typed(key, value)?,
        "general.units" => cfg.general.units = typed::<Units>(key, value)?,
        SHORTS_AUTOPLAY => cfg.apps.youtube.shorts_autoplay = typed(key, value)?,
        "nav.default_app" => cfg.nav.default_app = typed(key, value)?,
        "phone.bluetooth" => cfg.phone.bluetooth = typed(key, value)?,
        "phone.bluetooth_with_car" => cfg.phone.bluetooth_with_car = typed(key, value)?,
        "phone.auto_connect" => cfg.phone.auto_connect = typed(key, value)?,
        "phone.play_audio" => cfg.phone.play_audio = typed(key, value)?,
        "phone.to_spotify" => cfg.phone.to_spotify = typed(key, value)?,
        "shell.theme" => cfg.shell.theme = typed(key, value)?,
        "shell.app_size_pct" => cfg.shell.app_size_pct = typed::<u16>(key, value)?.clamp(50, 200),
        "shell.map_quality" => cfg.shell.map_quality = typed(key, value)?,
        "shell.reduce_motion" => cfg.shell.reduce_motion = typed(key, value)?,
        "shell.home" => cfg.shell.home = typed::<HomeLayout>(key, value)?.tidy(),
        _ => return Err(ServiceError::invalid("this setting cannot be changed here")),
    }
    Ok(())
}

/// Lays the saved settings over `cfg` and returns them, and whether the file
/// was damaged. A file or a value that cannot be used is skipped with a warning.
pub fn overlay(cfg: &mut Config) -> (Saved, bool) {
    let saved: Saved = match carlink_core::fsutil::read_optional(&path_of(cfg)) {
        Ok(None) => return (Saved::new(), false),
        Ok(Some(bytes)) => match serde_json::from_slice(&bytes) {
            Ok(saved) => saved,
            Err(e) => {
                tracing::warn!(error = %e, "saved settings are damaged; using the configuration");
                return (Saved::new(), true);
            }
        },
        Err(e) => {
            tracing::warn!(error = %e, "saved settings not readable; using the configuration");
            return (Saved::new(), true);
        }
    };
    let saved = saved
        .into_iter()
        .filter(|(key, value)| match apply(cfg, key, value) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(key, error = %e, "ignored a saved setting");
                false
            }
        })
        .collect();
    (saved, false)
}

/// The settings as they are now.
pub struct Settings {
    current: watch::Sender<Arc<Config>>,
    saved: Mutex<Saved>,
    path: PathBuf,
    /// One writer at a time, so an older state never replaces a newer one.
    writing: tokio::sync::Mutex<()>,
}

impl Settings {
    /// `saved` is what [`overlay`] returned for `cfg`.
    pub fn new(cfg: Arc<Config>, saved: Saved) -> Self {
        let path = path_of(&cfg);
        Self {
            current: watch::Sender::new(cfg),
            saved: Mutex::new(saved),
            path,
            writing: tokio::sync::Mutex::new(()),
        }
    }

    /// The configuration with every change so far.
    pub fn current(&self) -> Arc<Config> {
        self.current.borrow().clone()
    }

    /// The same for a service that keeps running.
    pub fn watch(&self) -> CurrentConfig {
        self.current.subscribe().into()
    }

    fn lock(&self) -> MutexGuard<'_, Saved> {
        self.saved.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Applies and saves a change. A change that cannot be saved still holds
    /// until the daemon stops, and the error says so.
    pub async fn set(&self, key: &str, value: Value) -> ServiceResult<()> {
        {
            let mut saved = self.lock();
            let mut cfg = Config::clone(&self.current());
            apply(&mut cfg, key, &value)?;
            self.current.send_replace(Arc::new(cfg));
            saved.insert(key.to_owned(), value);
        }
        let _one = self.writing.lock().await;
        let saved = self.lock().clone();
        let path = self.path.clone();
        let written = tokio::task::spawn_blocking(move || {
            let text = serde_json::to_vec_pretty(&saved).map_err(|e| e.to_string())?;
            carlink_core::fsutil::write_atomic(&path, &text).map_err(|e| e.to_string())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        written.map_err(|e| {
            tracing::warn!(key, error = %e, "setting not saved");
            ServiceError::Backend("the change is lost at the next start".into())
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use carlink_core::NavApp;
    use serde_json::json;

    fn config(dir: &std::path::Path) -> Config {
        let mut cfg = Config::default();
        cfg.general.data_dir = dir.to_path_buf();
        cfg
    }

    #[tokio::test]
    async fn a_change_holds_now_and_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::new(Arc::new(config(dir.path())), Saved::new());
        let service = settings.watch();
        settings
            .set("nav.default_app", json!("google_maps"))
            .await
            .unwrap();
        settings
            .set("safety.allow_video_in_motion", json!(false))
            .await
            .unwrap();
        assert_eq!(settings.current().nav.default_app, NavApp::GoogleMaps);
        assert_eq!(service.get().nav.default_app, NavApp::GoogleMaps);

        let home = HomeLayout {
            pins: vec![carlink_core::AppId::Waze],
            ..HomeLayout::default()
        };
        settings.set("shell.home", json!(home)).await.unwrap();
        settings.set(SHORTS_AUTOPLAY, json!(true)).await.unwrap();

        let mut next = config(dir.path());
        assert_eq!(overlay(&mut next).0.len(), 4);
        assert!(next.apps.youtube.shorts_autoplay);
        assert_eq!(next.shell.home, home);
        assert_eq!(next.nav.default_app, NavApp::GoogleMaps);
        assert!(!next.safety.allow_video_in_motion);
    }

    #[test]
    fn damaged_settings_put_no_limit_on_a_car_that_moves() {
        use carlink_core::MotionState::{Moving, Unknown};
        let dir = tempfile::tempdir().unwrap();
        for saved in [
            "{}",
            r#"{"safety.allow_video_in_motion":null,"safety.allow_keyboard_in_motion":"no"}"#,
        ] {
            let mut cfg = config(dir.path());
            std::fs::write(path_of(&cfg), saved).unwrap();
            assert!(overlay(&mut cfg).0.is_empty());
            for motion in [Moving, Unknown] {
                assert!(cfg.safety.video_allowed(motion));
                assert!(cfg.safety.keyboard_allowed(motion));
            }
        }
    }

    #[test]
    fn it_is_dark_until_the_owner_chooses_another_look() {
        use carlink_core::config::ThemeMode;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        overlay(&mut cfg);
        assert_eq!(cfg.shell.theme, ThemeMode::Dark);
        for (saved, theme) in [("auto", ThemeMode::Auto), ("light", ThemeMode::Light)] {
            let mut cfg = config(dir.path());
            let text = json!({ "shell.theme": saved }).to_string();
            std::fs::write(path_of(&cfg), text).unwrap();
            overlay(&mut cfg);
            assert_eq!(cfg.shell.theme, theme);
        }
    }

    #[test]
    fn the_side_bar_of_an_older_version_becomes_the_usual_four() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        std::fs::write(
            path_of(&cfg),
            r#"{"shell.home":{"order":[{"app":"phone"},{"app":"later"}],
                "pins":[{"app":"assistant"}],"hidden":[]}}"#,
        )
        .unwrap();
        assert_eq!(overlay(&mut cfg).0.len(), 1);
        assert_eq!(cfg.shell.home.order, [carlink_core::AppId::Phone]);
        assert_eq!(cfg.shell.home.pins, HomeLayout::default().pins);
    }

    #[tokio::test]
    async fn other_keys_and_wrong_values_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::new(Arc::new(config(dir.path())), Saved::new());
        for (key, value) in [
            ("assistant.base_url", json!("https://example.com")),
            ("shell.command", json!("/bin/sh")),
            ("general.units", json!("furlongs")),
            ("shell.map_quality", json!("best")),
            ("safety.allow_video_in_motion", json!("yes")),
        ] {
            let err = settings.set(key, value).await.unwrap_err();
            assert_eq!(err.kind(), "invalid_argument", "{key}");
        }
        assert!(!path_of(&settings.current()).exists());
    }

    #[test]
    fn a_damaged_file_leaves_the_configuration_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        assert_eq!(overlay(&mut cfg), (Saved::new(), false), "no file is fine");
        for junk in ["", "{ not json", "[]", "\0\0\0\0"] {
            std::fs::write(path_of(&cfg), junk).unwrap();
            assert_eq!(overlay(&mut cfg), (Saved::new(), true));
        }
        assert_eq!(cfg.general.units, Units::Imperial);
        std::fs::write(
            path_of(&cfg),
            r#"{"general.units":"metric","shell.command":"x"}"#,
        )
        .unwrap();
        assert_eq!(overlay(&mut cfg).0.len(), 1);
        assert_eq!(cfg.general.units, Units::Metric);
    }
}
