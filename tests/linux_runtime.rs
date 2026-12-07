//! Linux's lifecycle checks for the shared lifecycle scenario in `nightcap::testing`,
//! run on mock backends on every OS, plus Linux native discovery and opt-in hardware
//! QA on Linux. Never requests a power action.

use anyhow::{Context, Result, ensure};
use nightcap::{
    engine::Snapshot,
    platform::Backends,
    settings::Settings,
    testing::{
        Checkpoint, DisplayQuirks, Fade, Hold, Levels, MockBrightness, MockPower, MockVolume,
        PlatformChecks, Probe, QuirkyDisplay, Restoration, lifecycle_scenario, mock_backends,
    },
};
use std::{fs, path::Path};

// wpctl prints two decimal places; pactl writes whole percentages.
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

fn validate_volume_levels(levels: &[f32]) -> Result<()> {
    ensure!(!levels.is_empty(), "no raw volume levels found");
    for level in levels {
        ensure!(
            level.is_finite() && (0.0..=1.0).contains(level),
            "raw volume {level} cannot be restored by the normalized backend; disable amplification before running the hardware test"
        );
    }
    Ok(())
}

/// Linux's checks: one reading each, within the tolerances of the level the fade
/// requested at the first midpoint and at completion, and of an earlier reading at
/// discovery, after the extension, after each engine restore and after the
/// restore-off cancel. Nothing is read anywhere else.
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
                ensure!(snapshot.last_error.is_none(), "engine error: {snapshot:?}");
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
            // The restore-off completion is new to this run; it holds the same
            // completed fade as any other.
            Checkpoint::Completed | Checkpoint::RestoreOffCompleted => {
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
            Checkpoint::Resumed | Checkpoint::ResumedLate | Checkpoint::BeforeQuit => Ok(None),
        }
    }

    /// Read once the timer is extended, not on the paused tick before it.
    fn check_held(&self, at: Hold, lowered: Levels, probe: &mut Probe<'_>) -> Result<()> {
        match at {
            Hold::Paused => Ok(()),
            Hold::Extended => self.matches(lowered, probe).map(drop),
        }
    }

    /// The engine's restores are read; the guard's own restore is not.
    fn check_restored(
        &self,
        after: Restoration,
        original: Levels,
        probe: &mut Probe<'_>,
    ) -> Result<()> {
        match after {
            Restoration::Guard => Ok(()),
            Restoration::Cancel | Restoration::Wake | Restoration::Quit => {
                self.matches(original, probe).map(drop)
            }
        }
    }

    /// A restore-off cancel keeps the first midpoint's levels; the restore-off wake,
    /// new to this run, keeps what the completed fade left.
    fn check_kept(
        &self,
        at: Checkpoint,
        first: Levels,
        retained: Option<Levels>,
        probe: &mut Probe<'_>,
    ) -> Result<()> {
        let expected = if at == Checkpoint::RestoreOffMidpoint {
            first
        } else {
            retained.context("no reading at the restore-off completion")?
        };
        self.matches(expected, probe).map(drop)
    }

    fn check_stopped(&self, _faded: &Snapshot, stopped: &Snapshot) -> Result<()> {
        ensure!(stopped.last_error.is_none());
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
fn raw_volume_preflight_rejects_amplification_and_invalid_levels() {
    assert!(validate_volume_levels(&[0.0, 0.42, 1.0]).is_ok());
    for levels in [
        vec![1.3],
        vec![0.8, 1.1],
        vec![-0.1],
        vec![f32::NAN],
        vec![f32::INFINITY],
        vec![],
    ] {
        assert!(validate_volume_levels(&levels).is_err(), "{levels:?}");
    }
}

#[test]
fn runtime_lifecycle_matches_engine_in_native_and_overlay_modes() -> Result<()> {
    let checks = LinuxChecks {
        brightness: TOLERANCE,
        volume: TOLERANCE,
    };
    for (initial_brightness, hibernate_supported) in [(Some(0.8), true), (None, false)] {
        let brightness = initial_brightness.map(MockBrightness::new);
        let volume = MockVolume::new(0.6);
        lifecycle_scenario(
            mock_backends(brightness.as_ref(), Some(&volume), hibernate_supported),
            &checks,
        )?;
    }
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
    lifecycle_scenario(display_backends(&display, &volume), &checks)?;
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
    let error = lifecycle_scenario(display_backends(&display, &volume), &checks)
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
        engine::{Command, Engine, TimerState},
        platform,
        testing::FakeClock,
    };
    use std::{process::Command as OsCommand, thread};

    fn discover() -> Result<LinuxChecks> {
        // Match native discovery's CLI priority, checking raw levels before any
        // guard exists: its Drop would otherwise write a clamped capture back.
        for (program, args) in [
            ("wpctl", vec!["get-volume", "@DEFAULT_AUDIO_SINK@"]),
            ("pactl", vec!["get-sink-volume", "@DEFAULT_SINK@"]),
        ] {
            #[expect(
                clippy::disallowed_methods,
                reason = "opt-in hardware test preflight outside the app binary"
            )]
            let Ok(output) = OsCommand::new(program)
                .args(args)
                .env("LC_ALL", "C")
                .output()
            else {
                continue;
            };
            if !output.status.success() {
                continue;
            }
            let output = String::from_utf8(output.stdout)?;
            let levels = if program == "wpctl" {
                vec![
                    output
                        .trim()
                        .strip_prefix("Volume:")
                        .and_then(|value| value.split_whitespace().next())
                        .context("missing raw wpctl volume")?
                        .parse::<f32>()?,
                ]
            } else {
                output
                    .split_whitespace()
                    .filter_map(|word| word.strip_suffix('%'))
                    .map(|value| value.parse::<f32>().map(|value| value / 100.0))
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            validate_volume_levels(&levels)?;
            return Ok(LinuxChecks {
                brightness: brightness_tolerance(Path::new("/sys/class/backlight")),
                volume: TOLERANCE,
            });
        }
        Ok(LinuxChecks {
            brightness: brightness_tolerance(Path::new("/sys/class/backlight")),
            // ALSA's mapped mixer controls can have coarser steps than the
            // percentage arguments accepted by amixer.
            volume: 0.05,
        })
    }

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
        let checks = discover()?;
        ensure!(
            Levels::observe(&mut platform::backends())?.brightness != Some(0.0),
            "requires a backlight above zero to observe a native fade"
        );
        lifecycle_scenario(platform::backends, &checks)
    }
}
