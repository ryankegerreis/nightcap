//! The timer controls every surface shares: the tray menu and the main window.
//!
//! A surface reads the timer's state only to draw itself. Each control sends the
//! request its label shows, so a Pause item asks to pause and a Resume item asks to
//! resume, and never checks whether the request may still apply. The engine applies
//! each request in the states where it makes sense and ignores it otherwise (see
//! `engine::Command`), at the moment it handles it, so a request racing another
//! surface cannot act on a stale state.

use std::time::Duration;

use crate::engine::{Command, EngineHandle};

/// How much "+15 Minutes" adds to a running or paused timer.
pub const EXTEND_MINUTES: u32 = 15;

/// What a person asked the timer to do, from any surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerRequest {
    /// Starts a timer of this length while idle.
    Start(Duration),
    /// Pauses a running timer that has time left.
    Pause,
    /// Resumes a paused timer.
    Resume,
    /// Adds `EXTEND_MINUTES` to a running or paused timer.
    Extend,
    /// Ends any timer that is not idle, finishing ones included.
    Cancel,
}

/// Sending returns nothing: whether a request took effect is decided on the engine
/// thread, and shows up in the snapshot and its repaint hook. Answering here would
/// block the caller, often the tray's event thread, on the engine.
pub trait TimerControls {
    fn request(&self, request: TimerRequest);
}

impl TimerControls for EngineHandle {
    fn request(&self, request: TimerRequest) {
        let command = match request {
            TimerRequest::Start(duration) => Command::Start { duration },
            TimerRequest::Pause => Command::Pause,
            TimerRequest::Resume => Command::Resume,
            TimerRequest::Extend => Command::AddMinutes(EXTEND_MINUTES),
            TimerRequest::Cancel => Command::Cancel,
        };
        if let Err(error) = self.send(command) {
            log::warn!("Timer command failed: {error}");
        }
    }
}

/// A stand-in for the engine that records each request, for surface tests.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<TimerRequest>>>);

#[cfg(test)]
impl Recorder {
    /// The requests since the last call.
    pub(crate) fn take(&self) -> Vec<TimerRequest> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[cfg(test)]
impl TimerControls for Recorder {
    fn request(&self, request: TimerRequest) {
        self.0.lock().unwrap().push(request);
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

        fn ask(&self, requests: &[TimerRequest]) {
            for request in requests {
                self.engine.request(*request);
            }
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
            use TimerRequest::*;
            match state {
                TimerState::Idle => {}
                TimerState::Running => self.ask(&[Start(30 * MINUTE)]),
                TimerState::Paused => self.ask(&[Start(30 * MINUTE), Pause]),
                // A zero-length timer ends at once and its (mock) end action succeeds.
                TimerState::Finishing => self.ask(&[Start(Duration::ZERO)]),
            }
            assert_eq!(self.settle().state, state);
        }
    }

    #[test]
    fn each_control_takes_effect_only_where_it_makes_sense() {
        use TimerRequest::*;
        use TimerState::*;
        let extended = 30 * MINUTE + Duration::from_secs(u64::from(EXTEND_MINUTES) * 60);
        // From each state: the state after the request, and its total length.
        let cases = [
            (Start(10 * MINUTE), Idle, Running, 10 * MINUTE),
            (Start(10 * MINUTE), Running, Running, 30 * MINUTE),
            (Start(10 * MINUTE), Paused, Paused, 30 * MINUTE),
            (Start(10 * MINUTE), Finishing, Finishing, Duration::ZERO),
            (Pause, Idle, Idle, Duration::ZERO),
            (Pause, Running, Paused, 30 * MINUTE),
            (Pause, Paused, Paused, 30 * MINUTE),
            (Pause, Finishing, Finishing, Duration::ZERO),
            (Resume, Idle, Idle, Duration::ZERO),
            (Resume, Running, Running, 30 * MINUTE),
            (Resume, Paused, Running, 30 * MINUTE),
            (Resume, Finishing, Finishing, Duration::ZERO),
            (Extend, Idle, Idle, Duration::ZERO),
            (Extend, Running, Running, extended),
            (Extend, Paused, Paused, extended),
            (Extend, Finishing, Finishing, Duration::ZERO),
            (Cancel, Idle, Idle, Duration::ZERO),
            (Cancel, Running, Idle, Duration::ZERO),
            (Cancel, Paused, Idle, Duration::ZERO),
            (Cancel, Finishing, Idle, Duration::ZERO),
        ];
        for (request, from, to, total) in cases {
            let mut worker = Worker::new();
            worker.enter(from);
            let starts = worker.engine.starts();
            worker.ask(&[request]);
            let after = worker.settle();
            let case = format!("{request:?} while {from:?}");
            assert_eq!(after.state, to, "{case}");
            assert_eq!(after.total, total, "{case}");
            let started: Vec<_> = starts.try_iter().collect();
            let expected = matches!((request, from), (Start(_), Idle)).then_some(TimerStarted {
                length: 10 * MINUTE,
            });
            assert_eq!(started, Vec::from_iter(expected), "{case}");
        }
    }

    /// The window and the tray can both send what they show before the engine
    /// handles either: two Pause clicks pause, and two Resume clicks resume.
    #[test]
    fn repeated_pause_or_resume_requests_keep_the_direction_asked_for() {
        use TimerRequest::*;
        for (from, requests, expected) in [
            (TimerState::Running, [Pause, Pause], TimerState::Paused),
            (TimerState::Paused, [Resume, Resume], TimerState::Running),
        ] {
            let mut worker = Worker::new();
            worker.enter(from);
            worker.ask(&requests);
            assert_eq!(worker.settle().state, expected, "{requests:?}");
        }
    }

    /// Two surfaces that both showed an idle timer can each ask to start one. The
    /// first starts and the second is ignored, as any Start is while a timer runs:
    /// the timer the surfaces then show is the one that started, never one that
    /// was swapped out (and its levels restored) a moment later.
    #[test]
    fn of_two_starts_sent_while_idle_the_first_wins() {
        let mut worker = Worker::new();
        let starts = worker.engine.starts();
        worker.ask(&[
            TimerRequest::Start(30 * MINUTE),
            TimerRequest::Start(45 * MINUTE),
        ]);
        assert_eq!(worker.settle().total, 30 * MINUTE);
        let lengths: Vec<_> = starts.try_iter().map(|started| started.length).collect();
        assert_eq!(lengths, [30 * MINUTE]);
    }

    #[test]
    fn starts_reach_every_subscriber_in_order_and_dropped_ones_unsubscribe() {
        use TimerRequest::*;
        let mut worker = Worker::new();
        let (first, dropped) = (worker.engine.starts(), worker.engine.starts());
        drop(dropped);
        worker.ask(&[Start(30 * MINUTE), Extend, Cancel, Start(45 * MINUTE)]);
        worker.settle();
        let lengths: Vec<_> = first.try_iter().map(|started| started.length).collect();
        assert_eq!(lengths, [30 * MINUTE, 45 * MINUTE]);
        // A subscriber hears only the starts after it subscribed.
        let late = worker.engine.starts();
        worker.settle();
        assert_eq!(late.try_recv(), Err(mpsc::TryRecvError::Empty));
    }

    /// After shutdown no timer can start, so every subscriber, old or new, hears the
    /// starts already sent and then a disconnect, while other handles still exist.
    #[test]
    fn shutdown_ends_every_start_stream_after_its_last_start() {
        let worker = Worker::new();
        let other = worker.engine.clone();
        let starts = worker.engine.starts();
        worker.ask(&[TimerRequest::Start(30 * MINUTE)]);
        worker.engine.shutdown();
        let wait = Duration::from_secs(5);
        assert_eq!(
            starts.recv_timeout(wait).map(|started| started.length),
            Ok(30 * MINUTE)
        );
        assert_eq!(
            starts.recv_timeout(wait),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert_eq!(
            other.starts().recv_timeout(wait),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
