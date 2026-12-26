//! Drawing of the screens. Each module adds `draw_*` methods to [`ShellApp`];
//! the pure decisions they make (what a tap means, which rows show) come from the
//! crate's tested modules.

pub(crate) mod bar_apps;
mod calls;
mod contacts;
mod dial_pad;
pub mod dock;
pub(crate) mod guard;
pub mod home;
pub mod media;
pub(crate) mod music;
pub mod opening;
pub mod overlay;
mod pages;
pub(crate) mod people;
pub mod phone;
pub(crate) mod places;
pub(crate) mod roll;
pub mod search;
pub mod settings;
mod settings_bar;
pub(crate) mod setup;
mod starlink;
pub(crate) mod turn;
pub mod widgets;
pub(crate) mod wifi;

#[cfg(test)]
mod motion_tests;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod touch_tests;

use carlink_core::config::ShellLook;
use egui::Ui;

use crate::app::{ShellApp, UiAction};
use crate::layout::Layout;
use crate::motion;
use crate::screen::Screen;
use crate::theme::Palette;

impl ShellApp {
    /// Theme, movement and launcher: the daemon's choice once received, else the
    /// config.
    pub(crate) fn look(&self) -> ShellLook {
        match &self.state.settings {
            Some(settings) => settings.look.clone(),
            None => self.config.shell.look(),
        }
    }

    /// Units for display: the daemon's setting once received, else the config.
    pub(crate) fn imperial(&self) -> bool {
        match &self.state.settings {
            Some(settings) => settings.imperial_units,
            None => self.config.general.units == carlink_core::config::Units::Imperial,
        }
    }

    /// Draws the screen on top of the stack.
    pub(crate) fn draw_screen(
        &mut self,
        ui: &mut Ui,
        layout: &Layout,
        palette: &Palette,
        actions: &mut Vec<UiAction>,
        now_ms: u64,
    ) {
        let page = motion::mark(ui);
        match self.stack.current() {
            // These two keep their ground, and move what stands on it.
            Screen::Home => return self.draw_home(ui, layout, palette, actions, now_ms),
            Screen::Search => self.draw_search(ui, layout, palette, actions, now_ms),
            Screen::Fuel => self.draw_fuel(ui, layout, palette, actions),
            Screen::NowPlaying => return self.draw_music(ui, layout, palette, actions, now_ms),
            Screen::Video => self.draw_video(ui, layout, palette, actions, now_ms),
            Screen::Phone => self.draw_phone(ui, layout, palette, actions, now_ms),
            Screen::Settings => self.draw_settings(ui, layout, palette, actions),
            Screen::Display => self.draw_display(ui, layout, palette, actions),
            Screen::SideBar => self.draw_side_bar_settings(ui, layout, palette, actions),
            Screen::Bluetooth => self.draw_iphone(ui, layout, palette, actions),
            Screen::BluetoothSwitches => {
                self.draw_bluetooth_switches(ui, layout, palette, actions);
            }
            Screen::Pairing => self.draw_pairing(ui, layout, palette, actions),
            Screen::Wifi => self.draw_wifi(ui, layout, palette, actions, now_ms),
            Screen::Starlink => self.draw_starlink(ui, layout, palette, actions),
        }
        // What lies below the setup sheet stays, and the sheet comes in.
        if self.setup.is_none() {
            self.motion.enter(ui, page);
        }
    }
}
