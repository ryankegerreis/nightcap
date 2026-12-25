//! Linux's lifecycle checks for the shared lifecycle scenario in `nightcap::testing`,
//! run on mock backends on every OS, plus Linux native discovery and opt-in hardware
//! QA on Linux. Never requests a power action.

use anyhow::{Result, bail, ensure};
use nightcap::{
    engine::TimerState,
    platform::Backends,
    settings::{EndAction, Settings},
    testing::{
        Checkpoint, Controls, DisplayQuirks, Fade, GuardRestore, Held, Hold, Levels, MockVolume,
        Plan, PlatformChecks, Probe, QuirkyDisplay, Restoration, Restored, Stopped, Traffic,
        mock_lifecycle_scenario, mock_traffic, paired_backends,
    },
};
use std::{fs, path::Path, time::Duration};

// Allow the volume tools' whole-percent rounding.
const TOLERANCE: f32 = 0.015;

fn brightness_tolerance(root: &Path) -> f32 {
    let Ok(entries) = fs::read_dir(root) else {
        return TOLERANCE;
    };
    entries
        .flatten()
        .filter_map(|entry| fs::read_to_string(entry.path().join("max_brightness")).ok())
        .filter_map(|value| value.trim().parse::<u32>().ok())
        .filter(|max| *max > 0)
        // Native writes round to the nearest step. Allow half a step plus the
        // percentage rounding used by the test's target settings.
        .map(|max| TOLERANCE + 0.5 / max as f32)
        .fold(TOLERANCE, f32::max)
}

/// Linux compares a single reading with the requested level at midpoint and
/// completion, and with earlier readings after pause, cancel, wake and quit.
struct LinuxChecks {
    /// How far a backlight may read from a requested level or an earlier reading.
    brightness: f32,
    /// How far volume may read from a requested level or an earlier reading.
    volume: f32,
}

impl LinuxChecks {
    /// One reading, within the tolerances of `expected`.
    fn matches(&self, expected: Levels, probe: &mut Probe<'_>) -> Result<Levels> {
        let actual = probe.read()?;
        actual.ensure_within(expected, self.brightness, self.volume)?;
        Ok(actual)
    }
}

impl PlatformChecks for LinuxChecks {
    fn plan(&self) -> Plan {
        Plan {
            paused_tick: true,
            resumed: const { &[Duration::from_secs(60)] },
            end_actions: &[EndAction::Sleep, EndAction::Hibernate, EndAction::Shutdown],
            restore_off_wake: false,
            guard_restore: GuardRestore::Rewrite,
            cleanup_attempts: 1,
            // A tick can call several tools with 10 s timeouts.
            settle: Duration::from_secs(60),
        }
    }

    /// Dimming starts with the 15-minute timer and fades over 10 minutes, as volume
    /// does, so both are halfway down 300 s in.
    fn settings(&self) -> Settings {
        let mut settings = Settings::default();
        settings.dim.start_before_min = 15;
        settings.dim.over_min = 10;
        settings
    }

    fn read(&self, observer: &mut Backends) -> Result<Levels> {
        Levels::observe(observer)
    }

    fn check_discovered(&self, original: Levels, probe: &mut Probe<'_>) -> Result<()> {
        self.matches(original, probe).map(drop)
    }

    fn check_controls(&self, guard: Controls, observer: Controls, engine: Controls) -> Result<()> {
        ensure!(
            guard == observer && guard == engine,
            "guard {guard:?}, observer {observer:?}, engine {engine:?}"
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
            snapshot,
            settings,
            original,
            ..
        } = *fade;
        match at {
            Checkpoint::Midpoint => {
                ensure!(
                    snapshot.state == TimerState::Running && snapshot.last_error.is_none(),
                    "engine error: {snapshot:?}"
                );
                let lowered = self.matches(
                    Levels {
                        brightness: original.brightness.map(|v| v * 0.75),
                        volume: original.volume.map(|v| v * 0.75),
                    },
                    probe,
                )?;
                if original.brightness.is_none() {
                    ensure!((snapshot.dimming.overlay_alpha - 0.225).abs() < 0.001);
                }
                Ok(Some(lowered))
            }
            Checkpoint::Completed => {
                ensure!(snapshot.last_error.is_none(), "engine error: {snapshot:?}");
                let completed = self.matches(
                    Levels {
                        brightness: original
                            .brightness
                            .map(|_| f32::from(settings.dim.target_percent) / 100.0),
                        volume: original
                            .volume
                            .map(|_| f32::from(settings.volume.target_percent) / 100.0),
                    },
                    probe,
                )?;
                Ok(Some(completed))
            }
            Checkpoint::RestoreOffMidpoint => {
                if original.brightness.is_none() {
                    ensure!(snapshot.dimming.overlay_alpha > 0.0);
                }
                Ok(None)
            }
            Checkpoint::Resumed | Checkpoint::BeforeQuit => Ok(None),
            Checkpoint::RestoreOffCompleted => bail!("Linux's plan has no restore-off wake"),
        }
    }

    /// After the paused tick the time is unchanged; after the extension it is 15
    /// minutes longer and the levels are read once.
    fn check_held(&self, held: &Held<'_>, probe: &mut Probe<'_>) -> Result<()> {
        let Held {
            at,
            faded,
            now,
            lowered,
            ..
        } = *held;
        match at {
            Hold::Paused => Ok(()),
            Hold::Ticked => {
                ensure!(
                    now.remaining == faded.remaining,
                    "pause changed remaining time"
                );
                Ok(())
            }
            Hold::Extended => {
                ensure!(
                    now.remaining == faded.remaining + Duration::from_secs(900),
                    "extension lost time"
                );
                self.matches(lowered, probe).map(drop)
            }
        }
    }

    /// The engine's restores are read; the guard's own restore is not. A cancel
    /// requested no end action.
    fn check_restored(&self, restored: &Restored<'_>, probe: &mut Probe<'_>) -> Result<()> {
        if restored.after == Restoration::Guard {
            return Ok(());
        }
        self.matches(restored.original, probe)?;
        if restored.after == Restoration::Cancel {
            ensure!(
                restored.actions.is_empty(),
                "cancel performed an end action"
            );
        }
        Ok(())
    }

    /// A restore-off cancel keeps the first midpoint's levels.
    fn check_kept(
        &self,
        _at: Checkpoint,
        first: Levels,
        _retained: Option<Levels>,
        probe: &mut Probe<'_>,
    ) -> Result<()> {
        self.matches(first, probe).map(drop)
    }

    fn check_stopped(&self, stopped: &Stopped<'_>) -> Result<()> {
        ensure!(
            stopped.stopped.state == TimerState::Idle,
            "worker did not stop"
        );
        ensure!(stopped.stopped.last_error.is_none());
        Ok(())
    }
}

#[test]
fn coarse_backlight_rounding_is_accepted_without_hiding_large_errors() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let panel = dir.path().join("panel");
    fs::create_dir(&panel)?;
    fs::write(panel.join("max_brightness"), "15\n")?;
    let tolerance = brightness_tolerance(dir.path());
    // A 50% request rounds to 8/15 on this panel. A 75% reading is wrong.
    ensure!((8.0 / 15.0 - 0.5_f32).abs() <= tolerance);
    ensure!((0.75 - 0.5_f32).abs() > tolerance);
    // Without a backlight, brightness reads back within the plain tolerance.
    ensure!(brightness_tolerance(&dir.path().join("missing")) == TOLERANCE);
    Ok(())
}

#[test]
fn runtime_lifecycle_matches_engine_in_native_and_overlay_modes() -> Result<()> {
    let checks = LinuxChecks {
        brightness: TOLERANCE,
        volume: TOLERANCE,
    };
    // One reading each at discovery, the midpoint, the extension, the cancel, each
    // completion and its wake, the restore-off cancel and the quit.
    let native = mock_traffic(Some(0.8), true, &checks)?;
    ensure!(
        native
            == Traffic {
                readings: 12,
                brightness: Some((15, 7)),
                volume: 13,
            },
        "{native:?}"
    );
    let overlay = mock_traffic(None, false, &checks)?;
    ensure!(
        overlay
            == Traffic {
                readings: 10,
                brightness: None,
                volume: 11,
            },
        "{overlay:?}"
    );
    Ok(())
}

/// Check all three discoveries before the guard can write on drop. The same
/// controls can be present even when the selected device changed.
fn checked_discoveries<I: Eq>(
    mut discover: impl FnMut() -> Result<(Backends, I, f32)>,
) -> Result<(impl FnMut() -> Backends, f32)> {
    let (guard, identity, tolerance) = discover()?;
    let (observer, observed, _) = discover()?;
    let (engine, controlled, _) = discover()?;
    ensure!(
        identity == observed && identity == controlled,
        "device changed during discovery"
    );
    let mut backends = [guard, observer, engine].into_iter();
    Ok((
        move || backends.next().expect("expected three discoveries"),
        tolerance,
    ))
}

#[test]
fn only_matching_devices_pass_preflight_before_the_guard_can_write() -> Result<()> {
    let volume = MockVolume::new(0.8);
    let mut make = nightcap::testing::mock_backends(None, Some(&volume), false);
    for identities in [[1, 2, 1], [1, 1, 2]] {
        let mut ids = identities.into_iter();
        let devices = checked_discoveries(|| Ok((make(), ids.next().unwrap(), TOLERANCE)));
        assert!(devices.is_err());
    }
    assert!(volume.state.lock().unwrap().set_calls.is_empty());
    let (devices, tolerance) = checked_discoveries(|| Ok((make(), 1, TOLERANCE)))?;
    mock_lifecycle_scenario(
        devices,
        &LinuxChecks {
            brightness: TOLERANCE,
            volume: tolerance,
        },
    )?;
    assert_eq!(volume.level(), 0.8);
    Ok(())
}

#[test]
fn newly_discovered_controls_cannot_fade_without_a_guard() {
    let checks = LinuxChecks {
        brightness: TOLERANCE,
        volume: TOLERANCE,
    };
    for brightness in [false, true] {
        let display = QuirkyDisplay::new(0.8, DisplayQuirks::default());
        let volume = MockVolume::new(0.8);
        let mut discoveries = 0;
        let mut pair = paired_backends(&display, &volume);
        let make = || {
            discoveries += 1;
            let mut backends = pair();
            if discoveries < 3 {
                if brightness {
                    backends.brightness = None;
                } else {
                    backends.volume = None;
                }
            }
            backends
        };
        let error = mock_lifecycle_scenario(make, &checks)
            .expect_err("the engine acquired a control the guard missed");
        assert!(
            error
                .to_string()
                .contains("controls changed during discovery")
        );
        assert_eq!(display.lowest(), 0.8);
        assert_eq!(volume.level(), 0.8);
    }
}

#[test]
fn earlier_readings_allow_the_backlight_tolerance() -> Result<()> {
    // A 15-step panel whose 77% capture is restored to the nearest step, 80%: 0.03
    // from the capture, over 0.015 but within half a step plus 0.015.
    let dir = tempfile::tempdir()?;
    let panel = dir.path().join("panel");
    fs::create_dir(&panel)?;
    fs::write(panel.join("max_brightness"), "15\n")?;
    let checks = LinuxChecks {
        brightness: brightness_tolerance(dir.path()),
        volume: TOLERANCE,
    };
    let display = QuirkyDisplay::new(
        0.77,
        DisplayQuirks {
            steps: 15,
            ..DisplayQuirks::default()
        },
    );
    let volume = MockVolume::new(0.6);
    mock_lifecycle_scenario(paired_backends(&display, &volume), &checks)?;
    ensure!((display.level() - 0.8).abs() < 0.001);
    Ok(())
}

#[test]
fn a_midpoint_misread_fails_without_a_second_read() -> Result<()> {
    // The midpoint asks for 60% of the display; after that first fade write it
    // reads 70% once, then 60%.
    let checks = LinuxChecks {
        brightness: TOLERANCE,
        volume: TOLERANCE,
    };
    let display = QuirkyDisplay::new(
        0.8,
        DisplayQuirks {
            misread: Some((1, 0.7)),
            ..DisplayQuirks::default()
        },
    );
    let volume = MockVolume::new(0.6);
    let error = mock_lifecycle_scenario(paired_backends(&display, &volume), &checks)
        .expect_err("a single 70% midpoint reading passed for a 60% request");
    ensure!(!display.misread_pending(), "the misread was never read");
    ensure!(
        format!("{error:#}").contains("at Midpoint"),
        "failed elsewhere: {error:#}"
    );
    ensure!(display.level() == 0.8 && volume.level() == 0.6);
    Ok(())
}

/// Native discovery and hardware runs, which only Linux can do.
#[cfg(target_os = "linux")]
mod native {
    use super::*;
    use nightcap::{
        dimming::DimMethod,
        engine::{Command, Engine},
        platform,
        testing::{FakeClock, MockPower},
    };
    use std::thread;

    #[test]
    fn native_discovery_and_worker_reads() -> Result<()> {
        let mut backends = platform::backends();
        backends.power = Box::new(MockPower::default());
        let brightness = backends.brightness.is_some();
        let volume = backends.volume.is_some();
        let hibernate = backends.hibernate_supported;
        thread::spawn(move || -> Result<()> {
            println!(
                "native levels: {:?}; hibernate={hibernate}",
                Levels::observe(&mut backends)?
            );
            let mut engine = Engine::new(Settings::default(), backends, FakeClock::new());
            let snapshot = engine.snapshot();
            ensure!(snapshot.state == TimerState::Idle);
            ensure!((snapshot.dimming.method == DimMethod::Native) == brightness);
            ensure!(snapshot.volume_supported == volume);
            ensure!(snapshot.hibernate_supported == hibernate);
            ensure!(snapshot.last_error.is_none());
            ensure!(!engine.command(Command::Shutdown));
            Ok(())
        })
        .join()
        .expect("native worker panicked")
    }

    #[test]
    #[ignore = "changes real Linux brightness/volume; run alone with stable devices; power is dry-run"]
    fn native_fades_controls_completion_and_restoration() -> Result<()> {
        let (make, volume) = checked_discoveries(platform::linux::checked_runtime_backends)?;
        let checks = LinuxChecks {
            brightness: brightness_tolerance(Path::new("/sys/class/backlight")),
            volume,
        };
        nightcap::testing::lifecycle_scenario(make, &checks)
    }
}
