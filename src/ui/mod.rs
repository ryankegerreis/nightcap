//! App routing between the main timer, settings viewport, and dimming overlay.

use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use eframe::egui;

use crate::controls::{TimerControls, TimerRequest};
use crate::engine::{Command, EngineHandle, TimerStarted};
use crate::preferences::{Preferences, SaveClock};
use crate::tray::{Tray, TrayAction};
use crate::updates::{UpdateChecker, UpdateStatus};

use self::main_window::{MAX_MINUTES, MIN_MINUTES, PRESETS};
pub use self::window_lifecycle::Activation;
use self::window_lifecycle::{WindowLifecycle, WindowRequest};

pub mod main_window;
mod overlay;
pub mod settings_window;
pub mod theme;
pub mod widgets;
mod window_lifecycle;

const NOTICE_DURATION: Duration = Duration::from_millis(4500);

pub struct NightcapApp {
    engine: EngineHandle,
    tray: Option<Tray>,
    updates: UpdateChecker,
    overlay: overlay::Overlay,
    windows: WindowLifecycle,
    /// Timers started from any surface, for the duration picker and the next launch.
    starts: mpsc::Receiver<TimerStarted>,
    /// The one live copy of the settings; it publishes and saves every edit.
    preferences: Preferences,
    duration_min: u32,
    custom_duration: bool,
    notice: Option<StatusNote>,
    ctx: Option<egui::Context>,
    activations: Option<mpsc::Receiver<Activation>>,
    #[cfg(target_os = "macos")]
    _wake_observer: crate::platform::macos::WakeObserver,
}

struct StatusNote {
    text: String,
    until: Instant,
}

impl NightcapApp {
    /// `starts` comes from `engine.starts()`, taken before any surface (the tray
    /// included) can start a timer, so the app hears about every one. `preferences`
    /// already publishes to `engine` and `updates`.
    pub fn new(
        engine: EngineHandle,
        starts: mpsc::Receiver<TimerStarted>,
        preferences: Preferences,
        tray: Option<Tray>,
        updates: UpdateChecker,
    ) -> Self {
        window_lifecycle::set_activation_policy(true);
        let windows = WindowLifecycle::new(tray.is_some());
        let duration_min = preferences
            .settings()
            .last_duration_min
            .clamp(MIN_MINUTES, MAX_MINUTES);
        let custom_duration = !PRESETS.contains(&duration_min);
        Self {
            #[cfg(target_os = "macos")]
            _wake_observer: crate::platform::macos::WakeObserver::new(engine.clone()),
            engine,
            tray,
            updates,
            overlay: overlay::Overlay::new(),
            windows,
            starts,
            preferences,
            duration_min,
            custom_duration,
            notice: None,
            ctx: None,
            activations: None,
        }
    }

    /// Each request, from a later launch of Nightcap, shows and focuses the main
    /// window. Its reply says whether that was requested, which is false while quitting.
    pub fn with_activations(mut self, activations: mpsc::Receiver<Activation>) -> Self {
        self.activations = Some(activations);
        self
    }

    pub fn open_settings(&mut self) {
        let requests = self.windows.open_settings();
        if let Some(ctx) = self.ctx.clone() {
            self.perform(&ctx, requests);
        }
    }

    pub fn engine(&self) -> &EngineHandle {
        &self.engine
    }

    fn perform(&self, ctx: &egui::Context, requests: Vec<WindowRequest>) {
        for request in requests {
            window_lifecycle::perform(ctx, &self.engine, request);
        }
    }

    fn send(&self, command: Command) {
        if let Err(error) = self.engine.send(command) {
            log::warn!("Timer command failed: {error}");
        }
    }

    /// Follows the timers started since the last call, from any surface, into the
    /// duration picker and, through `preferences`, the length the next launch
    /// offers. Only the latest counts.
    fn follow_starts(&mut self) {
        if let Some(started) = self.starts.try_iter().last() {
            follow_start(
                started,
                &mut self.preferences,
                &mut self.duration_min,
                &mut self.custom_duration,
            );
        }
    }

    /// Finishes a root frame after the main window's `preferences.edit_held`: any
    /// request but Start, then the Settings window, then Start.
    ///
    /// A frame's settings reach the engine as one `UpdateSettings`, since the engine
    /// re-evaluates a running fade on each: two halves of one frame's change (Dim
    /// screen turned on, then its target raised) would fade to the first half's
    /// target and never brighten back. The one exception keeps the order the app
    /// always had: a Pause, Resume, Extend or Cancel goes after the main window's
    /// settings and before the Settings window's, so Cancel uses the restore
    /// preference the main window's notice already showed. Start waits for both
    /// windows' settings, so a timer started in the frame that, say, turned off
    /// Dim screen never captures the brightness. `settings_window` shows that
    /// window and edits through `preferences.edit_held`.
    fn finish_frame(
        &mut self,
        timer: Option<TimerRequest>,
        settings_window: impl FnOnce(&mut Self),
    ) {
        let start = match timer {
            Some(start @ TimerRequest::Start(_)) => Some(start),
            Some(request) => {
                self.preferences.publish();
                self.engine.request(request);
                None
            }
            None => None,
        };
        settings_window(self);
        self.preferences.publish();
        if let Some(start) = start {
            self.engine.request(start);
        }
    }

    /// Stops the engine, then records the last start it handled on the way down and
    /// saves: a timer started just before Quit, with no UI pass after it, still sets
    /// the length the next launch offers. Nothing is published to the stopped engine.
    fn stop(&mut self) {
        self.engine.shutdown();
        // Drop all tray callbacks before the last EngineHandle joins its worker.
        self.tray.take();
        // Every start is in the stream now; it closed when the worker stopped.
        let last_start = self.starts.try_iter().last();
        self.preferences.finish(last_start);
    }

    /// Carries out what the Settings window asked for besides editing preferences.
    fn settings_outcome(&self, outcome: settings_window::SettingsOutcome) {
        if outcome.check_now {
            self.updates.check_now();
        }
        if let Some(url) = outcome.download {
            crate::updates::open_in_browser(&url);
        }
    }
}

impl eframe::App for NightcapApp {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        theme::install(ctx);
        self.ctx = Some(ctx.clone());
        self.engine.set_window_visible(self.windows.root_visible());
        self.preferences.poll();
        let snapshot = self.engine.snapshot();
        self.follow_starts();
        let updates = self.updates.status();
        let settings = self.preferences.settings();
        // Settings still reports a manual check while automatic checks are off.
        let offered = updates
            .available
            .as_ref()
            .filter(|_| settings.check_for_updates);
        let actions = if let Some(tray) = &mut self.tray {
            tray.update(&snapshot, settings.show_time_in_menu_bar, offered);
            tray.poll()
        } else {
            Vec::new()
        };
        for action in actions {
            let requests = match action {
                TrayAction::OpenWindow => self.windows.show_root(true),
                TrayAction::OpenSettings => self.windows.open_settings_from_tray(),
                TrayAction::Quit => self.windows.quit(),
            };
            self.perform(ctx, requests);
        }
        // Hidden input retains the last UI's key events: only consume shortcuts
        // while visible. Native app-menu shortcuts use the tray queue above.
        if self.windows.root_visible()
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::Q))
        {
            let requests = self.windows.quit();
            self.perform(ctx, requests);
        }
        let close_requested = ctx.input(|input| input.viewport().close_requested());
        let requests = self.windows.close(close_requested, || {
            ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::W))
        });
        self.perform(ctx, requests);
        // After this pass's Quit and close handling, so a quitting app refuses.
        if let Some(activations) = &self.activations {
            let engine = &self.engine;
            self.windows
                .answer_activations(activations, Instant::now(), |requests| {
                    for request in requests {
                        window_lifecycle::perform(ctx, engine, request);
                    }
                });
        }
        if let Some(available) = self.overlay.update(
            ctx,
            frame,
            snapshot.dimming.overlay_alpha,
            self.windows.root_visible(),
        ) {
            self.send(Command::OverlayAvailable(available));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        theme::install(ui.ctx());
        self.ctx = Some(ui.ctx().clone());
        self.engine.set_window_visible(self.windows.root_visible());
        self.preferences.poll();
        if self
            .notice
            .as_ref()
            .is_some_and(|note| Instant::now() >= note.until)
        {
            self.notice = None;
        }

        if ui.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::Comma)) {
            self.open_settings();
        }

        let snapshot = self.engine.snapshot();
        let updates = self.updates.status();
        let tokens = theme::tokens(ui.ctx());
        ui.painter().rect_filled(ui.max_rect(), 0.0, tokens.window);
        self.overlay.register(ui.ctx());
        if !self.windows.root_visible() {
            let (open, opening) = self.windows.settings_flags();
            // Held until after the outcome, as on the visible path: a manual check
            // is queued before automatic checks are switched on.
            let outcome = self.preferences.edit_held(|settings| {
                settings_window::show(
                    ui.ctx(),
                    open,
                    opening,
                    settings,
                    settings_view(&snapshot, &updates),
                )
            });
            self.settings_outcome(outcome);
            self.preferences.publish();
            return;
        }
        if let Some(note) = &self.notice {
            ui.ctx()
                .request_repaint_after(note.until.saturating_duration_since(Instant::now()));
        }

        let tokens = theme::tokens(ui.ctx());
        let notice = self.notice.as_ref().map(|note| note.text.clone());
        let mut outcome = main_window::MainOutcome::default();
        // Held for `finish_frame`, which publishes the frame's settings.
        self.preferences.edit_held(|settings| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(tokens.window))
                .show(ui, |ui| {
                    outcome = main_window::show(
                        ui,
                        main_window::MainView {
                            snapshot: &snapshot,
                            settings,
                            duration_min: &mut self.duration_min,
                            custom: &mut self.custom_duration,
                            notice: notice.as_deref(),
                        },
                    );
                });
        });

        if outcome.open_settings {
            self.open_settings();
        }
        if let Some(text) = outcome.notice {
            self.notice = Some(StatusNote {
                text: text.to_owned(),
                until: Instant::now() + NOTICE_DURATION,
            });
            ui.ctx().request_repaint_after(NOTICE_DURATION);
        }
        if matches!(outcome.timer, Some(TimerRequest::Start(_))) {
            self.notice = None;
        }
        let ctx = ui.ctx();
        self.finish_frame(outcome.timer, |app| {
            let (open, opening) = app.windows.settings_flags();
            let outcome = app.preferences.edit_held(|settings| {
                settings_window::show(
                    ctx,
                    open,
                    opening,
                    settings,
                    settings_view(&snapshot, &updates),
                )
            });
            app.settings_outcome(outcome);
            let requests = app.windows.settings_frame_shown();
            app.perform(ctx, requests);
        });
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn on_exit(&mut self, #[cfg(target_os = "windows")] _gl: Option<&eframe::glow::Context>) {
        self.stop();
    }
}

/// A timer started from any surface sets the duration picker and, through
/// `preferences`, the length the next launch offers. Extending a timer is not a
/// start, so it changes neither.
fn follow_start(
    started: TimerStarted,
    preferences: &mut Preferences,
    duration_min: &mut u32,
    custom: &mut bool,
) {
    let minutes = preferences.record_start(started);
    *duration_min = minutes;
    *custom = !PRESETS.contains(&minutes);
}

/// The app's `SaveClock`: real time, and a root repaint when a save falls due, so
/// it is written even while nothing else redraws the window.
pub struct RepaintClock(egui::Context);

impl RepaintClock {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self(cc.egui_ctx.clone())
    }
}

impl SaveClock for RepaintClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wake_after(&self, delay: Duration) {
        self.0
            .request_repaint_after_for(delay, egui::ViewportId::ROOT);
    }
}

fn settings_view<'a>(
    snapshot: &crate::engine::Snapshot,
    updates: &'a UpdateStatus,
) -> settings_window::SettingsView<'a> {
    settings_window::SettingsView {
        dimming: snapshot.dimming.method,
        volume_supported: snapshot.volume_supported,
        hibernate_supported: snapshot.hibernate_supported,
        updates,
    }
}

/// Requests root repaints from the engine, tray, and later launches, on any thread.
///
/// On Windows, a redraw requested as the tray menu's modal loop starts can be
/// lost. egui still counts that repaint as pending and ignores later requests,
/// so a visible window would stop updating and leave tray actions queued until
/// the pointer moves over it. A native paint request recovers it.
#[derive(Clone)]
pub struct RootWaker {
    ctx: egui::Context,
    last_pass: Arc<AtomicU64>,
    #[cfg(target_os = "windows")]
    hwnd: Option<isize>,
}

impl RootWaker {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        #[cfg(target_os = "windows")]
        let hwnd = {
            use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
            match cc.window_handle().map(|handle| handle.as_raw()) {
                Ok(RawWindowHandle::Win32(handle)) => Some(handle.hwnd.get()),
                _ => None,
            }
        };
        Self {
            ctx: cc.egui_ctx.clone(),
            last_pass: Arc::new(AtomicU64::new(u64::MAX)),
            #[cfg(target_os = "windows")]
            hwnd,
        }
    }

    /// Frequent engine updates. Recover only when no root pass ran since the last one.
    pub fn wake_after(&self, delay: Duration) {
        self.ctx
            .request_repaint_after_for(delay, egui::ViewportId::ROOT);
        let pass = self.ctx.cumulative_pass_nr_for(egui::ViewportId::ROOT);
        if self.last_pass.swap(pass, Ordering::Relaxed) == pass {
            self.paint_natively();
        }
    }

    /// User requests: the tray menu that delivers them is what loses redraws.
    pub fn wake_now(&self) {
        self.ctx.request_repaint_of(egui::ViewportId::ROOT);
        self.last_pass.store(
            self.ctx.cumulative_pass_nr_for(egui::ViewportId::ROOT),
            Ordering::Relaxed,
        );
        self.paint_natively();
    }

    fn paint_natively(&self) {
        #[cfg(target_os = "windows")]
        if let Some(hwnd) = self.hwnd {
            use windows::Win32::{
                Foundation::HWND,
                Graphics::Gdi::{RDW_INTERNALPAINT, RedrawWindow},
                UI::WindowsAndMessaging::{IsIconic, IsWindowVisible},
            };
            let window = HWND(hwnd as _);
            // SAFETY: plain Win32 calls; a stale handle fails harmlessly. Hidden and
            // minimized roots get no WM_PAINT, and eframe already paints them directly.
            unsafe {
                if IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() {
                    let _ = RedrawWindow(Some(window), None, None, RDW_INTERNALPAINT);
                }
            }
        }
    }
}

/// Keep native decorations on Windows/Linux; macOS paints its unified header.
pub fn window_builder(title: &str) -> egui::ViewportBuilder {
    let builder = egui::ViewportBuilder::default()
        .with_title(title)
        .with_icon(window_icon());
    #[cfg(target_os = "macos")]
    let builder = builder
        .with_fullsize_content_view(true)
        .with_titlebar_shown(false)
        .with_title_shown(false);
    builder
}

fn in_app_bundle() -> bool {
    cfg!(target_os = "macos")
        && std::env::current_exe()
            .is_ok_and(|path| path.to_string_lossy().contains(".app/Contents/MacOS/"))
}

/// Settings rebuilds its viewport every root pass. egui compares icons by pointer,
/// so share one: a fresh icon would be rendered and re-sent to the OS each frame.
fn window_icon() -> Arc<egui::IconData> {
    static ICON: OnceLock<Arc<egui::IconData>> = OnceLock::new();
    Arc::clone(ICON.get_or_init(|| {
        // An empty icon tells eframe to leave the bundle's own icon alone.
        Arc::new(if in_app_bundle() {
            egui::IconData::default()
        } else {
            app_icon()
        })
    }))
}

fn app_icon() -> egui::IconData {
    let mut rgba = crate::tray::moon_rgba(128);
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel[..3].copy_from_slice(&[88, 86, 214]);
    }
    egui::IconData {
        rgba,
        width: 128,
        height: 128,
    }
}

/// macOS ignores winit's window icon; use the same crescent for the Dock.
/// A bundled Nightcap.app keeps the icon from its bundle instead.
pub fn install_app_icon() {
    #[cfg(target_os = "macos")]
    if let Some(mtm) = objc2::MainThreadMarker::new()
        && !in_app_bundle()
    {
        use image::ImageEncoder as _;
        use objc2::AnyThread;
        use objc2_app_kit::{NSApplication, NSImage};
        use objc2_foundation::NSData;
        let icon = app_icon();
        let mut png = Vec::new();
        if image::codecs::png::PngEncoder::new(&mut png)
            .write_image(
                &icon.rgba,
                icon.width,
                icon.height,
                image::ExtendedColorType::Rgba8,
            )
            .is_ok()
            && let Some(image) = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(&png))
        {
            // SAFETY: live AppKit objects, on the main thread; NSApplication retains the image.
            unsafe {
                NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Engine, TimerState};
    use crate::platform::{Backends, fallback};
    use crate::preferences::{Capabilities, FakeClock, Heard};
    use crate::settings::Settings;

    fn minutes(value: u64) -> Duration {
        Duration::from_secs(value * 60)
    }

    /// An app without a tray or update checks, on `engine`, whose preferences start
    /// from `settings` saved in `dir` and publish to `engine` as the app's do.
    fn app(engine: EngineHandle, settings: Settings, dir: &tempfile::TempDir) -> NightcapApp {
        observed_app(engine, settings, dir).0
    }

    /// Like `app`, with a record of what its preferences published and the clock
    /// they ask to be woken by.
    fn observed_app(
        engine: EngineHandle,
        settings: Settings,
        dir: &tempfile::TempDir,
    ) -> (NightcapApp, Heard, FakeClock) {
        assert!(!settings.check_for_updates, "tests never reach the network");
        let path = settings_path(dir);
        settings.save_to(&path).unwrap();
        let clock = FakeClock::new();
        let mut preferences = Preferences::load(Ok(path), Capabilities { hibernate: false })
            .with_clock(Box::new(clock.clone()));
        let heard = Heard::default();
        preferences.subscribe(engine.clone());
        preferences.subscribe(heard.clone());
        let starts = engine.starts();
        let updates = UpdateChecker::spawn(false, Arc::new(|| {}));
        let app = NightcapApp::new(engine, starts, preferences, None, updates);
        (app, heard, clock)
    }

    /// Timer time that tests move by hand. Wall time is real, so a jump never looks
    /// like the computer waking.
    #[derive(Clone, Default)]
    struct ManualClock(Arc<std::sync::Mutex<Duration>>);

    impl crate::engine::Clock for ManualClock {
        fn now(&self) -> crate::engine::ClockReading {
            crate::engine::ClockReading {
                monotonic: *self.0.lock().unwrap(),
                wall: std::time::SystemTime::now(),
            }
        }
    }

    /// A 60-minute timer 10 minutes in, with Dim screen off but set to fade to 10%
    /// over the first 15 minutes: turning it on now dims a brightness of 80% two
    /// thirds of the way, to 33.3%.
    struct MidFade {
        app: NightcapApp,
        engine: EngineHandle,
        brightness: fallback::MockBrightness,
        heard: Heard,
        _dir: tempfile::TempDir,
    }

    impl MidFade {
        fn new() -> Self {
            let brightness = fallback::MockBrightness::new(0.8);
            let backends = Backends {
                brightness: Some(Box::new(brightness.clone())),
                volume: None,
                power: Box::new(fallback::MockPower::default()),
                hibernate_supported: false,
            };
            let mut settings = quiet_settings();
            settings.dim = crate::settings::FadeSettings {
                enabled: false,
                start_before_min: 60,
                over_min: 15,
                target_percent: 10,
            };
            assert!(settings.restore_on_cancel_or_wake);
            let clock = ManualClock::default();
            let engine = Engine::spawn_with_clock(
                settings.clone(),
                backends,
                clock.clone(),
                Box::new(|| {}),
            )
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let (app, heard, _) = observed_app(engine.clone(), settings, &dir);
            engine.request(TimerRequest::Start(minutes(60)));
            let deadline = Instant::now() + Duration::from_secs(5);
            while engine.snapshot().state != TimerState::Running {
                assert!(Instant::now() < deadline, "the timer never started");
                std::thread::sleep(Duration::from_millis(5));
            }
            *clock.0.lock().unwrap() += minutes(10);
            Self {
                app,
                engine,
                brightness,
                heard,
                _dir: dir,
            }
        }

        /// Stops the engine, once it has handled everything sent, and returns the
        /// brightness state.
        fn stop(&self) -> fallback::MockLevelState {
            self.engine.shutdown();
            std::mem::take(&mut *self.brightness.state.lock().unwrap())
        }
    }

    fn settings_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
        dir.path().join("settings.json")
    }

    fn quiet_settings() -> Settings {
        Settings {
            check_for_updates: false,
            ..Settings::default()
        }
    }

    #[test]
    fn a_start_in_the_frame_that_turns_off_dimming_never_reads_the_brightness() {
        let brightness = fallback::MockBrightness::new(0.8);
        let backends = Backends {
            brightness: Some(Box::new(brightness.clone())),
            volume: None,
            power: Box::new(fallback::MockPower::default()),
            hibernate_supported: false,
        };
        let settings = quiet_settings();
        assert!(settings.dim.enabled);
        let engine = Engine::spawn(settings.clone(), backends, Box::new(|| {})).unwrap();
        let starts = engine.starts();
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(engine.clone(), settings, &dir);
        // One frame turns Dim screen off and clicks Start. A one-minute timer is
        // inside the dim lead time, so its fade would capture the brightness at once.
        app.finish_frame(Some(TimerRequest::Start(minutes(1))), |app| {
            app.preferences
                .edit_held(|settings| settings.dim.enabled = false);
        });
        engine.shutdown();
        assert_eq!(starts.try_iter().count(), 1, "the timer started");
        assert_eq!(brightness.state.lock().unwrap().get_calls, 0);
    }

    #[test]
    fn a_cancel_in_the_frame_that_turns_off_restoring_still_restores() {
        let brightness = fallback::MockBrightness::new(0.8);
        let backends = Backends {
            brightness: Some(Box::new(brightness.clone())),
            volume: None,
            power: Box::new(fallback::MockPower::default()),
            hibernate_supported: false,
        };
        let settings = quiet_settings();
        assert!(settings.dim.enabled && settings.restore_on_cancel_or_wake);
        let engine = Engine::spawn(settings.clone(), backends, Box::new(|| {})).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(engine.clone(), settings, &dir);
        // A one-minute timer is inside the dim lead time: its fade captures the
        // brightness at once.
        engine.request(TimerRequest::Start(minutes(1)));
        let deadline = Instant::now() + Duration::from_secs(5);
        while brightness.state.lock().unwrap().get_calls == 0 {
            assert!(Instant::now() < deadline, "the fade never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        // One frame clicks Cancel, whose notice says the brightness was restored,
        // and turns off "restore on cancel or wake" in Settings.
        app.finish_frame(Some(TimerRequest::Cancel), |app| {
            app.preferences
                .edit_held(|settings| settings.restore_on_cancel_or_wake = false);
        });
        engine.shutdown();
        assert_eq!(brightness.state.lock().unwrap().restore_calls, [0.8]);
    }

    #[test]
    fn edits_in_both_windows_reach_a_running_fade_as_one_change() {
        let mut fade = MidFade::new();
        // One frame turns Dim screen on in the main window and raises its target
        // to 80% in Settings. Sent separately, the first would dim to 33.3%, and a
        // fade never brightens back.
        fade.app
            .preferences
            .edit_held(|settings| settings.dim.enabled = true);
        fade.app.finish_frame(None, |app| {
            app.preferences
                .edit_held(|settings| settings.dim.target_percent = 80);
        });
        let heard = fade.heard.take();
        assert_eq!(heard.len(), 1, "one change");
        assert!(heard[0].dim.enabled && heard[0].dim.target_percent == 80);
        let brightness = fade.stop();
        assert!(brightness.get_calls > 0, "the fade read the brightness");
        assert!(
            brightness.set_calls.iter().all(|&level| level > 0.799),
            "dimmed below the 80% target: {:?}",
            brightness.set_calls
        );
    }

    #[test]
    fn a_main_window_edit_reaches_the_engine_before_its_cancel() {
        let mut fade = MidFade::new();
        // One frame turns Dim screen on in the main window and clicks Cancel, and
        // turns off "restore on cancel or wake" in Settings. The engine gets the
        // main window's settings, then Cancel, then the Settings window's.
        fade.app
            .preferences
            .edit_held(|settings| settings.dim.enabled = true);
        fade.app.finish_frame(Some(TimerRequest::Cancel), |app| {
            app.preferences
                .edit_held(|settings| settings.restore_on_cancel_or_wake = false);
        });
        let heard = fade.heard.take();
        assert_eq!(heard.len(), 2);
        assert!(heard[0].dim.enabled && heard[0].restore_on_cancel_or_wake);
        assert!(heard[1].dim.enabled && !heard[1].restore_on_cancel_or_wake);
        let brightness = fade.stop();
        // Dimmed by the main window's settings before the Cancel restored it.
        assert!(
            brightness
                .set_calls
                .iter()
                .any(|&level| (level - 0.8 / 3.0 - 0.1 * 2.0 / 3.0).abs() < 0.001),
            "{:?}",
            brightness.set_calls
        );
        assert_eq!(brightness.restore_calls, [0.8]);
    }

    #[test]
    fn a_main_window_edit_with_start_is_published_once_before_the_start() {
        let brightness = fallback::MockBrightness::new(0.8);
        let backends = Backends {
            brightness: Some(Box::new(brightness.clone())),
            volume: None,
            power: Box::new(fallback::MockPower::default()),
            hibernate_supported: false,
        };
        let settings = quiet_settings();
        assert!(settings.dim.enabled && settings.volume.enabled);
        let engine = Engine::spawn(settings.clone(), backends, Box::new(|| {})).unwrap();
        let starts = engine.starts();
        let dir = tempfile::tempdir().unwrap();
        let (mut app, heard, _) = observed_app(engine.clone(), settings, &dir);
        // The main window turns Dim screen off and clicks Start; Settings turns
        // volume off in the same frame. A one-minute timer is inside the dim lead
        // time, so a fade started before the settings would read the brightness.
        app.preferences
            .edit_held(|settings| settings.dim.enabled = false);
        app.finish_frame(Some(TimerRequest::Start(minutes(1))), |app| {
            app.preferences
                .edit_held(|settings| settings.volume.enabled = false);
        });
        engine.shutdown();
        assert_eq!(starts.try_iter().count(), 1, "the timer started");
        assert_eq!(brightness.state.lock().unwrap().get_calls, 0);
        let heard = heard.take();
        assert_eq!(heard.len(), 1, "one change");
        assert!(!heard[0].dim.enabled && !heard[0].volume.enabled);
    }

    #[test]
    fn a_timer_started_just_before_quit_sets_the_next_launch_length() {
        // From the window (through its frame) or the tray (straight to the engine),
        // then Quit before another UI pass reads the start.
        for from_window in [true, false] {
            let engine =
                Engine::spawn(quiet_settings(), fallback::backends(), Box::new(|| {})).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let (mut app, heard, clock) = observed_app(engine.clone(), quiet_settings(), &dir);
            assert_ne!(app.preferences.settings().last_duration_min, 90);
            let start = TimerRequest::Start(minutes(90));
            if from_window {
                app.finish_frame(Some(start), |_| {});
            } else {
                engine.request(start);
            }
            app.stop();
            assert_eq!(app.preferences.settings().last_duration_min, 90);
            // The stopped engine hears nothing, and teardown asks for no repaint.
            assert!(heard.take().is_empty(), "published on exit");
            assert!(clock.wakes().is_empty(), "asked for a wake on exit");
            let saved = Settings::load_from(&settings_path(&dir));
            assert_eq!(
                saved.last_duration_min, 90,
                "saved, from_window={from_window}"
            );
        }
        // Nothing started, nothing to save.
        let engine =
            Engine::spawn(quiet_settings(), fallback::backends(), Box::new(|| {})).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(engine, quiet_settings(), &dir);
        std::fs::remove_file(settings_path(&dir)).unwrap();
        app.stop();
        assert!(!settings_path(&dir).exists(), "nothing was pending");
    }

    #[test]
    fn a_tray_timer_sets_the_length_but_extending_it_does_not() {
        use TimerRequest::*;
        let engine =
            Engine::spawn(Settings::default(), fallback::backends(), Box::new(|| {})).unwrap();
        let starts = engine.starts();
        let dir = tempfile::tempdir().unwrap();
        let mut preferences = Preferences::load(
            Ok(dir.path().join("settings.json")),
            Capabilities { hibernate: false },
        )
        .with_clock(Box::new(FakeClock::new()));
        let heard = Heard::default();
        preferences.subscribe(heard.clone());
        let (mut duration, mut custom) = (45, false);
        let mut follow =
            |started| follow_start(started, &mut preferences, &mut duration, &mut custom);
        // The tray (or the window) starts a timer, then extends it. Only the start counts.
        for request in [Start(minutes(30)), Extend, Pause] {
            engine.request(request);
        }
        let started = starts.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(started.length, minutes(30));
        follow(started);
        assert_eq!(heard.take().len(), 1, "a new length is published and saved");
        engine.request(Cancel);
        // The same length again changes nothing to save.
        engine.request(Start(minutes(30)));
        let started = starts.recv_timeout(Duration::from_secs(5)).unwrap();
        follow(started);
        assert!(heard.take().is_empty());
        assert_eq!(
            starts.try_recv(),
            Err(mpsc::TryRecvError::Empty),
            "extended, not started"
        );
        drop(follow);
        assert_eq!(
            (preferences.settings().last_duration_min, duration, custom),
            (30, 30, false)
        );
        // A length outside the presets selects Custom, bounded like the picker.
        for (length, expected) in [(50, 50), (900, 720)] {
            let started = TimerStarted {
                length: minutes(length),
            };
            follow_start(started, &mut preferences, &mut duration, &mut custom);
            assert_eq!(heard.take().len(), 1);
            assert_eq!(
                (preferences.settings().last_duration_min, duration, custom),
                (expected, expected, true)
            );
        }
    }

    #[test]
    fn rebuilt_window_builders_send_no_repeated_icon_commands() {
        let mut current = window_builder("Settings");
        for _ in 0..3 {
            let (commands, recreate) = current.patch(window_builder("Settings"));
            assert!(commands.is_empty(), "{commands:?}");
            assert!(!recreate);
        }
    }
}
