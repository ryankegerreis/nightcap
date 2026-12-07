//! The timer controls every surface shares: the tray menu and the main window.
//!
//! A surface says what the person asked for and never reads the timer's state to
//! decide whether it may. The engine applies each request in the states where it
//! makes sense and ignores it otherwise (see `engine::Command`), at the moment it
//! handles it, so a request racing another surface cannot act on a stale state.

use std::time::Duration;

use crate::engine::{Command, EngineHandle};

/// How much "+15 Minutes" adds to a running or paused timer.
pub const EXTEND_MINUTES: u32 = 15;

/// The controls return nothing: whether a request took effect is decided on the
/// engine thread, and shows up in the snapshot and its repaint hook. Answering here
/// would block the caller, often the tray's event thread, on the engine.
pub trait TimerControls {
    /// Starts a timer of this length while idle.
    fn start(&self, duration: Duration);
    /// Pauses a running timer that has time left, or resumes a paused one.
    fn toggle_pause(&self);
    /// Adds `EXTEND_MINUTES` to a running or paused timer.
    fn extend(&self);
    /// Ends any timer that is not idle, finishing ones included.
    fn cancel(&self);
}

impl TimerControls for EngineHandle {
    fn start(&self, duration: Duration) {
        request(self, Command::Start { duration });
    }

    fn toggle_pause(&self) {
        request(self, Command::TogglePause);
    }

    fn extend(&self) {
        request(self, Command::AddMinutes(EXTEND_MINUTES));
    }

    fn cancel(&self) {
        request(self, Command::Cancel);
    }
}

fn request(engine: &EngineHandle, command: Command) {
    if let Err(error) = engine.send(command) {
        log::warn!("Timer command failed: {error}");
    }
}

/// A stand-in for the engine that records each request, for surface tests.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<Call>>>);

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Call {
    Start(Duration),
    TogglePause,
    Extend,
    Cancel,
}

#[cfg(test)]
impl Recorder {
    /// The requests since the last call.
    pub(crate) fn take(&self) -> Vec<Call> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }

    fn record(&self, call: Call) {
        self.0.lock().unwrap().push(call);
    }
}

#[cfg(test)]
impl TimerControls for Recorder {
    fn start(&self, duration: Duration) {
        self.record(Call::Start(duration));
    }

    fn toggle_pause(&self) {
        self.record(Call::TogglePause);
    }

    fn extend(&self) {
        self.record(Call::Extend);
    }

    fn cancel(&self) {
        self.record(Call::Cancel);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Instant;

    use super::*;
    use crate::dimming::DimMethod;
    use crate::engine::{Engine, Snapshot, TimerStarted, TimerState};
    use crate::platform::{Backends, fallback::MockPower};
    use crate::settings::Settings;

    const MINUTE: Duration = Duration::from_secs(60);

    /// A real worker. Without a brightness backend, overlay availability flips the
    /// dimming method, which `settle` uses to know every earlier request was handled.
    struct Worker {
        engine: EngineHandle,
    }

    impl Worker {
        fn new() -> Self {
            let backends = Backends {
                brightness: None,
                volume: None,
                power: Box::new(MockPower::default()),
                hibernate_supported: false,
            };
            let engine = Engine::spawn(Settings::default(), backends, Box::new(|| {})).unwrap();
            Self { engine }
        }

        /// Commands are handled in order, so once this flip shows, so has the rest.
        fn settle(&mut self) -> Snapshot {
            let overlay = self.engine.snapshot().dimming.method != DimMethod::Overlay;
            self.engine
                .send(Command::OverlayAvailable(overlay))
                .unwrap();
            let method = if overlay {
                DimMethod::Overlay
            } else {
                DimMethod::Unavailable
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let snapshot = self.engine.snapshot();
                if snapshot.dimming.method == method {
                    return snapshot;
                }
                assert!(Instant::now() < deadline, "worker stalled: {snapshot:?}");
                std::thread::yield_now();
            }
        }

        /// Reaches `state` through the controls alone.
        fn enter(&mut self, state: TimerState) {
            match state {
                TimerState::Idle => {}
                TimerState::Running => self.engine.start(30 * MINUTE),
                TimerState::Paused => {
                    self.engine.start(30 * MINUTE);
                    self.engine.toggle_pause();
                }
                // A zero-length timer ends at once and its (mock) end action succeeds.
                TimerState::Finishing => self.engine.start(Duration::ZERO),
            }
            assert_eq!(self.settle().state, state);
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Intent {
        Start,
        TogglePause,
        Extend,
        Cancel,
    }

    #[test]
    fn each_control_takes_effect_only_where_it_makes_sense() {
        use Intent::*;
        use TimerState::*;
        let extended = 30 * MINUTE + Duration::from_secs(u64::from(EXTEND_MINUTES) * 60);
        // From each state: the state after the request, and its total length.
        let cases = [
            (Start, Idle, Running, 10 * MINUTE),
            (Start, Running, Running, 30 * MINUTE),
            (Start, Paused, Paused, 30 * MINUTE),
            (Start, Finishing, Finishing, Duration::ZERO),
            (TogglePause, Idle, Idle, Duration::ZERO),
            (TogglePause, Running, Paused, 30 * MINUTE),
            (TogglePause, Paused, Running, 30 * MINUTE),
            (TogglePause, Finishing, Finishing, Duration::ZERO),
            (Extend, Idle, Idle, Duration::ZERO),
            (Extend, Running, Running, extended),
            (Extend, Paused, Paused, extended),
            (Extend, Finishing, Finishing, Duration::ZERO),
            (Cancel, Idle, Idle, Duration::ZERO),
            (Cancel, Running, Idle, Duration::ZERO),
            (Cancel, Paused, Idle, Duration::ZERO),
            (Cancel, Finishing, Idle, Duration::ZERO),
        ];
        for (intent, from, to, total) in cases {
            let mut worker = Worker::new();
            worker.enter(from);
            let starts = worker.engine.starts();
            match intent {
                Start => worker.engine.start(10 * MINUTE),
                TogglePause => worker.engine.toggle_pause(),
                Extend => worker.engine.extend(),
                Cancel => worker.engine.cancel(),
            }
            let after = worker.settle();
            let case = format!("{intent:?} while {from:?}");
            assert_eq!(after.state, to, "{case}");
            assert_eq!(after.total, total, "{case}");
            let started: Vec<_> = starts.try_iter().collect();
            let expected = matches!((intent, from), (Start, Idle)).then_some(TimerStarted {
                length: 10 * MINUTE,
            });
            assert_eq!(started, Vec::from_iter(expected), "{case}");
        }
    }

    #[test]
    fn starts_reach_every_subscriber_in_order_and_dropped_ones_unsubscribe() {
        let mut worker = Worker::new();
        let (first, dropped) = (worker.engine.starts(), worker.engine.starts());
        drop(dropped);
        worker.engine.start(30 * MINUTE);
        worker.engine.extend();
        worker.engine.cancel();
        worker.engine.start(45 * MINUTE);
        worker.settle();
        let lengths: Vec<_> = first.try_iter().map(|started| started.length).collect();
        assert_eq!(lengths, [30 * MINUTE, 45 * MINUTE]);
        // A subscriber hears only the starts after it subscribed.
        let late = worker.engine.starts();
        worker.settle();
        assert_eq!(late.try_recv(), Err(mpsc::TryRecvError::Empty));
    }
}
