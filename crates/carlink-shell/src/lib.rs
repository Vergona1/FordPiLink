//! `carlink-shell`: the on-screen UI of carlink.
//!
//! The crate is split in two layers. Everything the screens show is computed by
//! pure modules (state, layout, keyboard, search, navigation stack, tiles, demo
//! daemon, formatting) that are unit tested on any host. The `ui` and `app`
//! modules draw that state with egui and talk to `carlinkd` through `ipc_client`
//! (or to the built-in demo daemon with `--demo`).
//!
//! See `README.md` in the crate directory for usage and the truck test list.

pub mod app;
pub mod app_icons;
pub mod args;
pub mod arrange;
pub mod background;
pub mod covers;
pub mod demo;
pub mod dictation;
pub mod format;
pub mod icons;
pub mod inbox;
pub mod ipc_client;
pub mod keyboard;
pub mod layout;
pub mod motion;
pub mod pins;
pub mod screen;
pub mod search;
pub mod sizes;
pub mod state;
pub mod theme;
pub mod tiles;
pub mod touch_area;
pub mod ui;
mod wish;
pub mod words;
