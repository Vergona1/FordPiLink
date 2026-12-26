//! Starlink: the state of the dish, and the account of its owner.
//!
//! The official app for Android cannot be installed here, because Google Play refuses
//! this device. The two things it is used for in a car are done instead: [`dish`] asks
//! the dish in the local network how it is doing, and [`account`] shows the account
//! website in a browser window of its own.

pub mod account;
pub mod dish;

pub use account::AccountWindow;
