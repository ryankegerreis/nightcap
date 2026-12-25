//! Windows's lifecycle checks for the shared lifecycle scenario in `nightcap::testing`,
//! run on mock backends on every OS, plus native Windows discovery and opt-in
//! hardware QA on Windows; run ignored hardware tests alone with stable output
//! devices.

use anyhow::{Context, Result, ensure};
use nightcap::{
    dimming::DimMethod,
    engine::{Snapshot, TimerState},
    platform::Backends,
    settings::EndAction,
    testing::{
        Checkpoint, Controls, DisplayQuirks, Fade, GuardRestore, Held, Hold, Levels, MockVolume,
        Plan, PlatformChecks, Probe, QuirkyDisplay, Restoration, Restored, Stopped, Traffic,
        check_overlay, mock_lifecycle_scenario, mock_traffic, paired_backends,
    },
};
use std::time::Duration;

const BRIGHTNESS_TOLERANCE: f32 = 0.02;
const VOLUME_TOLERANCE: f32 = 0.003;

/// Windows's checks: at each fade checkpoint the native levels settle to what the
/// engine reports applying, after which nothing rose, each control visibly fell and
/// the overlay agrees; every other reading settles to an earlier one. Only those
/// comparisons with a requested or earlier level are polled; discovery reads once.
/// A failed native brightness write may hand dimming to the overlay, as some
/// external monitors do; any other engine error fails the run.
struct WindowsChecks;

impl WindowsChecks {
    fn matches(expected: Levels, actual: Levels) -> Result<()> {
        actual.ensure_within(expected, BRIGHTNESS_TOLERANCE, VOLUME_TOLERANCE)
    }

    /// Reads until the levels match `expected`, for up to five seconds.
    fn settle(expected: Levels, probe: &mut Probe<'_>) -> Result<Levels> {
        probe.settle(|actual| Self::matches(expected, actual))
    }

    fn assert_faded(fade: &Fade<'_>, probe: &mut Probe<'_>) -> Result<Levels> {
        let Fade {
            snapshot,
            original,
            overlay_reference,
            ..
        } = *fade;
        ensure!(snapshot.volume_supported == original.volume.is_some());
        let native = snapshot.dimming.method == DimMethod::Native;
        let mut expected = Levels::reported(snapshot, original);
        if !native {
            // The overlay dims instead; native brightness must hold what it read first.
            expected.brightness = probe.read()?.brightness;
        }
        let actual = Self::settle(expected, probe)?;
        for (name, original, actual, tolerance) in [
            (
                "brightness",
                original.brightness,
                actual.brightness,
                BRIGHTNESS_TOLERANCE,
            ),
            ("volume", original.volume, actual.volume, VOLUME_TOLERANCE),
        ] {
            if let (Some(original), Some(actual)) = (original, actual) {
                ensure!(
                    actual <= original + tolerance,
                    "{name} increased during fade"
                );
                if original > tolerance * 4.0 && (name != "brightness" || native) {
                    ensure!(actual < original - tolerance, "{name} did not visibly fade");
                }
            }
        }
        check_overlay(snapshot, overlay_reference)?;
        Ok(actual)
    }
}

impl PlatformChecks for WindowsChecks {
    fn plan(&self) -> Plan {
        Plan {
            paused_tick: false,
            resumed: const { &[Duration::from_secs(1050)] },
            end_actions: &[EndAction::Sleep, EndAction::Hibernate, EndAction::Shutdown],
            restore_off_wake: true,
            guard_restore: GuardRestore::Rewrite,
            cleanup_attempts: 3,
            settle: Duration::from_secs(15),
        }
    }

    fn read(&self, observer: &mut Backends) -> Result<Levels> {
        Levels::observe(observer)
    }

    fn check_snapshot(&self, snapshot: &Snapshot) -> Result<()> {
        if let Some(error) = &snapshot.last_error {
            ensure!(
                snapshot.dimming.method != DimMethod::Native
                    && error.starts_with("setting brightness:"),
                "native engine error: {snapshot:?}"
            );
        }
        Ok(())
    }

    fn check_discovered(&self, original: Levels, probe: &mut Probe<'_>) -> Result<()> {
        Self::matches(original, probe.read()?)
    }

    /// The engine discovers the controls the guard captured.
    fn check_controls(&self, guard: Controls, _observer: Controls, engine: Controls) -> Result<()> {
        ensure!(engine.brightness == guard.brightness);
        ensure!(engine.volume == guard.volume);
        Ok(())
    }

    fn check_faded(
        &self,
        at: Checkpoint,
        fade: &Fade<'_>,
        probe: &mut Probe<'_>,
    ) -> Result<Option<Levels>> {
        if at == Checkpoint::Completed {
            let snapshot = fade.snapshot;
            ensure!(snapshot.remaining == Duration::ZERO && snapshot.ends_at.is_none());
        }
        Self::assert_faded(fade, probe).map(Some)
    }

    /// Once the timer is extended, nothing but its length changed, and the levels
    /// settle to the midpoint's.
    fn check_held(&self, held: &Held<'_>, probe: &mut Probe<'_>) -> Result<()> {
        let Held {
            at,
            paused,
            now,
            lowered,
            ..
        } = *held;
        if at != Hold::Extended {
            return Ok(());
        }
        ensure!(now.state == TimerState::Paused);
        ensure!(now.total == paused.total + Duration::from_secs(900));
        ensure!(now.dimming.percent == paused.dimming.percent);
        ensure!(now.volume_percent == paused.volume_percent);
        ensure!(now.dimming.overlay_alpha == paused.dimming.overlay_alpha);
        Self::settle(lowered, probe).map(drop)
    }

    /// Every restore settles to the original; a cancel requested no end action.
    fn check_restored(&self, restored: &Restored<'_>, probe: &mut Probe<'_>) -> Result<()> {
        Self::settle(restored.original, probe)?;
        if restored.after == Restoration::Cancel {
            ensure!(
                restored.actions.is_empty(),
                "cancel performed an end action"
            );
        }
        Ok(())
    }

    fn check_kept(
        &self,
        _at: Checkpoint,
        _first: Levels,
        retained: Option<Levels>,
        probe: &mut Probe<'_>,
    ) -> Result<()> {
        let retained = retained.context("no reading before the levels were kept")?;
        Self::settle(retained, probe).map(drop)
    }

    fn check_stopped(&self, stopped: &Stopped<'_>) -> Result<()> {
        ensure!(
            stopped.stopped.last_error == stopped.faded.last_error,
            "worker reported an error during shutdown"
        );
        ensure!(
            stopped.stopped.state == TimerState::Idle,
            "worker did not shut down gracefully"
        );
        ensure!(
            stopped.actions == stopped.expected,
            "unexpected dry-run power action"
        );
        Ok(())
    }
}

#[test]
fn runtime_lifecycle_matches_engine_in_native_and_overlay_modes() -> Result<()> {
    // Readings that settle at once: one each at discovery, every fade checkpoint,
    // the extension, every restore and every restore-off retention. Without native
    // brightness, each fade checkpoint first reads the brightness to hold.
    let native = mock_traffic(Some(0.8), true, &WindowsChecks)?;
    ensure!(
        native
            == Traffic {
                readings: 19,
                brightness: Some((19, 8)),
                volume: 16,
            },
        "{native:?}"
    );
    let overlay = mock_traffic(None, false, &WindowsChecks)?;
    ensure!(
        overlay
            == Traffic {
                readings: 24,
                brightness: None,
                volume: 14,
            },
        "{overlay:?}"
    );
    Ok(())
}

#[test]
fn a_panel_can_fade_to_minimum_but_must_start_above_it() -> Result<()> {
    let panel = |level| {
        QuirkyDisplay::new(
            level,
            DisplayQuirks {
                steps: 100,
                zero_is_minimum: true,
                ..Default::default()
            },
        )
    };
    let run = |display: &QuirkyDisplay| {
        mock_lifecycle_scenario(
            paired_backends(display, &MockVolume::new(0.6)),
            &WindowsChecks,
        )
    };
    let display = panel(0.01);
    run(&display)?;
    assert_eq!(display.lowest(), 0.0);
    assert_eq!(display.level(), 0.01);
    assert!(
        run(&panel(0.0))
            .unwrap_err()
            .is::<nightcap::platform::AtMinimum>()
    );
    Ok(())
}

#[test]
fn overlay_fallback_holds_the_first_brightness_reading() -> Result<()> {
    // A monitor that rejects every fade write: the overlay dims while its
    // brightness holds at 80%.
    let run = |misread: Option<(usize, f32)>| {
        let display = QuirkyDisplay::new(
            0.8,
            DisplayQuirks {
                rejects_writes: true,
                misread,
                ..DisplayQuirks::default()
            },
        );
        let volume = MockVolume::new(0.6);
        let outcome = mock_lifecycle_scenario(paired_backends(&display, &volume), &WindowsChecks);
        assert!(!display.misread_pending(), "the misread was never read");
        assert_eq!(display.level(), 0.8);
        assert_eq!(volume.level(), 0.6);
        outcome
    };
    run(None)?;
    // Each timer tries one native write. At the sleep completion, the second timer,
    // the first reading is 70%; every later one, 80%, never matches it. Nothing
    // after the completion compares with its reading.
    let error = run(Some((2, 0.7))).expect_err("the fallback brightness was compared with itself");
    ensure!(
        format!("{error:#}").contains("at Completed"),
        "failed elsewhere: {error:#}"
    );
    Ok(())
}

/// Native discovery and hardware runs, which only Windows can do.
#[cfg(target_os = "windows")]
mod native {
    use super::*;
    use nightcap::{
        engine::{Command, Engine},
        platform,
        settings::Settings,
        testing::{FakeClock, MockPower},
    };
    use std::thread;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};

    struct UiApartment;

    impl UiApartment {
        fn enter() -> Result<Self> {
            // SAFETY: initializes an STA on this test thread, balanced once in Drop.
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
                .ok()
                .context("initializing the simulated UI thread's STA")?;
            Ok(Self)
        }
    }

    impl Drop for UiApartment {
        fn drop(&mut self) {
            // SAFETY: balances the successful `CoInitializeEx` in `enter` on the same thread.
            unsafe { CoUninitialize() };
        }
    }

    fn read_only_level(level: f32) -> Result<()> {
        ensure!(
            level.is_finite() && (0.0..=1.0).contains(&level),
            "native backend returned invalid level {level}"
        );
        Ok(())
    }

    #[test]
    fn native_discovery_without_an_existing_com_apartment() {
        thread::spawn(|| {
            let mut backends = platform::backends();
            backends.power = Box::new(MockPower::default());
            if let Some(volume) = backends.volume.as_mut() {
                read_only_level(volume.get().unwrap()).unwrap();
            }
        })
        .join()
        .unwrap();
    }

    #[test]
    fn native_discovery_on_ui_thread_and_volume_read_on_worker() -> Result<()> {
        let _apartment = UiApartment::enter()?;
        let mut backends = platform::backends();
        backends.power = Box::new(MockPower::default());
        let volume_available = backends.volume.is_some();
        let brightness_available = backends.brightness.is_some();
        let hibernate_supported = backends.hibernate_supported;
        thread::spawn(move || -> Result<()> {
            if let Some(volume) = backends.volume.as_mut() {
                read_only_level(
                    volume
                        .get()
                        .context("reading volume after transfer to worker")?,
                )?;
            } else {
                eprintln!("no native output volume available; cross-thread volume read skipped");
            }
            let mut engine = Engine::new(Settings::default(), backends, FakeClock::new());
            let snapshot = engine.snapshot();
            ensure!(
                snapshot.state == TimerState::Idle,
                "discovery started a timer"
            );
            ensure!(snapshot.volume_supported == volume_available);
            ensure!((snapshot.dimming.method == DimMethod::Native) == brightness_available);
            ensure!(snapshot.hibernate_supported == hibernate_supported);
            ensure!(snapshot.last_error.is_none());
            ensure!(
                !engine.command(Command::Shutdown),
                "idle worker did not stop"
            );
            Ok(())
        })
        .join()
        .map_err(|_| anyhow::anyhow!("read-only native worker panicked"))?
    }

    #[test]
    #[ignore = "changes real Windows brightness and volume; run alone; power actions are only recorded"]
    fn native_fades_pause_extend_cancel_wake_and_worker_shutdown() -> Result<()> {
        // Discovery runs on this STA, as on the UI thread; the engine worker then uses
        // the controls from its own thread.
        let _apartment = UiApartment::enter()?;
        nightcap::testing::lifecycle_scenario(platform::backends, &WindowsChecks)
    }
}
