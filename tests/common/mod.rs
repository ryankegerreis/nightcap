//! In-memory backends shared by the platform runtime tests.

use anyhow::Result;
use nightcap::platform;
use std::sync::{Arc, Mutex};

/// A brightness control whose level lives in shared memory, so a test can
/// build fresh backends that all see the same display.
pub struct SharedBrightness(pub Arc<Mutex<f32>>);

impl platform::Brightness for SharedBrightness {
    fn get(&mut self) -> Result<f32> {
        Ok(*self.0.lock().unwrap())
    }

    fn set(&mut self, level: f32) -> Result<()> {
        *self.0.lock().unwrap() = level;
        Ok(())
    }

    fn restore(&mut self, level: f32) -> Result<()> {
        self.set(level)
    }
}

/// A volume control whose level lives in shared memory.
pub struct SharedVolume(pub Arc<Mutex<f32>>);

impl platform::Volume for SharedVolume {
    fn get(&mut self) -> Result<f32> {
        Ok(*self.0.lock().unwrap())
    }

    fn set(&mut self, level: f32) -> Result<()> {
        *self.0.lock().unwrap() = level;
        Ok(())
    }
}
