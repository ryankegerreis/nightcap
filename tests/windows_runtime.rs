//! Native Windows discovery, its tolerances and opt-in hardware QA through the shared
//! lifecycle scenario in `nightcap::testing`; run ignored hardware tests alone with
//! stable output devices.
#![cfg(target_os = "windows")]

use anyhow::{Context, Result, ensure};
use nightcap::{
    dimming::DimMethod,
    engine::{Command, Engine, TimerState},
    platform,
    settings::Settings,
    testing::{FakeClock, Lifecycle, MockPower, Tolerance, Tolerances, lifecycle_scenario},
};
use std::thread;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};

const TOLERANCES: Tolerances = Tolerances {
    brightness: Tolerance::continuous(0.02),
    volume: Tolerance::continuous(0.003),
};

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
    lifecycle_scenario(
        platform::backends,
        Lifecycle {
            tolerances: TOLERANCES,
            // This run has always let a failed native brightness write hand
            // dimming to the overlay instead of failing.
            brightness_may_fall_back: true,
        },
    )
}
