//! Unsupported controls, for platforms without native ones.

use anyhow::{Result, bail};

use super::{Backends, Power};
use crate::settings::EndAction;

pub struct UnsupportedPower;

impl Power for UnsupportedPower {
    fn perform(&mut self, action: EndAction) -> Result<()> {
        bail!("{action:?} is not supported on this platform")
    }
}

pub fn backends() -> Backends {
    Backends {
        brightness: None,
        volume: None,
        power: Box::new(UnsupportedPower),
        hibernate_supported: false,
    }
}
