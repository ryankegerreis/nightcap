//! Nightcap: a sleep timer that dims the screen and lowers the volume
//! before putting the computer to sleep.

// Release builds on Windows run without a console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::{
    sync::{Arc, atomic::AtomicBool, mpsc},
    time::{Duration, Instant},
};

use nightcap::{
    engine::{Engine, SpeedClock, SystemClock},
    instance::{self, Launch},
    platform,
    preferences::{Capabilities, Preferences},
    settings::Settings,
    tray::Tray,
    ui::{NightcapApp, RepaintClock, run_native, window_builder},
    updates::UpdateChecker,
};

fn main() -> eframe::Result {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    // Before touching devices: a second engine would capture faded levels as originals.
    let mut instance = match instance::acquire() {
        Launch::Primary(instance) => instance,
        Launch::Secondary { shown: true } => {
            log::info!("Nightcap is already running; showed its window");
            return Ok(());
        }
        Launch::Secondary { shown: false } => {
            log::error!("Nightcap is already running but could not be shown");
            std::process::exit(1);
        }
    };
    let instance = &mut instance;
    let mut backends = platform::backends();
    // Before eframe starts, so a value this machine can't honour (Hibernate) is
    // saved as its fallback even if the window never opens.
    let preferences = Preferences::load(
        Settings::config_path(),
        Capabilities {
            hibernate: backends.hibernate_supported,
        },
    );
    if std::env::var("NIGHTCAP_DRY_RUN").as_deref() == Ok("1") {
        log::warn!("Dry run enabled: brightness/volume fades are real, power actions are disabled");
        backends.power = Box::new(platform::DryRunPower);
    }
    let speed = std::env::var("NIGHTCAP_SPEED")
        .ok()
        .and_then(|value| match value.parse::<f64>() {
            Ok(speed) if speed.is_finite() && speed > 0.0 => Some(speed),
            _ => {
                log::warn!("Invalid NIGHTCAP_SPEED={value:?}; using real time");
                None
            }
        })
        .unwrap_or(1.0);
    let clock = SpeedClock::new(SystemClock::default(), speed).expect("validated timer speed");
    let mut options = eframe::NativeOptions {
        viewport: window_builder("Nightcap")
            .with_inner_size([340.0, 560.0])
            .with_min_inner_size([340.0, 480.0])
            // Only the egui overlay needs it, and Linux has native ones. There it would
            // also rule out X11 displays whose OpenGL has no transparent visuals.
            .with_transparent(cfg!(not(target_os = "linux"))),
        #[cfg(target_os = "macos")]
        event_loop_builder: Some(Box::new(|builder| {
            use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
            // Keep winit from replacing the graceful Quit/Settings app menu.
            builder
                .with_default_menu(false)
                .with_activation_policy(ActivationPolicy::Regular);
        })),
        ..Default::default()
    };
    prefer_light_graphics(&mut options);

    run_native(options, move |waker| {
        let mut preferences = preferences.with_clock(Box::new(RepaintClock(waker.clone())));
        let engine_waker = waker.clone();
        let engine = Engine::spawn_with_clock(
            preferences.settings().clone(),
            backends,
            clock,
            // A nonzero delay avoids egui's extra immediate-repaint pass.
            // Hidden roots run App::logic only, refreshing tray/overlay at engine cadence.
            Box::new(move || engine_waker.wake_after(Duration::from_millis(16))),
        )?;
        // Before the tray exists, so the app hears about every timer it starts.
        let starts = engine.starts();
        let quit = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        {
            let (engine, quit, waker) = (engine.clone(), Arc::clone(&quit), waker.clone());
            nightcap::terminate::on_signal(engine, move || {
                quit.store(true, std::sync::atomic::Ordering::Relaxed);
                waker.wake_now();
            });
        }
        let tray_waker = waker.clone();
        let tray = Tray::new(engine.clone(), Arc::new(move || tray_waker.wake_now()))
            .map_err(|error| {
                log::warn!("Tray unavailable; closing the window will quit: {error:#}")
            })
            .ok();
        let updates_waker = waker.clone();
        let updates = UpdateChecker::spawn(
            preferences.settings().check_for_updates,
            Arc::new(move || updates_waker.wake_now()),
        );
        // Both started from the current settings; they hear each change after.
        preferences.subscribe(engine.clone());
        preferences.subscribe(updates.clone());
        let (activate, activations) = mpsc::channel();
        // The UI accepts once it has asked the window to show, or refuses while
        // quitting; a refused launch starts its own copy after this one exits.
        // Requests the UI reaches too late expire instead of opening the window.
        instance.on_activate(move |allowed| {
            let (reply, shown) = mpsc::channel();
            if activate.send((reply, Instant::now() + allowed)).is_err() {
                return false;
            }
            waker.wake_now();
            shown.recv_timeout(allowed).unwrap_or(false)
        });
        Ok(NightcapApp::new(engine, starts, preferences, tray, updates)
            .with_activations(activations)
            .with_quit_request(quit))
    })
}

/// This window is a flat 2D panel that is usually hidden, so graphics should stay small.
/// OpenGL takes less code than wgpu, and on Linux less memory and time to start. macOS
/// has deprecated it.
#[cfg(not(target_os = "macos"))]
fn prefer_light_graphics(options: &mut eframe::NativeOptions) {
    options.renderer = eframe::Renderer::Glow;
    // With vsync a Wayland window waits in each draw for the compositor to want one,
    // which it does not while the screen is off or the window is out of sight. The
    // UI thread would hang there, deaf to the tray and to later launches.
    if cfg!(target_os = "linux") {
        options.glow_options.vsync = false;
    }
}

/// Keeps a single frame in flight and asks the allocator to stay small.
#[cfg(target_os = "macos")]
fn prefer_light_graphics(options: &mut eframe::NativeOptions) {
    options.wgpu_options.surface = eframe::egui_wgpu::SurfaceConfig::LOW_LATENCY;
    let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup
    else {
        return;
    };
    let previous = Arc::clone(&setup.device_descriptor);
    setup.device_descriptor = Arc::new(move |adapter| {
        let mut descriptor = previous(adapter);
        descriptor.memory_hints = eframe::wgpu::MemoryHints::MemoryUsage;
        descriptor
    });
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    #[test]
    fn windows_renderer_supports_transparent_hidden_viewports() {
        let mut options = eframe::NativeOptions::default();
        super::prefer_light_graphics(&mut options);
        assert!(matches!(options.renderer, eframe::Renderer::Glow));
    }
}
