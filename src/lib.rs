//! Core timer, settings, and platform contracts for Nightcap.

pub mod controls;
pub mod dimming;
pub mod engine;
pub mod fade;
pub mod instance;
pub mod platform;
mod restore;
pub mod settings;
pub use settings::preferences;
#[cfg(unix)]
pub mod terminate;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod tray;
pub mod ui;
pub mod updates;
mod volume;
