//! The overlay as a native, unmanaged window on composited X11 desktops, with a
//! verified empty input region, independent of egui's renderer. It has its own X
//! connection, driven by a [`Session`]'s thread.

use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use eframe::egui;
use rustix::event::PollFlags;
use x11rb::{
    connection::Connection,
    protocol::{
        randr::{ConnectionExt as _, MonitorInfo, NotifyMask},
        render::{ConnectionExt as _, PictType},
        shape::{ConnectionExt as _, SK, SO},
        xfixes::{ConnectionExt as _, SelectionEventMask},
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ColormapAlloc,
            ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, PropMode, Rectangle,
            StackMode, Visualid, Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use super::{
    Cadence, OverlaySurface,
    session::{AppWaker, Link, Session, Target},
};

/// How often a showing overlay goes back above windows opened since.
const RESTACK: Duration = Duration::from_millis(250);

/// Dims the monitor under the main window, or under the place it last was while it
/// is closed to the tray. Opens a fresh session after a failure.
#[derive(Default)]
pub(crate) struct X11Surface {
    app: AppWaker,
    /// The middle of the main window, in root window pixels.
    center: Option<(i32, i32)>,
    session: Option<Session>,
}

impl OverlaySurface for X11Surface {
    fn cadence(&self) -> Cadence {
        Cadence::BACKOFF
    }

    fn follow(&mut self, ctx: &egui::Context, _root: &eframe::Frame) -> bool {
        self.app.follow(ctx);
        let window = ctx.input(|input| input.viewport().inner_rect);
        if let Some(window) = window {
            let center = window.center() * ctx.pixels_per_point();
            self.center = Some((center.x as i32, center.y as i32));
        }
        false
    }

    fn apply(&mut self, alpha: f32) -> Result<bool> {
        let target = Target {
            alpha,
            center: self.center,
        };
        let result = match &self.session {
            Some(session) => session.apply(target),
            None => open(&self.app, target).map(|(session, available)| {
                self.session = Some(session);
                available
            }),
        };
        if result.is_err() {
            self.session = None;
        }
        result.context("X11 dimming overlay unavailable")
    }
}

/// Connects, shows `target` and starts the thread that follows later ones. This is
/// the only time the app waits on the X server. Returns whether the overlay can dim.
fn open(app: &AppWaker, target: Target) -> Result<(Session, bool)> {
    let mut layer = Layer::new()?;
    let available = layer.apply(target)?;
    let session = Session::spawn(
        "nightcap-x11-overlay",
        app,
        target,
        available,
        move |link| layer.drive(link, target),
    )?;
    Ok((session, available))
}

struct Layer {
    connection: RustConnection,
    root: Window,
    compositor: Atom,
    window: Window,
    alpha_shift: u16,
    alpha_mask: u16,
    visible: bool,
    pixel: u32,
    bounds: Option<Rectangle>,
}

impl Layer {
    /// An unmapped overlay on the display's default screen, where winit opens windows.
    fn new() -> Result<Self> {
        let (connection, screen) = x11rb::connect(None).context("opening X11 display")?;
        let root = connection.setup().roots[screen].root;
        let shape = connection.shape_query_version()?.reply()?;
        ensure!(
            (shape.major_version, shape.minor_version) >= (1, 1),
            "X11 input shaping is unavailable"
        );
        let randr = connection.randr_query_version(1, 5)?.reply()?;
        ensure!(
            (randr.major_version, randr.minor_version) >= (1, 5),
            "X11 monitor geometry is unavailable"
        );
        // Compositing itself needs XFixes, so a desktop without it cannot dim anyway.
        connection
            .xfixes_query_version(2, 0)?
            .reply()
            .context("X11 compositor changes are unavailable")?;
        let compositor = connection
            .intern_atom(false, format!("_NET_WM_CM_S{screen}").as_bytes())?
            .reply()?
            .atom;
        // Hear about compositors that start or stop, and monitors that change.
        connection
            .xfixes_select_selection_input(
                root,
                compositor,
                SelectionEventMask::SET_SELECTION_OWNER
                    | SelectionEventMask::SELECTION_WINDOW_DESTROY
                    | SelectionEventMask::SELECTION_CLIENT_CLOSE,
            )?
            .check()?;
        connection
            .randr_select_input(
                root,
                NotifyMask::SCREEN_CHANGE | NotifyMask::CRTC_CHANGE | NotifyMask::OUTPUT_CHANGE,
            )?
            .check()?;
        let (visual, alpha_shift, alpha_mask) = alpha_visual(&connection, screen)?;
        let colormap = connection.generate_id()?;
        connection
            .create_colormap(ColormapAlloc::NONE, colormap, root, visual)?
            .check()?;
        let window = connection.generate_id()?;
        connection
            .create_window(
                32,
                window,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &CreateWindowAux::new()
                    .colormap(colormap)
                    .border_pixel(0)
                    .background_pixel(0)
                    .override_redirect(1),
            )?
            .check()?;
        connection
            .change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                b"Nightcap Dimming Overlay",
            )?
            .check()?;
        // Apply and verify the input shape before any request can map the window.
        connection
            .shape_rectangles(
                SO::SET,
                SK::INPUT,
                ClipOrdering::UNSORTED,
                window,
                0,
                0,
                &[],
            )?
            .check()?;
        ensure!(
            connection
                .shape_get_rectangles(window, SK::INPUT)?
                .reply()?
                .rectangles
                .is_empty(),
            "X11 did not accept an empty overlay input region"
        );
        Ok(Self {
            connection,
            root,
            compositor,
            window,
            alpha_shift,
            alpha_mask,
            visible: false,
            pixel: 0,
            bounds: None,
        })
    }

    /// The session's thread: shows each target after `shown`, and checks the desktop
    /// again when the X server reports a change to it. Sleeps otherwise, except to stay
    /// on top.
    fn drive(&mut self, link: &Link, mut shown: Target) -> Result<()> {
        while let Some((target, _)) = link.target() {
            let mut stale = shown != target;
            // Replies read events into the connection's own queue, so empty it
            // before waiting on the socket.
            while self
                .connection
                .poll_for_event()
                .context("reading X11 events")?
                .is_some()
            {
                stale = true;
            }
            if stale {
                link.report(self.apply(target)?);
                shown = target;
                continue;
            }
            let timeout = self.visible.then_some(RESTACK);
            let socket = self.connection.stream();
            let woken = link.wait(socket, PollFlags::IN, timeout)?;
            if self.visible && woken.timed_out {
                self.raise()?;
            }
        }
        Ok(())
    }

    /// Dims to `target`. Returns whether the desktop lets the overlay dim.
    fn apply(&mut self, target: Target) -> Result<bool> {
        let composited = self
            .connection
            .get_selection_owner(self.compositor)?
            .reply()?
            .owner
            != x11rb::NONE;
        if !composited || target.alpha == 0.0 {
            self.hide()?;
            return Ok(composited);
        }
        let monitors = self
            .connection
            .randr_get_monitors(self.root, true)?
            .reply()?
            .monitors;
        let bounds = monitor_at(&monitors, target.center);
        self.apply_to_monitor(bounds, target.alpha)
    }

    fn hide(&mut self) -> Result<()> {
        if self.visible {
            self.connection.unmap_window(self.window)?.check()?;
            self.visible = false;
        }
        Ok(())
    }

    fn apply_to_monitor(&mut self, bounds: Option<Rectangle>, alpha: f32) -> Result<bool> {
        let Some(bounds) = bounds else {
            self.hide()?;
            return Ok(false);
        };
        if self.bounds.is_none_or(|previous| {
            (previous.x, previous.y, previous.width, previous.height)
                != (bounds.x, bounds.y, bounds.width, bounds.height)
        }) {
            self.connection
                .configure_window(
                    self.window,
                    &ConfigureWindowAux::new()
                        .x(i32::from(bounds.x))
                        .y(i32::from(bounds.y))
                        .width(u32::from(bounds.width))
                        .height(u32::from(bounds.height)),
                )?
                .check()?;
            self.bounds = Some(bounds);
        }
        let pixel = ((alpha * f32::from(self.alpha_mask)).round() as u32) << self.alpha_shift;
        if pixel != self.pixel {
            self.connection
                .change_window_attributes(
                    self.window,
                    &ChangeWindowAttributesAux::new().background_pixel(pixel),
                )?
                .check()?;
            self.connection
                .clear_area(false, self.window, 0, 0, 0, 0)?
                .check()?;
            self.pixel = pixel;
        }
        if !self.visible {
            self.connection.map_window(self.window)?.check()?;
            self.visible = true;
        }
        self.raise()?;
        Ok(true)
    }

    /// Puts the overlay above every other window. Does nothing when it already is.
    fn raise(&self) -> Result<()> {
        self.connection
            .configure_window(
                self.window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )?
            .check()?;
        Ok(())
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        if let Ok(cookie) = self.connection.destroy_window(self.window) {
            let _ = cookie.check();
        }
    }
}

fn alpha_visual(connection: &RustConnection, screen: usize) -> Result<(Visualid, u16, u16)> {
    let reply = connection.render_query_pict_formats()?.reply()?;
    let picture = reply
        .screens
        .get(screen)
        .context("missing X Render screen")?;
    picture
        .depths
        .iter()
        .filter(|depth| depth.depth == 32)
        .flat_map(|depth| &depth.visuals)
        .find_map(|visual| {
            let format = reply.formats.iter().find(|format| {
                format.id == visual.format
                    && format.type_ == PictType::DIRECT
                    && format.direct.alpha_mask != 0
            })?;
            Some((
                visual.visual,
                format.direct.alpha_shift,
                format.direct.alpha_mask,
            ))
        })
        .context("no X11 visual supports alpha")
}

/// The monitor holding `center`, or the nearest one. Without a known place, the
/// primary monitor, or the first.
fn monitor_at(monitors: &[MonitorInfo], center: Option<(i32, i32)>) -> Option<Rectangle> {
    monitors
        .iter()
        .filter(|monitor| monitor.width > 0 && monitor.height > 0)
        .min_by_key(|monitor| {
            let distance = center.map_or(0, |(x, y)| {
                let left = i32::from(monitor.x);
                let top = i32::from(monitor.y);
                let dx = i64::from(x - x.clamp(left, left + i32::from(monitor.width) - 1));
                let dy = i64::from(y - y.clamp(top, top + i32::from(monitor.height) - 1));
                dx * dx + dy * dy
            });
            (distance, !monitor.primary)
        })
        .map(|monitor| Rectangle {
            x: monitor.x,
            y: monitor.y,
            width: monitor.width,
            height: monitor.height,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::{
        Event,
        xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, EventMask, ImageFormat, ImageOrder, MapState,
        },
        xtest::ConnectionExt as _,
    };

    #[test]
    fn overlay_uses_the_monitor_containing_the_anchor_or_the_nearest_one() {
        let monitors = [
            MonitorInfo {
                x: -100,
                width: 100,
                height: 100,
                ..Default::default()
            },
            MonitorInfo {
                width: 100,
                height: 100,
                primary: true,
                ..Default::default()
            },
        ];
        assert_eq!(monitor_at(&monitors, Some((-10, 20))).unwrap().x, -100);
        assert_eq!(monitor_at(&monitors, Some((-150, 20))).unwrap().x, -100);
        assert_eq!(monitor_at(&monitors, Some((200, 20))).unwrap().x, 0);
        let primary = monitor_at(&monitors, None).unwrap();
        assert_eq!(primary.x, 0, "an unknown place uses the primary monitor");
        assert!(monitor_at(&[], Some((0, 0))).is_none());
    }

    #[test]
    #[ignore = "requires an isolated X11 display and synthesizes clicks"]
    fn native_overlay_checks_input_alpha_and_cleanup() -> Result<()> {
        let composited = std::env::var("NIGHTCAP_X11_TEST_COMPOSITED")
            .context("set NIGHTCAP_X11_TEST_COMPOSITED to 0 or 1 on an isolated X11 display")?
            == "1";
        let (connection, screen) = x11rb::connect(None)?;
        let screen = &connection.setup().roots[screen];
        let target = |x| -> Result<Window> {
            let window = connection.generate_id()?;
            connection
                .create_window(
                    screen.root_depth,
                    window,
                    screen.root,
                    x,
                    50,
                    60,
                    60,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    screen.root_visual,
                    &CreateWindowAux::new()
                        .override_redirect(1)
                        .event_mask(EventMask::BUTTON_PRESS),
                )?
                .check()?;
            connection.map_window(window)?.check()?;
            Ok(window)
        };
        let first = target(50)?;
        let second = target(150)?;
        let at = |alpha| Target {
            alpha,
            center: Some((80, 80)),
        };
        let mut layer = Layer::new()?;
        let window = layer.window;
        assert_eq!(layer.apply(at(0.5))?, composited);
        let attributes = connection.get_window_attributes(window)?.reply()?;
        assert!(attributes.override_redirect);
        assert_eq!(connection.query_tree(window)?.reply()?.parent, screen.root);
        assert_eq!(
            attributes.map_state,
            if composited {
                MapState::VIEWABLE
            } else {
                MapState::UNMAPPED
            }
        );
        assert!(
            connection
                .shape_get_rectangles(window, SK::INPUT)?
                .reply()?
                .rectangles
                .is_empty()
        );

        if composited {
            let geometry = connection.get_geometry(window)?.reply()?;
            let children = connection.query_tree(screen.root)?.reply()?.children;
            let stack = |id| children.iter().position(|child| *child == id).unwrap();
            for (x, target) in [(70, first), (170, second)] {
                assert!(
                    (i32::from(geometry.x)..i32::from(geometry.x) + i32::from(geometry.width))
                        .contains(&x)
                );
                assert!(
                    (i32::from(geometry.y)..i32::from(geometry.y) + i32::from(geometry.height))
                        .contains(&70)
                );
                assert!(stack(window) > stack(target));
            }
            let image = connection
                .get_image(ImageFormat::Z_PIXMAP, window, 0, 0, 1, 1, u32::MAX)?
                .reply()?;
            let bytes = image.data[..4].try_into()?;
            let pixel = if connection.setup().image_byte_order == ImageOrder::LSB_FIRST {
                u32::from_le_bytes(bytes)
            } else {
                u32::from_be_bytes(bytes)
            };
            assert_eq!(pixel, layer.pixel);
            assert_ne!(pixel, 0);
        }
        for (x, window) in [(70, first), (170, second)] {
            connection
                .warp_pointer(x11rb::NONE, screen.root, 0, 0, 0, 0, x, 70)?
                .check()?;
            for event in [BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT] {
                connection
                    .xtest_fake_input(event, 1, 0, screen.root, 0, 0, 0)?
                    .check()?;
            }
            assert!(
                matches!(connection.poll_for_event()?, Some(Event::ButtonPress(click)) if click.event == window)
            );
        }
        if composited {
            // Simulate RandR temporarily returning no active monitors.
            assert!(!layer.apply_to_monitor(None, 0.5)?);
            assert_eq!(
                connection.get_window_attributes(window)?.reply()?.map_state,
                MapState::UNMAPPED
            );
            assert!(layer.apply(at(0.5))?);
            assert_eq!(
                connection.get_window_attributes(window)?.reply()?.map_state,
                MapState::VIEWABLE
            );
        }
        layer.apply(at(0.0))?;
        assert_eq!(
            connection.get_window_attributes(window)?.reply()?.map_state,
            MapState::UNMAPPED
        );
        drop(layer);
        assert!(connection.get_window_attributes(window)?.reply().is_err());

        // The thread that drives a session shows, raises, hides and cleans up too.
        let overlays = || -> Result<Vec<(usize, MapState)>> {
            let children = connection.query_tree(screen.root)?.reply()?.children;
            let mut found = Vec::new();
            for (position, child) in children.into_iter().enumerate() {
                let name = connection
                    .get_property(false, child, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 64)?
                    .reply();
                if name.is_ok_and(|name| name.value == b"Nightcap Dimming Overlay") {
                    let state = connection.get_window_attributes(child)?.reply()?.map_state;
                    found.push((position, state));
                }
            }
            Ok(found)
        };
        let wait_for = |what: &str, done: &dyn Fn() -> Result<bool>| -> Result<()> {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !done()? {
                ensure!(std::time::Instant::now() < deadline, "waiting for {what}");
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(())
        };
        let mut surface = X11Surface {
            center: Some((80, 80)),
            ..Default::default()
        };
        assert_eq!(surface.apply(0.0)?, composited);
        assert_eq!(surface.apply(0.5)?, composited);
        if composited {
            let shown = || Ok(overlays()?.iter().any(|(_, s)| *s == MapState::VIEWABLE));
            wait_for("the overlay to show", &shown)?;
            let later = target(250)?;
            wait_for("the overlay to cover a later window", &|| {
                let children = connection.query_tree(screen.root)?.reply()?.children;
                let later = children.iter().position(|child| *child == later);
                Ok(overlays()?.iter().any(|(at, _)| Some(*at) > later))
            })?;
            surface.apply(0.0)?;
            wait_for("the overlay to hide", &|| shown().map(|shown| !shown))?;
        }
        drop(surface);
        wait_for(
            "the overlay to be destroyed",
            &|| Ok(overlays()?.is_empty()),
        )?;
        Ok(())
    }
}
