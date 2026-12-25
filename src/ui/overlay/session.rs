//! A Linux overlay driven by a thread of its own. The app hands the thread what to
//! show and returns at once, so no egui pass waits on the display server. The thread
//! wakes the app only when the overlay's availability changes: waking a visible
//! window redraws all of it, far too costly for a poll.

use std::{
    os::fd::{AsFd, OwnedFd},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread::JoinHandle,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, ensure};
use eframe::egui;
use rustix::{
    event::{EventfdFlags, PollFd, PollFlags, Timespec},
    io::Errno,
};

/// Requests a root pass from an overlay's thread, through whichever egui context the
/// app has now: reopening the window makes a new one.
#[derive(Clone, Default)]
pub(super) struct AppWaker(Arc<Mutex<Option<egui::Context>>>);

impl AppWaker {
    pub(super) fn follow(&self, ctx: &egui::Context) {
        let mut current = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if current.as_ref() != Some(ctx) {
            *current = Some(ctx.clone());
        }
    }

    fn wake(&self) {
        // Cloned first: a repaint request calls back into eframe.
        let ctx = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(ctx) = ctx {
            ctx.request_repaint_of(egui::ViewportId::ROOT);
        }
    }
}

/// What the app asks an overlay to show.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Target {
    /// Within `0.0..=1.0`; zero hides the overlay.
    pub alpha: f32,
    /// The middle of the main window on the X11 screen, where known.
    pub center: Option<(i32, i32)>,
}

struct State {
    target: Target,
    /// A new fade can replace a zero target before Wayland resets closed outputs.
    pending_hide: bool,
    quit: bool,
    available: bool,
    /// Why the thread stopped, until the app takes it.
    failure: Option<anyhow::Error>,
}

/// The thread's side of a [`Session`].
pub(super) struct Link {
    state: Mutex<State>,
    /// An eventfd that wakes the thread.
    wake: OwnedFd,
    app: AppWaker,
}

/// Why [`Link::wait`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Woken {
    /// The display server's socket has something to read, or has closed.
    pub readable: bool,
    /// Nothing happened for the whole timeout.
    pub timed_out: bool,
}

impl Link {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take any intervening hide together with the latest target, or stop on quit.
    pub(super) fn target(&self) -> Option<(Target, bool)> {
        let mut state = self.state();
        (!state.quit).then(|| (state.target, std::mem::take(&mut state.pending_hide)))
    }

    /// Records whether the overlay can dim, waking the app when that changed.
    pub(super) fn report(&self, available: bool) {
        let changed = std::mem::replace(&mut self.state().available, available) != available;
        if changed {
            self.app.wake();
        }
    }

    /// Waits for the display server's `socket`, the app, or `timeout`.
    pub(super) fn wait(
        &self,
        socket: impl AsFd,
        interest: PollFlags,
        timeout: Option<Duration>,
    ) -> Result<Woken> {
        let timeout = timeout.map(Timespec::try_from).transpose()?;
        let mut fds = [
            PollFd::new(&socket, interest),
            PollFd::new(&self.wake, PollFlags::IN),
        ];
        match rustix::event::poll(&mut fds, timeout.as_ref()) {
            Ok(0) => {
                return Ok(Woken {
                    readable: false,
                    timed_out: true,
                });
            }
            Ok(_) => {}
            Err(Errno::INTR) => {
                return Ok(Woken {
                    readable: false,
                    timed_out: false,
                });
            }
            Err(error) => return Err(error).context("waiting for display server events"),
        }
        if fds[1].revents().contains(PollFlags::IN) {
            let mut count = [0; 8];
            let _ = rustix::io::read(&self.wake, &mut count);
        }
        Ok(Woken {
            readable: fds[0]
                .revents()
                .intersects(PollFlags::IN | PollFlags::ERR | PollFlags::HUP),
            timed_out: false,
        })
    }

    fn wake(&self) {
        // A full counter already wakes the thread.
        let _ = rustix::io::write(&self.wake, &1u64.to_ne_bytes());
    }
}

/// One connection to the display server and the thread that drives it. Dropping it
/// removes the overlay; the display server also removes it if the process dies.
pub(super) struct Session {
    link: Arc<Link>,
    thread: Option<JoinHandle<()>>,
}

impl Session {
    /// Runs `drive` on a thread named `name` until it returns. It must return soon
    /// after [`Link::target`] does `None`; an error reaches the app's next `apply`.
    pub(super) fn spawn(
        name: &str,
        app: &AppWaker,
        target: Target,
        available: bool,
        drive: impl FnOnce(&Link) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let wake = rustix::event::eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
            .context("creating the overlay's wake-up")?;
        let link = Arc::new(Link {
            state: Mutex::new(State {
                target,
                pending_hide: false,
                quit: false,
                available,
                failure: None,
            }),
            wake,
            app: app.clone(),
        });
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn({
                let link = Arc::clone(&link);
                move || {
                    // A panic must reach the app too, or it would wait for an overlay
                    // that is gone.
                    let ended = catch_unwind(AssertUnwindSafe(|| drive(&link)))
                        .unwrap_or_else(|_| Err(anyhow!("the overlay's thread panicked")));
                    if let Err(error) = ended {
                        link.state().failure = Some(error);
                        link.app.wake();
                    }
                }
            })
            .context("starting the overlay's thread")?;
        Ok(Self {
            link,
            thread: Some(thread),
        })
    }

    /// Hands `target` to the thread. Returns whether the overlay can dim, or the
    /// error that stopped the thread.
    pub(super) fn apply(&self, target: Target) -> Result<bool> {
        let mut state = self.link.state();
        if let Some(failure) = state.failure.take() {
            return Err(failure);
        }
        ensure!(
            self.thread
                .as_ref()
                .is_some_and(|thread| !thread.is_finished()),
            "the overlay's thread stopped"
        );
        let changed = std::mem::replace(&mut state.target, target) != target;
        state.pending_hide |= changed && target.alpha == 0.0;
        let available = state.available;
        drop(state);
        if changed {
            self.link.wake();
        }
        Ok(available)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.link.state().quit = true;
        self.link.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{os::unix::net::UnixStream, sync::mpsc, time::Instant};

    use super::*;

    const LONG: Duration = Duration::from_secs(5);

    /// An app waker that reports each requested root repaint.
    fn app() -> (AppWaker, mpsc::Receiver<()>) {
        let (sender, wakes) = mpsc::channel();
        let ctx = egui::Context::default();
        ctx.set_request_repaint_callback(move |_| {
            let _ = sender.send(());
        });
        let app = AppWaker::default();
        app.follow(&ctx);
        (app, wakes)
    }

    #[test]
    fn the_thread_follows_the_target_and_reports_only_changes() {
        let (app, wakes) = app();
        let (_peer, socket) = UnixStream::pair().unwrap();
        let (seen, targets) = mpsc::channel();
        let session = Session::spawn("test", &app, Target::default(), true, move |link| {
            while let Some((target, _)) = link.target() {
                link.report(target.alpha < 0.5);
                seen.send(target.alpha).unwrap();
                link.wait(&socket, PollFlags::IN, None)?;
            }
            Ok(())
        })
        .unwrap();
        let at = |alpha| Target {
            alpha,
            center: None,
        };
        assert_eq!(targets.recv_timeout(LONG), Ok(0.0));
        assert!(session.apply(at(0.25)).unwrap());
        assert_eq!(targets.recv_timeout(LONG), Ok(0.25));
        assert!(wakes.try_recv().is_err(), "nothing changed for the app");
        // The same target does not even wake the thread.
        assert!(session.apply(at(0.25)).unwrap());
        assert!(targets.recv_timeout(Duration::from_millis(50)).is_err());

        session.apply(at(0.75)).unwrap();
        wakes.recv_timeout(LONG).unwrap();
        assert!(!session.apply(at(0.75)).unwrap());
        drop(session);
        assert!(targets.iter().eq([0.75]), "the thread has ended");
    }

    #[test]
    fn a_failure_wakes_the_app_and_is_returned_once_applied() {
        let (app, wakes) = app();
        let session = Session::spawn("test", &app, Target::default(), true, |_| {
            anyhow::bail!("the display server went away")
        })
        .unwrap();
        wakes.recv_timeout(LONG).unwrap();
        let error = session.apply(Target::default()).unwrap_err();
        assert_eq!(error.to_string(), "the display server went away");
    }

    #[test]
    fn a_panic_wakes_the_app_and_fails_the_next_apply() {
        let (app, wakes) = app();
        let session = Session::spawn("test", &app, Target::default(), true, |_| {
            panic!("a bug in the overlay")
        })
        .unwrap();
        wakes.recv_timeout(LONG).unwrap();
        let error = session.apply(Target::default()).unwrap_err();
        assert_eq!(error.to_string(), "the overlay's thread panicked");
    }

    #[test]
    fn waiting_ends_for_the_socket_or_the_timeout() {
        let (peer, socket) = UnixStream::pair().unwrap();
        let link = Link {
            state: Mutex::new(State {
                target: Target::default(),
                pending_hide: false,
                quit: false,
                available: false,
                failure: None,
            }),
            wake: rustix::event::eventfd(0, EventfdFlags::NONBLOCK).unwrap(),
            app: AppWaker::default(),
        };
        let started = Instant::now();
        let short = Some(Duration::from_millis(20));
        let woken = link.wait(&socket, PollFlags::IN, short).unwrap();
        assert!(!woken.readable && woken.timed_out);
        assert!(started.elapsed() >= Duration::from_millis(20));
        link.wake();
        let woken = link.wait(&socket, PollFlags::IN, None).unwrap();
        assert!(!woken.readable && !woken.timed_out, "the app woke it");
        drop(peer);
        let woken = link.wait(&socket, PollFlags::IN, None).unwrap();
        assert!(woken.readable, "a closed socket is reported");
    }
}
