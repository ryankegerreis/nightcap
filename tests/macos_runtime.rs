//! macOS's lifecycle checks and opt-in hardware QA through the shared lifecycle
//! scenario in `nightcap::testing`. Run alone; end actions are only recorded.
#![cfg(target_os = "macos")]

use anyhow::{Context, Result, ensure};
use nightcap::{
    engine::Snapshot,
    platform::{self, Backends},
    testing::{
        Checkpoint, Fade, Levels, MockBrightness, MockVolume, PlatformChecks, lifecycle_scenario,
        mock_backends,
    },
};

/// Native brightness and volume both read back within this of an earlier reading.
const TOLERANCE: f32 = 0.003;

/// macOS's checks: the midpoint fades lower each native level, the overlay shows
/// wherever native brightness does not, and readings repeat within `TOLERANCE`.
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
    fn read(&self, observer: &mut Backends) -> Result<Levels> {
        let levels = Levels::read(observer)?;
        ensure!(levels.volume.is_some(), "requires software output volume");
        Ok(levels)
    }

    /// Nothing is compared before the run fades.
    fn check_discovered(&self, _original: Levels, _actual: Levels) -> Result<()> {
        Ok(())
    }

    fn check_faded(&self, at: Checkpoint, fade: &Fade<'_>, actual: Levels) -> Result<()> {
        let Fade {
            snapshot, original, ..
        } = *fade;
        let overlay_alpha = snapshot.dimming.overlay_alpha;
        match at {
            // Each midpoint fade must lower native brightness, or show the overlay
            // where there is none, and must lower volume.
            Checkpoint::Midpoint | Checkpoint::RestoreOffMidpoint => {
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
            }
            Checkpoint::Completed | Checkpoint::RestoreOffCompleted | Checkpoint::BeforeQuit => {
                if original.brightness.is_none() {
                    ensure!(
                        overlay_alpha > 0.0,
                        "overlay must be visible before wake or quit clears it"
                    );
                }
            }
            Checkpoint::Resumed | Checkpoint::ResumedLate => {}
        }
        Ok(())
    }

    fn check_held(&self, lowered: Levels, actual: Levels) -> Result<()> {
        ensure!(same_levels(actual, lowered), "pause changed levels");
        Ok(())
    }

    fn check_restored(&self, original: Levels, actual: Levels) -> Result<()> {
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

    fn check_kept(
        &self,
        _at: Checkpoint,
        _first: Levels,
        retained: Levels,
        actual: Levels,
    ) -> Result<()> {
        ensure!(
            same_levels(actual, retained),
            "restore-off changed native levels"
        );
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
#[ignore = "changes real macOS brightness and volume; run alone; never requests sleep or shutdown"]
fn native_fades_pause_extend_cancel_wake_and_quit() -> Result<()> {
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
