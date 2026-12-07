//! Linux native discovery, its tolerances and opt-in hardware QA through the shared
//! lifecycle scenario in `nightcap::testing`. Never requests a power action.
#![cfg(target_os = "linux")]

use anyhow::{Context, Result, ensure};
use nightcap::{
    dimming::DimMethod,
    engine::{Command, Engine, TimerState},
    platform,
    settings::Settings,
    testing::{FakeClock, Levels, Lifecycle, MockPower, Tolerance, Tolerances, lifecycle_scenario},
};
use std::{fs, path::Path, process::Command as OsCommand, thread};

// wpctl prints two decimal places; pactl writes whole percentages.
const TOLERANCE: f32 = 0.015;

/// Native writes round to the nearest step of the coarsest backlight; a reading
/// also allows the percentage rounding used by the test's target settings.
fn brightness_tolerance(root: &Path) -> Tolerance {
    let step = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| fs::read_to_string(entry.path().join("max_brightness")).ok())
        .filter_map(|value| value.trim().parse::<u32>().ok())
        .filter(|max| *max > 0)
        .map(|max| 1.0 / max as f32)
        .fold(0.0, f32::max);
    Tolerance {
        reading: TOLERANCE,
        step,
    }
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

/// Native discovery's volume tool sets how finely volume can be written.
fn discover_tolerances() -> Result<Tolerances> {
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
        return Ok(Tolerances {
            brightness: brightness_tolerance(Path::new("/sys/class/backlight")),
            volume: Tolerance::continuous(TOLERANCE),
        });
    }
    Ok(Tolerances {
        brightness: brightness_tolerance(Path::new("/sys/class/backlight")),
        // ALSA's mapped mixer controls can have coarser steps than the
        // percentage arguments accepted by amixer.
        volume: Tolerance::continuous(0.05),
    })
}

#[test]
fn coarse_backlight_rounding_is_accepted_without_hiding_large_errors() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let panel = dir.path().join("panel");
    fs::create_dir(&panel)?;
    fs::write(panel.join("max_brightness"), "15\n")?;
    let tolerance = brightness_tolerance(dir.path()).requested();
    // A 50% request rounds to 8/15 on this panel. A 75% reading is wrong.
    ensure!((8.0 / 15.0 - 0.5_f32).abs() <= tolerance);
    ensure!((0.75 - 0.5_f32).abs() > tolerance);
    // Without a backlight, brightness reads back within the plain tolerance.
    ensure!(brightness_tolerance(&dir.path().join("missing")).requested() == TOLERANCE);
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
#[ignore = "changes real Linux brightness/volume; run alone with stable devices; power is dry-run"]
fn native_fades_controls_completion_and_restoration() -> Result<()> {
    let tolerances = discover_tolerances()?;
    ensure!(
        Levels::observe(&mut platform::backends())?.brightness != Some(0.0),
        "requires a backlight above zero to observe a native fade"
    );
    lifecycle_scenario(
        platform::backends,
        Lifecycle {
            tolerances,
            brightness_may_fall_back: false,
        },
    )
}
