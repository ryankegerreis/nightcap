//! The overlay: a click-through black window over the root's monitor (every output
//! on Wayland) that dims it when native brightness cannot.
//!
//! [`Overlay`] is the portable driver. It follows the fade's alpha, retries a
//! failed surface with backoff, logs only the first failure of a failing run,
//! schedules the repaints that keep it going while the root is hidden, and reports
//! only changes in availability. Each platform supplies an [`OverlaySurface`]
//! adapter that holds only native concerns:
//!
//! - `viewport`: a passive, transparent egui viewport (macOS and other platforms).
//! - `layered`: a native black layered popup on Windows.
//! - `linux`: picks `x11` or `wayland` from the root window's display server.
//! - `x11`: a native, unmanaged X11 window when compositing and input shaping are
//!   available.
//! - `wayland`: wlr-layer-shell surfaces over every output, on compositors that
//!   offer the protocol.
//!
//! The integrator must enable transparency on NativeOptions' root viewport and return
//! `[0.0; 4]` from App::clear_color (all viewports share that clear color). Paint the
//! normal windows' backgrounds explicitly. Call [`Overlay::update`] on every logic
//! pass and [`Overlay::register`] on every root UI pass.

use std::time::{Duration, Instant};

use eframe::egui::Context;

use crate::dimming::DimMethod;

#[cfg(target_os = "windows")]
mod layered;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
mod viewport;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
mod x11;

#[cfg(target_os = "windows")]
pub(crate) type PlatformSurface = layered::LayeredPopup;
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub(crate) type PlatformSurface = viewport::ViewportSurface;
#[cfg(target_os = "linux")]
pub(crate) type PlatformSurface = linux::LinuxSurface;

/// The seam between the portable driver and one platform's overlay window.
pub(crate) trait OverlaySurface {
    /// How the driver retries and polls this surface.
    fn cadence(&self) -> Cadence;

    /// Points the surface at the root window, hidden or not. Returns whether it
    /// moved to a different root, so earlier failures no longer count.
    fn follow(&mut self, _root: &eframe::Frame) -> bool {
        false
    }

    /// Whether there is anything to try. Detached surfaces are unavailable and are
    /// neither applied nor polled.
    fn attached(&self) -> bool {
        true
    }

    /// Dims with `alpha` within `0.0..=1.0`, hiding at zero. `Ok(false)` means the
    /// surface cannot dim right now; an error makes the driver back off and log
    /// only the first failure of a failing run.
    fn apply(&mut self, alpha: f32) -> anyhow::Result<bool>;

    /// Whether an `apply` that works but cannot dim (`Ok(false)`) ends a failing
    /// run, so the next failure is logged again. A surface that keeps reporting an
    /// earlier failure as `Ok(false)` while it hides returns false.
    fn cannot_dim_ends_failure(&self) -> bool {
        true
    }

    /// Called on every root UI pass.
    fn register(&mut self, _ctx: &Context) {}
}

/// How the driver paces one surface, where the platforms genuinely differ.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cadence {
    /// The first retry delay after a failure. Each further failure doubles it.
    pub retry_first: Duration,
    /// The longest retry delay.
    pub retry_cap: Duration,
    /// Try a failed surface again on every pass, using the delay only to wake an
    /// app that has no other reason to run, instead of waiting the delay out.
    pub retry_on_every_pass: bool,
    /// How soon to check again while there is something to dim.
    pub poll_while_dimming: Option<Duration>,
    /// How soon to check again while nothing dims but the root window is visible.
    pub poll_while_visible: Option<Duration>,
    /// Repaint at once when availability changes.
    pub wake_on_change: bool,
}

impl Cadence {
    pub const RETRY_FIRST: Duration = Duration::from_secs(2);

    /// Polling cadence for Linux display-server adapters: backs off failures up to
    /// a minute, polls faster while dimming and slower while visible, and repaints
    /// at once when availability changes.
    #[cfg(any(target_os = "linux", test))]
    pub const POLLING: Self = Self {
        retry_first: Self::RETRY_FIRST,
        retry_cap: Duration::from_secs(60),
        retry_on_every_pass: false,
        poll_while_dimming: Some(Duration::from_millis(250)),
        poll_while_visible: Some(Duration::from_secs(2)),
        wake_on_change: true,
    };

    /// The delay after a failure, given the delay after the one before it.
    fn retry_delay(&self, previous: Option<Duration>) -> Duration {
        previous.map_or(self.retry_first, |delay| (delay * 2).min(self.retry_cap))
    }
}

#[derive(Clone, Copy, Debug)]
struct Retry {
    at: Instant,
    delay: Duration,
}

/// What one logic pass asks of the app.
#[derive(Debug, PartialEq)]
struct Pass {
    /// Availability to send to the engine, when it differs from what it last heard.
    report: Option<bool>,
    /// Repaint at once.
    wake_now: bool,
    /// Run another logic pass within this delay.
    wake_after: Option<Duration>,
    /// First failure of a failing run, logged once by the driver.
    warning: Option<String>,
}

pub(crate) struct Overlay<S: OverlaySurface = PlatformSurface> {
    surface: S,
    /// What the engine last heard about the overlay.
    reported: Option<bool>,
    /// The pending retry after a failure.
    retry: Option<Retry>,
    /// The surface is in a failing run whose first error has already been logged.
    failing: bool,
}

impl Default for Overlay {
    fn default() -> Self {
        Self::new()
    }
}

impl Overlay {
    pub(crate) fn new() -> Self {
        Self::with_surface(PlatformSurface::default())
    }
}

impl<S: OverlaySurface> Overlay<S> {
    fn with_surface(surface: S) -> Self {
        Self {
            surface,
            reported: None,
            retry: None,
            failing: false,
        }
    }

    /// Applies `alpha` over the root's monitor. Returns the overlay's availability
    /// when the engine has not heard it yet, for `Command::OverlayAvailable`.
    /// Keeps dimming while the root is hidden, when only logic passes run.
    pub(crate) fn update(
        &mut self,
        ctx: &Context,
        root: &eframe::Frame,
        alpha: f32,
        root_visible: bool,
    ) -> Option<bool> {
        if self.surface.follow(root) {
            self.root_moved();
        }
        let pass = self.step(alpha, root_visible, &Instant::now);
        if let Some(warning) = pass.warning {
            log::warn!("{warning}");
        }
        if let Some(delay) = pass.wake_after {
            ctx.request_repaint_after(delay);
        }
        if pass.wake_now {
            ctx.request_repaint();
        }
        pass.report
    }

    /// Call from every root UI pass.
    pub(crate) fn register(&mut self, ctx: &Context) {
        self.surface.register(ctx);
    }

    /// A different root window gets a fresh attempt.
    fn root_moved(&mut self) {
        self.retry = None;
        self.failing = false;
    }

    /// A pass at a fixed instant, for tests.
    #[cfg(test)]
    fn pass(&mut self, alpha: f32, root_visible: bool, now: Instant) -> Pass {
        self.step(alpha, root_visible, &|| now)
    }

    /// One logic pass. `clock` is read again after a failed `apply`, so a slow
    /// failure still waits out its whole delay.
    fn step(&mut self, alpha: f32, root_visible: bool, clock: &dyn Fn() -> Instant) -> Pass {
        let now = clock();
        let alpha = normalized(alpha);
        let cadence = self.surface.cadence();
        let mut available = false;
        let mut wake_after = None;
        let mut warning = None;
        if self.surface.attached() {
            let due = self.retry.is_none_or(|retry| now >= retry.at);
            if cadence.retry_on_every_pass || due {
                match self.surface.apply(alpha) {
                    Ok(dims) => {
                        available = dims;
                        self.retry = None;
                        if dims || self.surface.cannot_dim_ends_failure() {
                            self.failing = false;
                        }
                    }
                    Err(error) => {
                        if !self.failing {
                            warning = Some(format!("{error:#}"));
                            self.failing = true;
                        }
                        let delay = cadence.retry_delay(self.retry.map(|retry| retry.delay));
                        self.retry = Some(Retry {
                            at: clock() + delay,
                            delay,
                        });
                    }
                }
            }
            // Nothing needs a hidden, idle root to wake up.
            if alpha > 0.0 || root_visible {
                wake_after = match self.retry {
                    // A surface tried on every pass only needs a wake-up after a stall.
                    Some(retry) if cadence.retry_on_every_pass => Some(retry.delay),
                    Some(retry) => Some(retry.at.saturating_duration_since(clock())),
                    None if alpha > 0.0 => cadence.poll_while_dimming,
                    None => cadence.poll_while_visible,
                };
            }
        }
        let changed = self.reported.unwrap_or(false) != available;
        let report = (self.reported != Some(available)).then_some(available);
        self.reported = Some(available);
        Pass {
            report,
            wake_now: changed && cadence.wake_on_change,
            wake_after,
            warning,
        }
    }
}

/// Explains a screen that cannot dim through its own brightness.
pub(super) fn fallback_message(method: DimMethod) -> Option<&'static str> {
    match method {
        DimMethod::Native => None,
        DimMethod::Overlay => Some(
            "This display doesn’t support brightness control. Nightcap will dim it with an overlay instead.",
        ),
        DimMethod::Unavailable => Some("Screen dimming is unavailable on this desktop."),
    }
}

fn normalized(alpha: f32) -> f32 {
    if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use anyhow::anyhow;

    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    /// What the fake does when applied.
    #[derive(Clone, Copy, Debug)]
    enum Outcome {
        Dims,
        CannotDim,
        Fails,
    }

    struct FakeSurface {
        cadence: Cadence,
        attached: bool,
        /// What every apply does until the test changes it.
        outcome: Outcome,
        /// Every alpha the driver applied.
        applied: Vec<f32>,
        /// A test clock that each apply moves forward, and by how much.
        slow: Option<(Rc<Cell<Instant>>, Duration)>,
        /// What the next `follow` returns.
        new_root: bool,
        /// Whether `Ok(false)` ends a failing run (false like the Windows popup).
        cannot_dim_ends_failure: bool,
    }

    impl FakeSurface {
        fn new(cadence: Cadence) -> Self {
            Self {
                cadence,
                attached: true,
                outcome: Outcome::Dims,
                applied: Vec::new(),
                slow: None,
                new_root: false,
                cannot_dim_ends_failure: true,
            }
        }

        fn then(&mut self, outcome: Outcome) {
            self.outcome = outcome;
        }
    }

    impl OverlaySurface for FakeSurface {
        fn cadence(&self) -> Cadence {
            self.cadence
        }

        fn follow(&mut self, _root: &eframe::Frame) -> bool {
            std::mem::take(&mut self.new_root)
        }

        fn attached(&self) -> bool {
            self.attached
        }

        fn apply(&mut self, alpha: f32) -> anyhow::Result<bool> {
            self.applied.push(alpha);
            if let Some((clock, takes)) = &self.slow {
                clock.set(clock.get() + *takes);
            }
            match self.outcome {
                Outcome::Dims => Ok(true),
                Outcome::CannotDim => Ok(false),
                Outcome::Fails => Err(anyhow!("no surface")),
            }
        }

        fn cannot_dim_ends_failure(&self) -> bool {
            self.cannot_dim_ends_failure
        }
    }

    /// Waits out failures with a growing delay, and polls (like X11).
    fn polling() -> Cadence {
        Cadence::POLLING
    }

    /// Tries every pass with a fixed wake-up delay, and never polls (like Windows).
    fn every_pass() -> Cadence {
        Cadence {
            retry_first: 2 * SECOND,
            retry_cap: 2 * SECOND,
            retry_on_every_pass: true,
            poll_while_dimming: None,
            poll_while_visible: None,
            wake_on_change: false,
        }
    }

    fn overlay(cadence: Cadence) -> Overlay<FakeSurface> {
        Overlay::with_surface(FakeSurface::new(cadence))
    }

    #[test]
    fn retry_delay_doubles_until_it_reaches_the_cap() {
        let cadence = polling();
        let mut delay = None;
        for expected in [2, 4, 8, 16, 32, 60, 60] {
            delay = Some(cadence.retry_delay(delay));
            assert_eq!(delay, Some(expected * SECOND));
        }
        assert_eq!(cadence.retry_delay(None), 2 * SECOND);
        let fixed = every_pass();
        assert_eq!(fixed.retry_delay(Some(fixed.retry_first)), 2 * SECOND);
    }

    #[test]
    fn availability_is_reported_once_per_change() {
        let mut overlay = overlay(polling());
        let now = Instant::now();
        let mut reports = Vec::new();
        for outcome in [
            Outcome::Dims,
            Outcome::Dims,
            Outcome::CannotDim,
            Outcome::CannotDim,
            Outcome::Dims,
        ] {
            overlay.surface.then(outcome);
            reports.push(overlay.pass(0.5, true, now).report);
        }
        assert_eq!(
            reports,
            [Some(true), None, Some(false), None, Some(true)],
            "only changes reach the engine"
        );
    }

    #[test]
    fn the_first_pass_reports_even_an_unavailable_overlay() {
        let mut overlay = overlay(polling());
        overlay.surface.then(Outcome::CannotDim);
        let pass = overlay.pass(0.0, true, Instant::now());
        assert_eq!(pass.report, Some(false));
        assert!(!pass.wake_now, "nothing changed from the starting state");
        assert_eq!(overlay.pass(0.0, true, Instant::now()).report, None);
    }

    #[test]
    fn alpha_is_clamped_and_invalid_alpha_hides() {
        let mut overlay = overlay(polling());
        let now = Instant::now();
        for alpha in [-1.0, f32::NAN, f32::INFINITY, 0.4, 3.0] {
            overlay.pass(alpha, true, now);
        }
        assert_eq!(overlay.surface.applied, [0.0, 0.0, 0.0, 0.4, 1.0]);
    }

    #[test]
    fn a_failed_surface_waits_out_a_doubling_delay() {
        let mut overlay = overlay(polling());
        overlay.surface.then(Outcome::Fails);
        let start = Instant::now();
        let pass = overlay.pass(0.5, false, start);
        assert_eq!(pass.report, Some(false));
        assert_eq!(pass.wake_after, Some(2 * SECOND), "wakes for the retry");
        assert_eq!(overlay.surface.applied.len(), 1);

        // Passes before the retry is due leave the surface alone.
        let pass = overlay.pass(0.5, false, start + SECOND);
        assert_eq!(overlay.surface.applied.len(), 1);
        assert_eq!(pass.wake_after, Some(SECOND), "still wakes for the retry");
        assert_eq!(pass.report, None);

        let mut now = start;
        for delay in [2, 4, 8, 16, 32, 60, 60] {
            now += delay * SECOND;
            let before = overlay.surface.applied.len();
            let pass = overlay.pass(0.5, false, now);
            assert_eq!(
                overlay.surface.applied.len(),
                before + 1,
                "retried when due"
            );
            let next = (2 * delay).min(60);
            assert_eq!(pass.wake_after, Some(next * SECOND));
        }
    }

    #[test]
    fn a_surface_that_comes_back_resumes_at_the_current_alpha() {
        let mut overlay = overlay(polling());
        overlay.surface.then(Outcome::Fails);
        let start = Instant::now();
        overlay.pass(0.3, false, start);
        // The fade keeps going while the surface is down.
        overlay.pass(0.5, false, start + SECOND);
        overlay.surface.then(Outcome::Dims);
        let pass = overlay.pass(0.6, false, start + 2 * SECOND);
        assert_eq!(overlay.surface.applied, [0.3, 0.6]);
        assert_eq!(pass.report, Some(true));
        assert!(pass.wake_now, "availability changed");
        assert_eq!(pass.wake_after, Some(Duration::from_millis(250)));

        // Success clears the backoff: the next failure starts over.
        overlay.surface.then(Outcome::Fails);
        let pass = overlay.pass(0.7, false, start + 3 * SECOND);
        assert_eq!(pass.wake_after, Some(2 * SECOND));
    }

    #[test]
    fn a_surface_that_cannot_dim_is_polled_not_backed_off() {
        let mut overlay = overlay(polling());
        overlay.surface.then(Outcome::CannotDim);
        let now = Instant::now();
        for _ in 0..3 {
            let pass = overlay.pass(0.5, false, now);
            assert_eq!(pass.wake_after, Some(Duration::from_millis(250)));
        }
        assert_eq!(overlay.surface.applied.len(), 3, "tried on every pass");
    }

    #[test]
    fn a_slow_failure_waits_out_its_whole_delay() {
        let mut overlay = overlay(polling());
        overlay.surface.then(Outcome::Fails);
        let clock = Rc::new(Cell::new(Instant::now()));
        overlay.surface.slow = Some((Rc::clone(&clock), 2 * SECOND));
        let pass = overlay.step(0.5, false, &|| clock.get());
        assert_eq!(
            pass.wake_after,
            Some(2 * SECOND),
            "counted from the failure"
        );

        // The pass right after the slow failure must not try again.
        overlay.surface.slow = None;
        let pass = overlay.step(0.5, false, &|| clock.get());
        assert_eq!(overlay.surface.applied.len(), 1);
        assert_eq!(pass.wake_after, Some(2 * SECOND));
        clock.set(clock.get() + 2 * SECOND);
        overlay.step(0.5, false, &|| clock.get());
        assert_eq!(overlay.surface.applied.len(), 2, "retried when due");
    }

    #[test]
    fn an_every_pass_surface_wakes_after_its_full_delay_even_after_a_stall() {
        let mut overlay = overlay(every_pass());
        overlay.surface.then(Outcome::Fails);
        // Every read of the clock finds the UI thread a second later.
        let clock = Cell::new(Instant::now());
        let stalling = || {
            clock.set(clock.get() + SECOND);
            clock.get()
        };
        let pass = overlay.step(0.5, false, &stalling);
        assert_eq!(pass.wake_after, Some(2 * SECOND));
    }

    #[test]
    fn a_new_root_window_gets_a_fresh_attempt() {
        let ctx = Context::default();
        let root = eframe::Frame::_new_kittest();
        let mut overlay = overlay(polling());
        overlay.surface.then(Outcome::Fails);
        overlay.update(&ctx, &root, 0.5, false);
        overlay.update(&ctx, &root, 0.5, false);
        assert_eq!(overlay.surface.applied.len(), 1, "backing off");
        overlay.surface.new_root = true;
        overlay.surface.then(Outcome::Dims);
        assert_eq!(overlay.update(&ctx, &root, 0.5, false), Some(true));
        assert_eq!(overlay.surface.applied.len(), 2);
    }

    #[test]
    fn a_hidden_idle_root_is_not_woken() {
        let mut overlay = overlay(polling());
        let now = Instant::now();
        assert_eq!(overlay.pass(0.0, false, now).wake_after, None);
        assert_eq!(
            overlay.pass(0.0, true, now).wake_after,
            Some(2 * SECOND),
            "a visible idle window notices a compositor that comes or goes"
        );
        assert_eq!(
            overlay.pass(0.4, false, now).wake_after,
            Some(Duration::from_millis(250)),
            "a fade keeps polling while the root is hidden"
        );

        // Even a pending retry waits for a reason to wake.
        overlay.surface.then(Outcome::Fails);
        assert_eq!(overlay.pass(0.0, false, now).wake_after, None);
        assert_eq!(
            overlay.pass(0.0, true, now + SECOND).wake_after,
            Some(SECOND)
        );
        assert_eq!(
            overlay.surface.applied.len(),
            4,
            "the hidden pass still applied"
        );
    }

    #[test]
    fn a_detached_surface_is_unavailable_and_never_polled() {
        let mut overlay = overlay(polling());
        overlay.surface.attached = false;
        let pass = overlay.pass(0.5, true, Instant::now());
        assert_eq!(
            pass,
            Pass {
                report: Some(false),
                wake_now: false,
                wake_after: None,
                warning: None,
            }
        );
        assert!(overlay.surface.applied.is_empty());

        overlay.surface.attached = true;
        assert_eq!(overlay.pass(0.5, true, Instant::now()).report, Some(true));
        overlay.surface.attached = false;
        let pass = overlay.pass(0.5, true, Instant::now());
        assert_eq!(pass.report, Some(false));
        assert!(pass.wake_now, "losing the overlay repaints at once");
    }

    #[test]
    fn an_every_pass_surface_retries_each_pass_and_wakes_after_a_fixed_delay() {
        let mut overlay = overlay(every_pass());
        overlay.surface.then(Outcome::Fails);
        let now = Instant::now();
        for _ in 0..3 {
            let pass = overlay.pass(0.5, false, now);
            assert_eq!(
                pass.wake_after,
                Some(2 * SECOND),
                "wakes a paused hidden app"
            );
            assert!(!pass.wake_now);
        }
        assert_eq!(overlay.surface.applied.len(), 3);

        // Nothing to dim: the surface reports itself and nothing wakes.
        overlay.surface.then(Outcome::CannotDim);
        let pass = overlay.pass(0.0, true, now);
        assert_eq!(pass.wake_after, None);
        assert_eq!(pass.report, None, "still unavailable");
        // An alpha too small to show is nothing to dim either.
        let pass = overlay.pass(0.001, false, now);
        assert_eq!(pass.wake_after, None);
        assert_eq!(pass.report, None);

        overlay.surface.then(Outcome::Dims);
        let pass = overlay.pass(0.5, true, now);
        assert_eq!(pass.report, Some(true));
        assert_eq!(pass.wake_after, None, "a working surface is not polled");
    }

    #[test]
    fn a_failing_surface_warns_once_until_an_attempt_works_or_it_moves() {
        let mut overlay = overlay(every_pass());
        let now = Instant::now();
        overlay.surface.then(Outcome::Fails);
        assert_eq!(
            overlay.pass(0.5, false, now).warning.as_deref(),
            Some("no surface")
        );
        assert_eq!(overlay.pass(0.5, false, now).warning, None);

        // An attempt that works but cannot dim (an X11 desktop without a
        // compositor) ends the run, so a later failure is logged.
        overlay.surface.then(Outcome::CannotDim);
        assert_eq!(overlay.pass(0.5, false, now).warning, None);
        overlay.surface.then(Outcome::Fails);
        assert_eq!(
            overlay.pass(0.5, false, now).warning.as_deref(),
            Some("no surface")
        );

        // So does one that dims.
        overlay.surface.then(Outcome::Dims);
        assert_eq!(overlay.pass(0.5, false, now).warning, None);
        overlay.surface.then(Outcome::Fails);
        assert_eq!(
            overlay.pass(0.5, false, now).warning.as_deref(),
            Some("no surface")
        );
        assert_eq!(overlay.pass(0.5, false, now).warning, None);

        // Moving to a new root window also starts a fresh run.
        overlay.root_moved();
        assert_eq!(
            overlay.pass(0.5, false, now).warning.as_deref(),
            Some("no surface")
        );
    }

    #[test]
    fn a_popup_hidden_after_a_failure_stays_in_the_failing_run() {
        let mut overlay = overlay(every_pass());
        overlay.surface.cannot_dim_ends_failure = false;
        let now = Instant::now();
        overlay.surface.then(Outcome::Fails);
        assert_eq!(
            overlay.pass(0.5, false, now).warning.as_deref(),
            Some("no surface")
        );

        // Hiding a failed popup reports the failure as Ok(false), which must not
        // re-arm the warning for the next failed show.
        overlay.surface.then(Outcome::CannotDim);
        assert_eq!(overlay.pass(0.0, false, now).warning, None);
        overlay.surface.then(Outcome::Fails);
        assert_eq!(overlay.pass(0.5, false, now).warning, None);

        // Only showing the window again ends the run.
        overlay.surface.then(Outcome::Dims);
        assert_eq!(overlay.pass(0.5, false, now).warning, None);
        overlay.surface.then(Outcome::Fails);
        assert_eq!(
            overlay.pass(0.5, false, now).warning.as_deref(),
            Some("no surface")
        );
    }
}
