//! Linux picks the overlay for the display server the root window runs on: an X11
//! window for an X11 (or XWayland) root, layer-shell surfaces for a native Wayland
//! root.

use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};

use super::{Cadence, OverlaySurface, wayland::WaylandSurface, x11::X11Surface};

/// Delegates to the adapter for the root's display server.
#[derive(Default)]
pub(crate) enum LinuxSurface {
    /// No root window handle yet, or one from neither display server.
    #[default]
    Detached,
    /// Boxed: the X11 adapter holds a whole X connection.
    X11(Box<X11Surface>),
    Wayland(WaylandSurface),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Server {
    X11,
    Wayland,
}

/// The display server a root window handle belongs to.
fn server(handle: &RawWindowHandle) -> Option<Server> {
    match handle {
        RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_) => Some(Server::X11),
        RawWindowHandle::Wayland(_) => Some(Server::Wayland),
        _ => None,
    }
}

impl LinuxSurface {
    fn server(&self) -> Option<Server> {
        match self {
            Self::Detached => None,
            Self::X11(_) => Some(Server::X11),
            Self::Wayland(_) => Some(Server::Wayland),
        }
    }

    /// Switches to the adapter for `server`. Returns whether it changed.
    fn switch(&mut self, server: Option<Server>) -> bool {
        if self.server() == server {
            return false;
        }
        *self = match server {
            None => Self::Detached,
            Some(Server::X11) => Self::X11(Box::default()),
            Some(Server::Wayland) => Self::Wayland(WaylandSurface::default()),
        };
        true
    }
}

impl OverlaySurface for LinuxSurface {
    fn cadence(&self) -> Cadence {
        match self {
            Self::Wayland(surface) => surface.cadence(),
            Self::X11(surface) => surface.cadence(),
            // Detached is never tried, but repaints when it loses an adapter.
            Self::Detached => Cadence::POLLING,
        }
    }

    fn follow(&mut self, root: &eframe::Frame) -> bool {
        let server = root
            .window_handle()
            .ok()
            .and_then(|handle| server(&handle.as_raw()));
        let switched = self.switch(server);
        let moved = match self {
            Self::Detached => false,
            Self::X11(surface) => surface.follow(root),
            Self::Wayland(surface) => surface.follow(root),
        };
        switched || moved
    }

    fn attached(&self) -> bool {
        match self {
            Self::Detached => false,
            Self::X11(surface) => surface.attached(),
            Self::Wayland(surface) => surface.attached(),
        }
    }

    fn apply(&mut self, alpha: f32) -> anyhow::Result<bool> {
        match self {
            Self::Detached => Ok(false),
            Self::X11(surface) => surface.apply(alpha),
            Self::Wayland(surface) => surface.apply(alpha),
        }
    }

    fn cannot_dim_ends_failure(&self) -> bool {
        match self {
            Self::Detached => true,
            Self::X11(surface) => surface.cannot_dim_ends_failure(),
            Self::Wayland(surface) => surface.cannot_dim_ends_failure(),
        }
    }

    fn register(&mut self, ctx: &eframe::egui::Context) {
        match self {
            Self::Detached => {}
            Self::X11(surface) => surface.register(ctx),
            Self::Wayland(surface) => surface.register(ctx),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU32, ptr::NonNull};

    use raw_window_handle::{
        WaylandWindowHandle, Win32WindowHandle, XcbWindowHandle, XlibWindowHandle,
    };

    use super::*;

    #[test]
    fn each_display_server_gets_its_own_overlay() {
        let surface = NonNull::<std::ffi::c_void>::dangling();
        let window = NonZeroU32::MIN;
        assert_eq!(
            server(&RawWindowHandle::Xlib(XlibWindowHandle::new(7))),
            Some(Server::X11)
        );
        assert_eq!(
            server(&RawWindowHandle::Xcb(XcbWindowHandle::new(window))),
            Some(Server::X11)
        );
        assert_eq!(
            server(&RawWindowHandle::Wayland(WaylandWindowHandle::new(surface))),
            Some(Server::Wayland)
        );
        let hwnd = std::num::NonZeroIsize::MIN;
        assert_eq!(
            server(&RawWindowHandle::Win32(Win32WindowHandle::new(hwnd))),
            None
        );
    }

    #[test]
    fn switching_display_servers_replaces_the_adapter() {
        let mut surface = LinuxSurface::default();
        assert!(!surface.attached(), "detached until a root window appears");
        assert!(!surface.switch(None));
        assert!(surface.switch(Some(Server::Wayland)));
        assert!(matches!(surface, LinuxSurface::Wayland(_)));
        assert!(
            surface.attached(),
            "Wayland is tried until it proves unsupported"
        );
        assert!(
            !surface.switch(Some(Server::Wayland)),
            "the same server keeps its adapter"
        );
        assert!(surface.switch(Some(Server::X11)));
        assert!(matches!(surface, LinuxSurface::X11(_)));
        assert!(
            !surface.attached(),
            "an X11 adapter attaches only to a root window"
        );
        assert!(surface.switch(None));
        assert!(matches!(surface, LinuxSurface::Detached));
    }

    #[test]
    fn a_root_without_a_window_handle_is_detached() {
        let root = eframe::Frame::_new_kittest();
        let mut surface = LinuxSurface::Wayland(WaylandSurface::default());
        assert!(surface.follow(&root), "losing the root is a change");
        assert!(!surface.attached());
        assert_eq!(surface.apply(0.5).ok(), Some(false));
    }
}
