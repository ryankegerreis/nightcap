//! macOS's lifecycle checks for the shared lifecycle scenario in `nightcap::testing`,
//! run on mock backends on every OS, plus opt-in hardware QA on macOS. Run the
//! hardware test alone; end actions are only recorded.

use anyhow::{Context, Result, bail, ensure};
use nightcap::{
    platform::Backends,
    settings::EndAction,
    testing::{
        Checkpoint, Controls, DisplayQuirks, Fade, GuardRestore, Held, Hold, Levels, MockPower,
        MockVolume, Plan, PlatformChecks, Probe, QuirkyDisplay, Restoration, Restored, Stopped,
        Traffic, counting_observer, mock_lifecycle_scenario, mock_traffic,
    },
};
use std::{sync::atomic::Ordering, time::Duration};

/// Native brightness and volume both read back within this of an earlier reading.
const TOLERANCE: f32 = 0.003;

/// macOS's checks, from its old synchronous test: one `Levels::read` each. The
/// midpoint fades lower each native level, the paused tick holds them, the
/// restore-off cancel keeps them, and cancel, wake and quit restore them within
/// `TOLERANCE`. Nothing is read at discovery, after the extension, at completions,
/// before the quit or after the guard's own restore.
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
    /// A paused tick; cancel as soon as the timer resumes; sleep and shutdown only;
    /// a restore-off cancel only; the guard writes brightness back through
    /// `restore` alone, and tries once on drop.
    fn plan(&self) -> Plan {
        Plan {
            paused_tick: true,
            resumed: &[],
            end_actions: &[EndAction::Sleep, EndAction::Shutdown],
            restore_off_wake: false,
            guard_restore: GuardRestore::RestoreOnly,
            cleanup_attempts: 1,
            // The old test ticked the engine itself, with no limit; a tick's tools
            // may each take up to their 10 s timeout.
            settle: Duration::from_secs(60),
        }
    }

    /// A display at its minimum fails with `AtMinimum`, as it always did; the plan
    /// never reads one there.
    fn read(&self, observer: &mut Backends) -> Result<Levels> {
        let levels = Levels::read(observer)?;
        ensure!(levels.volume.is_some(), "requires software output volume");
        Ok(levels)
    }

    /// Nothing is read: the levels the guard captured must be high enough to show
    /// a fade.
    fn check_discovered(&self, original: Levels, _probe: &mut Probe<'_>) -> Result<()> {
        let volume = original.volume.context("requires software output volume")?;
        ensure!(
            original.brightness.is_none_or(|level| level > 0.01) && volume > 0.01,
            "requires nonzero starting levels to observe a fade"
        );
        Ok(())
    }

    /// The guard can only restore displays it captured, so every discovery must
    /// agree on whether brightness is controllable.
    fn check_controls(&self, guard: Controls, observer: Controls, engine: Controls) -> Result<()> {
        ensure!(
            engine.brightness == guard.brightness && observer.brightness == guard.brightness,
            "display control changed during discovery"
        );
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
        let Some(volume) = original.volume else {
            bail!("requires software output volume");
        };
        match at {
            Checkpoint::Midpoint => {
                let actual = probe.read()?;
                match (actual.brightness, original.brightness) {
                    (Some(dimmed), Some(brightness)) => {
                        ensure!(dimmed < brightness, "native fade must lower brightness")
                    }
                    _ => ensure!(overlay_alpha > 0.0, "overlay fade must darken the screen"),
                }
                let lowered = actual.volume.context("requires software output volume")?;
                ensure!(lowered < volume, "native fade must lower volume");
                Ok(Some(actual))
            }
            Checkpoint::RestoreOffMidpoint => {
                if original.brightness.is_none() {
                    ensure!(
                        overlay_alpha > 0.0,
                        "overlay fade must darken the screen before a restore-off cancel"
                    );
                }
                let actual = probe.read()?;
                let lowered = actual.volume.context("requires software output volume")?;
                ensure!(
                    actual
                        .brightness
                        .zip(original.brightness)
                        .is_none_or(|(now, original)| now < original)
                        && lowered < volume,
                    "restore-off run did not fade"
                );
                Ok(Some(actual))
            }
            // The run waited for `Finishing`.
            Checkpoint::Completed => {
                if original.brightness.is_none() {
                    ensure!(
                        overlay_alpha > 0.0,
                        "overlay must be visible before wake clears it"
                    );
                }
                Ok(None)
            }
            Checkpoint::BeforeQuit => {
                if original.brightness.is_none() {
                    ensure!(
                        overlay_alpha > 0.0,
                        "overlay must be visible before quit clears it"
                    );
                }
                Ok(None)
            }
            Checkpoint::Resumed | Checkpoint::RestoreOffCompleted => {
                bail!("macOS's plan has no resumed run or restore-off wake")
            }
        }
    }

    /// The pause keeps the overlay; the paused tick keeps the time, the overlay and
    /// the levels (one reading); the extension adds 15 minutes.
    fn check_held(&self, held: &Held<'_>, probe: &mut Probe<'_>) -> Result<()> {
        let Held {
            at,
            faded,
            paused,
            now,
            lowered,
        } = *held;
        let overlay_alpha = faded.dimming.overlay_alpha;
        match at {
            Hold::Paused => ensure!(
                now.dimming.overlay_alpha == overlay_alpha,
                "pause changed overlay opacity"
            ),
            Hold::Ticked => {
                ensure!(
                    now.remaining == paused.remaining,
                    "pause changed remaining time"
                );
                ensure!(
                    now.dimming.overlay_alpha == overlay_alpha,
                    "overlay kept fading while paused"
                );
                ensure!(same_levels(probe.read()?, lowered), "pause changed levels");
            }
            Hold::Extended => ensure!(
                now.remaining == paused.remaining + Duration::from_secs(900),
                "extension lost time"
            ),
        }
        Ok(())
    }

    /// The engine's restores are read; the guard's own restore is not.
    fn check_restored(&self, restored: &Restored<'_>, probe: &mut Probe<'_>) -> Result<()> {
        if restored.after == Restoration::Guard {
            return Ok(());
        }
        let actual = probe.read()?;
        if let (Some(brightness), Some(original)) =
            (actual.brightness, restored.original.brightness)
        {
            ensure!(
                (brightness - original).abs() < TOLERANCE,
                "brightness not restored: {brightness}"
            );
        }
        let (Some(volume), Some(original)) = (actual.volume, restored.original.volume) else {
            bail!("requires software output volume");
        };
        ensure!(
            (volume - original).abs() < TOLERANCE,
            "volume not restored: {volume}"
        );
        Ok(())
    }

    /// The restore-off cancel keeps its midpoint reading.
    fn check_kept(
        &self,
        _at: Checkpoint,
        _first: Levels,
        retained: Option<Levels>,
        probe: &mut Probe<'_>,
    ) -> Result<()> {
        let retained = retained.context("no restore-off reading")?;
        ensure!(
            same_levels(probe.read()?, retained),
            "restore-off cancel changed native levels"
        );
        Ok(())
    }

    /// Nothing beyond the run's own checks that the worker stopped and the overlay
    /// cleared: no state, error or end action checks.
    fn check_stopped(&self, _stopped: &Stopped<'_>) -> Result<()> {
        Ok(())
    }
}

/// One reading each at the midpoint, the paused tick, the cancel, each wake, the
/// restore-off fade and its cancel, and the quit.
const READINGS: usize = 8;

#[test]
fn runtime_lifecycle_matches_engine_in_native_and_overlay_modes() -> Result<()> {
    // The writes of the old test's commands and clock steps. Hibernate is never
    // completed, even where it is supported.
    let native = mock_traffic(Some(0.8), true, &MacChecks)?;
    ensure!(
        native
            == Traffic {
                readings: READINGS,
                brightness: Some((12, 6)),
                volume: 11,
            },
        "{native:?}"
    );
    let overlay = mock_traffic(None, true, &MacChecks)?;
    ensure!(
        overlay
            == Traffic {
                readings: READINGS,
                brightness: None,
                volume: 11,
            },
        "{overlay:?}"
    );
    Ok(())
}

fn display_backends(display: &QuirkyDisplay, volume: &MockVolume) -> impl FnMut() -> Backends {
    let display = display.clone();
    let volume = volume.clone();
    move || Backends {
        brightness: Some(Box::new(display.clone())),
        volume: Some(Box::new(volume.clone())),
        power: Box::new(MockPower::default()),
        hibernate_supported: false,
    }
}

#[test]
fn levels_captured_too_low_to_fade_fail_before_anything_fades() -> Result<()> {
    // The threshold applies to the levels the guard captured; nothing else is read.
    for (brightness, level) in [(0.01, 0.6), (0.8, 0.01)] {
        let display = QuirkyDisplay::new(brightness, DisplayQuirks::default());
        let volume = MockVolume::new(level);
        let (make_backends, reads) = counting_observer(display_backends(&display, &volume));
        let error = mock_lifecycle_scenario(make_backends, &MacChecks)
            .expect_err("a fade was started from levels too low to observe it");
        ensure!(
            format!("{error:#}").contains("requires nonzero starting levels"),
            "failed elsewhere: {error:#}"
        );
        ensure!(
            reads.load(Ordering::SeqCst) == 0,
            "discovery read the levels"
        );
        ensure!(display.lowest() == brightness, "brightness faded");
        ensure!(
            volume
                .state
                .lock()
                .unwrap()
                .set_calls
                .iter()
                .all(|&set| set == level),
            "volume faded"
        );
    }
    Ok(())
}

#[test]
fn a_display_at_its_minimum_is_never_read() -> Result<()> {
    // At 1.5% the fade targets 0%, which each completion reaches. A display group
    // there reads `AtMinimum`, which fails a macOS reading as it always did, so
    // reading at a completion, or anywhere else the display sits at 0, fails.
    let display = QuirkyDisplay::new(
        0.015,
        DisplayQuirks {
            zero_is_minimum: true,
            ..DisplayQuirks::default()
        },
    );
    let volume = MockVolume::new(0.6);
    let (make_backends, reads) = counting_observer(display_backends(&display, &volume));
    mock_lifecycle_scenario(make_backends, &MacChecks)?;
    ensure!(display.lowest() == 0.0, "the fade never reached 0%");
    ensure!(display.level() == 0.015 && volume.level() == 0.6);
    let reads = reads.load(Ordering::SeqCst);
    ensure!(reads == READINGS, "{reads} readings, expected {READINGS}");
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "changes real macOS brightness and volume; run alone; never requests sleep or shutdown"]
fn native_fades_pause_extend_cancel_wake_and_quit() -> Result<()> {
    nightcap::testing::lifecycle_scenario(nightcap::platform::backends, &MacChecks)
}
