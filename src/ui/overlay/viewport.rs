//! The overlay as a passive, transparent egui viewport (macOS and other platforms),
//! independent of the root's render callback.
//!
//! The viewport exists once `register` has run on a root UI pass. Registering the
//! hidden child before the root can close lets logic-only passes reveal it without
//! revealing or focusing the root.

use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

use eframe::egui::{
    self, Color32, Context, LayerId, Order, ViewportBuilder, ViewportClass, ViewportId, WindowLevel,
};

use super::{Cadence, OverlaySurface};

pub(crate) struct ViewportSurface {
    /// The applied alpha, shared with the deferred viewport's render callback.
    alpha: Arc<AtomicU32>,
    id: ViewportId,
    /// Set by the first root UI pass, which registers the viewport.
    ctx: Option<Context>,
}

impl Default for ViewportSurface {
    fn default() -> Self {
        Self {
            alpha: Arc::new(AtomicU32::new(0.0_f32.to_bits())),
            id: ViewportId::from_hash_of("nightcap-dimming-overlay"),
            ctx: None,
        }
    }
}

impl OverlaySurface for ViewportSurface {
    /// The viewport always dims, so it never retries and has nothing to poll.
    fn cadence(&self) -> Cadence {
        Cadence {
            retry_first: Cadence::RETRY_FIRST,
            retry_cap: Cadence::RETRY_FIRST,
            retry_on_every_pass: false,
            poll_while_dimming: None,
            poll_while_visible: None,
            wake_on_change: false,
        }
    }

    /// Logic-only passes keep an existing child alive when the root is hidden.
    fn apply(&mut self, alpha: f32) -> anyhow::Result<bool> {
        let previous = self.alpha.swap(alpha.to_bits(), Ordering::Relaxed);
        if let Some(ctx) = &self.ctx
            && previous != alpha.to_bits()
        {
            // Hiding is immediate even if the root has no UI pass to remove it.
            ctx.send_viewport_cmd_to(self.id, egui::ViewportCommand::Visible(alpha > 0.0));
            ctx.request_repaint_of(self.id);
        }
        Ok(true)
    }

    /// Zero alpha keeps the child hidden, ready for a fade started from the tray
    /// while the root is hidden. macOS uses a separate viewport without entering a
    /// fullscreen Space.
    fn register(&mut self, ctx: &Context) {
        self.ctx = Some(ctx.clone());
        let alpha = f32::from_bits(self.alpha.load(Ordering::Relaxed));
        #[cfg(target_os = "macos")]
        install_macos_focus_guard();
        let builder = monitor_builder(ctx)
            .with_title("Nightcap Dimming Overlay")
            .with_visible(alpha > 0.0)
            .with_decorations(false)
            .with_transparent(true)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_mouse_passthrough(true)
            .with_taskbar(false)
            .with_active(false)
            .with_resizable(false)
            .with_has_shadow(false);
        let shared_alpha = Arc::clone(&self.alpha);
        ctx.show_viewport_deferred(self.id, builder, move |ui, class| {
            // Embedded viewports would dim the app itself and intercept input.
            if class == ViewportClass::EmbeddedWindow {
                return;
            }
            #[cfg(target_os = "macos")]
            install_macos_focus_guard();
            let ctx = ui.ctx();
            let alpha = f32::from_bits(shared_alpha.load(Ordering::Relaxed));
            let rect = ctx.input(|input| input.viewport_rect());
            ctx.layer_painter(LayerId::new(
                Order::Background,
                egui::Id::new("nightcap-dim"),
            ))
            .rect_filled(
                rect,
                0.0,
                Color32::from_black_alpha((alpha * 255.0).round() as u8),
            );
        });
    }
}

fn monitor_builder(ctx: &Context) -> ViewportBuilder {
    let (size, root_rect) =
        ctx.input(|input| (input.viewport().monitor_size, input.viewport().outer_rect));
    let mut builder = ViewportBuilder::default();
    if let Some(size) = size {
        builder = builder.with_inner_size(size);
    }
    #[cfg(target_os = "macos")]
    {
        // AppKit screen coordinates point upward; egui/winit coordinates point down
        // from the top of the primary screen. Divide by egui's extra zoom factor.
        use objc2::MainThreadMarker;
        use objc2_app_kit::NSScreen;
        if let Some(mtm) = MainThreadMarker::new() {
            let screens = NSScreen::screens(mtm);
            if let Some(primary) = screens.firstObject() {
                let primary_frame = primary.frame();
                let top = primary_frame.origin.y + primary_frame.size.height;
                let zoom = f64::from(ctx.zoom_factor());
                let center = root_rect.map(|rect| rect.center());
                let mut selected = None;
                for screen in &screens {
                    let frame = screen.frame();
                    let origin = egui::pos2(
                        (frame.origin.x / zoom) as f32,
                        ((top - frame.origin.y - frame.size.height) / zoom) as f32,
                    );
                    let size = egui::vec2(
                        (frame.size.width / zoom) as f32,
                        (frame.size.height / zoom) as f32,
                    );
                    let rect = egui::Rect::from_min_size(origin, size);
                    if selected.is_none() || center.is_some_and(|center| rect.contains(center)) {
                        selected = Some(rect);
                    }
                    if center.is_some_and(|center| rect.contains(center)) {
                        break;
                    }
                }
                if let Some(rect) = selected {
                    return builder.with_position(rect.min).with_inner_size(rect.size());
                }
            }
        }
        builder.with_position([0.0, 0.0])
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(rect) = root_rect {
            builder = builder.with_position(rect.center());
        }
        builder.with_fullscreen(true)
    }
}

/// winit overrides key/main eligibility for every NSWindow. Preserve its original
/// behavior for normal windows while rejecting this passive overlay. Patch methods
/// rather than changing the object's class: AppKit KVO owns the window's isa pointer.
#[cfg(target_os = "macos")]
fn install_macos_focus_guard() {
    use objc2::rc::Retained;
    use objc2::{
        MainThreadMarker, msg_send,
        runtime::{AnyClass, AnyObject, Bool, Imp, Sel},
        sel,
    };
    use objc2_foundation::NSString;
    use std::sync::{Once, OnceLock};

    static INSTALL: Once = Once::new();
    static KEY: OnceLock<Imp> = OnceLock::new();
    static MAIN: OnceLock<Imp> = OnceLock::new();
    type Getter = unsafe extern "C-unwind" fn(&AnyObject, Sel) -> Bool;

    unsafe fn eligibility(window: &AnyObject, selector: Sel, original: Imp) -> Bool {
        // SAFETY: the hooks are installed only on NSWindow's BOOL eligibility getters.
        let title: Retained<NSString> = unsafe { msg_send![window, title] };
        if title.to_string() == "Nightcap Dimming Overlay" {
            return Bool::NO;
        }
        // SAFETY: `original` was captured from `WinitWindow`'s BOOL eligibility getter,
        // which has the exact Objective-C `Getter` ABI.
        let getter: Getter = unsafe { std::mem::transmute(original) };
        // SAFETY: `window` and `selector` come directly from the hooked NSWindow message send.
        unsafe { getter(window, selector) }
    }
    unsafe extern "C-unwind" fn key(window: &AnyObject, selector: Sel) -> Bool {
        // SAFETY: `KEY` holds `canBecomeKeyWindow`'s original IMP and this hook is
        // installed only for that selector, so `original` matches the `Getter` ABI.
        unsafe { eligibility(window, selector, *KEY.get().expect("original key getter")) }
    }
    unsafe extern "C-unwind" fn main(window: &AnyObject, selector: Sel) -> Bool {
        // SAFETY: `MAIN` holds `canBecomeMainWindow`'s original IMP and this hook is
        // installed only for that selector, so `original` matches the `Getter` ABI.
        unsafe { eligibility(window, selector, *MAIN.get().expect("original main getter")) }
    }
    if MainThreadMarker::new().is_none() {
        return;
    }
    let Some(class) = AnyClass::get(c"WinitWindow") else {
        return;
    };
    INSTALL.call_once(|| {
        let key_method = class
            .instance_method(sel!(canBecomeKeyWindow))
            .expect("winit key getter");
        let main_method = class
            .instance_method(sel!(canBecomeMainWindow))
            .expect("winit main getter");
        KEY.set(key_method.implementation())
            .expect("one focus guard");
        MAIN.set(main_method.implementation())
            .expect("one focus guard");
        // SAFETY: replacement methods have exactly the original getters' ABI and
        // signature; each delegates to its saved original for all normal windows.
        unsafe {
            key_method.set_implementation(std::mem::transmute::<Getter, Imp>(key));
            main_method.set_implementation(std::mem::transmute::<Getter, Imp>(main));
        }
    });
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::super::Overlay;
    use super::*;

    fn root_pass(
        ctx: &Context,
        overlay: &mut Overlay<ViewportSurface>,
        alpha: f32,
    ) -> egui::FullOutput {
        ctx.run_ui(Default::default(), |ui| {
            overlay.pass(alpha, true, Instant::now());
            overlay.register(ui.ctx());
        })
    }

    #[test]
    fn zero_or_invalid_alpha_registers_a_hidden_passive_viewport() {
        let ctx = Context::default();
        ctx.set_embed_viewports(false);
        let mut overlay = Overlay::with_surface(ViewportSurface::default());
        for alpha in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let mut output = root_pass(&ctx, &mut overlay, alpha);
            output.textures_delta.clear();
            assert_eq!(
                output.viewport_output[&overlay.surface.id].builder.visible,
                Some(false)
            );
        }
    }

    #[test]
    fn dimming_child_is_passive_and_hides_when_cleared() {
        let ctx = Context::default();
        ctx.set_embed_viewports(false);
        let mut overlay = Overlay::with_surface(ViewportSurface::default());
        let mut output = root_pass(&ctx, &mut overlay, 0.6);
        output.textures_delta.clear();
        let child = &output.viewport_output[&overlay.surface.id];
        assert!(child.class == ViewportClass::Deferred);
        assert_eq!(child.builder.transparent, Some(true));
        assert_eq!(child.builder.decorations, Some(false));
        assert_eq!(child.builder.active, Some(false));
        assert_eq!(child.builder.mouse_passthrough, Some(true));
        assert_eq!(child.builder.taskbar, Some(false));
        assert_eq!(child.builder.window_level, Some(WindowLevel::AlwaysOnTop));
        let mut output = root_pass(&ctx, &mut overlay, 0.0);
        output.textures_delta.clear();
        assert_eq!(
            output.viewport_output[&overlay.surface.id].builder.visible,
            Some(false)
        );
    }

    #[test]
    fn logic_only_updates_reveal_and_hide_the_registered_child() {
        let ctx = Context::default();
        ctx.set_embed_viewports(false);
        let mut overlay = Overlay::with_surface(ViewportSurface::default());
        let mut output = root_pass(&ctx, &mut overlay, 0.0);
        output.textures_delta.clear();
        for (alpha, visible) in [(0.6, true), (0.0, false)] {
            let output = ctx.run_logic(&Default::default(), |_| {
                overlay.pass(alpha, false, Instant::now());
            });
            assert!(
                output.viewport_commands[&overlay.surface.id]
                    .contains(&egui::ViewportCommand::Visible(visible))
            );
        }
        assert_eq!(overlay.reported, Some(true), "the viewport always dims");
    }
}
