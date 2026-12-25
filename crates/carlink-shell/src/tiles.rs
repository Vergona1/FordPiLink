//! The launcher grid: which tiles exist, what they show and what a tap does.

use carlink_core::{AppId, AppInfo, HomeLayout};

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
const CATALOGUE: [(AppId, &str, IconKind); 8] = [
    (AppId::Search, "Destination", IconKind::Flag),
    (AppId::Waze, "Waze", IconKind::Waze),
    (AppId::GoogleMaps, "Google Maps", IconKind::Maps),
    (AppId::Spotify, "Spotify", IconKind::Music),
    (AppId::YouTube, "YouTube", IconKind::Video),
    (AppId::Phone, "Phone", IconKind::Phone),
    (AppId::Assistant, "Assistant", IconKind::Assistant),
    (AppId::Settings, "Settings", IconKind::Settings),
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

/// The apps in the side bar: those opened last. Until an app was opened they are
/// the pinned ones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recents {
    /// From top to bottom.
    shown: Vec<AppId>,
    /// The same apps, the one used last at the end.
    used: Vec<AppId>,
}

impl Recents {
    /// Most apps in the side bar.
    pub const MAX: usize = HomeLayout::MAX_PINS;

    /// `app` came to the front. A new one goes to the top and the one that was not
    /// used for longest leaves; one that is there already keeps its place.
    pub fn opened(&mut self, app: &AppId, pins: &[AppId]) {
        if !HomeLayout::can_place(app) {
            return;
        }
        if self.shown.is_empty() {
            self.shown = pins.iter().take(Self::MAX).cloned().collect();
            self.used = self.shown.iter().rev().cloned().collect();
        }
        self.used.retain(|a| a != app);
        self.used.push(app.clone());
        if self.shown.contains(app) {
            return;
        }
        if self.shown.len() >= Self::MAX {
            let oldest = self.used.remove(0);
            self.shown.retain(|a| *a != oldest);
        }
        self.shown.insert(0, app.clone());
    }

    /// Shows the apps of the last drive, the one used last first, with pinned
    /// ones in what is left. Without effect once an app was opened.
    pub fn bring_back(&mut self, apps: &[AppId], pins: &[AppId]) {
        if !self.shown.is_empty() || apps.is_empty() {
            return;
        }
        for app in apps.iter().filter(|a| HomeLayout::can_place(a)).chain(pins) {
            if self.shown.len() < Self::MAX && !self.shown.contains(app) {
                self.shown.push(app.clone());
            }
        }
        self.used = self.shown.iter().rev().cloned().collect();
    }

    /// The apps to show, from top to bottom.
    pub fn shown<'a>(&'a self, pins: &'a [AppId]) -> &'a [AppId] {
        if self.shown.is_empty() {
            &pins[..pins.len().min(Self::MAX)]
        } else {
            &self.shown
        }
    }

    /// Starts again with the pinned apps.
    pub fn forget(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_side_bar_has_the_last_three_apps_and_they_keep_their_places() {
        use AppId::{GoogleMaps, Phone, Search, Settings, Spotify, Waze, YouTube};
        let pins = [Phone, Search];
        let mut recents = Recents::default();
        assert_eq!(recents.shown(&pins), pins);
        recents.opened(&Waze, &pins);
        assert_eq!(recents.shown(&pins), [Waze, Phone, Search]);
        // The pins give way, the last one first.
        recents.opened(&Spotify, &pins);
        recents.opened(&YouTube, &pins);
        assert_eq!(recents.shown(&pins), [YouTube, Spotify, Waze]);
        // Back to Waze: nothing moves, but it is not the one to leave next.
        recents.opened(&Waze, &pins);
        assert_eq!(recents.shown(&pins), [YouTube, Spotify, Waze]);
        recents.opened(&GoogleMaps, &pins);
        assert_eq!(recents.shown(&pins), [GoogleMaps, YouTube, Waze]);
        recents.opened(&AppId::Home, &pins);
        recents.opened(&AppId::Browser, &pins);
        assert_eq!(recents.shown(&pins).len(), 3);
        recents.forget();
        recents.opened(&Settings, &[]);
        assert_eq!(recents.shown(&pins), [Settings]);
    }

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
        for i in 0..60 {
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

    #[test]
    fn the_side_bar_of_the_last_drive_comes_back_until_an_app_is_opened() {
        let pins = [AppId::Waze, AppId::Phone, AppId::YouTube];
        let mut bar = Recents::default();
        bar.bring_back(&[AppId::Spotify, AppId::Home, AppId::Waze], &pins);
        assert_eq!(
            bar.shown(&pins),
            [AppId::Spotify, AppId::Waze, AppId::Phone]
        );
        // The one used longest ago leaves first.
        bar.opened(&AppId::Settings, &pins);
        assert_eq!(
            bar.shown(&pins),
            [AppId::Settings, AppId::Spotify, AppId::Waze]
        );
        bar.bring_back(&[AppId::YouTube], &pins);
        assert_eq!(bar.shown(&pins)[0], AppId::Settings);
    }
}
