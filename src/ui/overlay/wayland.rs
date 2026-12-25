//! The overlay as wlr-layer-shell surfaces, for native Wayland roots on compositors
//! that offer the protocol (Hyprland, Sway, KDE and most wlroots desktops). GNOME
//! does not, so there the overlay is unavailable.
//!
//! Surface events report overlapping outputs only while the root exists. To keep
//! dimming after closing to the tray, the overlay follows every output. It talks to the
//! compositor over its own connection, driven by a dedicated thread, so no egui pass
//! waits on the compositor once the connection is open.

use std::{collections::BTreeMap, os::fd::AsFd as _};

#[cfg(test)]
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context as _, Result, ensure};
use eframe::egui;
use rustix::{event::PollFlags, fs::MemfdFlags};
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

use super::{
    Cadence, OverlaySurface,
    session::{AppWaker, Link, Session, Target},
};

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
    app: AppWaker,
    session: Option<Session>,
    /// The compositor lacks a protocol the overlay needs, which no retry can fix.
    unsupported: bool,
    #[cfg(test)]
    painted: Painted,
}

/// Last successfully flushed commits, indexed by output registry name.
#[cfg(test)]
type Painted = Arc<Mutex<BTreeMap<u32, Option<u32>>>>;

impl OverlaySurface for WaylandSurface {
    fn cadence(&self) -> Cadence {
        Cadence::BACKOFF
    }

    fn follow(&mut self, ctx: &egui::Context, _root: &eframe::Frame) -> bool {
        self.app.follow(ctx);
        false
    }

    /// A compositor without layer shell never gains it, so stop trying.
    fn attached(&self) -> bool {
        !self.unsupported
    }

    fn apply(&mut self, alpha: f32) -> Result<bool> {
        let result = self
            .try_apply(alpha)
            .context("Wayland dimming overlay unavailable");
        if result.is_err() {
            self.session = None;
        }
        result
    }
}

impl WaylandSurface {
    fn try_apply(&mut self, alpha: f32) -> Result<bool> {
        let target = Target {
            alpha,
            // The overlay covers every output, wherever the window is.
            center: None,
        };
        if let Some(session) = &self.session {
            return session.apply(target);
        }
        match open(self, target)? {
            Opened::Ready(session, available) => {
                self.session = Some(session);
                Ok(available)
            }
            Opened::Unsupported(missing) => {
                log::info!(
                    "The Wayland compositor does not offer {missing}, so the overlay cannot dim the screen"
                );
                self.unsupported = true;
                Ok(false)
            }
        }
    }
}

/// What opening a session found.
enum Opened {
    /// The session, and whether there is an output to dim.
    Ready(Session, bool),
    /// The interface the compositor lacks.
    Unsupported(&'static str),
}

/// Connects, checks what the compositor offers and starts the session's thread. The
/// round trip here is the only time the app waits on the compositor.
fn open(surface: &WaylandSurface, target: Target) -> Result<Opened> {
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
        #[cfg(test)]
        painted: Arc::clone(&surface.painted),
    };
    for global in interfaces
        .iter()
        .filter(|global| global.interface == OUTPUT)
    {
        let output = bind_output(globals.registry(), global.name, global.version, &qh);
        painter.screens.add(global.name, output);
    }
    let available = painter.screens.open() > 0;
    let session = Session::spawn(
        "nightcap-wayland-overlay",
        &surface.app,
        target,
        available,
        move |link| drive(&connection, queue, painter, link),
    )?;
    Ok(Opened::Ready(session, available))
}

/// The session's thread: follows the app's target until told to quit or the
/// connection fails.
fn drive(
    connection: &Connection,
    mut queue: EventQueue<Painter>,
    mut painter: Painter,
    link: &Link,
) -> Result<()> {
    let qh = queue.handle();
    loop {
        queue
            .dispatch_pending(&mut painter)
            .context("handling Wayland events")?;
        let Some((target, pending_hide)) = link.target() else {
            break;
        };
        painter.paint(target.alpha, pending_hide, &qh)?;
        link.report(painter.screens.open() > 0);
        let mut interest = PollFlags::IN;
        match connection.flush() {
            Ok(()) => {
                #[cfg(test)]
                painter.record_commits();
            }
            Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {
                interest |= PollFlags::OUT;
            }
            Err(error) => return Err(error).context("sending Wayland requests"),
        }
        // Events are already queued: handle them before waiting.
        let Some(read) = queue.prepare_read() else {
            continue;
        };
        if link.wait(read.connection_fd(), interest, None)?.readable {
            match read.read() {
                Ok(_) => {}
                Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error).context("reading Wayland events"),
            }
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
    /// None until the first configure. Zero axes still need a usable size.
    size: Option<(i32, i32)>,
}

impl<O, L> Default for Screens<O, L> {
    fn default() -> Self {
        Self {
            screens: BTreeMap::new(),
        }
    }
}

impl<O, L> Screens<O, L> {
    fn add(&mut self, name: u32, output: O) {
        self.screens.insert(
            name,
            Screen {
                output,
                layer: None,
                closed: false,
                size: None,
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

    /// Pending layers count as available until the compositor tells us otherwise.
    fn open(&self) -> usize {
        self.screens
            .values()
            .filter(|screen| !screen.closed && screen.size.is_none_or(|(w, h)| w > 0 && h > 0))
            .count()
    }

    /// A zero axis lets us choose. Reuse the previous dimension if known, and
    /// keep listening for a usable configure if the initial size is incomplete.
    fn configure(&mut self, name: u32, width: u32, height: u32) -> Option<&mut L> {
        let screen = self.screens.get_mut(&name)?;
        let layer = screen.layer.as_mut()?;
        let (w, h) = screen.size.unwrap_or_default();
        let dimension = |value, previous| {
            if value == 0 {
                previous
            } else {
                i32::try_from(value).unwrap_or(0)
            }
        };
        screen.size = Some((dimension(width, w), dimension(height, h)));
        Some(layer)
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

    fn configured_layers(&mut self) -> impl Iterator<Item = (&mut L, (i32, i32))> {
        self.screens.values_mut().filter_map(|screen| {
            let size = screen.size.filter(|(w, h)| *w > 0 && *h > 0)?;
            Some((screen.layer.as_mut()?, size))
        })
    }

    /// Clear layers in output order and let closed outputs try again next time.
    fn hide(&mut self) {
        for screen in self.screens.values_mut() {
            screen.layer = None;
            screen.closed = false;
            screen.size = None;
        }
    }

    fn begin_pass(&mut self, alpha: f32, pending_hide: bool) -> bool {
        if pending_hide || alpha <= 0.0 {
            self.hide();
        }
        alpha > 0.0
    }
}

/// One output's overlay: a layer surface stretched over the output by a viewport.
struct Layer {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: WpViewport,
    /// The shade last committed.
    shade: Option<u32>,
    /// The buffer last attached. Released buffers destroy themselves.
    buffer: Option<WlBuffer>,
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
            shade: None,
            buffer: None,
        }
    }

    fn paint(
        &mut self,
        pixels: &PixelSource,
        shade: u32,
        (width, height): (i32, i32),
        qh: &QueueHandle<Painter>,
    ) -> Result<()> {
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
    #[cfg(test)]
    painted: Painted,
}

impl Painter {
    #[cfg(test)]
    fn record_commits(&self) {
        // Compare both pixel formats at the precision supported by wl_shm.
        let byte = |shade: u32| match self.pixels {
            PixelSource::SinglePixel(_) => {
                (f64::from(shade) * 255.0 / f64::from(u32::MAX)).round() as u32
            }
            PixelSource::Shm(_) => shade,
        };
        *self.painted.lock().unwrap_or_else(PoisonError::into_inner) = self
            .screens
            .screens
            .iter()
            .map(|(&name, screen)| {
                let shade = screen.layer.as_ref().and_then(|layer| layer.shade);
                (name, shade.map(byte))
            })
            .collect();
    }

    /// Shows black at `alpha` on every output, or removes the overlay at zero.
    fn paint(&mut self, alpha: f32, pending_hide: bool, qh: &QueueHandle<Painter>) -> Result<()> {
        if !self.screens.begin_pass(alpha, pending_hide) {
            return Ok(());
        }
        let mut screens = std::mem::take(&mut self.screens);
        screens.cover(|name, output| Layer::open(self, name, output, qh));
        self.screens = screens;
        let shade = self.pixels.shade(alpha);
        for (layer, size) in self.screens.configured_layers() {
            layer.paint(&self.pixels, shade, size, qh)?;
        }
        Ok(())
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        self.screens.hide();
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
                if let Some(layer) = painter.screens.configure(*name, width, height) {
                    // Commit again at the new size even if the shade hasn't changed.
                    layer.shade = None;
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

    type TestScreens = Screens<u32, u32>;

    fn open(name: u32, output: &u32) -> u32 {
        assert_eq!(name, *output);
        name
    }

    fn layers(screens: &TestScreens) -> Vec<u32> {
        screens.screens.values().filter_map(|s| s.layer).collect()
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
    fn a_delegated_dimension_reuses_the_last_size_or_waits_for_one() {
        let mut screens = TestScreens::default();
        screens.add(1, 1);
        screens.cover(open);
        assert_eq!(screens.open(), 1, "pending initial configure");
        for (w, h) in [(0, 0), (0, 1080), (u32::MAX, 1), (1, u32::MAX)] {
            screens.configure(1, w, h);
            assert_eq!(screens.open(), 0);
            assert_eq!(screens.configured_layers().count(), 0);
        }
        screens.configure(1, 1920, 1080);
        screens.configure(1, 0, 1200);
        screens.configure(1, 1600, 0);
        screens.configure(1, 0, 0);
        assert_eq!(screens.open(), 1);
        assert_eq!(screens.configured_layers().next().unwrap().1, (1600, 1200));
        screens.hide();
        screens.cover(open);
        screens.configure(1, 1920, 0);
        assert_eq!(screens.open(), 0, "a new layer has no previous height");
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
        let mut screens = TestScreens::default();
        screens.cover(open);
        assert_eq!(screens.len(), 0);
        screens.add(10, 10);
        screens.add(20, 20);
        screens.cover(open);
        assert_eq!(layers(&screens), [10, 20]);
        assert_eq!(screens.configured_layers().count(), 0);
        screens.configure(10, 640, 480);
        screens.configure(20, 800, 600);
        assert_eq!(screens.configured_layers().count(), 2);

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
        assert_eq!(layer, Some(20));
        assert!(screens.remove(20).is_none(), "already gone");
        assert_eq!(screens.len(), 2);
        assert_eq!(screens.configured_layers().count(), 1);
    }

    #[test]
    fn a_closed_layer_stays_closed_until_the_overlay_hides() {
        let mut screens = TestScreens::default();
        screens.add(1, 1);
        screens.add(2, 2);
        screens.cover(open);
        assert_eq!(screens.close(1), Some(1));
        assert!(screens.close(1).is_none());
        assert!(screens.close(9).is_none(), "an unknown output");
        assert_eq!(screens.open(), 1, "a closed output cannot be covered");
        screens.cover(|name, _| panic!("reopened output {name}"));
        assert_eq!(layers(&screens), [2]);

        screens.hide();
        assert!(layers(&screens).is_empty());
        assert_eq!(screens.len(), 2, "hiding keeps the outputs");
        assert_eq!(screens.open(), 2, "hiding lets closed outputs count again");
        screens.cover(open);
        assert_eq!(layers(&screens), [1, 2], "showing again retries");
    }

    #[test]
    fn a_blocked_worker_retries_closed_outputs_even_if_the_next_fade_has_started() {
        use std::sync::mpsc;
        let (resume, blocked) = mpsc::channel();
        let (send, result) = mpsc::channel();
        let fade = Target {
            alpha: 0.5,
            center: None,
        };
        let timeout = Duration::from_secs(5);
        let session = Session::spawn("test", &AppWaker::default(), fade, true, move |link| {
            let mut screens = TestScreens::default();
            screens.add(1, 1);
            screens.cover(open);
            screens.close(1);
            blocked.recv_timeout(timeout)?;
            let (target, pending_hide) = link.target().unwrap();
            if screens.begin_pass(target.alpha, pending_hide) {
                screens.cover(open);
            }
            send.send((target, layers(&screens), link.target().unwrap().1))?;
            Ok(())
        })
        .unwrap();
        session.apply(Target::default()).unwrap();
        session.apply(fade).unwrap();
        resume.send(()).unwrap();
        assert_eq!(
            result.recv_timeout(timeout).unwrap(),
            (fade, vec![1], false)
        );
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
        let painted = Arc::clone(&surface.painted);
        wait_for("the first flush", || !painted.lock().unwrap().is_empty());
        let outputs: Vec<_> = painted.lock().unwrap().keys().copied().collect();
        let all_show = |expected: Option<u32>| {
            let commits = painted.lock().unwrap();
            commits.len() == outputs.len()
                && outputs
                    .iter()
                    .all(|name| commits.get(name) == Some(&expected))
        };
        wait_for("every output to show the overlay", || all_show(Some(51)));
        if let (Some(layers), Some(monitors)) = (hyprland_layers(), hyprland_monitors()) {
            assert_eq!(monitors.len(), outputs.len());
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
        wait_for("the deeper shade to be painted", || all_show(Some(77)));
        assert!(surface.apply(0.0)?, "still able to dim");
        wait_for("the overlay to hide", || all_show(None));
        if hyprland_layers().is_some() {
            wait_for("Hyprland to drop the layers", no_overlay_on_hyprland);
        }

        // Dropping a showing overlay removes it.
        assert!(surface.apply(0.2)?);
        wait_for("the overlay to show again", || all_show(Some(51)));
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
