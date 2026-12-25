//! Command-line fades spawn a process only when the whole percent changes.
//! Native continuous backends (CoreAudio, WASAPI) keep every step.

use anyhow::Result;

use super::{Volume, normalized};

/// A command-line volume with whole-percent fade steps.
pub(crate) trait PercentOutput: Send {
    fn get(&mut self) -> Result<f32>;
    /// Checks that still apply when the percent is unchanged, such as device identity.
    fn ready(&mut self) -> Result<()> {
        Ok(())
    }
    /// Keep the unrounded level to distinguish an exact restore from a nearby target.
    fn write_percent(&mut self, percent: u8, level: f32) -> Result<()>;
}

/// Fade steps skip an unchanged whole percent. `get` and `restore` always talk
/// to the device, so a restore cannot skip a hand-changed original.
pub(crate) struct PercentVolume<V> {
    inner: V,
    written: Option<u8>,
}

impl<V> PercentVolume<V> {
    pub(crate) fn new(inner: V) -> Self {
        Self {
            inner,
            written: None,
        }
    }
}

impl<V: PercentOutput> PercentVolume<V> {
    fn write(&mut self, level: f32, restoring: bool) -> Result<()> {
        self.inner.ready()?;
        if restoring {
            self.written = None;
        }
        let level = normalized(level)?;
        let percent = (level * 100.0).round() as u8;
        if self.written == Some(percent) {
            return Ok(());
        }
        // The command may change the device even when it reports a failure.
        self.written = None;
        self.inner.write_percent(percent, level)?;
        self.written = Some(percent);
        Ok(())
    }
}

impl<V: PercentOutput> Volume for PercentVolume<V> {
    fn get(&mut self) -> Result<f32> {
        self.written = None;
        self.inner.get()
    }

    fn set(&mut self, level: f32) -> Result<()> {
        self.write(level, false)
    }

    fn restore(&mut self, level: f32) -> Result<()> {
        self.write(level, true)
    }
}

/// A whole-percent output that records the percents written to it.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use anyhow::{Result, bail};

    use super::{PercentOutput, PercentVolume};

    /// The percents written so far and the device's level, shared with the output.
    #[derive(Clone, Default)]
    pub(crate) struct Writes {
        percents: Arc<Mutex<Vec<u8>>>,
        level: Arc<Mutex<f32>>,
        fail: Arc<AtomicBool>,
    }

    impl Writes {
        pub(crate) fn level(&self) -> f32 {
            *self.level.lock().unwrap()
        }

        /// The device moves without a write, as when the default output changes.
        pub(crate) fn move_device(&self, level: f32) {
            *self.level.lock().unwrap() = level;
        }

        pub(crate) fn percents(&self) -> Vec<u8> {
            self.percents.lock().unwrap().clone()
        }

        /// Makes later writes fail after they are recorded.
        pub(crate) fn fail(&self, fail: bool) {
            self.fail.store(fail, Ordering::SeqCst);
        }
    }

    impl PercentOutput for Writes {
        fn get(&mut self) -> Result<f32> {
            Ok(self.level())
        }

        fn write_percent(&mut self, percent: u8, _level: f32) -> Result<()> {
            self.percents.lock().unwrap().push(percent);
            if self.fail.load(Ordering::SeqCst) {
                bail!("write failed");
            }
            self.move_device(f32::from(percent) / 100.0);
            Ok(())
        }
    }

    /// A whole-percent volume starting at `level`.
    pub(crate) fn volume(level: f32) -> (PercentVolume<Writes>, Writes) {
        let writes = Writes::default();
        writes.move_device(level);
        (PercentVolume::new(writes.clone()), writes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_steps_skip_an_unchanged_whole_percent_and_keep_boundaries() {
        let (mut volume, writes) = fake::volume(0.6);
        for level in [0.605, 0.606, 0.614, 0.615, 0.0, 1.0] {
            volume.set(level).unwrap();
        }
        assert_eq!(writes.percents(), [61, 62, 0, 100]);
    }

    #[test]
    fn restore_and_get_force_the_next_write() {
        let (mut volume, writes) = fake::volume(0.6);
        volume.set(0.6).unwrap();
        volume.set(0.604).unwrap();
        assert_eq!(writes.percents(), [60]);
        volume.restore(0.6).unwrap();
        assert_eq!(writes.percents(), [60, 60]);
        volume.get().unwrap();
        volume.set(0.6).unwrap();
        assert_eq!(writes.percents(), [60, 60, 60]);
    }

    #[test]
    fn a_rejected_restore_still_forgets_the_written_percent() {
        let (mut volume, writes) = fake::volume(0.6);
        volume.set(0.6).unwrap();
        assert!(volume.restore(f32::NAN).is_err());
        volume.set(0.6).unwrap();
        assert_eq!(writes.percents(), [60, 60]);
    }

    #[test]
    fn a_failed_write_is_not_remembered() {
        let (mut volume, writes) = fake::volume(0.6);
        volume.set(0.4).unwrap();
        writes.fail(true);
        assert!(volume.set(0.2).is_err());
        writes.fail(false);
        volume.set(0.4).unwrap();
        assert_eq!(
            writes.percents(),
            [40, 20, 40],
            "a failed write must not leave the previous percent cached"
        );
    }
}
