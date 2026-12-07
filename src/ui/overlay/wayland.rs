//! The overlay as wlr-layer-shell surfaces, for native Wayland roots on compositors
//! that offer the protocol (Hyprland, Sway, KDE and most wlroots desktops). GNOME
//! does not, so there the overlay is unavailable.
//!
//! A Wayland client cannot learn which output its window is on, so the overlay
//! covers every output and follows outputs as they come and go. It talks to the
//! compositor over its own connection, driven by a dedicated thread, so no egui pass
//! waits on the compositor once the connection is open.

use std::{
    collections::BTreeMap,
    os::fd::{AsFd as _, OwnedFd},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread::JoinHandle,
    time::Duration,
};

use anyhow::{Context as _, Result, ensure};
use rustix::{
    event::{EventfdFlags, PollFd, PollFlags},
    fs::MemfdFlags,
    io::Errno,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy as _, QueueHandle,
    backend::WaylandError,
    delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_compositor::WlCompositor,
        wl_output::WlOutput,
        wl_region::WlRegion,
        wl_registry::{self, WlRegistry},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::{
    single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1,
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use super::{Cadence, OverlaySurface};

/// The layer surfaces' namespace, for compositor rules such as Hyprland's `layerrule`.
pub(crate) const NAMESPACE: &str = "nightcap-overlay";

const COMPOSITOR: &str = "wl_compositor";
const LAYER_SHELL: &str = "zwlr_layer_shell_v1";
const VIEWPORTER: &str = "wp_viewporter";
const SINGLE_PIXEL: &str = "wp_single_pixel_buffer_manager_v1";
const SHM: &str = "wl_shm";
const OUTPUT: &str = "wl_output";

/// Opens a [`Session`] with the compositor on first use and again after a failure.
#[derive(Default)]
pub(crate) struct WaylandSurface {
    session: Option<Session>,
    /// The compositor lacks a protocol the overlay needs, which no retry can fix.
    unsupported: bool,
    /// The last attempt failed, so the failure has been logged.
    failing: bool,
}

impl OverlaySurface for WaylandSurface {
    /// Like X11: poll faster during a fade, including when the main window is
    /// hidden, and slower while an idle window is visible, so a lost session is
    /// noticed. Opening the connection backs off up to a minute.
    fn cadence(&self) -> Cadence {
        Cadence {
            retry_first: Cadence::RETRY_FIRST,
            retry_cap: Duration::from_secs(60),
            retry_on_every_pass: false,
            poll_while_dimming: Some(Duration::from_millis(250)),
            poll_while_visible: Some(Duration::from_secs(2)),
            wake_on_change: true,
        }
    }

    /// A compositor without layer shell never gains it, so stop trying.
    fn attached(&self) -> bool {
        !self.unsupported
    }

    fn apply(&mut self, alpha: f32) -> Result<bool> {
        let result = self
            .try_apply(alpha)
            .context("Wayland dimming overlay unavailable");
        match &result {
            Ok(_) => self.failing = false,
            Err(error) => {
                // Retries repeat until one works, so log only the first failure.
                if !self.failing {
                    log::warn!("{error:#}");
                }
                self.failing = true;
                self.session = None;
            }
        }
        result
    }
}

impl WaylandSurface {
    fn try_apply(&mut self, alpha: f32) -> Result<bool> {
        let session = match &mut self.session {
            Some(session) => session,
            None => match Session::open()? {
                Opened::Ready(session) => self.session.insert(session),
                Opened::Unsupported(missing) => {
                    log::info!(
                        "The Wayland compositor does not offer {missing}, so the overlay cannot dim the screen"
                    );
                    self.unsupported = true;
                    return Ok(false);
                }
            },
        };
        session.apply(alpha)
    }
}

/// What opening a session found.
enum Opened {
    Ready(Session),
    /// The interface the compositor lacks.
    Unsupported(&'static str),
}

/// One connection to the compositor and the thread that drives it. Dropping it
/// removes the overlay; the compositor also removes it if the process dies.
struct Session {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    /// The alpha the thread was last given.
    sent: Option<f32>,
}

/// What the UI thread and the session's thread share.
struct Shared {
    status: Mutex<Status>,
    /// An eventfd that wakes the session's thread.
    wake: OwnedFd,
}

#[derive(Default)]
struct Status {
    /// The alpha to show, from the UI thread.
    alpha: f32,
    /// The UI thread is closing the session.
    quit: bool,
    /// Outputs the overlay can cover: those whose layer the compositor has not
    /// closed, from the session's thread.
    outputs: usize,
    /// Outputs currently showing the overlay, from the session's thread.
    shown: usize,
    /// The alpha the session's thread last painted.
    #[cfg(test)]
    painted: f32,
    /// Why the session's thread stopped.
    failure: Option<anyhow::Error>,
}

impl Shared {
    fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wake(&self) {
        // A full counter already wakes the thread.
        let _ = rustix::io::write(&self.wake, &1u64.to_ne_bytes());
    }
}

impl Session {
    /// Connects, checks what the compositor offers and starts the session's thread.
    /// The round trip here is the only time the UI thread waits on the
    /// compositor, as X11's overlay waits on the X server.
    fn open() -> Result<Opened> {
        let connection =
            Connection::connect_to_env().context("connecting to the Wayland compositor")?;
        let (globals, queue) = registry_queue_init::<Painter>(&connection)
            .context("listing the Wayland compositor's globals")?;
        let interfaces = globals.contents().clone_list();
        let names: Vec<&str> = interfaces
            .iter()
            .map(|global| global.interface.as_str())
            .collect();
        let pixels = match support(&names) {
            Ok(pixels) => pixels,
            Err(missing) => return Ok(Opened::Unsupported(missing)),
        };
        let qh = queue.handle();
        let pixels = match pixels {
            PixelKind::SinglePixel => PixelSource::SinglePixel(globals.bind(&qh, 1..=1, ())?),
            PixelKind::Shm => PixelSource::Shm(globals.bind(&qh, 1..=1, ())?),
        };
        let mut painter = Painter {
            compositor: globals.bind(&qh, 1..=4, ())?,
            layer_shell: globals.bind(&qh, 1..=4, ())?,
            viewporter: globals.bind(&qh, 1..=1, ())?,
            pixels,
            screens: Screens::default(),
        };
        for global in interfaces
            .iter()
            .filter(|global| global.interface == OUTPUT)
        {
            let output = bind_output(globals.registry(), global.name, global.version, &qh);
            painter.screens.add(global.name, output);
        }
        let wake = rustix::event::eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
            .context("creating the Wayland overlay's wake-up")?;
        let shared = Arc::new(Shared {
            status: Mutex::new(Status {
                outputs: painter.screens.open(),
                ..Status::default()
            }),
            wake,
        });
        let thread = std::thread::Builder::new()
            .name("nightcap-wayland-overlay".into())
            .spawn({
                let shared = Arc::clone(&shared);
                move || {
                    let result = drive(&connection, queue, painter, &shared);
                    let mut status = shared.status();
                    status.shown = 0;
                    if let Err(error) = result {
                        status.failure = Some(error);
                    }
                }
            })
            .context("starting the Wayland overlay's thread")?;
        Ok(Opened::Ready(Self {
            shared,
            thread: Some(thread),
            sent: None,
        }))
    }

    /// Hands `alpha` to the session's thread. Returns whether there is an output to
    /// dim, or the error that stopped the thread.
    fn apply(&mut self, alpha: f32) -> Result<bool> {
        let outputs = {
            let mut status = self.shared.status();
            if let Some(failure) = status.failure.take() {
                return Err(failure);
            }
            ensure!(
                self.thread
                    .as_ref()
                    .is_some_and(|thread| !thread.is_finished()),
                "the Wayland overlay's thread stopped"
            );
            status.alpha = alpha;
            status.outputs
        };
        if self.sent != Some(alpha) {
            self.sent = Some(alpha);
            self.shared.wake();
        }
        Ok(outputs > 0)
    }

    /// Outputs currently showing the overlay.
    #[cfg(test)]
    fn shown(&self) -> usize {
        self.shared.status().shown
    }

    /// The alpha the session's thread last painted.
    #[cfg(test)]
    fn painted(&self) -> f32 {
        self.shared.status().painted
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shared.status().quit = true;
        self.shared.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The session's thread: follows the shared alpha until told to quit or the
/// connection fails.
fn drive(
    connection: &Connection,
    mut queue: EventQueue<Painter>,
    mut painter: Painter,
    shared: &Shared,
) -> Result<()> {
    let qh = queue.handle();
    loop {
        queue
            .dispatch_pending(&mut painter)
            .context("handling Wayland events")?;
        let alpha = {
            let status = shared.status();
            if status.quit {
                break;
            }
            status.alpha
        };
        painter.paint(alpha, &qh)?;
        {
            let mut status = shared.status();
            status.outputs = painter.screens.open();
            status.shown = painter.screens.shown();
            #[cfg(test)]
            {
                status.painted = alpha;
            }
        }
        let blocked = match connection.flush() {
            Ok(()) => false,
            Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => true,
            Err(error) => return Err(error).context("sending Wayland requests"),
        };
        // Events are already queued: handle them before waiting.
        let Some(read) = queue.prepare_read() else {
            continue;
        };
        let (readable, woken) = {
            let mut socket = PollFlags::IN;
            if blocked {
                socket |= PollFlags::OUT;
            }
            let connection_fd = read.connection_fd();
            let mut fds = [
                PollFd::new(&connection_fd, socket),
                PollFd::new(&shared.wake, PollFlags::IN),
            ];
            match rustix::event::poll(&mut fds, None) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error).context("waiting for Wayland events"),
            }
            let socket = fds[0].revents();
            (
                socket.intersects(PollFlags::IN | PollFlags::ERR | PollFlags::HUP),
                fds[1].revents().contains(PollFlags::IN),
            )
        };
        if readable {
            match read.read() {
                Ok(_) => {}
                Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error).context("reading Wayland events"),
            }
        } else {
            drop(read);
        }
        if woken {
            let mut count = [0; 8];
            let _ = rustix::io::read(&shared.wake, &mut count);
        }
    }
    // Remove the overlay before the connection closes.
    drop(painter);
    let _ = connection.flush();
    Ok(())
}

/// How the overlay makes its black pixel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PixelKind {
    /// wp_single_pixel_buffer_manager_v1, with 32-bit alpha.
    SinglePixel,
    /// A one-pixel wl_shm buffer, with 8-bit alpha.
    Shm,
}

/// Whether the compositor offers what the overlay needs, given the interfaces it
/// advertises. An error names the first missing interface.
fn support(interfaces: &[&str]) -> Result<PixelKind, &'static str> {
    let offers = |interface| interfaces.contains(&interface);
    // The viewport stretches a one-pixel buffer over the output.
    for required in [COMPOSITOR, LAYER_SHELL, VIEWPORTER] {
        if !offers(required) {
            return Err(required);
        }
    }
    if offers(SINGLE_PIXEL) {
        Ok(PixelKind::SinglePixel)
    } else if offers(SHM) {
        Ok(PixelKind::Shm)
    } else {
        Err(SHM)
    }
}

/// The alpha of a premultiplied single-pixel buffer, where `u32::MAX` is opaque.
fn single_pixel_alpha(alpha: f32) -> u32 {
    (f64::from(alpha.clamp(0.0, 1.0)) * f64::from(u32::MAX)).round() as u32
}

/// The alpha of an 8-bit pixel.
fn shm_alpha(alpha: f32) -> u8 {
    (alpha.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Black at `alpha` as one premultiplied ARGB8888 pixel, in wl_shm's little-endian
/// byte order.
fn shm_pixel(alpha: u8) -> [u8; 4] {
    (u32::from(alpha) << 24).to_le_bytes()
}

enum PixelSource {
    SinglePixel(WpSinglePixelBufferManagerV1),
    Shm(WlShm),
}

impl PixelSource {
    /// `alpha` at this source's precision, so equal shades need no new buffer.
    fn shade(&self, alpha: f32) -> u32 {
        match self {
            Self::SinglePixel(_) => single_pixel_alpha(alpha),
            Self::Shm(_) => u32::from(shm_alpha(alpha)),
        }
    }

    /// A one-pixel black buffer of `shade`.
    fn buffer(&self, shade: u32, qh: &QueueHandle<Painter>) -> Result<WlBuffer> {
        match self {
            Self::SinglePixel(manager) => {
                Ok(manager.create_u32_rgba_buffer(0, 0, 0, shade, qh, ()))
            }
            Self::Shm(shm) => {
                let pixel = shm_pixel(u8::try_from(shade).unwrap_or(u8::MAX));
                let file = rustix::fs::memfd_create(NAMESPACE, MemfdFlags::CLOEXEC)
                    .context("creating the overlay's pixel")?;
                let written =
                    rustix::io::write(&file, &pixel).context("writing the overlay's pixel")?;
                ensure!(written == pixel.len(), "the overlay's pixel was cut short");
                let size = i32::try_from(pixel.len())?;
                let pool = shm.create_pool(file.as_fd(), size, qh, ());
                let buffer = pool.create_buffer(0, 1, 1, size, wl_shm::Format::Argb8888, qh, ());
                pool.destroy();
                Ok(buffer)
            }
        }
    }
}

/// Every output the compositor offers, by registry name, and the layer covering it.
/// Generic so the bookkeeping is tested without a compositor.
struct Screens<O, L> {
    screens: BTreeMap<u32, Screen<O, L>>,
}

struct Screen<O, L> {
    output: O,
    layer: Option<L>,
    /// The compositor closed this output's layer, so leave it bare until the overlay
    /// next hides rather than reopen a layer the compositor keeps closing.
    closed: bool,
}

impl<O, L> Default for Screens<O, L> {
    fn default() -> Self {
        Self {
            screens: BTreeMap::new(),
        }
    }
}

impl<O, L: Shown> Screens<O, L> {
    fn add(&mut self, name: u32, output: O) {
        self.screens.insert(
            name,
            Screen {
                output,
                layer: None,
                closed: false,
            },
        );
    }

    /// Forgets an output that went away, returning it and its layer to destroy.
    fn remove(&mut self, name: u32) -> Option<(O, Option<L>)> {
        self.screens
            .remove(&name)
            .map(|screen| (screen.output, screen.layer))
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.screens.len()
    }

    /// Outputs the overlay can cover: every output whose layer the compositor has not
    /// closed. Closed outputs count again once the overlay hides.
    fn open(&self) -> usize {
        self.screens
            .values()
            .filter(|screen| !screen.closed)
            .count()
    }

    /// Outputs whose layer shows the overlay.
    fn shown(&self) -> usize {
        self.screens
            .values()
            .filter(|screen| screen.layer.as_ref().is_some_and(L::shown))
            .count()
    }

    /// The compositor closed `name`'s layer. Returns the layer to destroy.
    fn close(&mut self, name: u32) -> Option<L> {
        let screen = self.screens.get_mut(&name)?;
        screen.closed = true;
        screen.layer.take()
    }

    /// Opens a layer, with `open`, on every output that should have one and lacks it.
    fn cover(&mut self, mut open: impl FnMut(u32, &O) -> L) {
        for (name, screen) in &mut self.screens {
            if screen.layer.is_none() && !screen.closed {
                screen.layer = Some(open(*name, &screen.output));
            }
        }
    }

    fn layer_mut(&mut self, name: u32) -> Option<&mut L> {
        self.screens.get_mut(&name)?.layer.as_mut()
    }

    fn layers_mut(&mut self) -> impl Iterator<Item = &mut L> {
        self.screens
            .values_mut()
            .filter_map(|screen| screen.layer.as_mut())
    }

    /// Takes every layer to destroy, and lets closed outputs try again next time.
    fn hide(&mut self) -> Vec<L> {
        self.screens
            .values_mut()
            .filter_map(|screen| {
                screen.closed = false;
                screen.layer.take()
            })
            .collect()
    }
}

/// Whether a layer is showing the overlay.
trait Shown {
    fn shown(&self) -> bool;
}

/// One output's overlay: a layer surface stretched over the output by a viewport.
struct Layer {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: WpViewport,
    /// The size the compositor last configured, in surface coordinates.
    size: Option<(i32, i32)>,
    /// The shade last committed.
    shade: Option<u32>,
    /// The buffer last attached. Released buffers destroy themselves.
    buffer: Option<WlBuffer>,
}

impl Shown for Layer {
    fn shown(&self) -> bool {
        self.shade.is_some()
    }
}

impl Layer {
    /// An unmapped layer on `output`. It maps once the compositor configures it.
    fn open(painter: &Painter, name: u32, output: &WlOutput, qh: &QueueHandle<Painter>) -> Self {
        let surface = painter.compositor.create_surface(qh, ());
        // An empty input region lets every click through.
        let region = painter.compositor.create_region(qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        let viewport = painter.viewporter.get_viewport(&surface, qh, ());
        let layer = painter.layer_shell.get_layer_surface(
            &surface,
            Some(output),
            zwlr_layer_shell_v1::Layer::Overlay,
            NAMESPACE.into(),
            qh,
            name,
        );
        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer.set_size(0, 0);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        surface.commit();
        Self {
            surface,
            layer,
            viewport,
            size: None,
            shade: None,
            buffer: None,
        }
    }

    fn configure(&mut self, width: u32, height: u32) {
        let size = i32::try_from(width).ok().zip(i32::try_from(height).ok());
        self.size = size.filter(|(width, height)| *width > 0 && *height > 0);
        // Show the shade again at the new size.
        self.shade = None;
    }

    fn paint(&mut self, pixels: &PixelSource, shade: u32, qh: &QueueHandle<Painter>) -> Result<()> {
        let Some((width, height)) = self.size else {
            return Ok(());
        };
        if self.shade == Some(shade) {
            return Ok(());
        }
        let buffer = pixels.buffer(shade, qh)?;
        self.surface.attach(Some(&buffer), 0, 0);
        self.viewport.set_destination(width, height);
        self.surface.damage(0, 0, i32::MAX, i32::MAX);
        self.surface.commit();
        self.buffer = Some(buffer);
        self.shade = Some(shade);
        Ok(())
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        self.viewport.destroy();
        self.layer.destroy();
        self.surface.destroy();
        // Destroying a buffer that already released itself does nothing.
        if let Some(buffer) = self.buffer.take() {
            buffer.destroy();
        }
    }
}

/// The session thread's Wayland state.
struct Painter {
    compositor: WlCompositor,
    layer_shell: ZwlrLayerShellV1,
    viewporter: WpViewporter,
    pixels: PixelSource,
    screens: Screens<WlOutput, Layer>,
}

impl Painter {
    /// Shows black at `alpha` on every output, or removes the overlay at zero.
    fn paint(&mut self, alpha: f32, qh: &QueueHandle<Painter>) -> Result<()> {
        if alpha <= 0.0 {
            drop(self.screens.hide());
            return Ok(());
        }
        let mut screens = std::mem::take(&mut self.screens);
        screens.cover(|name, output| Layer::open(self, name, output, qh));
        self.screens = screens;
        let shade = self.pixels.shade(alpha);
        for layer in self.screens.layers_mut() {
            layer.paint(&self.pixels, shade, qh)?;
        }
        Ok(())
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        drop(self.screens.hide());
        for screen in self.screens.screens.values() {
            release_output(&screen.output);
        }
    }
}

fn bind_output(
    registry: &WlRegistry,
    name: u32,
    version: u32,
    qh: &QueueHandle<Painter>,
) -> WlOutput {
    // Version 3 adds `release`; the overlay needs nothing newer.
    registry.bind(name, version.min(3), qh, ())
}

fn release_output(output: &WlOutput) {
    if output.version() >= 3 {
        output.release();
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Painter {
    fn event(
        painter: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == OUTPUT => {
                painter
                    .screens
                    .add(name, bind_output(registry, name, version, qh));
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some((output, layer)) = painter.screens.remove(name) {
                    drop(layer);
                    release_output(&output);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u32> for Painter {
    fn event(
        painter: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                if let Some(layer) = painter.screens.layer_mut(*name) {
                    layer.configure(width, height);
                }
            }
            zwlr_layer_surface_v1::Event::Closed => drop(painter.screens.close(*name)),
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, ()> for Painter {
    fn event(
        _: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            buffer.destroy();
        }
    }
}

delegate_noop!(Painter: ignore WlCompositor);
delegate_noop!(Painter: ignore WlSurface);
delegate_noop!(Painter: ignore WlRegion);
delegate_noop!(Painter: ignore WlOutput);
delegate_noop!(Painter: ignore WlShm);
delegate_noop!(Painter: ignore WlShmPool);
delegate_noop!(Painter: ignore WpViewporter);
delegate_noop!(Painter: ignore WpViewport);
delegate_noop!(Painter: ignore WpSinglePixelBufferManagerV1);
delegate_noop!(Painter: ignore ZwlrLayerShellV1);

#[cfg(test)]
mod tests {
    use std::{
        process::Command,
        time::{Duration, Instant},
    };

    use super::*;

    #[derive(Debug, PartialEq)]
    struct FakeLayer {
        output: u32,
        shown: bool,
    }

    impl Shown for FakeLayer {
        fn shown(&self) -> bool {
            self.shown
        }
    }

    fn open(name: u32, output: &u32) -> FakeLayer {
        assert_eq!(name, *output);
        FakeLayer {
            output: *output,
            shown: false,
        }
    }

    #[test]
    fn interface_names_match_the_protocols() {
        assert_eq!(COMPOSITOR, WlCompositor::interface().name);
        assert_eq!(LAYER_SHELL, ZwlrLayerShellV1::interface().name);
        assert_eq!(VIEWPORTER, WpViewporter::interface().name);
        assert_eq!(SINGLE_PIXEL, WpSinglePixelBufferManagerV1::interface().name);
        assert_eq!(SHM, WlShm::interface().name);
        assert_eq!(OUTPUT, WlOutput::interface().name);
    }

    #[test]
    fn a_compositor_without_layer_shell_is_unsupported() {
        let full = [
            OUTPUT,
            SHM,
            COMPOSITOR,
            VIEWPORTER,
            LAYER_SHELL,
            SINGLE_PIXEL,
        ];
        assert_eq!(support(&full), Ok(PixelKind::SinglePixel));
        assert_eq!(
            support(&full[..5]),
            Ok(PixelKind::Shm),
            "falls back to wl_shm"
        );
        // GNOME offers no layer shell.
        let gnome = [OUTPUT, SHM, COMPOSITOR, VIEWPORTER, SINGLE_PIXEL];
        assert_eq!(support(&gnome), Err(LAYER_SHELL));
        assert_eq!(support(&[COMPOSITOR, LAYER_SHELL, SHM]), Err(VIEWPORTER));
        assert_eq!(support(&[COMPOSITOR, LAYER_SHELL, VIEWPORTER]), Err(SHM));
        assert_eq!(support(&[]), Err(COMPOSITOR));
    }

    #[test]
    fn alpha_becomes_premultiplied_black() {
        assert_eq!(single_pixel_alpha(0.0), 0);
        assert_eq!(single_pixel_alpha(1.0), u32::MAX);
        assert_eq!(single_pixel_alpha(0.5), u32::MAX / 2 + 1);
        assert_eq!(single_pixel_alpha(2.0), u32::MAX, "clamped");
        assert_eq!(single_pixel_alpha(-1.0), 0, "clamped");
        assert_eq!(shm_alpha(0.0), 0);
        assert_eq!(shm_alpha(0.3), 77);
        assert_eq!(shm_alpha(1.0), 255);
        assert_eq!(shm_alpha(7.0), 255, "clamped");
        // ARGB8888 is little-endian: blue, green, red, then alpha, all black.
        assert_eq!(shm_pixel(77), [0, 0, 0, 77]);
        assert_eq!(shm_pixel(255), [0, 0, 0, 255]);
    }

    #[test]
    fn every_output_gets_a_layer_and_removed_outputs_give_theirs_back() {
        let mut screens = Screens::<u32, FakeLayer>::default();
        screens.cover(open);
        assert_eq!(screens.len(), 0);
        screens.add(10, 10);
        screens.add(20, 20);
        screens.cover(open);
        assert_eq!(screens.layers_mut().count(), 2);
        assert_eq!(screens.shown(), 0, "unconfigured layers show nothing");
        for layer in screens.layers_mut() {
            layer.shown = true;
        }
        assert_eq!(screens.shown(), 2);

        // A hot-plugged output is covered on the next pass; the others keep theirs.
        screens.add(30, 30);
        let mut opened = Vec::new();
        screens.cover(|name, output| {
            opened.push(name);
            open(name, output)
        });
        assert_eq!(opened, [30]);
        assert_eq!(screens.len(), 3);

        let (output, layer) = screens.remove(20).unwrap();
        assert_eq!(output, 20);
        assert_eq!(
            layer,
            Some(FakeLayer {
                output: 20,
                shown: true
            })
        );
        assert!(screens.remove(20).is_none(), "already gone");
        assert_eq!(screens.len(), 2);
        assert_eq!(screens.shown(), 1);
    }

    #[test]
    fn a_closed_layer_stays_closed_until_the_overlay_hides() {
        let mut screens = Screens::<u32, FakeLayer>::default();
        screens.add(1, 1);
        screens.add(2, 2);
        screens.cover(open);
        assert_eq!(screens.close(1).map(|layer| layer.output), Some(1));
        assert!(screens.close(1).is_none());
        assert!(screens.close(9).is_none(), "an unknown output");
        assert_eq!(screens.open(), 1, "a closed output cannot be covered");
        screens.cover(|name, _| panic!("reopened output {name}"));
        assert!(screens.layer_mut(1).is_none());
        assert!(screens.layer_mut(2).is_some());

        let hidden = screens.hide();
        assert_eq!(hidden.len(), 1);
        assert_eq!(screens.layers_mut().count(), 0);
        assert_eq!(screens.len(), 2, "hiding keeps the outputs");
        assert_eq!(screens.open(), 2, "hiding lets closed outputs count again");
        screens.cover(open);
        assert_eq!(screens.layers_mut().count(), 2, "showing again retries");
    }

    #[test]
    fn an_unsupported_compositor_detaches() {
        let mut surface = WaylandSurface {
            unsupported: true,
            ..WaylandSurface::default()
        };
        assert!(!surface.attached());
        surface.unsupported = false;
        assert!(surface.attached());
    }

    /// A rectangle in Hyprland's global, logical coordinates.
    type Rect = (i64, i64, i64, i64);

    fn hyprctl(what: &str) -> Option<serde_json::Value> {
        std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
        let json = crate::platform::process::run(
            Command::new("hyprctl").args([what, "-j"]),
            Duration::from_secs(5),
        )
        .ok()?;
        serde_json::from_str(&json).ok()
    }

    /// Each monitor's overlay layers on Hyprland, or `None` elsewhere.
    fn hyprland_layers() -> Option<BTreeMap<String, Vec<Rect>>> {
        let monitors = hyprctl("layers")?;
        let rect = |layer: &serde_json::Value| -> Option<Rect> {
            Some((
                layer["x"].as_i64()?,
                layer["y"].as_i64()?,
                layer["w"].as_i64()?,
                layer["h"].as_i64()?,
            ))
        };
        Some(
            monitors
                .as_object()?
                .iter()
                .map(|(monitor, layers)| {
                    let ours = |level: &str| -> Vec<Rect> {
                        layers["levels"][level]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter(|layer| layer["namespace"] == NAMESPACE)
                            .filter_map(rect)
                            .collect()
                    };
                    for level in ["0", "1", "2"] {
                        assert!(
                            ours(level).is_empty(),
                            "the overlay belongs on the overlay layer, not {level}"
                        );
                    }
                    (monitor.clone(), ours("3"))
                })
                .collect(),
        )
    }

    /// Each Hyprland monitor's whole area, in logical coordinates.
    fn hyprland_monitors() -> Option<BTreeMap<String, Rect>> {
        let monitors = hyprctl("monitors")?;
        monitors
            .as_array()?
            .iter()
            .map(|monitor| {
                let scale = monitor["scale"].as_f64()?;
                let logical = |pixels: &serde_json::Value| -> Option<i64> {
                    Some((pixels.as_f64()? / scale).round() as i64)
                };
                let (mut width, mut height) =
                    (logical(&monitor["width"])?, logical(&monitor["height"])?);
                // Odd transforms turn the monitor sideways.
                if monitor["transform"].as_i64()? % 2 == 1 {
                    std::mem::swap(&mut width, &mut height);
                }
                Some((
                    monitor["name"].as_str()?.to_owned(),
                    (
                        monitor["x"].as_i64()?,
                        monitor["y"].as_i64()?,
                        width,
                        height,
                    ),
                ))
            })
            .collect()
    }

    fn no_overlay_on_hyprland() -> bool {
        hyprland_layers().is_some_and(|layers| layers.values().all(Vec::is_empty))
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Shows a faint overlay briefly on every output. Click-through cannot be checked
    /// from a client; the empty input region is set before the first commit.
    #[test]
    #[ignore = "requires a Wayland session with layer shell and briefly dims every output"]
    fn native_overlay_covers_outputs_hides_and_cleans_up() -> Result<()> {
        ensure!(
            std::env::var_os("WAYLAND_DISPLAY").is_some(),
            "run inside a Wayland session"
        );
        let mut surface = WaylandSurface::default();
        let dims = surface.apply(0.2)?;
        ensure!(surface.attached(), "the compositor lacks layer shell");
        ensure!(dims, "the compositor reports no outputs");
        let shown = |surface: &WaylandSurface| surface.session.as_ref().map_or(0, Session::shown);
        let painted =
            |surface: &WaylandSurface| surface.session.as_ref().map_or(0.0, Session::painted);
        let outputs = surface
            .session
            .as_ref()
            .map_or(0, |session| session.shared.status().outputs);
        wait_for("every output to show the overlay", || {
            shown(&surface) == outputs
        });
        if let (Some(layers), Some(monitors)) = (hyprland_layers(), hyprland_monitors()) {
            assert_eq!(monitors.len(), outputs);
            for (name, area) in &monitors {
                assert_eq!(
                    layers.get(name),
                    Some(&vec![*area]),
                    "one overlay covers all of {name}"
                );
            }
        }

        // A deeper shade repaints, and zero removes every layer.
        assert!(surface.apply(0.3)?);
        wait_for("the deeper shade to be painted", || {
            painted(&surface) == 0.3
        });
        assert!(surface.apply(0.0)?, "still able to dim");
        wait_for("the overlay to hide", || shown(&surface) == 0);
        if hyprland_layers().is_some() {
            wait_for("Hyprland to drop the layers", no_overlay_on_hyprland);
        }

        // Dropping a showing overlay removes it.
        assert!(surface.apply(0.2)?);
        wait_for("the overlay to show again", || shown(&surface) == outputs);
        drop(surface);
        if hyprland_layers().is_some() {
            wait_for(
                "Hyprland to drop the layers after teardown",
                no_overlay_on_hyprland,
            );
        }
        Ok(())
    }
}
