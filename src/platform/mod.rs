//! Normalized platform controls; all levels use the range `0.0..=1.0`.

use anyhow::Result;

use crate::settings::EndAction;

#[cfg(any(target_os = "linux", test))]
mod ddcutil;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux", test))]
mod display_group;
pub mod fallback;
// Linux's command parsers and sysfs math are portable and tested on every host.
#[cfg(any(target_os = "linux", test))]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub(crate) mod process;
#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux", test))]
pub(crate) fn normalized(level: f32) -> Result<f32> {
    anyhow::ensure!(level.is_finite(), "control level must be finite");
    Ok(level.clamp(0.0, 1.0))
}

/// Skips CLI volume writes that would not change the device's whole-percent level.
/// Native continuous backends do not use this; they keep every distinct float step.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
#[derive(Default)]
pub(crate) struct WholePercent {
    last: Option<u8>,
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
impl WholePercent {
    /// The whole percent to write, or `None` when the device is already there.
    pub(crate) fn prepare(&mut self, level: f32) -> Result<Option<u8>> {
        let percent = (normalized(level)? * 100.0).round() as u8;
        if self.last == Some(percent) {
            Ok(None)
        } else {
            Ok(Some(percent))
        }
    }

    pub(crate) fn recorded(&mut self, percent: u8) {
        self.last = Some(percent);
    }
}

/// Some displays took the level and others failed. The engine keeps fading the
/// healthy displays natively, and keeps retrying a restore until all succeed.
#[derive(Debug)]
pub struct Partial(pub String);

/// The captured device no longer exists, so its level cannot be restored.
/// The engine drops that original instead of retrying it.
#[derive(Debug)]
pub struct Disconnected(pub String);

/// Every display is already at its minimum, so none of them can fade natively.
#[derive(Debug)]
pub struct AtMinimum;

impl std::fmt::Display for AtMinimum {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("every display is already at its minimum brightness")
    }
}

impl std::fmt::Display for Partial {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::fmt::Display for Disconnected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for AtMinimum {}
impl std::error::Error for Partial {}
impl std::error::Error for Disconnected {}

pub trait Brightness: Send {
    /// Captures the displays for a fade and returns the level to restore.
    fn get(&mut self) -> Result<f32>;
    fn set(&mut self, level: f32) -> Result<()>;

    /// Return to the captured level. Unlike `set`, this also retries displays
    /// that failed earlier in the fade.
    fn restore(&mut self, level: f32) -> Result<()>;
}

pub trait Volume: Send {
    fn get(&mut self) -> Result<f32>;
    fn set(&mut self, level: f32) -> Result<()>;
}

pub trait Power: Send {
    fn perform(&mut self, action: EndAction) -> Result<()>;
}

pub struct Backends {
    pub brightness: Option<Box<dyn Brightness>>,
    pub volume: Option<Box<dyn Volume>>,
    pub power: Box<dyn Power>,
    /// Checked once at startup, including permission to request hibernation.
    pub hibernate_supported: bool,
}

pub fn backends() -> Backends {
    #[cfg(target_os = "macos")]
    {
        macos::backends()
    }
    #[cfg(target_os = "windows")]
    {
        windows::backends()
    }
    #[cfg(target_os = "linux")]
    {
        linux::backends()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        fallback::backends()
    }
}

/// Used for live UI/fade verification without requesting any system power action.
pub struct DryRunPower;

impl Power for DryRunPower {
    fn perform(&mut self, action: EndAction) -> Result<()> {
        log::warn!("NIGHTCAP_DRY_RUN: would perform {action:?}; no power action requested");
        Ok(())
    }
}

#[cfg(test)]
mod whole_percent_tests {
    use super::WholePercent;

    #[test]
    fn prepare_skips_unchanged_whole_percents_and_keeps_boundaries() {
        let mut skip = WholePercent::default();
        assert_eq!(skip.prepare(0.605).unwrap(), Some(61));
        skip.recorded(61);
        assert_eq!(skip.prepare(0.606).unwrap(), None);
        assert_eq!(skip.prepare(0.614).unwrap(), None, "still rounds to 61");
        assert_eq!(skip.prepare(0.615).unwrap(), Some(62));
        skip.recorded(62);
        assert_eq!(skip.prepare(0.0).unwrap(), Some(0));
        skip.recorded(0);
        assert_eq!(skip.prepare(1.0).unwrap(), Some(100));
    }
}
