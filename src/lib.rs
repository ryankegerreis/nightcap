//! Core timer, settings, and platform contracts for Nightcap.

pub mod controls;
pub mod dimming;
pub mod engine;
pub mod fade;
pub mod instance;
pub mod platform;
pub mod preferences;
mod restore;
pub mod settings;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod tray;
pub mod ui;
pub mod updates;
mod volume;
