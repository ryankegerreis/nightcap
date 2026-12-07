//! Native Windows discovery, Windows's lifecycle checks and opt-in hardware QA
//! through the shared lifecycle scenario in `nightcap::testing`; run ignored hardware
//! tests alone with stable output devices.
#![cfg(target_os = "windows")]

use anyhow::{Context, Result, ensure};
use nightcap::{
    dimming::DimMethod,
    engine::{Command, Engine, Snapshot, TimerState},
    platform,
    settings::Settings,
    testing::{
        Checkpoint, Fade, FakeClock, Levels, MockBrightness, MockPower, MockVolume, PlatformChecks,
        check_overlay, lifecycle_scenario, mock_backends,
    },
};
use std::thread;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};

const BRIGHTNESS_TOLERANCE: f32 = 0.02;
const VOLUME_TOLERANCE: f32 = 0.003;

/// Windows's checks: at each fade checkpoint the native levels match what the
/// engine reports applying, nothing rose, each control visibly fell, and the
/// overlay agrees; every other reading matches an earlier one. A failed native
/// brightness write may hand dimming to the overlay, as some external monitors
/// do; any other engine error fails the run.
struct WindowsChecks;

impl WindowsChecks {
    fn matches(expected: Levels, actual: Levels) -> Result<()> {
        actual.ensure_within(expected, BRIGHTNESS_TOLERANCE, VOLUME_TOLERANCE)
    }

    fn assert_faded(fade: &Fade<'_>, actual: Levels) -> Result<()> {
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
            // The overlay dims instead; native brightness keeps what it reads.
            expected.brightness = actual.brightness;
        }
        Self::matches(expected, actual)?;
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
        check_overlay(snapshot, overlay_reference)
    }
}

impl PlatformChecks for WindowsChecks {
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

    fn check_faded(&self, at: Checkpoint, fade: &Fade<'_>, actual: Levels) -> Result<()> {
        match at {
            // The run checks the resumed fade once, 450 s from the end.
            Checkpoint::Resumed => Ok(()),
            _ => Self::assert_faded(fade, actual),
        }
    }

    fn check_held(&self, lowered: Levels, actual: Levels) -> Result<()> {
        Self::matches(lowered, actual)
    }

    fn check_restored(&self, original: Levels, actual: Levels) -> Result<()> {
        Self::matches(original, actual)
    }

    fn check_kept(
        &self,
        _at: Checkpoint,
        _first: Levels,
        retained: Levels,
        actual: Levels,
    ) -> Result<()> {
        Self::matches(retained, actual)
    }

    fn check_stopped(&self, faded: &Snapshot, stopped: &Snapshot) -> Result<()> {
        ensure!(stopped.last_error == faded.last_error);
        Ok(())
    }
}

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
fn runtime_lifecycle_matches_engine_in_native_and_overlay_modes() -> Result<()> {
    for (initial_brightness, hibernate_supported) in [(Some(0.8), true), (None, false)] {
        let brightness = initial_brightness.map(MockBrightness::new);
        let volume = MockVolume::new(0.6);
        lifecycle_scenario(
            mock_backends(brightness.as_ref(), Some(&volume), hibernate_supported),
            &WindowsChecks,
        )?;
    }
    Ok(())
}

#[test]
#[ignore = "changes real Windows brightness and volume; run alone; power actions are only recorded"]
fn native_fades_pause_extend_cancel_wake_and_worker_shutdown() -> Result<()> {
    // Discovery runs on this STA, as on the UI thread; the engine worker then uses
    // the controls from its own thread.
    let _apartment = UiApartment::enter()?;
    lifecycle_scenario(platform::backends, &WindowsChecks)
}
