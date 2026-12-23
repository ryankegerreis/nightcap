//! Hiding on Linux releases the eframe windows, then runs the same logic without a
//! window until asked to reopen. winit cannot hide a Wayland toplevel at all, and
//! eframe keeps drawing a hidden X11 window and holding its graphics device, by far
//! most of the app's processor time and memory. Keep pumping winit so it can retire
//! the surfaces and deliver wakeups.
use std::time::Instant;

use eframe::{App, UserEvent, egui};
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    platform::run_on_demand::EventLoopExtRunOnDemand as _,
    window::WindowId,
};

use super::{APP_ID, NightcapApp, RootWaker, setup_window};

pub(super) fn run(
    options: eframe::NativeOptions,
    create: impl FnOnce(RootWaker) -> anyhow::Result<NightcapApp>,
) -> eframe::Result {
    let mut events = EventLoop::<UserEvent>::with_user_event().build()?;
    let waker = RootWaker::detached();
    let mut app =
        create(waker.clone()).map_err(|error| eframe::Error::AppCreation(error.into()))?;
    let mut placement = Placement::default();
    let result = loop {
        let mut options = options.clone();
        options.viewport = placement.apply(options.viewport);
        let mut window = eframe::create_native(
            APP_ID,
            options,
            Box::new(|cc| {
                setup_window(cc);
                placement.zoom_like_before(&cc.egui_ctx);
                waker.attach(&cc.egui_ctx);
                Ok(Box::new(Window {
                    app: &mut app,
                    placement: &mut placement,
                }))
            }),
            &events,
        );
        let result = events.run_app_on_demand(&mut window);
        drop(window);
        if let Err(error) = result {
            break Err(error.into());
        }
        if app.controller.quitting() {
            break Ok(());
        }
        // eframe logs renderer errors but doesn't expose its internal
        // result through ApplicationHandler. A visible root must not exit.
        if app.controller.root_visible() {
            break Err(eframe::Error::AppCreation(
                "Nightcap's window stopped unexpectedly".into(),
            ));
        }
        release_freed_memory();
        let mut tray = Background::new(&mut app, waker.context());
        if let Err(error) = events.run_app_on_demand(&mut tray) {
            break Err(error.into());
        }
        if app.controller.quitting() || !app.controller.root_visible() {
            break Ok(());
        }
    };
    app.stop();
    result
}

/// Hands the closed window's memory back to the system. glibc otherwise keeps it, and
/// what it keeps grows by several megabytes each time the window reopens.
fn release_freed_memory() {
    #[cfg(target_env = "gnu")]
    // SAFETY: malloc_trim has no preconditions and may run beside other threads.
    unsafe {
        libc::malloc_trim(0);
    }
}

impl RootWaker {
    fn detached() -> Self {
        Self {
            ctx: Default::default(),
            last_pass: Default::default(),
        }
    }

    fn attach(&self, ctx: &egui::Context) {
        *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = ctx.clone();
    }
}

/// Where the main window was, so that reopening it looks like showing it again.
/// Unlike egui's, its units do not change with the zoom, as a new window opens at 100%.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Placement {
    size: Option<egui::Vec2>,
    /// The outer corner. A Wayland client is never told.
    position: Option<egui::Pos2>,
    maximized: bool,
    /// What the user zoomed to with Ctrl and plus or minus.
    zoom: f32,
}

impl Default for Placement {
    fn default() -> Self {
        Self {
            size: None,
            position: None,
            maximized: false,
            zoom: 1.0,
        }
    }
}

impl Placement {
    fn note(&mut self, ctx: &egui::Context) {
        let (size, position, maximized) = ctx.input(|input| {
            let viewport = input.viewport();
            (
                input.viewport_rect().size(),
                viewport.outer_rect.map(|rect| rect.min),
                viewport.maximized.unwrap_or(false),
            )
        });
        self.maximized = maximized;
        self.zoom = ctx.zoom_factor();
        // Un-maximizing goes back to the last ordinary place.
        if !maximized && size.is_finite() && size.min_elem() >= 1.0 {
            self.size = Some(size * self.zoom);
            self.position = position.map(|corner| corner * self.zoom);
        }
    }

    /// Restores the zoom in a context that has not run a pass yet. `set_zoom_factor`
    /// would lay out the first frame for egui's huge default screen.
    fn zoom_like_before(&self, ctx: &egui::Context) {
        ctx.options_mut(|options| options.zoom_factor = self.zoom);
    }

    fn apply(&self, mut window: egui::ViewportBuilder) -> egui::ViewportBuilder {
        if let Some(size) = self.size {
            window = window.with_inner_size(size);
        }
        if let Some(position) = self.position {
            window = window.with_position(position);
        }
        if self.maximized {
            window = window.with_maximized(true);
        }
        window
    }
}

// eframe calls on_exit for each window. Only the outer loop stops the app.
struct Window<'a> {
    app: &'a mut NightcapApp,
    placement: &'a mut Placement,
}

impl App for Window<'_> {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.app.logic(ctx, frame);
        // Let a native close retire the surface. Ctrl+W needs an explicit
        // Close. A simultaneous launch can still win before this pass ends.
        if !self.app.controller.quitting() {
            let requested = ctx.input(|input| input.viewport().close_requested());
            match (requested, self.app.controller.root_visible()) {
                (false, false) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                (true, true) => ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose),
                _ => {}
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.placement.note(ui.ctx());
        self.app.ui(ui, frame);
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        self.app.clear_color(visuals)
    }
}

struct Background<'a> {
    app: &'a mut NightcapApp,
    ctx: egui::Context,
}

impl<'a> Background<'a> {
    fn new(app: &'a mut NightcapApp, ctx: egui::Context) -> Self {
        // Logic-only passes retain the last frame's key events. A repeated
        // Ctrl+W must not close the window again on the next tray Open.
        ctx.input_mut(|input| input.events.clear());
        Self { app, ctx }
    }

    fn run_pass_and_check_exit(&mut self) -> bool {
        // The context still delivers repaint requests to this event loop.
        // There are no native windows to receive its viewport commands.
        let _ = self.ctx.run_logic(&egui::RawInput::default(), |ctx| {
            self.app.run_logic(ctx, None)
        });
        self.app.controller.root_visible() || self.app.controller.quitting()
    }
}

fn schedule(current: ControlFlow, when: Instant) -> ControlFlow {
    match current {
        ControlFlow::Poll => current,
        ControlFlow::WaitUntil(earlier) if earlier <= when => current,
        _ => ControlFlow::WaitUntil(when),
    }
}

impl ApplicationHandler<UserEvent> for Background<'_> {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        events.set_control_flow(ControlFlow::Poll);
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}

    fn user_event(&mut self, events: &ActiveEventLoop, event: UserEvent) {
        if let UserEvent::RequestRepaint {
            when,
            viewport_id: egui::ViewportId::ROOT,
            ..
        } = event
        {
            events.set_control_flow(schedule(events.control_flow(), when));
        }
    }

    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        match events.control_flow() {
            ControlFlow::Wait => return,
            ControlFlow::WaitUntil(when) if when > Instant::now() => return,
            _ => {}
        }
        events.set_control_flow(ControlFlow::Wait);
        if self.run_pass_and_check_exit() {
            events.exit();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controls::{TimerControls, TimerRequest};
    use crate::engine::TimerState;
    use std::{sync::mpsc, time::Duration};

    fn window<'a>(app: &'a mut NightcapApp, placement: &'a mut Placement) -> Window<'a> {
        Window { app, placement }
    }

    #[test]
    fn a_reopened_window_returns_to_its_size_and_place() {
        let first = egui::ViewportBuilder::default().with_inner_size([340.0, 560.0]);
        let mut placement = Placement::default();
        assert_eq!(placement.apply(first.clone()), first);

        let pass = |placement: &mut Placement, corner: Option<egui::Pos2>, maximized| {
            let size = egui::vec2(400.0, 600.0);
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            };
            let root = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
            root.outer_rect = corner.map(|corner| egui::Rect::from_min_size(corner, size));
            root.maximized = Some(maximized);
            let mut output = egui::Context::default().run_ui(input, |ui| placement.note(ui.ctx()));
            output.textures_delta.clear();
        };
        let corner = egui::pos2(30.0, 40.0);
        pass(&mut placement, Some(corner), false);
        let reopened = placement.apply(first.clone());
        assert_eq!(reopened.inner_size, Some(egui::vec2(400.0, 600.0)));
        assert_eq!(reopened.position, Some(corner));
        assert_eq!(reopened.maximized, None);

        // The place to un-maximize to is kept.
        pass(&mut placement, Some(egui::Pos2::ZERO), true);
        let reopened = placement.apply(first.clone());
        assert_eq!(reopened.position, Some(corner));
        assert_eq!(reopened.maximized, Some(true));

        // Zoomed to 200%, the same window measures half as many egui points.
        let ctx = egui::Context::default();
        placement.zoom = 2.0;
        placement.zoom_like_before(&ctx);
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(200.0, 300.0),
            )),
            ..Default::default()
        };
        let root = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
        root.outer_rect = Some(egui::Rect::from_min_size(
            corner / 2.0,
            egui::vec2(200.0, 300.0),
        ));
        let mut output = ctx.run_ui(input, |ui| placement.note(ui.ctx()));
        output.textures_delta.clear();
        let reopened = placement.apply(first.clone());
        assert_eq!(reopened.inner_size, Some(egui::vec2(400.0, 600.0)));
        assert_eq!(reopened.position, Some(corner));
        assert_eq!(placement.zoom, 2.0);

        // Wayland reports no position.
        pass(&mut placement, None, false);
        assert_eq!(placement.apply(first).position, None);
    }

    #[test]
    fn workers_follow_the_recreated_window() {
        let waker = RootWaker::detached();
        let worker = waker.clone();
        let first = egui::Context::default();
        waker.attach(&first);
        assert!(worker.context() == first);
        let reopened = egui::Context::default();
        waker.attach(&reopened);
        assert!(worker.context() == reopened);
    }

    #[test]
    fn background_repaints_keep_the_earliest_wakeup() {
        use ControlFlow::*;
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        assert_eq!(schedule(Wait, later), WaitUntil(later));
        assert_eq!(schedule(WaitUntil(later), now), WaitUntil(now));
        assert_eq!(schedule(WaitUntil(now), later), WaitUntil(now));
        assert_eq!(schedule(Poll, later), Poll);
    }

    #[test]
    fn ctrl_w_requests_close_and_key_repeats_do_not_survive_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _, _) = super::super::tests::launched_app(&dir);
        let ctx = egui::Context::default();
        let press = |repeat| {
            ctx.input_mut(|input| {
                input.events.push(egui::Event::Key {
                    key: egui::Key::W,
                    physical_key: None,
                    pressed: true,
                    repeat,
                    modifiers: egui::Modifiers::COMMAND,
                })
            })
        };
        press(false);
        let output = ctx.run_logic(&egui::RawInput::default(), |ctx| {
            window(&mut app, &mut Placement::default())
                .logic(ctx, &mut eframe::Frame::_new_kittest());
        });
        assert!(
            output.viewport_commands[&egui::ViewportId::ROOT]
                .contains(&egui::ViewportCommand::Close)
        );
        press(true);
        let mut background = Background::new(&mut app, ctx.clone());
        assert!(!background.run_pass_and_check_exit());
        assert!(!ctx.input(|input| input.key_pressed(egui::Key::W)));
        app.stop();
    }

    #[test]
    fn native_close_releases_the_window_and_a_launch_reopens_the_same_timer() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, engine, launches) = super::super::tests::launched_app(&dir);
        engine.request(TimerRequest::Start(Duration::from_secs(900)));
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .events
            .push(egui::ViewportEvent::Close);
        let output = ctx.run_logic(&input, |ctx| {
            window(&mut app, &mut Placement::default())
                .logic(ctx, &mut eframe::Frame::_new_kittest());
        });
        assert!(!app.controller.root_visible());
        assert!(!app.controller.quitting());
        assert!(
            !output
                .viewport_commands
                .values()
                .flatten()
                .any(|cmd| matches!(
                    cmd,
                    egui::ViewportCommand::CancelClose | egui::ViewportCommand::Visible(false)
                ))
        );

        let (reply, answer) = mpsc::channel();
        let deadline = Instant::now() + Duration::from_secs(5);
        launches.send((reply, deadline)).unwrap();
        assert!(Background::new(&mut app, ctx).run_pass_and_check_exit());
        assert_eq!(answer.try_recv(), Ok(true));
        assert!(app.controller.root_visible());
        while engine.snapshot().state != TimerState::Running {
            assert!(Instant::now() < deadline, "timer stopped on close");
            std::thread::sleep(Duration::from_millis(5));
        }
        app.stop();
    }

    #[test]
    fn a_launch_in_the_close_pass_keeps_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _, launches) = super::super::tests::launched_app(&dir);
        let (reply, answer) = mpsc::channel();
        launches
            .send((reply, Instant::now() + Duration::from_secs(5)))
            .unwrap();
        let mut input = egui::RawInput::default();
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .events
            .push(egui::ViewportEvent::Close);
        let output = egui::Context::default().run_logic(&input, |ctx| {
            window(&mut app, &mut Placement::default())
                .logic(ctx, &mut eframe::Frame::_new_kittest());
        });
        assert_eq!(answer.try_recv(), Ok(true));
        assert!(app.controller.root_visible());
        assert!(
            output.viewport_commands[&egui::ViewportId::ROOT]
                .contains(&egui::ViewportCommand::CancelClose)
        );
        app.stop();
    }
}
