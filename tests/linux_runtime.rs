//! Linux native discovery, Linux's lifecycle checks, and opt-in hardware QA through
//! the shared lifecycle scenario in `nightcap::testing`. Never requests a power action.
#![cfg(target_os = "linux")]

use anyhow::{Context, Result, ensure};
use nightcap::{
    dimming::DimMethod,
    engine::{Command, Engine, Snapshot, TimerState},
    platform::{self, Backends},
    settings::Settings,
    testing::{
        Checkpoint, Fade, FakeClock, Levels, MockBrightness, MockPower, MockVolume, PlatformChecks,
        lifecycle_scenario, mock_backends,
    },
};
use std::{fs, path::Path, process::Command as OsCommand, thread};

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

/// Linux's checks: native levels within a tolerance of where the fade should be at
/// the first midpoint and at completion, and of earlier readings otherwise.
struct LinuxChecks {
    /// How far a backlight may read from a requested level.
    brightness: f32,
    /// How far volume may read from a requested level or an earlier reading.
    volume: f32,
}

impl LinuxChecks {
    fn discover() -> Result<Self> {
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
            return Ok(Self {
                brightness: brightness_tolerance(Path::new("/sys/class/backlight")),
                volume: TOLERANCE,
            });
        }
        Ok(Self {
            brightness: brightness_tolerance(Path::new("/sys/class/backlight")),
            // ALSA's mapped mixer controls can have coarser steps than the
            // percentage arguments accepted by amixer.
            volume: 0.05,
        })
    }

    /// A reading against levels the engine requested.
    fn requested(&self, expected: Levels, actual: Levels) -> Result<()> {
        actual.ensure_within(expected, self.brightness, self.volume)
    }

    /// A reading against an earlier reading. sysfs takes and reports whole steps,
    /// so a backlight that returns to a level reads the same step again.
    fn unchanged(&self, expected: Levels, actual: Levels) -> Result<()> {
        actual.ensure_within(expected, TOLERANCE, self.volume)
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

    fn check_faded(&self, at: Checkpoint, fade: &Fade<'_>, actual: Levels) -> Result<()> {
        let Fade {
            snapshot,
            settings,
            original,
            ..
        } = *fade;
        match at {
            Checkpoint::Midpoint => {
                ensure!(snapshot.last_error.is_none(), "engine error: {snapshot:?}");
                self.requested(
                    Levels {
                        brightness: original.brightness.map(|v| v * 0.75),
                        volume: original.volume.map(|v| v * 0.75),
                    },
                    actual,
                )?;
                if original.brightness.is_none() {
                    ensure!((snapshot.dimming.overlay_alpha - 0.225).abs() < 0.001);
                }
            }
            // The restore-off completion is new to this run; it holds the same
            // completed fade as any other.
            Checkpoint::Completed | Checkpoint::RestoreOffCompleted => {
                ensure!(snapshot.last_error.is_none(), "engine error: {snapshot:?}");
                self.requested(
                    Levels {
                        brightness: original
                            .brightness
                            .map(|_| f32::from(settings.dim.target_percent) / 100.0),
                        volume: original
                            .volume
                            .map(|_| f32::from(settings.volume.target_percent) / 100.0),
                    },
                    actual,
                )?;
            }
            Checkpoint::RestoreOffMidpoint => {
                if original.brightness.is_none() {
                    ensure!(snapshot.dimming.overlay_alpha > 0.0);
                }
            }
            Checkpoint::Resumed | Checkpoint::ResumedLate | Checkpoint::BeforeQuit => {}
        }
        Ok(())
    }

    fn check_held(&self, lowered: Levels, actual: Levels) -> Result<()> {
        self.unchanged(lowered, actual)
    }

    fn check_restored(&self, original: Levels, actual: Levels) -> Result<()> {
        self.unchanged(original, actual)
    }

    /// A restore-off cancel keeps the first midpoint's levels; the restore-off wake,
    /// new to this run, keeps what the completed fade left.
    fn check_kept(
        &self,
        at: Checkpoint,
        first: Levels,
        retained: Levels,
        actual: Levels,
    ) -> Result<()> {
        if at == Checkpoint::RestoreOffMidpoint {
            self.unchanged(first, actual)
        } else {
            self.unchanged(retained, actual)
        }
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

#[test]
#[ignore = "changes real Linux brightness/volume; run alone with stable devices; power is dry-run"]
fn native_fades_controls_completion_and_restoration() -> Result<()> {
    let checks = LinuxChecks::discover()?;
    ensure!(
        Levels::observe(&mut platform::backends())?.brightness != Some(0.0),
        "requires a backlight above zero to observe a native fade"
    );
    lifecycle_scenario(platform::backends, &checks)
}
