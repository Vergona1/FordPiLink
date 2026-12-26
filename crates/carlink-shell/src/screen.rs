//! Which shell screen is showing, and the back stack.

use carlink_core::AppId;

pub(crate) mod grid;

/// Maximum depth of the back stack; older entries are dropped.
pub const MAX_DEPTH: usize = 8;

/// A screen drawn by this crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, clap::ValueEnum)]
pub enum Screen {
    /// The launcher grid.
    Home,
    /// Destination search with our keyboard and autocomplete.
    Search,
    /// Fuel stops around the car or along the route.
    Fuel,
    /// Spotify now playing and search.
    NowPlaying,
    /// YouTube controls and search (the video itself is in Chromium).
    Video,
    /// Phone keypad, contacts and call screen.
    Phone,
    /// Settings summary and switches.
    Settings,
    /// Theme, movement and the launcher's layout.
    Display,
    /// Which apps are in the side bar, a step behind the page of the display.
    SideBar,
    /// The iPhone, and what works with it.
    Bluetooth,
    /// Bluetooth itself, a step behind the page of the iPhone.
    BluetoothSwitches,
    /// Pairing codes for "send from iPhone" and Bluetooth.
    Pairing,
    /// The switch of the Wi-Fi, its networks and their passwords.
    Wifi,
    /// The state of the Starlink dish, and the way to the account.
    Starlink,
}

impl Screen {
    /// Title for the header.
    pub const fn title(self) -> &'static str {
        match self {
            Self::Home => "Home",
            Self::Search => "Where to?",
            Self::Fuel => "Fuel stops",
            Self::NowPlaying => "Now playing",
            Self::Video => "YouTube",
            Self::Phone => "Phone",
            Self::Settings => "Settings",
            Self::Display => "Display",
            Self::SideBar => "Side bar",
            Self::Bluetooth => "iPhone",
            Self::BluetoothSwitches => "Bluetooth",
            Self::Pairing => "Pairing",
            Self::Wifi => "Wi-Fi",
            Self::Starlink => "Starlink",
        }
    }

    /// The app id reported to the daemon with `ScreenChanged`, or `None` when the
    /// screen does not stand for a shell app. The YouTube controls are not one:
    /// `AppId::YouTube` is the external Chromium window, so reporting it would make
    /// the daemon treat this screen as an external app and hide it.
    pub fn app_id(self) -> Option<AppId> {
        Some(match self {
            Self::Home => AppId::Home,
            Self::Search | Self::Fuel => AppId::Search,
            Self::NowPlaying => AppId::NowPlaying,
            Self::Video => return None,
            Self::Phone => AppId::Phone,
            Self::Starlink => AppId::Starlink,
            Self::Settings
            | Self::Display
            | Self::SideBar
            | Self::Bluetooth
            | Self::BluetoothSwitches
            | Self::Pairing
            | Self::Wifi => AppId::Settings,
        })
    }

    /// The shell screen that a launcher or daemon app id opens, if any.
    pub fn for_app(app: &AppId) -> Option<Self> {
        Some(match app {
            AppId::Home => Self::Home,
            AppId::Search => Self::Search,
            AppId::Spotify | AppId::NowPlaying => Self::NowPlaying,
            AppId::YouTube => Self::Video,
            AppId::Phone => Self::Phone,
            AppId::Settings => Self::Settings,
            AppId::Starlink => Self::Starlink,
            _ => return None,
        })
    }
}

/// A page of the settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsPage {
    /// The way to all others.
    #[default]
    Main,
    /// Each app with the way to start it anew.
    Apps,
    /// Units, and what is allowed while driving.
    Driving,
    /// Usual places: the switch, and what was learned.
    Places,
    /// One of them, a step behind.
    Place,
    /// Its new name, one more.
    PlaceName,
    /// The two sign-ins.
    Spotify,
    /// What the car reports.
    Vehicle,
    /// Network, assistant and software.
    About,
}

/// A tab of the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PhoneTab {
    /// The favourites.
    #[default]
    Favourites,
    /// The last calls.
    Recents,
    /// The phone book.
    Contacts,
    /// The keys to dial with.
    Keypad,
}

/// The back stack. Never empty: the bottom entry is always [`Screen::Home`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenStack {
    stack: Vec<Screen>,
    /// The page of the settings: a step of its own for Back.
    page: SettingsPage,
    /// The tab of the phone.
    pub phone: PhoneTab,
}

impl Default for ScreenStack {
    fn default() -> Self {
        Self {
            stack: vec![Screen::Home],
            page: SettingsPage::Main,
            phone: PhoneTab::Favourites,
        }
    }
}

impl ScreenStack {
    /// A stack showing the launcher.
    pub fn new() -> Self {
        Self::default()
    }

    /// The visible screen.
    pub fn current(&self) -> Screen {
        self.stack.last().copied().unwrap_or(Screen::Home)
    }

    /// The page of the settings.
    pub fn page(&self) -> SettingsPage {
        self.page
    }

    /// Opens a page of the settings.
    pub fn open_page(&mut self, page: SettingsPage) {
        self.page = page;
    }

    /// Opens `screen` on top. Opening the visible screen again does nothing.
    pub fn push(&mut self, screen: Screen) {
        if self.current() == screen {
            return;
        }
        if screen == Screen::Settings {
            self.page = SettingsPage::Main;
        }
        if self.stack.len() >= MAX_DEPTH {
            self.stack.remove(1);
        }
        self.stack.push(screen);
    }

    /// Replaces the visible screen.
    pub fn replace(&mut self, screen: Screen) {
        if let Some(top) = self.stack.last_mut() {
            *top = screen;
        }
    }

    /// Goes back one page or screen. Returns `false` when already on the launcher.
    pub fn back(&mut self) -> bool {
        if self.current() == Screen::Settings && self.page != SettingsPage::Main {
            self.page = match self.page {
                SettingsPage::PlaceName => SettingsPage::Place,
                SettingsPage::Place => SettingsPage::Places,
                _ => SettingsPage::Main,
            };
            return true;
        }
        if self.stack.len() > 1 {
            self.stack.pop();
            true
        } else {
            false
        }
    }

    /// Returns to the launcher.
    pub fn home(&mut self) {
        self.stack.truncate(1);
    }

    /// Number of entries, including the launcher.
    pub fn depth(&self) -> usize {
        self.stack.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_back_home() {
        let mut s = ScreenStack::new();
        assert_eq!(s.current(), Screen::Home);
        assert!(!s.back(), "cannot go back from the launcher");
        s.push(Screen::Search);
        s.push(Screen::Search);
        assert_eq!(s.depth(), 2, "pushing the visible screen is a no-op");
        s.push(Screen::Fuel);
        assert_eq!(s.current(), Screen::Fuel);
        assert!(s.back());
        assert_eq!(s.current(), Screen::Search);
        s.home();
        assert_eq!(s.current(), Screen::Home);
        assert_eq!(s.depth(), 1);
    }

    #[test]
    fn back_leaves_a_page_of_the_settings_before_the_settings() {
        let mut s = ScreenStack::new();
        s.push(Screen::Settings);
        s.open_page(SettingsPage::Vehicle);
        assert!(s.back());
        let now = (s.current(), s.page());
        assert_eq!(now, (Screen::Settings, SettingsPage::Main));
        assert!(s.back());
        assert_eq!(s.current(), Screen::Home);
        // Opened again, they start at the beginning.
        s.push(Screen::Settings);
        s.open_page(SettingsPage::About);
        s.home();
        s.push(Screen::Settings);
        assert_eq!(s.page(), SettingsPage::Main);
    }

    #[test]
    fn stack_is_bounded_and_keeps_home() {
        let mut s = ScreenStack::new();
        for i in 0..50 {
            s.push(if i % 2 == 0 {
                Screen::Phone
            } else {
                Screen::Settings
            });
        }
        assert!(s.depth() <= MAX_DEPTH);
        assert!(s.back());
        s.home();
        assert_eq!(s.current(), Screen::Home);
    }

    #[test]
    fn replace_keeps_depth() {
        let mut s = ScreenStack::new();
        s.push(Screen::Settings);
        s.replace(Screen::Pairing);
        assert_eq!(s.current(), Screen::Pairing);
        assert_eq!(s.depth(), 2);
    }

    #[test]
    fn app_mapping() {
        assert_eq!(Screen::for_app(&AppId::Spotify), Some(Screen::NowPlaying));
        assert_eq!(Screen::for_app(&AppId::Waze), None);
        assert_eq!(Screen::Pairing.app_id(), Some(AppId::Settings));
        assert_eq!(Screen::Fuel.app_id(), Some(AppId::Search));
        assert_eq!(
            Screen::Video.app_id(),
            None,
            "the YouTube controls are not the external YouTube window"
        );
    }

    #[test]
    fn shell_apps_open_their_screens() {
        assert_eq!(Screen::for_app(&AppId::Phone), Some(Screen::Phone));
        assert_eq!(Screen::for_app(&AppId::Search), Some(Screen::Search));
        assert_eq!(Screen::for_app(&AppId::YouTube), Some(Screen::Video));
        assert_eq!(Screen::for_app(&AppId::Assistant), None);
    }
}
