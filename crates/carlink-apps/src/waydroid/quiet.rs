//! The apps of Android keep to their own place: no banner of a notification comes over
//! another app, and Google Maps and Waze leave no small floating map there. The
//! notifications themselves still arrive, for the next turn (`turns.rs`) as well.

use carlink_core::nav::NavApp;

use super::Waydroid;
use super::heal::{PREPARE_TRIES, told};

impl Waydroid {
    /// Tells Android once for each of its starts; called on a timer. Android keeps this
    /// over its starts, so no app has to wait for it. With the switch off, what we have
    /// set is taken back.
    pub async fn quiet_apps(&self) {
        if !self.recently_ready() {
            return;
        }
        {
            let mut st = self.lock();
            if st.quieted || st.quiet_tries >= PREPARE_TRIES {
                return;
            }
            st.quiet_tries += 1;
        }
        let word = if self.cfg.quiet_apps { "on" } else { "off" };
        let answer = self.help(&["quiet-apps", word]).await;
        self.lock().quieted = told(&answer, "banners and floating maps");
    }

    /// Android is told again when a map app is new in the list: it was perhaps not there
    /// the last time. So it is after the first list of this daemon, too.
    pub(super) fn look_for_map_apps(&self, packages: &[String]) {
        let mut maps = vec![NavApp::Waze, NavApp::GoogleMaps];
        maps.retain(|app| packages.iter().any(|p| p == app.package()));
        let mut st = self.lock();
        if maps.iter().any(|app| !st.map_apps.contains(app)) {
            (st.quieted, st.quiet_tries) = (false, 0);
        }
        st.map_apps = maps;
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::Fakes;
    use super::*;

    #[tokio::test]
    async fn banners_and_floating_maps_go_once_for_each_start() {
        let f = Fakes::new();
        f.android.quiet_apps().await;
        assert!(f.calls("").is_empty(), "Android does not run");
        f.android.launch("com.waze").await.unwrap();
        f.android.quiet_apps().await;
        f.android.quiet_apps().await;
        assert_eq!(f.calls("quiet-apps"), ["quiet-apps on"]);
        // A new Android.
        f.android.end_session().await;
        f.android.ensure_ready().await.unwrap();
        f.android.quiet_apps().await;
        assert_eq!(f.calls("quiet-apps").len(), 2);
    }

    #[tokio::test]
    async fn a_map_app_that_was_installed_later_is_told() {
        let f = Fakes::new();
        // Waze is always in the list of this Android.
        let has = |more: &[&str]| {
            let lines = more.iter().map(|p| format!("packageName: {p}\n"));
            let list = lines.collect::<String>();
            std::fs::write(f.dir.path().join("apps"), list).unwrap();
        };
        let beat = async || {
            f.android.quiet_apps().await;
            f.android.look_for_apps().await;
            f.android.quiet_apps().await;
            f.calls("quiet-apps").len()
        };
        let (store, maps) = ("com.android.vending", "com.google.android.apps.maps");
        f.android.ensure_ready().await.unwrap();
        has(&[store]);
        assert_eq!(beat().await, 2, "the first list");
        assert_eq!(beat().await, 2);
        // Another app has nothing to be told, and changes the tiles.
        has(&[store, "org.example.zoo"]);
        assert_eq!(beat().await, 2);
        // The list of installed apps is read elsewhere, too.
        has(&[store, "org.example.zoo", maps]);
        f.android.lock().apps = None;
        f.android.installed().await.unwrap();
        assert_eq!(beat().await, 3);
        assert_eq!(beat().await, 3);
        // Android forgets the right of an app that is removed.
        has(&[store]);
        assert_eq!(beat().await, 3);
        has(&[store, maps]);
        assert_eq!(beat().await, 4);
    }

    #[tokio::test]
    async fn the_switch_takes_it_back_and_a_refusal_is_not_repeated_for_ever() {
        let f = Fakes::with_config(|cfg| cfg.quiet_apps = false);
        f.android.ensure_ready().await.unwrap();
        f.flag("refuse");
        for _ in 0..PREPARE_TRIES + 2 {
            f.android.quiet_apps().await;
        }
        let calls = f.calls("quiet-apps");
        assert_eq!(calls.len(), PREPARE_TRIES as usize);
        assert_eq!(calls[0], "quiet-apps off");
    }
}
