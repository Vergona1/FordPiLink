//! The launcher grid: which tiles exist, what they show and what a tap does.

use carlink_core::{AppId, AppInfo};

use crate::icons::IconKind;
use crate::screen::Screen;

/// What a tap on a tile does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TileAction {
    /// Open one of our screens.
    Open(Screen),
    /// Bring an external app (Waze, Google Maps, YouTube window) to the front.
    Launch(AppId),
    /// Open the assistant overlay.
    Assistant,
}

/// One launcher tile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    /// Caption under the icon.
    pub title: String,
    /// Icon drawn in code.
    pub icon: IconKind,
    /// Tap behaviour.
    pub action: TileAction,
    /// The app can be started now (false: greyed out).
    pub available: bool,
    /// The app is already running.
    pub running: bool,
}

/// Most extra Android tiles shown after the fixed ones.
pub const MAX_ANDROID_TILES: usize = 8;

/// Fixed order of the grid. The daemon may disable these through [`AppInfo`] and
/// add Android apps by package (see [`launcher_tiles`]); the shell never invents
/// an app the daemon did not list.
fn catalogue() -> Vec<(AppId, &'static str, IconKind, TileAction)> {
    vec![
        (
            AppId::Search,
            "Destination",
            IconKind::Search,
            TileAction::Open(Screen::Search),
        ),
        (
            AppId::Waze,
            "Waze",
            IconKind::Waze,
            TileAction::Launch(AppId::Waze),
        ),
        (
            AppId::GoogleMaps,
            "Google Maps",
            IconKind::Maps,
            TileAction::Launch(AppId::GoogleMaps),
        ),
        (
            AppId::Spotify,
            "Spotify",
            IconKind::Music,
            TileAction::Open(Screen::NowPlaying),
        ),
        (
            AppId::YouTube,
            "YouTube",
            IconKind::Video,
            TileAction::Open(Screen::Video),
        ),
        (
            AppId::Phone,
            "Phone",
            IconKind::Phone,
            TileAction::Open(Screen::Phone),
        ),
        (
            AppId::Assistant,
            "Assistant",
            IconKind::Assistant,
            TileAction::Assistant,
        ),
        (
            AppId::Settings,
            "Settings",
            IconKind::Settings,
            TileAction::Open(Screen::Settings),
        ),
    ]
}

/// Builds the grid. With no daemon list yet (bench, reconnect) every tile is
/// shown available; with a list, tiles the daemon does not report are unavailable.
/// After the fixed tiles comes one tile per Android app the daemon lists by
/// package (`AppId::Android`, configured by the owner), in the daemon's order, at
/// most [`MAX_ANDROID_TILES`] and each package once.
pub fn launcher_tiles(apps: &[AppInfo]) -> Vec<Tile> {
    let mut tiles = fixed_tiles(apps);
    let mut seen: Vec<&str> = Vec::new();
    for info in apps {
        let AppId::Android(package) = &info.id else {
            continue;
        };
        if seen.len() >= MAX_ANDROID_TILES {
            break;
        }
        if package.trim().is_empty() || seen.contains(&package.as_str()) {
            continue;
        }
        seen.push(package);
        let title = if info.title.trim().is_empty() {
            // The last part of the package name is the best label we have.
            package.rsplit('.').next().unwrap_or(package).to_owned()
        } else {
            info.title.clone()
        };
        tiles.push(Tile {
            title,
            icon: IconKind::App,
            action: TileAction::Launch(info.id.clone()),
            available: info.available,
            running: info.running,
        });
    }
    tiles
}

fn fixed_tiles(apps: &[AppInfo]) -> Vec<Tile> {
    catalogue()
        .into_iter()
        .map(|(id, default_title, icon, action)| {
            let info = apps.iter().find(|a| a.id == id);
            let (title, available, running) = match info {
                Some(info) => (
                    if info.title.trim().is_empty() {
                        default_title.to_owned()
                    } else {
                        info.title.clone()
                    },
                    info.available,
                    info.running,
                ),
                None => (default_title.to_owned(), apps.is_empty(), false),
            };
            Tile {
                title,
                icon,
                action,
                available,
                running,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_shows_everything_available() {
        let tiles = launcher_tiles(&[]);
        assert_eq!(tiles.len(), 8);
        assert!(tiles.iter().all(|t| t.available && !t.running));
        assert_eq!(tiles[1].action, TileAction::Launch(AppId::Waze));
    }

    #[test]
    fn android_apps_from_the_daemon_get_tiles_after_the_fixed_ones() {
        let android = |package: &str, title: &str| AppInfo {
            id: AppId::Android(package.into()),
            title: title.into(),
            available: true,
            running: false,
        };
        let mut apps = vec![
            android("com.example.podcasts", "Podcasts"),
            AppInfo {
                id: AppId::Waze,
                title: "Waze".into(),
                available: true,
                running: false,
            },
            android("org.example.weather", ""),
            android("com.example.podcasts", "Podcasts again"),
        ];
        let tiles = launcher_tiles(&apps);
        assert_eq!(tiles.len(), 10);
        assert_eq!(tiles[8].title, "Podcasts");
        assert_eq!(tiles[8].icon, IconKind::App);
        assert_eq!(
            tiles[8].action,
            TileAction::Launch(AppId::Android("com.example.podcasts".into()))
        );
        assert_eq!(
            tiles[9].title, "weather",
            "no title: the package's last part"
        );

        // Never more than the cap, however many the daemon lists.
        for i in 0..20 {
            apps.push(android(&format!("com.example.app{i}"), "App"));
        }
        assert_eq!(launcher_tiles(&apps).len(), 8 + MAX_ANDROID_TILES);
    }

    #[test]
    fn daemon_list_decides_availability_and_titles() {
        let apps = vec![
            AppInfo {
                id: AppId::Waze,
                title: "Waze (starting)".into(),
                available: false,
                running: false,
            },
            AppInfo {
                id: AppId::YouTube,
                title: String::new(),
                available: true,
                running: true,
            },
        ];
        let tiles = launcher_tiles(&apps);
        let waze = tiles
            .iter()
            .find(|t| t.action == TileAction::Launch(AppId::Waze));
        assert_eq!(
            waze.map(|t| (t.title.as_str(), t.available)),
            Some(("Waze (starting)", false))
        );
        let yt = tiles
            .iter()
            .find(|t| t.action == TileAction::Open(Screen::Video))
            .expect("youtube tile");
        assert_eq!(yt.title, "YouTube");
        assert!(yt.running);
        // Not listed by the daemon while the list is non-empty: unavailable.
        let maps = tiles
            .iter()
            .find(|t| t.action == TileAction::Launch(AppId::GoogleMaps))
            .expect("maps tile");
        assert!(!maps.available);
    }
}
