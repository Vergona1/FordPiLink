//! What the car screen has to know of Android while an app of it opens.

use serde::{Deserialize, Serialize};

use crate::apps::AppId;
use crate::nav::NavApp;

/// How far Android is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AndroidPhase {
    /// It was not started, or nothing is known.
    #[default]
    Off,
    /// It starts for the first time.
    Starting,
    /// It was there and starts again.
    Restarting,
    /// Apps can be opened.
    Up,
    /// It did not come back by itself.
    Stuck,
}

impl AndroidPhase {
    /// Apps have to wait until it is there.
    pub const fn is_starting(self) -> bool {
        matches!(self, Self::Starting | Self::Restarting)
    }
}

/// Android, and the app of it that is on its way to the screen.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AndroidStatus {
    /// How far Android is.
    pub phase: AndroidPhase,
    /// The app that is being opened, whoever asked for it. Not one that is only
    /// brought back.
    pub opening: Option<AppId>,
    /// The app that was started from nothing and has not drawn anything yet.
    pub drawing: Option<AppId>,
    /// The app that builds its picture anew because Android draws finer or less fine
    /// from now on.
    pub fitting: Option<AppId>,
}

impl AppId {
    /// The app with this Android package.
    pub fn from_package(package: &str) -> Self {
        [NavApp::Waze, NavApp::GoogleMaps]
            .into_iter()
            .find(|app| app.package() == package)
            .map_or_else(|| Self::Android(package.to_owned()), Self::from_nav_app)
    }

    /// The app runs in Android.
    pub const fn is_android(&self) -> bool {
        matches!(self, Self::Waze | Self::GoogleMaps | Self::Android(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_is_its_app() {
        assert_eq!(AppId::from_package("com.waze"), AppId::Waze);
        let maps = "com.google.android.apps.maps";
        assert_eq!(AppId::from_package(maps), AppId::GoogleMaps);
        let other = AppId::from_package("com.spotify.music");
        assert_eq!(other, AppId::Android("com.spotify.music".into()));
        assert!(other.is_android() && AppId::Waze.is_android());
        assert!(!AppId::YouTube.is_android() && !AppId::Home.is_android());
    }
}
