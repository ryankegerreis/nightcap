//! Opt-in real hardware QA. Run alone; end actions are always replaced by DryRunPower.
#![cfg(target_os = "macos")]

mod common;

use anyhow::{Result, ensure};
use common::{SharedBrightness, SharedVolume};
use nightcap::{
    engine::{Clock, ClockReading, Command, Engine, TimerState},
    platform::{self, Backends},
    settings::{EndAction, Settings},
};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

#[derive(Clone)]
struct TestClock(Arc<Mutex<ClockReading>>);
impl Clock for TestClock {
    fn now(&self) -> ClockReading {
        *self.0.lock().unwrap()
    }
}
impl TestClock {
    fn advance(&self, seconds: u64) {
        let mut time = self.0.lock().unwrap();
        time.monotonic += Duration::from_secs(seconds);
        // Keep wake detection separate from accelerated timer time.
        time.wall += Duration::from_millis(250);
    }
}
struct RestoreHardware {
    controls: Backends,
    // Reads recapture, so they must not disturb the capture cleanup depends on.
    observer: Backends,
    // None when no display is controllable and dimming falls back to the overlay.
    brightness: Option<f32>,
    volume: f32,
}
impl RestoreHardware {
    fn read(&mut self) -> Result<(Option<f32>, f32)> {
        Ok((
            self.observer
                .brightness
                .as_mut()
                .map(|brightness| brightness.get())
                .transpose()?,
            self.observer.volume.as_mut().unwrap().get()?,
        ))
    }
    fn assert_restored(&mut self) -> Result<()> {
        let (brightness, volume) = self.read()?;
        if let (Some(brightness), Some(original)) = (brightness, self.brightness) {
            ensure!(
                (brightness - original).abs() < 0.003,
                "brightness not restored: {brightness}"
            );
        }
        ensure!(
            (volume - self.volume).abs() < 0.003,
            "volume not restored: {volume}"
        );
        Ok(())
    }
}
/// Whether two `(brightness, volume)` readings match within hardware rounding.
fn same_levels(left: (Option<f32>, f32), right: (Option<f32>, f32)) -> bool {
    let same_brightness = match (left.0, right.0) {
        (Some(left), Some(right)) => (left - right).abs() < 0.003,
        (left, right) => left == right,
    };
    same_brightness && (left.1 - right.1).abs() < 0.003
}
impl Drop for RestoreHardware {
    fn drop(&mut self) {
        if let (Some(brightness), Some(level)) =
            (self.controls.brightness.as_mut(), self.brightness)
        {
            // A fade step ends the restored state, so the restore writes every display again.
            let _ = brightness.set(level);
            let _ = brightness.restore(level);
        }
        let _ = self.controls.volume.as_mut().unwrap().set(self.volume);
    }
}

fn run_runtime_lifecycle(mut make_backends: impl FnMut() -> Backends) -> Result<()> {
    let mut controls = make_backends();
    let brightness = controls
        .brightness
        .as_mut()
        .map(|brightness| brightness.get())
        .transpose()?;
    let volume = controls
        .volume
        .as_mut()
        .expect("requires software output volume")
        .get()?;
    let mut restore = RestoreHardware {
        controls,
        observer: make_backends(),
        brightness,
        volume,
    };
    println!("original brightness={brightness:?}, volume={volume:.6}");
    let clock = TestClock(Arc::new(Mutex::new(ClockReading {
        monotonic: Duration::ZERO,
        wall: SystemTime::now(),
    })));
    let mut settings = Settings::default();
    ensure!(
        brightness.is_none_or(|level| level > 0.01) && volume > 0.01,
        "requires nonzero starting levels to observe a fade"
    );
    // Below the original brightness, or half strength for the overlay.
    settings.dim.target_percent = (brightness.unwrap_or(1.0) * 50.0).floor() as u8;
    settings.volume.target_percent = (volume * 50.0).floor() as u8;
    let mut backends = make_backends();
    // The guard can only restore displays it captured, so every discovery must
    // agree on whether brightness is controllable before anything fades.
    ensure!(
        backends.brightness.is_some() == brightness.is_some()
            && restore.observer.brightness.is_some() == brightness.is_some(),
        "display control changed during discovery"
    );
    backends.power = Box::new(platform::DryRunPower);
    let mut engine = Engine::new(settings.clone(), backends, clock.clone());
    let start = || Command::Start {
        duration: Duration::from_secs(900),
    };
    engine.command(start());
    clock.advance(300);
    engine.tick();
    let (dimmed, lowered) = restore.read()?;
    let overlay_alpha = engine.snapshot().dimming.overlay_alpha;
    match (dimmed, brightness) {
        (Some(dimmed), Some(brightness)) => {
            ensure!(dimmed < brightness, "native fade must lower brightness")
        }
        _ => ensure!(overlay_alpha > 0.0, "overlay fade must darken the screen"),
    }
    ensure!(lowered < volume, "native fade must lower volume");
    println!("faded brightness={dimmed:?}, volume={lowered:.6}, overlay alpha={overlay_alpha}");
    engine.command(Command::Pause);
    let paused = engine.snapshot();
    ensure!(
        paused.dimming.overlay_alpha == overlay_alpha,
        "pause changed overlay opacity"
    );
    clock.advance(120);
    engine.tick();
    ensure!(
        engine.snapshot().remaining == paused.remaining,
        "pause changed remaining time"
    );
    ensure!(
        engine.snapshot().dimming.overlay_alpha == overlay_alpha,
        "overlay kept fading while paused"
    );
    ensure!(
        same_levels(restore.read()?, (dimmed, lowered)),
        "pause changed levels"
    );
    engine.command(Command::AddMinutes(15));
    ensure!(
        engine.snapshot().remaining == paused.remaining + Duration::from_secs(900),
        "extension lost time"
    );
    engine.command(Command::Resume);
    engine.command(Command::Cancel);
    ensure!(
        engine.snapshot().dimming.overlay_alpha == 0.0,
        "restoration left the dimming overlay visible"
    );
    restore.assert_restored()?;
    for action in [EndAction::Sleep, EndAction::Shutdown] {
        settings.end_action = action;
        engine.command(Command::UpdateSettings(settings.clone()));
        engine.command(start());
        clock.advance(900);
        engine.tick();
        ensure!(
            engine.snapshot().state == TimerState::Finishing,
            "end action did not finish"
        );
        if brightness.is_none() {
            ensure!(
                engine.snapshot().dimming.overlay_alpha > 0.0,
                "overlay must be visible before wake clears it"
            );
        }
        engine.command(Command::SystemWoke);
        ensure!(
            engine.snapshot().state == TimerState::Idle,
            "wake did not end timer"
        );
        ensure!(
            engine.snapshot().dimming.overlay_alpha == 0.0,
            "restoration left the dimming overlay visible"
        );
        restore.assert_restored()?;
    }
    settings.restore_on_cancel_or_wake = false;
    engine.command(Command::UpdateSettings(settings.clone()));
    engine.command(start());
    clock.advance(300);
    engine.tick();
    if brightness.is_none() {
        ensure!(
            engine.snapshot().dimming.overlay_alpha > 0.0,
            "overlay fade must darken the screen before a restore-off cancel"
        );
    }
    let before_cancel = restore.read()?;
    ensure!(
        before_cancel
            .0
            .zip(brightness)
            .is_none_or(|(now, original)| now < original)
            && before_cancel.1 < volume,
        "restore-off run did not fade"
    );
    engine.command(Command::Cancel);
    ensure!(
        engine.snapshot().dimming.overlay_alpha == 0.0,
        "restore-off cancel left dimming overlay visible"
    );
    ensure!(
        same_levels(restore.read()?, before_cancel),
        "restore-off cancel changed native levels"
    );
    if let (Some(control), Some(level)) = (restore.controls.brightness.as_mut(), brightness) {
        control.restore(level)?;
    }
    restore.controls.volume.as_mut().unwrap().set(volume)?;
    settings.restore_on_cancel_or_wake = true;
    engine.command(Command::UpdateSettings(settings));
    engine.command(start());
    clock.advance(300);
    engine.tick();
    if brightness.is_none() {
        ensure!(
            engine.snapshot().dimming.overlay_alpha > 0.0,
            "overlay must be visible before quit clears it"
        );
    }
    ensure!(
        !engine.command(Command::Shutdown),
        "quit did not stop worker"
    );
    ensure!(
        engine.snapshot().dimming.overlay_alpha == 0.0,
        "restoration left the dimming overlay visible"
    );
    restore.assert_restored()?;
    println!("cancel, wake, restore-off and quit verified; original levels restored");
    Ok(())
}

#[test]
fn runtime_lifecycle_matches_engine_in_native_and_overlay_modes() -> Result<()> {
    for initial_brightness in [Some(0.8), None] {
        let brightness = initial_brightness.map(|level| Arc::new(Mutex::new(level)));
        let volume = Arc::new(Mutex::new(0.6));
        run_runtime_lifecycle(|| Backends {
            brightness: brightness
                .as_ref()
                .map(|state| Box::new(SharedBrightness(Arc::clone(state))) as _),
            volume: Some(Box::new(SharedVolume(Arc::clone(&volume)))),
            power: Box::new(platform::DryRunPower),
            hibernate_supported: false,
        })?;
    }
    Ok(())
}

#[test]
#[ignore = "changes real macOS brightness and volume; run alone; never requests sleep or shutdown"]
fn native_fades_pause_extend_cancel_wake_and_quit() -> Result<()> {
    run_runtime_lifecycle(platform::backends)
}
