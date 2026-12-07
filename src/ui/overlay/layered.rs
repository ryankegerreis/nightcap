//! A plain black, click-through, topmost layered popup whose opacity is the
//! overlay alpha. eframe's transparent OpenGL viewport cannot do this on Windows:
//! winit's mouse passthrough leaves it layered without attributes, so it is never
//! drawn; its fullscreen request is lost once egui applies the position and size;
//! and moving it afterwards leaves a caption strip over a transparent surface.

use std::{marker::PhantomData, sync::Mutex};

use anyhow::{Context as _, ensure};
use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{
            BLACK_BRUSH, GetMonitorInfoW, GetStockObject, HBRUSH, HMONITOR,
            MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW,
            GetWindowRect, HWND_TOPMOST, IsWindowVisible, LWA_ALPHA, RegisterClassExW, SW_HIDE,
            SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW, SetLayeredWindowAttributes,
            SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_DISPLAYCHANGE, WNDCLASSEXW,
            WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
            WS_POPUP,
        },
    },
    core::{PCWSTR, w},
};

use super::{Cadence, OverlaySurface};

const CLASS: PCWSTR = w!("NightcapDimmingOverlay");

/// Handles are stored as integers. The window belongs to the UI thread that
/// made it, so the popup is not `Send`.
#[derive(Default)]
pub(crate) struct LayeredPopup {
    window: Option<isize>,
    root: Option<isize>,
    /// Applied opacity; zero while hidden.
    opacity: u8,
    /// The last attempt to show the window failed.
    failed: bool,
    _thread_bound: PhantomData<*const ()>,
}

fn monitor_rect(monitor: HMONITOR) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: valid monitor handle and output structure.
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info.rcMonitor)
}

unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Win32 calls on the window this procedure was called for.
    unsafe {
        // A paused timer with a hidden root gets no app updates, so follow
        // resolution and layout changes here, to the root's monitor (in user data).
        // The *LongPtr functions take and return i32 on 32-bit Windows.
        let root = GetWindowLongPtrW(window, GWLP_USERDATA) as isize;
        let anchor = if root != 0 { HWND(root as _) } else { window };
        if message == WM_DISPLAYCHANGE
            && IsWindowVisible(window).as_bool()
            && let Some(rect) = monitor_rect(MonitorFromWindow(anchor, MONITOR_DEFAULTTONEAREST))
        {
            let _ = SetWindowPos(
                window,
                None,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

fn create() -> windows::core::Result<HWND> {
    // SAFETY: plain Win32 calls; the class's black brush paints the whole client.
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        // Only a success is remembered, so a later retry can register the class.
        static REGISTERED: Mutex<bool> = Mutex::new(false);
        let mut registered = REGISTERED.lock().unwrap_or_else(|error| error.into_inner());
        if !*registered {
            let class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassExW(&class) == 0 {
                return Err(windows::core::Error::from_thread());
            }
            *registered = true;
        }
        drop(registered);
        // Transparent + layered passes input through; no-activate keeps focus put.
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CLASS,
            w!("Nightcap Dimming Overlay"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

/// The opacity for an alpha within `0.0..=1.0`.
fn opacity(alpha: f32) -> u8 {
    (alpha * 255.0).round() as u8
}

impl OverlaySurface for LayeredPopup {
    /// Showing a native popup is cheap, so a failed one is tried again on every
    /// pass; the fixed delay only wakes a paused timer whose root is hidden.
    fn cadence(&self) -> Cadence {
        Cadence {
            retry_first: Cadence::RETRY_FIRST,
            retry_cap: Cadence::RETRY_FIRST,
            retry_on_every_pass: true,
            poll_while_dimming: None,
            poll_while_visible: None,
            wake_on_change: false,
        }
    }

    /// The dimming covers the monitor that holds the root window, hidden or not.
    fn follow(&mut self, root: &eframe::Frame) -> bool {
        if let Ok(RawWindowHandle::Win32(handle)) = root.window_handle().map(|h| h.as_raw()) {
            self.follow_window(handle.hwnd.get());
        }
        false
    }

    /// A failure stays reported, and unlogged on later attempts, until a later
    /// non-zero alpha shows the window.
    fn apply(&mut self, alpha: f32) -> anyhow::Result<bool> {
        let opacity = opacity(alpha);
        if opacity == 0 {
            self.hide();
            return Ok(!self.failed);
        }
        let shown = self
            .show(opacity)
            .context("Showing the dimming overlay failed");
        if let Err(error) = &shown
            && !self.failed
        {
            // Retries repeat until one works, so log only the first failure.
            log::warn!("{error:#}");
        }
        self.failed = shown.is_err();
        shown.map(|()| true)
    }
}

impl LayeredPopup {
    fn follow_window(&mut self, root: isize) {
        if self.root != Some(root) {
            self.root = Some(root);
            self.share_root();
        }
    }

    /// The window procedure reads the root from user data on display changes.
    fn share_root(&self) {
        if let (Some(window), Some(root)) = (self.window, self.root) {
            // SAFETY: stores an integer in this popup's own window.
            unsafe { SetWindowLongPtrW(HWND(window as _), GWLP_USERDATA, root as _) };
        }
    }

    /// Unchanged values cost three cheap queries. Bounds are compared with the
    /// window's actual rectangle, since display changes also move it from the
    /// window procedure.
    fn show(&mut self, opacity: u8) -> anyhow::Result<()> {
        let window = self.window().context("creating its window")?;
        let bounds = self.monitor_bounds();
        // SAFETY: `window` is this popup's live window, on its creating thread.
        unsafe {
            // A failed attempt may have left a different opacity on the window.
            if opacity != self.opacity || self.failed {
                SetLayeredWindowAttributes(window, COLORREF(0), opacity, LWA_ALPHA)
                    .context("setting its opacity")?;
            }
            let mut current = RECT::default();
            let moved = GetWindowRect(window, &mut current).is_err() || bounds != Some(current);
            // A shown window stays useful if its monitor briefly cannot be read.
            ensure!(
                self.opacity != 0 || bounds.is_some(),
                "reading its monitor's bounds"
            );
            if (self.opacity == 0 || moved)
                && let Some(rect) = bounds
            {
                // Cover the root's monitor above other topmost windows, without focus.
                SetWindowPos(
                    window,
                    Some(HWND_TOPMOST),
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                )
                .context("placing it over the monitor")?;
            }
        }
        self.opacity = opacity;
        Ok(())
    }

    fn hide(&mut self) {
        if self.opacity != 0
            && let Some(window) = self.window
        {
            // SAFETY: hides this popup's own live window.
            let _ = unsafe { ShowWindow(HWND(window as _), SW_HIDE) };
        }
        self.opacity = 0;
    }

    fn monitor_bounds(&self) -> Option<RECT> {
        // SAFETY: monitor query; a stale root handle falls back to the nearest monitor.
        monitor_rect(unsafe {
            match self.root {
                Some(root) => MonitorFromWindow(HWND(root as _), MONITOR_DEFAULTTONEAREST),
                None => MonitorFromWindow(HWND::default(), MONITOR_DEFAULTTOPRIMARY),
            }
        })
    }

    fn window(&mut self) -> windows::core::Result<HWND> {
        if let Some(window) = self.window {
            return Ok(HWND(window as _));
        }
        let window = create()?;
        self.window = Some(window.0 as isize);
        self.share_root();
        Ok(window)
    }
}

impl Drop for LayeredPopup {
    fn drop(&mut self) {
        if let Some(window) = self.window.take() {
            // SAFETY: destroys this popup's own window, on its creating thread.
            let _ = unsafe { DestroyWindow(HWND(window as _)) };
        }
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowRect, IsWindow,
        IsWindowVisible,
    };

    use super::*;

    fn opacity(window: HWND) -> u8 {
        let mut alpha = 0;
        // SAFETY: live window; valid output pointer.
        unsafe { GetLayeredWindowAttributes(window, None, Some(&mut alpha), None) }.unwrap();
        alpha
    }

    #[test]
    fn dims_the_whole_primary_monitor_click_through_and_hides_at_zero() {
        let mut popup = LayeredPopup::default();
        assert!(popup.apply(0.0).unwrap());
        assert!(popup.apply(0.001).unwrap(), "rounds to hidden");
        assert!(popup.window.is_none(), "nothing to dim creates no window");
        assert!(popup.apply(0.5).unwrap());
        let window = HWND(popup.window.unwrap() as _);
        let mut rect = RECT::default();
        // SAFETY: live window owned by this test thread; valid output pointers.
        unsafe {
            assert!(IsWindowVisible(window).as_bool());
            GetWindowRect(window, &mut rect).unwrap();
            let style = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32;
            for required in [
                WS_EX_LAYERED,
                WS_EX_TRANSPARENT,
                WS_EX_TOPMOST,
                WS_EX_NOACTIVATE,
            ] {
                assert_eq!(style & required.0, required.0, "{required:?}");
            }
        }
        assert_eq!(Some(rect), popup.monitor_bounds());
        assert_eq!(opacity(window), 128);
        assert!(popup.apply(0.9).unwrap());
        assert_eq!(opacity(window), 230);
        assert!(popup.apply(0.0).unwrap());
        // SAFETY: as above.
        assert!(!unsafe { IsWindowVisible(window) }.as_bool());
        assert!(popup.apply(0.2).unwrap());
        // SAFETY: as above.
        assert!(unsafe { IsWindowVisible(window) }.as_bool());
        assert_eq!(opacity(window), 51);
        drop(popup);
        // SAFETY: only queries whether the handle still names a window.
        assert!(!unsafe { IsWindow(Some(window)) }.as_bool());
    }
}
