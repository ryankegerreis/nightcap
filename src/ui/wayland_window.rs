//! winit cannot hide a Wayland toplevel. Release the eframe windows on
//! close, then run the same logic without a window until asked to reopen.
//! Keep pumping winit so it can retire the surfaces and deliver wakeups.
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
    app.windowless_tray = true;
    let result = loop {
        let mut window = eframe::create_native(
            APP_ID,
            options.clone(),
            Box::new(|cc| {
                setup_window(cc);
                waker.attach(&cc.egui_ctx);
                Ok(Box::new(Window(&mut app)))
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
                "Nightcap's Wayland window stopped unexpectedly".into(),
            ));
        }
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

// eframe calls on_exit for each window. Only the outer loop stops the app.
struct Window<'a>(&'a mut NightcapApp);

impl App for Window<'_> {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.0.logic(ctx, frame);
        // Let a native close retire the surface. Ctrl+W needs an explicit
        // Close. A simultaneous launch can still win before this pass ends.
        if !self.0.controller.quitting() {
            let requested = ctx.input(|input| input.viewport().close_requested());
            match (requested, self.0.controller.root_visible()) {
                (false, false) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                (true, true) => ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose),
                _ => {}
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.0.ui(ui, frame);
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        self.0.clear_color(visuals)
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
        app.windowless_tray = true;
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
            Window(&mut app).logic(ctx, &mut eframe::Frame::_new_kittest());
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
        app.windowless_tray = true;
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
            Window(&mut app).logic(ctx, &mut eframe::Frame::_new_kittest());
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
    fn a_launch_in_the_close_pass_keeps_the_wayland_window() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _, launches) = super::super::tests::launched_app(&dir);
        app.windowless_tray = true;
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
            Window(&mut app).logic(ctx, &mut eframe::Frame::_new_kittest());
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
