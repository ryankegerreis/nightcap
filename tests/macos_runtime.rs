//! macOS's lifecycle checks for the shared lifecycle scenario in `nightcap::testing`,
//! run on mock backends on every OS, plus opt-in hardware QA on macOS. Run the
//! hardware test alone; end actions are only recorded.

use anyhow::{Context, Result, ensure};
use nightcap::{
    engine::Snapshot,
    platform::Backends,
    testing::{
        Checkpoint, DisplayQuirks, Fade, Hold, Levels, MockBrightness, MockPower, MockVolume,
        PlatformChecks, Probe, QuirkyDisplay, Restoration, lifecycle_scenario, mock_backends,
    },
};

/// Native brightness and volume both read back within this of an earlier reading.
const TOLERANCE: f32 = 0.003;

/// macOS's checks, one reading each: the midpoint fades lower each native level,
/// a pause holds them, and cancel, wake and quit restore them within `TOLERANCE`.
/// Completions and the quit are checked on the overlay alone, and nothing is read
/// at discovery, after the extension, at the resumed checkpoints or after the
/// guard's own restore.
struct MacChecks;

/// Whether two readings match within hardware rounding. Brightness is `None` when
/// no display is controllable and dimming falls back to the overlay.
fn same_levels(left: Levels, right: Levels) -> bool {
    let close = |left: Option<f32>, right: Option<f32>| match (left, right) {
        (Some(left), Some(right)) => (left - right).abs() < TOLERANCE,
        (left, right) => left == right,
    };
    close(left.brightness, right.brightness) && close(left.volume, right.volume)
}

impl PlatformChecks for MacChecks {
    /// Displays faded to their minimum read as zero.
    fn read(&self, observer: &mut Backends) -> Result<Levels> {
        let levels = Levels::observe(observer)?;
        ensure!(levels.volume.is_some(), "requires software output volume");
        Ok(levels)
    }

    fn check_discovered(&self, _original: Levels, _probe: &mut Probe<'_>) -> Result<()> {
        Ok(())
    }

    fn check_faded(
        &self,
        at: Checkpoint,
        fade: &Fade<'_>,
        probe: &mut Probe<'_>,
    ) -> Result<Option<Levels>> {
        let Fade {
            snapshot, original, ..
        } = *fade;
        let overlay_alpha = snapshot.dimming.overlay_alpha;
        match at {
            // Each midpoint fade must lower native brightness, or show the overlay
            // where there is none, and must lower volume.
            Checkpoint::Midpoint | Checkpoint::RestoreOffMidpoint => {
                let actual = probe.read()?;
                match (actual.brightness, original.brightness) {
                    (Some(dimmed), Some(brightness)) => {
                        ensure!(dimmed < brightness, "native fade must lower brightness")
                    }
                    _ => ensure!(overlay_alpha > 0.0, "overlay fade must darken the screen"),
                }
                let (Some(lowered), Some(volume)) = (actual.volume, original.volume) else {
                    anyhow::bail!("requires software output volume");
                };
                ensure!(lowered < volume, "native fade must lower volume");
                Ok(Some(actual))
            }
            Checkpoint::Completed | Checkpoint::RestoreOffCompleted | Checkpoint::BeforeQuit => {
                if original.brightness.is_none() {
                    ensure!(
                        overlay_alpha > 0.0,
                        "overlay must be visible before wake or quit clears it"
                    );
                }
                Ok(None)
            }
            Checkpoint::Resumed | Checkpoint::ResumedLate => Ok(None),
        }
    }

    /// Read on the paused tick, not after the extension.
    fn check_held(&self, at: Hold, lowered: Levels, probe: &mut Probe<'_>) -> Result<()> {
        if at == Hold::Paused {
            ensure!(same_levels(probe.read()?, lowered), "pause changed levels");
        }
        Ok(())
    }

    /// The engine's restores are read; the guard's own restore is not.
    fn check_restored(
        &self,
        after: Restoration,
        original: Levels,
        probe: &mut Probe<'_>,
    ) -> Result<()> {
        if after == Restoration::Guard {
            return Ok(());
        }
        let actual = probe.read()?;
        if let (Some(brightness), Some(original)) = (actual.brightness, original.brightness) {
            ensure!(
                (brightness - original).abs() < TOLERANCE,
                "brightness not restored: {brightness}"
            );
        }
        let (Some(volume), Some(original)) = (actual.volume, original.volume) else {
            anyhow::bail!("requires software output volume");
        };
        ensure!(
            (volume - original).abs() < TOLERANCE,
            "volume not restored: {volume}"
        );
        Ok(())
    }

    /// The restore-off cancel keeps its midpoint reading. The restore-off wake, new
    /// to this run, is checked on the overlay alone, as completions are.
    fn check_kept(
        &self,
        at: Checkpoint,
        _first: Levels,
        retained: Option<Levels>,
        probe: &mut Probe<'_>,
    ) -> Result<()> {
        if at == Checkpoint::RestoreOffMidpoint {
            let retained = retained.context("no restore-off reading")?;
            ensure!(
                same_levels(probe.read()?, retained),
                "restore-off changed native levels"
            );
        }
        Ok(())
    }

    /// Nothing about errors: the levels' own checks catch a write that failed.
    fn check_stopped(&self, _faded: &Snapshot, _stopped: &Snapshot) -> Result<()> {
        Ok(())
    }
}

#[test]
fn runtime_lifecycle_matches_engine_in_native_and_overlay_modes() -> Result<()> {
    for initial_brightness in [Some(0.8), None] {
        let brightness = initial_brightness.map(MockBrightness::new);
        let volume = MockVolume::new(0.6);
        lifecycle_scenario(
            mock_backends(brightness.as_ref(), Some(&volume), false),
            &MacChecks,
        )?;
    }
    Ok(())
}

#[test]
fn a_display_that_fades_to_its_minimum_passes() -> Result<()> {
    // At 1.5% the preflight passes and the fade targets 0%, where a display group
    // reads `AtMinimum`.
    let display = QuirkyDisplay::new(
        0.015,
        DisplayQuirks {
            zero_is_minimum: true,
            ..DisplayQuirks::default()
        },
    );
    let volume = MockVolume::new(0.6);
    let make_backends = {
        let display = display.clone();
        let volume = volume.clone();
        move || Backends {
            brightness: Some(Box::new(display.clone())),
            volume: Some(Box::new(volume.clone())),
            power: Box::new(MockPower::default()),
            hibernate_supported: false,
        }
    };
    lifecycle_scenario(make_backends, &MacChecks)?;
    ensure!(display.lowest() == 0.0, "the fade never reached 0%");
    ensure!(display.level() == 0.015 && volume.level() == 0.6);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "changes real macOS brightness and volume; run alone; never requests sleep or shutdown"]
fn native_fades_pause_extend_cancel_wake_and_quit() -> Result<()> {
    use nightcap::platform;

    let levels = Levels::read(&mut platform::backends())?;
    // Brightness is `None` when no display is controllable and dimming falls back
    // to the overlay.
    let volume = levels.volume.context("requires software output volume")?;
    ensure!(
        levels.brightness.is_none_or(|level| level > 0.01) && volume > 0.01,
        "requires nonzero starting levels to observe a fade"
    );
    lifecycle_scenario(platform::backends, &MacChecks)
}
