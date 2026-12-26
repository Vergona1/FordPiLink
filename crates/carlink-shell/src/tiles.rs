//! The launcher grid: which tiles exist, what they show and what a tap does.

use carlink_core::{AppId, AppInfo};

use egui::Color32;

use crate::icons::{IconKind, TileLook};
use crate::screen::Screen;
use crate::theme;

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
    /// The app.
    pub id: AppId,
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
pub const MAX_ANDROID_TILES: usize = 40;

/// Usual order of the grid. The daemon may disable these through [`AppInfo`] and
/// add Android apps by package (see [`launcher_tiles`]); the shell never invents
/// an app the daemon did not list.
const CATALOGUE: [(AppId, &str, IconKind); 9] = [
    (AppId::Search, "Destination", IconKind::Flag),
    (AppId::Waze, "Waze", IconKind::Waze),
    (AppId::GoogleMaps, "Google Maps", IconKind::Maps),
    (AppId::Spotify, "Spotify", IconKind::Music),
    (AppId::YouTube, "YouTube", IconKind::Video),
    (AppId::Phone, "Phone", IconKind::Phone),
    (AppId::Assistant, "Assistant", IconKind::Assistant),
    (AppId::Settings, "Settings", IconKind::Settings),
    // The last one, so that no other icon moved when it came.
    (AppId::Starlink, "Starlink", IconKind::Dish),
];

/// What a tap on an app's icon does.
pub fn action_for(app: &AppId) -> TileAction {
    match app {
        AppId::Assistant => TileAction::Assistant,
        // The real site, not our control screen.
        AppId::YouTube => TileAction::Launch(AppId::YouTube),
        app => match Screen::for_app(app) {
            Some(screen) => TileAction::Open(screen),
            None => TileAction::Launch(app.clone()),
        },
    }
}

/// The icon of an app.
pub fn icon_for(app: &AppId) -> IconKind {
    CATALOGUE
        .iter()
        .find(|(id, ..)| id == app)
        .map_or(IconKind::App, |(_, _, icon)| *icon)
}

/// How the tile of an app looks. `own` is the colour at the edge of its own picture,
/// which then goes on a plain tile instead of our glyph.
pub fn look_for(app: &AppId, icon: IconKind, own: Option<Color32>) -> TileLook {
    let (ground, ink) = theme::app_colours(app);
    TileLook {
        ground: own.unwrap_or(ground),
        glyph: own.is_none().then_some((icon, ink)),
        edge: *app == AppId::Assistant,
    }
}

/// Builds the grid. With no daemon list yet (bench, reconnect) every tile is
/// shown available; with a list, tiles the daemon does not report are unavailable.
/// After the fixed tiles comes one tile per Android app the daemon lists by
/// package (`AppId::Android`, installed or configured by the owner), in the daemon's order, at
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
            action: action_for(&info.id),
            id: info.id.clone(),
            available: info.available,
            running: info.running,
        });
    }
    tiles
}

fn fixed_tiles(apps: &[AppInfo]) -> Vec<Tile> {
    CATALOGUE
        .into_iter()
        .map(|(id, default_title, icon)| {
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
                action: action_for(&id),
                id,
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
    fn an_app_with_its_own_picture_gets_a_plain_tile() {
        let ours = look_for(&AppId::Phone, IconKind::Phone, None);
        assert_eq!(ours.ground, theme::CALL);
        assert_eq!(ours.glyph, Some((IconKind::Phone, Color32::WHITE)));
        assert!(!ours.edge);
        assert!(look_for(&AppId::Assistant, IconKind::Assistant, None).edge);
        let own = look_for(&AppId::Waze, IconKind::Waze, Some(Color32::RED));
        assert_eq!((own.ground, own.glyph), (Color32::RED, None));
    }

    #[test]
    fn bench_shows_everything_available() {
        let tiles = launcher_tiles(&[]);
        assert_eq!(tiles.len(), 9);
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
        assert_eq!(tiles.len(), 11);
        assert_eq!(tiles[9].title, "Podcasts");
        assert_eq!(tiles[9].icon, IconKind::App);
        assert_eq!(
            tiles[9].action,
            TileAction::Launch(AppId::Android("com.example.podcasts".into()))
        );
        assert_eq!(
            tiles[10].title, "weather",
            "no title: the package's last part"
        );

        // Never more than the cap, however many the daemon lists.
        for i in 0..60 {
            apps.push(android(&format!("com.example.app{i}"), "App"));
        }
        assert_eq!(launcher_tiles(&apps).len(), 9 + MAX_ANDROID_TILES);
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
            .find(|t| t.action == TileAction::Launch(AppId::YouTube))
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
