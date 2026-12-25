//! The apps of Android keep to their own place: no banner of a notification comes over
//! another app, and Google Maps and Waze leave no small floating map there. The
//! notifications themselves still arrive, for the next turn (`turns.rs`) as well.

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

    /// An app was installed or removed: a new map app has not been told.
    pub(super) fn quiet_again(&self) {
        let mut st = self.lock();
        (st.quieted, st.quiet_tries) = (false, 0);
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
        // A new app, or a new Android.
        f.android.quiet_again();
        f.android.quiet_apps().await;
        assert_eq!(f.calls("quiet-apps").len(), 2);
        f.android.end_session().await;
        f.android.ensure_ready().await.unwrap();
        f.android.quiet_apps().await;
        assert_eq!(f.calls("quiet-apps").len(), 3);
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
