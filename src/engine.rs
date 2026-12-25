//! Clock-driven timer state machine and its independent worker thread.

use std::{
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

use crate::{
    dimming::{DimStatus, ScreenDimming},
    fade::FadePlan,
    platform::Backends,
    restore::RestoreRetry,
    settings::Settings,
    volume::VolumeFade,
};

/// How often a fade steps, and how often a finished timer looks for a wake.
const TICK_INTERVAL: Duration = Duration::from_millis(250);
/// The longest wait while a timer is not idle. Well under `WAKE_THRESHOLD`, which
/// compares the wall clock between ticks.
const SLOW_TICK: Duration = Duration::from_secs(1);
/// Overlay opacity steps worth a redraw: finer than 8-bit displays can show, and
/// far coarser than a long fade's ticks.
const OVERLAY_STEPS: f32 = 1024.0;
const WAKE_THRESHOLD: Duration = Duration::from_secs(30);
const FINISHING_WAKE_THRESHOLD: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug)]
pub struct ClockReading {
    pub monotonic: Duration,
    pub wall: SystemTime,
}

pub trait Clock: Send {
    fn now(&self) -> ClockReading;

    /// Mock scenarios can shorten real sleeps without changing timer time.
    #[cfg(any(test, feature = "testing"))]
    fn max_worker_wait(&self) -> Duration {
        Duration::MAX
    }

    /// Convert timer time to real time for the displayed end time.
    fn wall_duration(&self, duration: Duration) -> Duration {
        duration
    }
}

pub struct SystemClock {
    origin: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn now(&self) -> ClockReading {
        ClockReading {
            monotonic: self.origin.elapsed(),
            wall: SystemTime::now(),
        }
    }
}

/// Speeds up timer time without speeding up wall time (and falsely detecting wake).
pub struct SpeedClock<C> {
    clock: C,
    speed: f64,
}

impl<C: Clock> SpeedClock<C> {
    pub fn new(clock: C, speed: f64) -> anyhow::Result<Self> {
        anyhow::ensure!(
            speed.is_finite() && speed > 0.0,
            "speed must be finite and positive"
        );
        Ok(Self { clock, speed })
    }
}

impl<C: Clock> Clock for SpeedClock<C> {
    fn now(&self) -> ClockReading {
        let mut reading = self.clock.now();
        reading.monotonic =
            Duration::try_from_secs_f64(reading.monotonic.as_secs_f64() * self.speed)
                .unwrap_or(Duration::MAX);
        reading
    }

    fn wall_duration(&self, duration: Duration) -> Duration {
        self.clock.wall_duration(
            Duration::try_from_secs_f64(duration.as_secs_f64() / self.speed)
                .unwrap_or(Duration::MAX),
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TimerState {
    #[default]
    Idle,
    Running,
    Paused,
    Finishing,
}

/// Each timer command takes effect only in the states where it makes sense and is
/// ignored otherwise, so a surface can send it without reading the state first:
/// `Start` while idle, `Pause` while running with time left, `Resume` while paused,
/// `AddMinutes` while running or paused, and `Cancel` while not idle. Of two queued
/// `Start`s the first wins, and a second `Cancel` leaves a failed restore to its
/// retry schedule. `crate::controls::TimerControls` wraps them for surfaces.
#[derive(Clone, Debug)]
pub enum Command {
    Start {
        duration: Duration,
    },
    Pause,
    Resume,
    Cancel,
    AddMinutes(u32),
    UpdateSettings(Settings),
    /// Whether the UI can currently draw the dimming overlay.
    OverlayAvailable(bool),
    SystemWoke,
    Shutdown,
}

/// Percent fields use `0.0..=100.0`; `None` means no level has been applied yet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub state: TimerState,
    /// The timer's length so far, including added minutes.
    pub total: Duration,
    pub remaining: Duration,
    pub ends_at: Option<chrono::DateTime<chrono::Local>>,
    pub dimming: DimStatus,
    pub volume_percent: Option<f32>,
    pub volume_supported: bool,
    pub hibernate_supported: bool,
    pub last_error: Option<String>,
}

impl Snapshot {
    /// Whole seconds shown in the menu bar. A partial second rounds up so the
    /// title reaches zero only when the timer does.
    pub(crate) fn menu_seconds(&self) -> u64 {
        self.remaining
            .as_secs()
            .saturating_add(u64::from(self.remaining.subsec_nanos() != 0))
    }

    /// Whether a surface would draw `self` and `previous` differently. The snapshot
    /// itself changes on every tick; redrawing that often costs far more than the
    /// tick. The countdown ring advances with the displayed second.
    fn looks_different(&self, previous: &Self, window_visible: bool) -> bool {
        // All that a hidden window's tray and overlay show.
        if self.state != previous.state
            || self.menu_seconds() != previous.menu_seconds()
            || overlay_step(self.dimming.overlay_alpha)
                != overlay_step(previous.dimming.overlay_alpha)
        {
            return true;
        }
        let whole = |percent: Option<f32>| percent.map(f32::round);
        let minute = |snapshot: &Self| {
            snapshot
                .ends_at
                .map(|ends_at| ends_at.timestamp().div_euclid(60))
        };
        window_visible
            && (self.total != previous.total
                || self.dimming.method != previous.dimming.method
                || whole(self.dimming.percent) != whole(previous.dimming.percent)
                || whole(self.volume_percent) != whole(previous.volume_percent)
                || self.volume_supported != previous.volume_supported
                || minute(self) != minute(previous)
                || self.last_error != previous.last_error)
    }
}

/// Zero, which hides the overlay, is a step of its own.
fn overlay_step(alpha: f32) -> Option<u32> {
    (alpha > 0.0).then(|| (alpha * OVERLAY_STEPS).round() as u32)
}

/// A timer the engine started, whichever surface asked for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerStarted {
    /// The length it was started with. Adding minutes later does not change it.
    pub length: Duration,
}

/// Everyone who asked to hear about timer starts. Shared by the engine and its handles.
/// `None` once the engine has shut down and can start no more timers.
#[derive(Clone)]
struct StartListeners(Arc<Mutex<Option<Vec<mpsc::Sender<TimerStarted>>>>>);

impl Default for StartListeners {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Some(Vec::new()))))
    }
}

impl StartListeners {
    /// After `close`, the receiver is already disconnected.
    fn subscribe(&self) -> mpsc::Receiver<TimerStarted> {
        let (sender, receiver) = mpsc::channel();
        if let Some(listeners) = self.lock().as_mut() {
            listeners.push(sender);
        }
        receiver
    }

    /// Dropped receivers unsubscribe.
    fn announce(&self, started: TimerStarted) {
        if let Some(listeners) = self.lock().as_mut() {
            listeners.retain(|listener| listener.send(started).is_ok());
        }
    }

    /// Disconnects every receiver once it has drained the starts already sent.
    fn close(&self) {
        self.lock().take();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Vec<mpsc::Sender<TimerStarted>>>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// Cloning retains the worker; dropping the last handle shuts it down and joins it.
#[derive(Clone)]
pub struct EngineHandle {
    inner: Arc<HandleInner>,
}

struct HandleInner {
    sender: mpsc::Sender<Command>,
    snapshot: Arc<Mutex<Snapshot>>,
    starts: StartListeners,
    window_visible: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl EngineHandle {
    pub fn send(&self, command: Command) -> Result<(), mpsc::SendError<Command>> {
        self.inner.sender.send(command)
    }

    /// Stop the worker and wait for level restoration, even when other handles exist.
    pub fn shutdown(&self) {
        self.inner.shutdown();
    }

    /// Every timer started from now on, from any surface, in order. Subscribe before
    /// handing the engine to a surface to hear about all of them. The stream ends
    /// (the receiver disconnects) after the last start once the engine shuts down,
    /// and a receiver taken after that is disconnected at once.
    ///
    /// Unread starts queue without bound, one small value per timer a person
    /// started; a subscriber that wants only the latest takes the last one queued.
    pub fn starts(&self) -> mpsc::Receiver<TimerStarted> {
        self.inner.starts.subscribe()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.inner
            .snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// The root window's visibility. Hidden timers still run; the worker just
    /// skips UI wakes that would not change the tray or the dimming overlay.
    pub fn set_window_visible(&self, visible: bool) {
        self.inner.window_visible.store(visible, Ordering::Relaxed);
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn window_visible(&self) -> bool {
        self.inner.window_visible.load(Ordering::Relaxed)
    }
}

impl HandleInner {
    fn shutdown(&self) {
        // Keep the lock through join so concurrent shutdown callers also wait for restore.
        let mut worker = self
            .worker
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(worker) = worker.take() {
            let _ = self.sender.send(Command::Shutdown);
            let _ = worker.join();
        }
    }
}

impl Drop for HandleInner {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub struct Engine<C: Clock = SystemClock> {
    clock: C,
    backends: Backends,
    settings: Settings,
    snapshot: Snapshot,
    shared: Arc<Mutex<Snapshot>>,
    window_visible: Arc<AtomicBool>,
    starts: StartListeners,
    repaint: Box<dyn Fn() + Send>,
    last_time: ClockReading,
    dimming: ScreenDimming,
    volume: VolumeFade,
    restore_retry: RestoreRetry,
}

impl Engine<SystemClock> {
    pub fn spawn(
        settings: Settings,
        backends: Backends,
        repaint: Box<dyn Fn() + Send>,
    ) -> io::Result<EngineHandle> {
        Self::spawn_with_clock(settings, backends, SystemClock::default(), repaint)
    }
}

impl<C: Clock + 'static> Engine<C> {
    pub fn spawn_with_clock(
        settings: Settings,
        backends: Backends,
        clock: C,
        repaint: Box<dyn Fn() + Send>,
    ) -> io::Result<EngineHandle> {
        let mut engine = Self::new(settings, backends, clock);
        engine.repaint = repaint;
        let snapshot = Arc::clone(&engine.shared);
        let window_visible = Arc::clone(&engine.window_visible);
        let starts = engine.starts.clone();
        let (sender, receiver) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("nightcap-timer".into())
            .spawn(move || {
                loop {
                    // An idle timer has nothing to advance and no wake to detect.
                    // Block until a command arrives instead of polling.
                    let incoming = match engine.next_tick() {
                        Some(wait) => {
                            #[cfg(any(test, feature = "testing"))]
                            let wait = wait.min(engine.clock.max_worker_wait());
                            receiver.recv_timeout(wait)
                        }
                        None => receiver
                            .recv()
                            .map_err(|mpsc::RecvError| mpsc::RecvTimeoutError::Disconnected),
                    };
                    let step = match incoming {
                        Ok(command) => Some(command),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => Some(Command::Shutdown),
                    };
                    if !engine.step(step) {
                        break;
                    }
                }
            })?;
        Ok(EngineHandle {
            inner: Arc::new(HandleInner {
                sender,
                snapshot,
                starts,
                window_visible,
                worker: Mutex::new(Some(worker)),
            }),
        })
    }
}

impl<C: Clock> Engine<C> {
    /// `settings` arrive already held to this machine's capabilities by
    /// `crate::preferences::Preferences`, as do later `UpdateSettings`.
    pub fn new(settings: Settings, mut backends: Backends, clock: C) -> Self {
        let dimming = ScreenDimming::new(backends.brightness.take());
        let volume = VolumeFade::new(backends.volume.take());
        let snapshot = Snapshot {
            dimming: dimming.status(),
            volume_supported: volume.supported(),
            hibernate_supported: backends.hibernate_supported,
            ..Snapshot::default()
        };
        let last_time = clock.now();
        Self {
            clock,
            backends,
            settings,
            shared: Arc::new(Mutex::new(snapshot.clone())),
            window_visible: Arc::new(AtomicBool::new(true)),
            starts: StartListeners::default(),
            snapshot,
            repaint: Box::new(|| {}),
            last_time,
            dimming,
            volume,
            restore_retry: RestoreRetry::default(),
        }
    }

    /// Applies a command immediately; returns false when the worker should stop.
    pub fn command(&mut self, command: Command) -> bool {
        self.advance_time();
        match command {
            Command::Start { duration } if self.snapshot.state == TimerState::Idle => {
                // Clear the previous timer's error before retrying any pending restore.
                self.snapshot.last_error = None;
                self.cancel();
                // The new fade owns any pending originals until its next cancel/wake.
                self.restore_retry.clear();
                self.snapshot.state = TimerState::Running;
                self.starts.announce(TimerStarted { length: duration });
                self.snapshot.total = duration;
                self.snapshot.remaining = duration;
                self.dimming.begin_timer();
                self.volume.begin_timer();
            }
            Command::Pause
                if self.snapshot.state == TimerState::Running
                    && !self.snapshot.remaining.is_zero() =>
            {
                self.apply_fades();
                self.snapshot.state = TimerState::Paused;
            }
            Command::Resume if self.snapshot.state == TimerState::Paused => {
                self.snapshot.state = TimerState::Running;
            }
            Command::Cancel if self.snapshot.state != TimerState::Idle => self.cancel(),
            Command::SystemWoke if self.snapshot.state != TimerState::Idle => self.cancel(),
            Command::AddMinutes(minutes)
                if matches!(
                    self.snapshot.state,
                    TimerState::Running | TimerState::Paused
                ) =>
            {
                let extra = Duration::from_secs(u64::from(minutes) * 60);
                self.snapshot.total = self.snapshot.total.saturating_add(extra);
                self.snapshot.remaining = self.snapshot.remaining.saturating_add(extra);
            }
            // Retain captured originals, and never raise an already faded level.
            Command::UpdateSettings(settings) => self.settings = settings,
            Command::OverlayAvailable(available) => {
                self.dimming.set_overlay_available(available);
            }
            Command::Shutdown => {
                self.cancel();
                self.publish();
                self.starts.close();
                return false;
            }
            _ => {}
        }
        self.evaluate();
        true
    }

    pub fn tick(&mut self) {
        self.advance_time();
        self.evaluate();
    }

    /// One worker step: a command, or a tick without one. Returns false when the
    /// worker should stop.
    ///
    /// A panic in a device backend must not leave the screen dark and the volume low
    /// with no thread left to restore them, so it ends the timer instead: levels are
    /// restored like a cancel, and the worker keeps serving commands.
    fn step(&mut self, command: Option<Command>) -> bool {
        let stopping = matches!(command, Some(Command::Shutdown));
        let outcome = catch_unwind(AssertUnwindSafe(|| match command {
            Some(command) => self.command(command),
            None => {
                self.tick();
                true
            }
        }));
        outcome.unwrap_or_else(|_| {
            log::error!("The timer hit an internal error; canceling it");
            self.recover();
            if stopping {
                self.starts.close();
            }
            !stopping
        })
    }

    /// Ends the timer after a panic, restoring what can still be restored.
    fn recover(&mut self) {
        let restored = catch_unwind(AssertUnwindSafe(|| self.cancel())).is_ok();
        if !restored {
            // The restore itself panics, so trying again would never end.
            self.dimming.end_fade(false);
            self.volume.end_fade(false);
            self.restore_retry.clear();
            self.idle();
        }
        self.snapshot.last_error =
            Some("Nightcap hit an internal error and stopped the timer".into());
        self.publish();
    }

    /// How long the worker may wait for a command before the next tick, in real
    /// time, or `None` when only a command can change anything.
    ///
    /// Nothing changes between one displayed second and the next except a fade, so
    /// a countdown ticks as its second turns, and every `TICK_INTERVAL` while a fade
    /// is moving. Paused timers only watch for a wake.
    fn next_tick(&self) -> Option<Duration> {
        match self.snapshot.state {
            // A failed restore is tried again on a later tick.
            TimerState::Idle => self.restore_retry.scheduled().then_some(SLOW_TICK),
            TimerState::Paused => Some(SLOW_TICK),
            // Its wake threshold is only seconds, so keep the gap between ticks small.
            TimerState::Finishing => Some(TICK_INTERVAL),
            TimerState::Running => {
                let second = Duration::from_secs(1);
                // Sped-up timers turn over several seconds per tick.
                if self.clock.wall_duration(second) < TICK_INTERVAL {
                    return Some(TICK_INTERVAL);
                }
                let remaining = self.snapshot.remaining;
                let turn = match remaining.subsec_nanos() {
                    0 => second,
                    part => Duration::from_nanos(part.into()),
                };
                let elapsed = self.snapshot.total.saturating_sub(remaining);
                // Whole-minute leads always start on a countdown second boundary.
                let fading = [self.settings.dim, self.settings.volume]
                    .into_iter()
                    .filter(|fade| fade.enabled)
                    .any(|fade| {
                        let plan = FadePlan::new(self.snapshot.total, &fade);
                        elapsed >= plan.start_offset && !plan.finished(elapsed)
                    });
                // The devices and the UI took some of the wait already.
                let spent = self
                    .clock
                    .now()
                    .monotonic
                    .saturating_sub(self.last_time.monotonic);
                let wait = self.clock.wall_duration(turn.saturating_sub(spent));
                Some(
                    if fading {
                        wait.min(TICK_INTERVAL)
                    } else {
                        wait
                    }
                    .min(SLOW_TICK),
                )
            }
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.clone()
    }

    /// Like `EngineHandle::starts`, for an engine driven directly.
    pub fn starts(&self) -> mpsc::Receiver<TimerStarted> {
        self.starts.subscribe()
    }

    fn advance_time(&mut self) {
        let now = self.clock.now();
        let elapsed = now.monotonic.saturating_sub(self.last_time.monotonic);
        let wall_gap = now
            .wall
            .duration_since(self.last_time.wall)
            .unwrap_or_default();
        self.last_time = now;
        let threshold = if self.snapshot.state == TimerState::Finishing {
            FINISHING_WAKE_THRESHOLD
        } else {
            WAKE_THRESHOLD
        };
        if self.snapshot.state != TimerState::Idle && wall_gap > threshold {
            // Suspend may stop the monotonic clock on some operating systems.
            self.cancel();
        } else if self.snapshot.state == TimerState::Running {
            self.snapshot.remaining = self.snapshot.remaining.saturating_sub(elapsed);
        }
    }

    fn evaluate(&mut self) {
        if self.restore_retry.is_due(self.last_time.wall) {
            self.restore();
        }
        if self.snapshot.state == TimerState::Running {
            self.apply_fades();
            if self.snapshot.remaining.is_zero() {
                let action = self.settings.end_action;
                self.snapshot.state = TimerState::Finishing;
                self.snapshot.ends_at = None;
                self.publish();
                // Final device writes can outlast the wake threshold. A power
                // request can itself block until wake, so sample before it.
                self.last_time = self.clock.now();
                if let Err(error) = self.backends.power.perform(action) {
                    self.report(error.context("performing end action"));
                    self.cancel();
                }
            }
        }
        self.snapshot.ends_at = if self.snapshot.state == TimerState::Running {
            chrono::TimeDelta::from_std(self.clock.wall_duration(self.snapshot.remaining))
                .ok()
                .and_then(|remaining| {
                    chrono::DateTime::<chrono::Local>::from(self.last_time.wall)
                        .checked_add_signed(remaining)
                })
        } else {
            None
        };
        self.publish();
    }

    fn apply_fades(&mut self) {
        let elapsed = self.snapshot.total.saturating_sub(self.snapshot.remaining);
        let dim = self.settings.dim;
        let dim_plan = FadePlan::new(self.snapshot.total, &dim);
        if dim.enabled
            && elapsed >= dim_plan.start_offset
            && let Err(error) = self.dimming.fade(dim_plan, elapsed, dim.target_percent)
        {
            self.report(error);
        }
        let volume = self.settings.volume;
        let volume_plan = FadePlan::new(self.snapshot.total, &volume);
        if volume.enabled
            && elapsed >= volume_plan.start_offset
            && let Err(error) = self
                .volume
                .fade(volume_plan, elapsed, volume.target_percent)
        {
            self.report(error);
        }
    }

    /// Restores every control, then lets the restore retry decide what happens to
    /// any original still owed.
    fn restore(&mut self) {
        if let Err(error) = self.dimming.restore() {
            self.report(error);
        }
        if let Err(error) = self.volume.restore() {
            self.report(error);
        }
        let pending = self.dimming.restore_pending() || self.volume.restore_pending();
        if self.restore_retry.record(pending, self.last_time.wall) {
            self.dimming.abandon_restore();
            self.volume.abandon_restore();
        }
    }

    fn cancel(&mut self) {
        let keep = self.settings.restore_on_cancel_or_wake;
        if keep {
            self.restore();
        } else {
            self.restore_retry.clear();
        }
        self.dimming.end_fade(keep);
        self.volume.end_fade(keep);
        self.idle();
    }

    fn idle(&mut self) {
        self.snapshot.state = TimerState::Idle;
        self.snapshot.total = Duration::ZERO;
        self.snapshot.remaining = Duration::ZERO;
        self.snapshot.ends_at = None;
    }

    fn report(&mut self, error: anyhow::Error) {
        let message = format!("{error:#}");
        log::warn!("{message}");
        self.snapshot.last_error = Some(message);
    }

    fn publish(&mut self) {
        self.snapshot.dimming = self.dimming.status();
        self.snapshot.volume_percent = self.volume.percent();
        self.snapshot.volume_supported = self.volume.supported();
        let mut shared = self
            .shared
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *shared != self.snapshot {
            let visible = self.window_visible.load(Ordering::Relaxed);
            let wake = self.snapshot.looks_different(&shared, visible);
            shared.clone_from(&self.snapshot);
            drop(shared);
            if wake {
                (self.repaint)();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        dimming::DimMethod,
        fade::fixtures::close,
        restore::{RESTORE_ATTEMPTS, RESTORE_RETRY},
        settings::{EndAction, FadeSettings},
        testing::{FakeClock, MockBrightness, MockPower, MockVolume},
    };

    struct Harness {
        engine: Engine<FakeClock>,
        clock: FakeClock,
        brightness: MockBrightness,
        volume: MockVolume,
        power: MockPower,
    }

    fn preferences() -> Settings {
        Settings {
            dim: FadeSettings {
                enabled: true,
                start_before_min: 2,
                over_min: 1,
                target_percent: 20,
            },
            volume: FadeSettings {
                enabled: true,
                start_before_min: 1,
                over_min: 1,
                target_percent: 20,
            },
            ..Settings::default()
        }
    }

    #[test]
    fn available_saved_hibernate_remains_selected_and_executes() {
        let mut settings = preferences();
        settings.end_action = EndAction::Hibernate;
        let mut h = Harness::with_hibernate(settings, true, true);
        assert!(h.engine.snapshot().hibernate_supported);
        h.start();
        h.advance(180);
        assert_eq!(
            h.power.state.lock().unwrap().calls,
            vec![EndAction::Hibernate]
        );
    }

    impl Harness {
        fn new(settings: Settings, brightness_supported: bool) -> Self {
            Self::with_hibernate(settings, brightness_supported, false)
        }

        fn with_hibernate(
            settings: Settings,
            brightness_supported: bool,
            hibernate_supported: bool,
        ) -> Self {
            let clock = FakeClock::new();
            let brightness = MockBrightness::new(0.8);
            let volume = MockVolume::new(0.6);
            let power = MockPower::default();
            let backends = Backends {
                brightness: brightness_supported
                    .then(|| Box::new(brightness.clone()) as Box<dyn crate::platform::Brightness>),
                volume: Some(Box::new(volume.clone())),
                power: Box::new(power.clone()),
                hibernate_supported,
            };
            let engine = Engine::new(settings, backends, clock.clone());
            Self {
                engine,
                clock,
                brightness,
                volume,
                power,
            }
        }

        fn start(&mut self) {
            self.engine.command(Command::Start {
                duration: Duration::from_secs(180),
            });
        }

        fn advance(&mut self, seconds: u64) {
            for _ in 0..seconds {
                self.clock.advance(Duration::from_secs(1));
                self.engine.tick();
            }
        }

        fn at(seconds: u64) -> Self {
            let mut h = Self::new(preferences(), true);
            h.start();
            h.advance(seconds);
            h
        }
    }

    #[test]
    fn captures_at_each_fade_start_and_finishes_once() {
        let mut h = Harness::at(59);
        assert_eq!(h.brightness.state.lock().unwrap().get_calls, 0);
        // Capture a user change made before fading, rather than the launch-time value.
        h.brightness.state.lock().unwrap().level = 1.0;
        h.advance(1);
        assert_eq!(h.brightness.state.lock().unwrap().get_calls, 1);
        assert_eq!(h.volume.state.lock().unwrap().get_calls, 0);
        h.advance(30);
        close(h.brightness.level(), 0.6);
        h.advance(30);
        close(h.brightness.level(), 0.2);
        assert_eq!(h.volume.state.lock().unwrap().get_calls, 1);
        h.advance(30);
        close(h.volume.level(), 0.4);
        h.advance(30);
        close(h.volume.level(), 0.2);
        assert_eq!(h.engine.snapshot().state, TimerState::Finishing);
        assert_eq!(h.engine.snapshot().remaining, Duration::ZERO);
        h.advance(10);
        assert_eq!(h.power.state.lock().unwrap().calls, vec![EndAction::Sleep]);
    }

    #[test]
    fn cancel_restores_captured_originals_and_clears_timer() {
        let mut h = Harness::at(150);
        assert!(h.brightness.state.lock().unwrap().restore_calls.is_empty());
        h.engine.command(Command::Cancel);
        assert_eq!(h.brightness.state.lock().unwrap().restore_calls, [0.8]);
        close(h.brightness.level(), 0.8);
        close(h.volume.level(), 0.6);
        assert_eq!(h.engine.snapshot().state, TimerState::Idle);
        assert_eq!(h.engine.snapshot().remaining, Duration::ZERO);
        assert_eq!(h.engine.snapshot().ends_at, None);
        assert!(h.power.state.lock().unwrap().calls.is_empty());
    }

    #[test]
    fn a_new_timer_only_reports_levels_it_has_captured() {
        let mut h = Harness::at(150);
        h.engine.command(Command::Cancel);
        h.brightness.state.lock().unwrap().level = 0.3;
        h.volume.state.lock().unwrap().level = 0.2;
        h.start();
        let snapshot = h.engine.snapshot();
        assert_eq!(snapshot.dimming.percent, None);
        assert_eq!(snapshot.volume_percent, None);
        h.advance(60);
        close(h.engine.snapshot().dimming.percent.unwrap(), 30.0);
        assert_eq!(h.engine.snapshot().volume_percent, None);
        h.advance(60);
        close(h.engine.snapshot().volume_percent.unwrap(), 20.0);
    }

    #[test]
    fn pause_freezes_countdown_and_fades_until_resume() {
        let mut h = Harness::at(90);
        h.engine.command(Command::Pause);
        assert_eq!(h.engine.snapshot().ends_at, None);
        h.advance(120);
        assert_eq!(h.engine.snapshot().remaining, Duration::from_secs(90));
        close(h.brightness.level(), 0.5);
        assert_eq!(h.engine.snapshot().state, TimerState::Paused);
        h.engine.command(Command::Resume);
        assert!(h.engine.snapshot().ends_at.is_some());
        h.advance(30);
        assert_eq!(h.engine.snapshot().remaining, Duration::from_secs(60));
        close(h.brightness.level(), 0.2);
    }

    #[test]
    fn adding_minutes_moves_deadline_without_restarting_or_raising_fade() {
        let mut h = Harness::at(90);
        let old_end = h.engine.snapshot().ends_at.unwrap();
        h.engine.command(Command::AddMinutes(1));
        assert_eq!(h.engine.snapshot().total, Duration::from_secs(240));
        assert_eq!(h.engine.snapshot().remaining, Duration::from_secs(150));
        assert_eq!(
            h.engine.snapshot().ends_at.unwrap() - old_end,
            chrono::TimeDelta::minutes(1)
        );
        h.advance(30);
        close(h.brightness.level(), 0.5);
        h.advance(60);
        close(h.brightness.level(), 0.2);
        h.engine.command(Command::Cancel);
        close(h.brightness.level(), 0.8);
    }

    #[test]
    fn each_accepted_start_is_announced_with_its_length_and_extensions_are_not() {
        let mut h = Harness::new(preferences(), true);
        let starts = h.engine.starts();
        h.start();
        h.engine.command(Command::AddMinutes(15));
        assert_eq!(
            h.engine.snapshot().total,
            Duration::from_secs(180 + 15 * 60)
        );
        // Ignored: a timer is already running.
        h.engine.command(Command::Start {
            duration: Duration::from_secs(60),
        });
        assert_eq!(
            h.engine.snapshot().remaining,
            Duration::from_secs(180 + 15 * 60)
        );
        h.engine.command(Command::Cancel);
        h.start();
        let lengths: Vec<_> = starts.try_iter().map(|started| started.length).collect();
        assert_eq!(lengths, [Duration::from_secs(180); 2]);
    }

    /// Two surfaces can both send Cancel before the engine handles the first. The
    /// second finds the timer idle and is ignored: a restore that failed keeps its
    /// 5 s retry schedule rather than hammering a display that just refused.
    #[test]
    fn a_second_cancel_leaves_a_failed_restore_to_its_retry_schedule() {
        let mut h = Harness::at(150);
        h.brightness.state.lock().unwrap().fail_set = true;
        h.engine.command(Command::Cancel);
        let calls = |h: &Harness| h.brightness.state.lock().unwrap().set_calls.len();
        let attempts = calls(&h);
        h.engine.command(Command::Cancel);
        h.engine.command(Command::Pause);
        h.engine.command(Command::Resume);
        h.engine.command(Command::AddMinutes(15));
        assert_eq!(calls(&h), attempts);
        assert_eq!(h.engine.snapshot().state, TimerState::Idle);
        h.brightness.state.lock().unwrap().fail_set = false;
        h.advance(RESTORE_RETRY.as_secs());
        assert!(calls(&h) > attempts, "the retry still runs on schedule");
        close(h.brightness.level(), 0.8);
    }

    #[test]
    fn adding_minutes_while_paused_keeps_it_paused() {
        let mut h = Harness::at(30);
        h.engine.command(Command::Pause);
        h.engine.command(Command::AddMinutes(2));
        h.advance(10);
        assert_eq!(h.engine.snapshot().state, TimerState::Paused);
        assert_eq!(h.engine.snapshot().remaining, Duration::from_secs(270));
        assert_eq!(h.engine.snapshot().ends_at, None);
    }

    #[test]
    fn editing_settings_while_finishing_does_not_dispatch_another_action() {
        let mut h = Harness::at(179);
        let mut settings = preferences();
        settings.end_action = EndAction::Shutdown;
        h.engine.command(Command::UpdateSettings(settings));
        h.advance(1);
        h.engine.command(Command::UpdateSettings(preferences()));
        assert_eq!(h.power.calls(), [EndAction::Shutdown]);
        assert_eq!(h.engine.snapshot().state, TimerState::Finishing);
    }

    #[test]
    fn settings_changes_apply_without_losing_originals_or_raising_levels() {
        let mut h = Harness::with_hibernate(preferences(), true, true);
        h.start();
        h.advance(90);
        let mut settings = preferences();
        settings.dim.target_percent = 0;
        settings.end_action = EndAction::Hibernate;
        h.engine.command(Command::UpdateSettings(settings.clone()));
        close(h.brightness.level(), 0.4);
        settings.dim.target_percent = 90;
        h.engine.command(Command::UpdateSettings(settings));
        close(h.brightness.level(), 0.4);
        h.advance(90);
        assert_eq!(
            h.power.state.lock().unwrap().calls,
            vec![EndAction::Hibernate]
        );
        h.engine.command(Command::Cancel);
        close(h.brightness.level(), 0.8);
    }

    #[test]
    fn missing_brightness_drives_overlay_and_cancel_removes_it() {
        let mut h = Harness::new(preferences(), false);
        h.start();
        h.advance(60);
        close(h.engine.snapshot().dimming.overlay_alpha, 0.0);
        h.advance(30);
        close(h.engine.snapshot().dimming.overlay_alpha, 0.36);
        assert_eq!(h.engine.snapshot().dimming.method, DimMethod::Overlay);
        h.advance(30);
        close(h.engine.snapshot().dimming.overlay_alpha, 0.72);
        h.engine.command(Command::Cancel);
        close(h.engine.snapshot().dimming.overlay_alpha, 0.0);
    }

    #[test]
    fn brightness_get_failure_uses_overlay_and_reports_error() {
        let mut h = Harness::new(preferences(), true);
        h.brightness.state.lock().unwrap().fail_get = true;
        h.start();
        h.advance(90);
        close(h.engine.snapshot().dimming.overlay_alpha, 0.36);
        assert_eq!(h.engine.snapshot().dimming.method, DimMethod::Overlay);
        assert!(h.engine.snapshot().last_error.is_some());
        assert_eq!(h.brightness.state.lock().unwrap().get_calls, 1);
    }

    #[test]
    fn overlay_reports_reach_an_idle_snapshot() {
        let mut h = Harness::new(preferences(), false);
        assert_eq!(h.engine.snapshot().dimming.method, DimMethod::Overlay);
        h.engine.command(Command::OverlayAvailable(false));
        assert_eq!(h.engine.snapshot().dimming.method, DimMethod::Unavailable);
        h.engine.command(Command::OverlayAvailable(true));
        assert_eq!(h.engine.snapshot().dimming.method, DimMethod::Overlay);
    }

    #[test]
    fn finishing_counts_sleep_during_power_but_not_the_slow_final_write() {
        struct SlowVolume(FakeClock, MockVolume);
        impl crate::platform::Volume for SlowVolume {
            fn get(&mut self) -> anyhow::Result<f32> {
                self.1.get()
            }
            fn set(&mut self, level: f32) -> anyhow::Result<()> {
                self.0.advance(Duration::from_secs(6));
                self.1.set(level)
            }
        }
        struct SuspendingPower(FakeClock);
        impl crate::platform::Power for SuspendingPower {
            fn perform(&mut self, _: EndAction) -> anyhow::Result<()> {
                self.0.jump_wall(Duration::from_secs(6));
                Ok(())
            }
        }

        for sleep in [false, true] {
            let mut h = Harness::new(preferences(), true);
            h.engine.volume = VolumeFade::new(Some(Box::new(SlowVolume(
                h.clock.clone(),
                h.volume.clone(),
            ))));
            if sleep {
                h.engine.backends.power = Box::new(SuspendingPower(h.clock.clone()));
            }
            h.engine.command(Command::Start {
                duration: Duration::ZERO,
            });
            close(h.volume.level(), 0.2);
            h.engine.tick();
            if sleep {
                assert_eq!(h.engine.snapshot().state, TimerState::Idle);
                close(h.volume.level(), 0.6);
            } else {
                assert_eq!(h.engine.snapshot().state, TimerState::Finishing);
                close(h.volume.level(), 0.2);
            }
        }
    }

    #[test]
    fn sub_five_second_gap_while_finishing_keeps_waiting() {
        let mut h = Harness::at(180);
        h.clock.jump_wall(Duration::from_secs(4));
        h.engine.tick();
        assert_eq!(h.engine.snapshot().state, TimerState::Finishing);
        close(h.brightness.level(), 0.2);
        close(h.volume.level(), 0.2);
        assert_eq!(h.power.state.lock().unwrap().calls.len(), 1);
    }

    #[test]
    fn short_wall_gap_while_running_or_paused_is_not_a_wake() {
        for pause in [false, true] {
            let mut h = Harness::at(90);
            if pause {
                h.engine.command(Command::Pause);
            }
            let sets = h.brightness.state.lock().unwrap().set_calls.len();
            h.clock.jump_wall(Duration::from_secs(20));
            h.engine.tick();
            assert_eq!(
                h.engine.snapshot().state,
                if pause {
                    TimerState::Paused
                } else {
                    TimerState::Running
                }
            );
            assert_eq!(h.brightness.state.lock().unwrap().set_calls.len(), sets);
            assert!(h.power.state.lock().unwrap().calls.is_empty());
        }
    }

    #[test]
    fn native_wake_ends_running_or_finishing_and_duplicate_detection_is_harmless() {
        for elapsed in [90, 180] {
            let mut h = Harness::at(elapsed);
            h.engine.command(Command::SystemWoke);
            assert_eq!(h.engine.snapshot().state, TimerState::Idle);
            close(h.brightness.level(), 0.8);
            close(h.volume.level(), 0.6);
            let calls = h.brightness.state.lock().unwrap().set_calls.len();
            h.clock.jump_wall(Duration::from_secs(6));
            h.engine.command(Command::SystemWoke);
            h.engine.tick();
            assert_eq!(h.brightness.state.lock().unwrap().set_calls.len(), calls);
            assert_eq!(
                h.power.state.lock().unwrap().calls.len(),
                usize::from(elapsed == 180)
            );
        }
    }

    #[test]
    fn wake_restore_failure_is_retried() {
        let mut h = Harness::at(180);
        h.volume.state.lock().unwrap().fail_set = true;
        h.engine.command(Command::SystemWoke);
        h.volume.state.lock().unwrap().fail_set = false;
        h.clock.advance(Duration::from_secs(5));
        h.engine.tick();
        close(h.volume.level(), 0.6);
    }

    #[test]
    fn failed_restores_retry_on_the_interval_and_keep_each_original() {
        let mut h = Harness::at(150);
        h.brightness.state.lock().unwrap().fail_set = true;
        h.volume.state.lock().unwrap().fail_set = true;
        h.engine.command(Command::Cancel);
        let calls = h.brightness.state.lock().unwrap().set_calls.len();
        for _ in 0..16 {
            h.clock.advance(Duration::from_millis(250));
            h.engine.tick();
        }
        assert_eq!(h.brightness.state.lock().unwrap().set_calls.len(), calls);
        h.brightness.state.lock().unwrap().fail_set = false;
        h.clock.advance(Duration::from_secs(1));
        h.engine.tick();
        close(h.brightness.level(), 0.8);
        assert!(!h.engine.dimming.restore_pending());
        assert!(h.engine.volume.restore_pending());
        h.volume.state.lock().unwrap().fail_set = false;
        h.clock.advance(Duration::from_secs(5));
        h.engine.tick();
        close(h.volume.level(), 0.6);
        assert!(!h.engine.volume.restore_pending());
        assert!(h.engine.next_tick().is_none());
    }

    #[test]
    fn restarting_replaces_old_errors_with_any_new_restore_error() {
        let mut h = Harness::at(150);
        h.brightness.state.lock().unwrap().fail_set = true;
        h.volume.state.lock().unwrap().fail_set = true;
        h.engine.command(Command::Cancel);
        assert!(
            h.engine
                .snapshot()
                .last_error
                .unwrap()
                .contains("restoring volume")
        );
        h.volume.state.lock().unwrap().fail_set = false;
        h.start();
        let snapshot = h.engine.snapshot();
        assert!(
            snapshot
                .last_error
                .unwrap()
                .contains("restoring brightness")
        );
        assert_eq!(snapshot.dimming.percent, None);
        assert_eq!(snapshot.volume_percent, None);
        h.brightness.state.lock().unwrap().fail_set = false;
        h.engine.command(Command::Cancel);
        h.start();
        assert_eq!(h.engine.snapshot().last_error, None);
    }

    #[test]
    fn restart_during_failed_restore_preserves_originals_and_baselines() {
        let mut h = Harness::at(150);
        h.brightness.state.lock().unwrap().fail_set = true;
        h.volume.state.lock().unwrap().fail_set = true;
        h.engine.command(Command::Cancel);
        h.start();
        let brightness_gets = h.brightness.state.lock().unwrap().get_calls;
        let volume_gets = h.volume.state.lock().unwrap().get_calls;
        h.brightness.state.lock().unwrap().fail_set = false;
        h.volume.state.lock().unwrap().fail_set = false;
        h.advance(150);
        assert_eq!(
            h.brightness.state.lock().unwrap().get_calls,
            brightness_gets
        );
        assert_eq!(h.volume.state.lock().unwrap().get_calls, volume_gets);
        h.engine.command(Command::Cancel);
        close(h.brightness.level(), 0.8);
        close(h.volume.level(), 0.6);
    }

    #[test]
    fn restart_after_a_failed_restore_fades_from_the_original_level() {
        let mut h = Harness::at(150);
        h.brightness.state.lock().unwrap().partial_set = true;
        h.volume.state.lock().unwrap().fail_set = true;
        h.engine.command(Command::Cancel);
        h.start();
        h.brightness.state.lock().unwrap().partial_set = false;
        h.volume.state.lock().unwrap().fail_set = false;
        // Restored displays do not jump back to the previous timer's faded level.
        h.advance(61);
        assert!(h.brightness.level() > 0.78, "{}", h.brightness.level());
        h.advance(60);
        assert!(h.volume.level() > 0.58, "{}", h.volume.level());
        h.engine.command(Command::Cancel);
        close(h.brightness.level(), 0.8);
        close(h.volume.level(), 0.6);
    }

    #[test]
    fn partial_brightness_failure_keeps_fading_natively() {
        let mut h = Harness::new(preferences(), true);
        h.brightness.state.lock().unwrap().partial_set = true;
        h.start();
        h.advance(90);
        close(h.brightness.level(), 0.5);
        close(h.engine.snapshot().dimming.overlay_alpha, 0.0);
        assert_eq!(h.engine.snapshot().dimming.method, DimMethod::Native);
        assert!(h.engine.snapshot().last_error.is_some());
        h.advance(30);
        close(h.brightness.level(), 0.2);
    }

    #[test]
    fn partially_restored_brightness_is_retried_until_every_display_returns() {
        let mut h = Harness::at(150);
        h.brightness.state.lock().unwrap().partial_set = true;
        h.engine.command(Command::Cancel);
        assert!(h.engine.dimming.restore_pending());
        h.brightness.state.lock().unwrap().partial_set = false;
        h.clock.advance(Duration::from_secs(5));
        h.engine.tick();
        assert!(!h.engine.dimming.restore_pending());
        assert!(h.engine.next_tick().is_none());
    }

    #[test]
    fn restore_gives_up_on_both_controls_after_bounded_retries_and_stops_polling() {
        let mut h = Harness::at(150);
        h.brightness.state.lock().unwrap().fail_set = true;
        h.volume.state.lock().unwrap().fail_set = true;
        h.engine.command(Command::Cancel);
        for _ in 1..RESTORE_ATTEMPTS {
            assert!(h.engine.next_tick().is_some());
            h.clock.advance(RESTORE_RETRY);
            h.engine.tick();
        }
        assert!(h.engine.next_tick().is_none());
        assert!(!h.engine.dimming.restore_pending());
        assert!(!h.engine.volume.restore_pending());
        let brightness_sets = h.brightness.state.lock().unwrap().set_calls.len();
        let volume_sets = h.volume.state.lock().unwrap().set_calls.len();
        h.clock.advance(RESTORE_RETRY);
        h.engine.tick();
        assert_eq!(
            h.brightness.state.lock().unwrap().set_calls.len(),
            brightness_sets
        );
        assert_eq!(h.volume.state.lock().unwrap().set_calls.len(), volume_sets);
    }

    #[test]
    fn shutdown_retries_pending_restoration_immediately() {
        let mut h = Harness::at(150);
        h.brightness.state.lock().unwrap().fail_set = true;
        h.engine.command(Command::Cancel);
        h.brightness.state.lock().unwrap().fail_set = false;
        assert!(!h.engine.command(Command::Shutdown));
        close(h.brightness.level(), 0.8);
    }

    #[test]
    fn wake_after_end_action_restores_and_does_not_repeat_action() {
        for gap in [6, 3600] {
            let mut h = Harness::at(180);
            h.clock.jump_wall(Duration::from_secs(gap));
            h.engine.tick();
            assert_eq!(h.engine.snapshot().state, TimerState::Idle);
            close(h.brightness.level(), 0.8);
            close(h.volume.level(), 0.6);
            h.advance(10);
            assert_eq!(h.power.state.lock().unwrap().calls.len(), 1);
        }
    }

    #[test]
    fn wake_during_run_restores_and_stops_timer() {
        let mut h = Harness::at(90);
        h.clock.jump_wall(Duration::from_secs(31));
        h.engine.tick();
        assert_eq!(h.engine.snapshot().state, TimerState::Idle);
        close(h.brightness.level(), 0.8);
        assert!(h.power.state.lock().unwrap().calls.is_empty());
    }

    #[test]
    fn restoration_setting_is_honored_on_cancel_and_wake() {
        for wake in [false, true] {
            let mut settings = preferences();
            settings.restore_on_cancel_or_wake = false;
            let mut h = Harness::new(settings, true);
            h.start();
            h.advance(150);
            if wake {
                h.clock.jump_wall(Duration::from_secs(60));
                h.engine.tick();
            } else {
                h.engine.command(Command::Cancel);
            }
            close(h.brightness.level(), 0.2);
            close(h.volume.level(), 0.4);
            assert_eq!(h.engine.snapshot().state, TimerState::Idle);
        }
    }

    #[test]
    fn without_restoration_cancel_and_wake_still_remove_the_overlay() {
        for wake in [false, true] {
            let mut settings = preferences();
            settings.restore_on_cancel_or_wake = false;
            let mut h = Harness::new(settings, false);
            h.start();
            h.advance(150);
            assert!(h.engine.snapshot().dimming.overlay_alpha > 0.5);
            if wake {
                h.clock.jump_wall(Duration::from_secs(60));
                h.engine.tick();
            } else {
                h.engine.command(Command::Cancel);
            }
            let snapshot = h.engine.snapshot();
            assert_eq!(snapshot.state, TimerState::Idle);
            // Volume keeps its faded level, as the setting asks.
            close(h.volume.level(), 0.4);
            // Nothing but Nightcap could take its own window away.
            close(snapshot.dimming.overlay_alpha, 0.0);
            assert_eq!(snapshot.dimming.percent, None);
            // The next timer fades from an undimmed screen.
            h.start();
            h.advance(90);
            close(h.engine.snapshot().dimming.overlay_alpha, 0.36);
        }
    }

    #[test]
    fn without_restoration_a_wake_after_native_failure_clears_only_the_overlay() {
        let mut settings = preferences();
        settings.restore_on_cancel_or_wake = false;
        let mut h = Harness::new(settings, true);
        h.start();
        h.advance(90);
        let last_written = h.brightness.level();
        close(last_written, 0.5);
        // Native writes fail partway, so the overlay carries the rest of the fade.
        h.brightness.state.lock().unwrap().fail_set = true;
        h.advance(90);
        let snapshot = h.engine.snapshot();
        assert_eq!(snapshot.state, TimerState::Finishing);
        assert!(snapshot.dimming.overlay_alpha > 0.0);
        h.engine.command(Command::SystemWoke);
        let snapshot = h.engine.snapshot();
        assert_eq!(snapshot.state, TimerState::Idle);
        close(snapshot.dimming.overlay_alpha, 0.0);
        assert_eq!(snapshot.dimming.percent, None);
        close(h.brightness.level(), last_written);
        assert!(h.brightness.state.lock().unwrap().restore_calls.is_empty());
    }

    #[test]
    fn power_failure_restores_and_reports_error_instead_of_staying_finishing() {
        let mut h = Harness::new(preferences(), true);
        h.power.state.lock().unwrap().fail = true;
        h.start();
        h.advance(180);
        assert_eq!(h.engine.snapshot().state, TimerState::Idle);
        assert!(h.engine.snapshot().last_error.is_some());
        close(h.brightness.level(), 0.8);
        close(h.volume.level(), 0.6);
        h.advance(10);
        assert_eq!(h.power.state.lock().unwrap().calls.len(), 1);
    }

    #[test]
    fn zero_duration_finishes_once_and_shutdown_restores() {
        let mut h = Harness::new(preferences(), true);
        h.engine.command(Command::Start {
            duration: Duration::ZERO,
        });
        h.engine.tick();
        assert_eq!(h.power.state.lock().unwrap().calls.len(), 1);
        assert!(h.brightness.level() < 0.8 && h.volume.level() < 0.6);
        assert!(!h.engine.command(Command::Shutdown));
        close(h.brightness.level(), 0.8);
        close(h.volume.level(), 0.6);
    }

    #[test]
    fn pause_arriving_at_zero_cannot_prevent_end_action() {
        let mut h = Harness::new(preferences(), true);
        h.engine.command(Command::Start {
            duration: Duration::from_secs(10),
        });
        h.clock.advance(Duration::from_secs(10));
        h.engine.command(Command::Pause);
        assert_eq!(h.engine.snapshot().state, TimerState::Finishing);
        assert_eq!(h.power.state.lock().unwrap().calls, vec![EndAction::Sleep]);
    }

    #[test]
    fn disabled_fades_do_not_read_or_write_levels() {
        let mut settings = preferences();
        settings.dim.enabled = false;
        settings.volume.enabled = false;
        let mut h = Harness::new(settings, true);
        h.start();
        h.advance(180);
        assert_eq!(h.brightness.state.lock().unwrap().get_calls, 0);
        assert_eq!(h.volume.state.lock().unwrap().get_calls, 0);
        assert!(h.brightness.state.lock().unwrap().set_calls.is_empty());
        assert!(h.volume.state.lock().unwrap().set_calls.is_empty());
        assert_eq!(h.power.state.lock().unwrap().calls.len(), 1);
    }

    #[test]
    fn target_above_original_never_raises_brightness() {
        let mut settings = preferences();
        settings.dim.target_percent = 90;
        let mut h = Harness::new(settings, true);
        h.start();
        h.advance(180);
        close(h.brightness.level(), 0.8);
        assert!(h.brightness.state.lock().unwrap().set_calls.is_empty());
    }

    #[test]
    fn failed_volume_reaches_the_snapshot_until_the_next_timer_and_brightness_still_restores() {
        let mut h = Harness::new(preferences(), true);
        h.volume.state.lock().unwrap().fail_get = true;
        h.start();
        h.advance(150);
        let snapshot = h.engine.snapshot();
        assert!(!snapshot.volume_supported);
        assert_eq!(snapshot.volume_percent, None);
        assert!(snapshot.last_error.unwrap().starts_with("reading volume: "));
        h.engine.command(Command::Cancel);
        close(h.brightness.level(), 0.8);
        assert!(!h.engine.snapshot().volume_supported);

        h.volume.state.lock().unwrap().fail_get = false;
        h.start();
        assert!(h.engine.snapshot().volume_supported);
        h.advance(150);
        close(h.engine.snapshot().volume_percent.unwrap(), 40.0);
    }

    #[test]
    fn disconnected_output_reports_the_error_and_schedules_no_retry() {
        let mut h = Harness::at(150);
        h.volume.state.lock().unwrap().disconnected = true;
        h.engine.command(Command::Cancel);
        close(h.brightness.level(), 0.8);
        assert!(!h.engine.volume.restore_pending());
        assert!(h.engine.next_tick().is_none());
        assert!(h.engine.snapshot().last_error.is_some());
    }

    #[test]
    fn native_brightness_failure_rebases_overlay_without_an_absolute_level_jump() {
        let mut settings = preferences();
        settings.dim.target_percent = 0;
        let mut h = Harness::new(settings, true);
        h.brightness.state.lock().unwrap().level = 0.1;
        h.brightness.state.lock().unwrap().fail_set = true;
        h.start();
        h.advance(61);
        close(h.brightness.level(), 0.1);
        close(h.engine.snapshot().dimming.overlay_alpha, 0.015);
        h.advance(29);
        close(h.engine.snapshot().dimming.overlay_alpha, 0.45);
        h.brightness.state.lock().unwrap().fail_set = false;
        h.engine.command(Command::Cancel);
        assert_eq!(h.brightness.state.lock().unwrap().restore_calls, [0.1]);
        close(h.brightness.level(), 0.1);
        close(h.engine.snapshot().dimming.overlay_alpha, 0.0);
    }

    #[test]
    fn brightness_write_failure_switches_to_overlay_and_retains_original() {
        let mut h = Harness::new(preferences(), true);
        h.brightness.state.lock().unwrap().fail_set = true;
        h.start();
        h.advance(90);
        assert_eq!(h.engine.snapshot().dimming.method, DimMethod::Overlay);
        assert!(h.engine.snapshot().dimming.overlay_alpha > 0.0);
        h.brightness.state.lock().unwrap().fail_set = false;
        h.engine.command(Command::Cancel);
        assert_eq!(h.brightness.state.lock().unwrap().restore_calls, [0.8]);
        close(h.brightness.level(), 0.8);
        close(h.engine.snapshot().dimming.overlay_alpha, 0.0);
    }

    #[test]
    fn overlay_never_exceeds_point_nine_at_zero_target() {
        let mut settings = preferences();
        settings.dim.target_percent = 0;
        let mut h = Harness::new(settings, false);
        h.start();
        h.advance(120);
        close(h.engine.snapshot().dimming.overlay_alpha, 0.9);
    }

    #[test]
    fn backwards_wall_clock_does_not_change_monotonic_countdown() {
        let mut h = Harness::new(preferences(), true);
        h.start();
        h.clock.advance(Duration::from_secs(10));
        h.clock.rewind_wall(Duration::from_secs(3600));
        h.engine.tick();
        assert_eq!(h.engine.snapshot().remaining, Duration::from_secs(170));
        assert_eq!(h.engine.snapshot().state, TimerState::Running);
    }

    #[test]
    fn worker_processes_commands_and_last_handle_drop_restores() {
        let brightness = MockBrightness::new(0.8);
        let volume = MockVolume::new(0.6);
        let power = MockPower::default();
        let (repaint_sender, repaint_receiver) = mpsc::channel();
        let handle = Engine::spawn(
            preferences(),
            Backends {
                brightness: Some(Box::new(brightness.clone())),
                volume: Some(Box::new(volume.clone())),
                power: Box::new(power.clone()),
                hibernate_supported: false,
            },
            Box::new(move || {
                let _ = repaint_sender.send(());
            }),
        )
        .unwrap();
        let clone = handle.clone();
        drop(handle);
        clone
            .send(Command::Start {
                duration: Duration::ZERO,
            })
            .unwrap();
        repaint_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert_eq!(clone.snapshot().state, TimerState::Finishing);
        assert!(brightness.level() < 0.8 && volume.level() < 0.6);
        drop(clone);
        assert_eq!(power.state.lock().unwrap().calls, vec![EndAction::Sleep]);
        close(brightness.level(), 0.8);
        close(volume.level(), 0.6);
    }

    #[test]
    fn concurrent_shutdown_waits_for_the_same_restore() {
        const LIMIT: Duration = Duration::from_secs(5);
        struct BlockRestore(mpsc::Sender<()>, mpsc::Receiver<()>);
        impl crate::platform::Brightness for BlockRestore {
            fn get(&mut self) -> anyhow::Result<f32> {
                Ok(0.8)
            }
            fn set(&mut self, _: f32) -> anyhow::Result<()> {
                Ok(())
            }
            fn restore(&mut self, _: f32) -> anyhow::Result<()> {
                self.0.send(())?;
                self.1.recv_timeout(LIMIT)?;
                Ok(())
            }
        }
        let (entered, restoring) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let mut backends = crate::testing::mock_backends(None, None, false)();
        backends.brightness = Some(Box::new(BlockRestore(entered, blocked)));
        let handle = Engine::spawn(preferences(), backends, Box::new(|| {})).unwrap();
        handle
            .send(Command::Start {
                duration: Duration::ZERO,
            })
            .unwrap();
        let (done, finished) = mpsc::channel();
        thread::scope(|scope| {
            let stop = || {
                handle.shutdown();
                done.send(()).unwrap();
            };
            scope.spawn(stop);
            restoring.recv_timeout(LIMIT).unwrap();
            // Once the first caller is joining, the second must still wait.
            assert!(matches!(
                handle.inner.worker.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            scope.spawn(stop);
            assert_eq!(
                finished.recv_timeout(Duration::from_millis(30)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            release.send(()).unwrap();
            for _ in 0..2 {
                finished.recv_timeout(LIMIT).unwrap();
            }
        });
    }

    #[test]
    fn accelerated_clock_uses_real_end_time_and_real_wake_detection() {
        let clock = FakeClock::new();
        let wall = clock.now().wall;
        let power = MockPower::default();
        let mut engine = Engine::new(
            preferences(),
            Backends {
                brightness: None,
                volume: None,
                power: Box::new(power.clone()),
                hibernate_supported: false,
            },
            SpeedClock::new(clock.clone(), 60.0).unwrap(),
        );
        engine.command(Command::Start {
            duration: Duration::from_secs(900),
        });
        assert_eq!(
            SystemTime::from(engine.snapshot().ends_at.unwrap()),
            wall + Duration::from_secs(15)
        );
        clock.advance(Duration::from_secs(5));
        engine.tick();
        assert_eq!(engine.snapshot().remaining, Duration::from_secs(600));
        assert_eq!(engine.snapshot().state, TimerState::Running);
        clock.advance(Duration::from_secs(10));
        engine.tick();
        assert_eq!(engine.snapshot().state, TimerState::Finishing);
        assert_eq!(power.state.lock().unwrap().calls, vec![EndAction::Sleep]);
        clock.jump_wall(Duration::from_secs(31));
        engine.tick();
        assert_eq!(engine.snapshot().state, TimerState::Idle);
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(SpeedClock::new(clock.clone(), invalid).is_err());
        }
    }

    #[test]
    fn idle_timer_waits_for_a_command_and_a_running_timer_keeps_ticking() {
        let mut engine = Engine::new(
            preferences(),
            Backends {
                brightness: None,
                volume: None,
                power: Box::new(MockPower::default()),
                hibernate_supported: false,
            },
            SystemClock::default(),
        );
        assert!(engine.next_tick().is_none());
        assert!(engine.command(Command::Start {
            duration: Duration::from_secs(60),
        }));
        assert!(engine.next_tick().is_some());
        assert!(engine.command(Command::Pause));
        assert!(engine.next_tick().is_some());
        assert!(engine.command(Command::Cancel));
        assert!(engine.next_tick().is_none());
    }

    fn running(remaining: Duration) -> Snapshot {
        Snapshot {
            state: TimerState::Running,
            total: Duration::from_secs(60),
            remaining,
            ..Snapshot::default()
        }
    }

    #[test]
    fn a_countdown_is_redrawn_only_when_something_shown_changes() {
        let previous = running(Duration::from_millis(10_500));
        for visible in [true, false] {
            let differs = |change: &dyn Fn(&mut Snapshot)| {
                let mut next = previous.clone();
                change(&mut next);
                next.looks_different(&previous, visible)
            };
            assert!(!differs(&|_| {}));
            // The same displayed second, then the next one.
            assert!(!differs(
                &|next| next.remaining = Duration::from_millis(10_200)
            ));
            assert!(differs(
                &|next| next.remaining = Duration::from_millis(10_000)
            ));
            assert!(differs(&|next| next.state = TimerState::Paused));
            // The overlay appears at any opacity, and follows visible steps.
            assert!(differs(&|next| next.dimming.overlay_alpha = 0.0001));
            assert!(differs(&|next| next.dimming.overlay_alpha = 0.25));
            // Only the main window shows these.
            assert_eq!(differs(&|next| next.dimming.percent = Some(40.0)), visible);
            assert_eq!(differs(&|next| next.volume_percent = Some(40.0)), visible);
            assert_eq!(differs(&|next| next.volume_supported = true), visible);
            assert_eq!(
                differs(&|next| next.last_error = Some("no".into())),
                visible
            );
            assert_eq!(
                differs(&|next| next.dimming.method = DimMethod::Native),
                visible
            );
        }
    }

    #[test]
    fn fades_redraw_once_per_visible_step() {
        let mut previous = running(Duration::from_secs(10));
        previous.dimming.percent = Some(40.4);
        previous.dimming.overlay_alpha = 0.5;
        let mut next = previous.clone();
        next.dimming.percent = Some(40.2);
        next.dimming.overlay_alpha = 0.5001;
        assert!(!next.looks_different(&previous, true));
        next.dimming.percent = Some(39.6);
        assert!(!next.looks_different(&previous, true), "both show 40%");
        next.dimming.percent = Some(39.4);
        assert!(next.looks_different(&previous, true));
        next.dimming.percent = previous.dimming.percent;
        next.dimming.overlay_alpha = 0.5 + 1.0 / OVERLAY_STEPS;
        assert!(next.looks_different(&previous, false));
    }

    #[test]
    fn the_worker_ticks_only_when_something_can_change() {
        // Dims from 60 s for 60 s, and lowers the volume from 120 s to the end.
        let mut h = Harness::new(preferences(), true);
        assert_eq!(h.engine.next_tick(), None, "idle waits for a command");
        h.start();
        assert_eq!(h.engine.next_tick(), Some(Duration::from_secs(1)));
        h.clock.advance(Duration::from_millis(300));
        h.engine.tick();
        assert_eq!(
            h.engine.next_tick(),
            Some(Duration::from_millis(700)),
            "the displayed second turns next"
        );
        // Time that passed since the tick counts.
        h.clock.advance(Duration::from_millis(500));
        assert_eq!(h.engine.next_tick(), Some(Duration::from_millis(200)));
        h.clock.advance(Duration::from_secs(5));
        assert_eq!(h.engine.next_tick(), Some(Duration::ZERO));

        h.engine.command(Command::Pause);
        assert_eq!(h.engine.next_tick(), Some(SLOW_TICK));
        h.engine.command(Command::Resume);
        h.advance(60);
        // Dimming, but the displayed second turns before the next fade step.
        assert_eq!(h.engine.next_tick(), Some(Duration::from_millis(200)));
        h.clock.advance(Duration::from_millis(200));
        h.engine.tick();
        assert_eq!(h.engine.next_tick(), Some(TICK_INTERVAL));
        h.advance(120);
        assert_eq!(h.engine.snapshot().state, TimerState::Finishing);
        assert_eq!(h.engine.next_tick(), Some(TICK_INTERVAL));
        h.engine.command(Command::Cancel);
        assert_eq!(h.engine.next_tick(), None);
    }

    #[test]
    fn a_fade_that_starts_or_holds_mid_second_is_not_waited_past() {
        let mut settings = preferences();
        settings.volume.enabled = false;
        let mut h = Harness::new(settings, true);
        // The fade starts 80.4 s in, while the second turns at 80.4 s, 81.4 s…
        h.engine.command(Command::Start {
            duration: Duration::from_millis(200_400),
        });
        h.advance(80);
        assert_eq!(h.engine.next_tick(), Some(Duration::from_millis(400)));
        h.clock.advance(Duration::from_millis(400));
        h.engine.tick();
        assert_eq!(h.engine.next_tick(), Some(TICK_INTERVAL));
        // It holds at its target for the last minute.
        h.advance(61);
        assert_eq!(h.engine.next_tick(), Some(Duration::from_secs(1)));
    }

    #[test]
    fn a_failed_restore_keeps_the_worker_ticking() {
        let mut h = Harness::at(90);
        h.brightness.state.lock().unwrap().fail_set = true;
        h.engine.command(Command::Cancel);
        assert_eq!(h.engine.next_tick(), Some(SLOW_TICK));
        h.brightness.state.lock().unwrap().fail_set = false;
        h.clock.advance(RESTORE_RETRY);
        h.engine.tick();
        close(h.brightness.level(), 0.8);
        assert_eq!(h.engine.next_tick(), None);
    }

    /// A volume whose writes below `panics_below` panic.
    struct PanickingVolume {
        volume: MockVolume,
        panics_below: f32,
    }

    impl crate::platform::Volume for PanickingVolume {
        fn get(&mut self) -> anyhow::Result<f32> {
            self.volume.get()
        }
        fn set(&mut self, level: f32) -> anyhow::Result<()> {
            assert!(level >= self.panics_below, "a bug in the backend");
            self.volume.set(level)
        }
    }

    /// A brightness whose restore panics while `broken`.
    struct PanickingRestore {
        brightness: MockBrightness,
        broken: Arc<AtomicBool>,
    }

    impl crate::platform::Brightness for PanickingRestore {
        fn get(&mut self) -> anyhow::Result<f32> {
            self.brightness.get()
        }
        fn set(&mut self, level: f32) -> anyhow::Result<()> {
            self.brightness.set(level)
        }
        fn restore(&mut self, level: f32) -> anyhow::Result<()> {
            assert!(!self.broken.load(Ordering::Relaxed), "a bug in the backend");
            self.brightness.set(level)
        }
    }

    #[test]
    fn a_panicking_restore_is_retried_and_does_not_cost_the_other_device() {
        let mut h = Harness::new(preferences(), true);
        let broken = Arc::new(AtomicBool::new(true));
        h.engine.dimming = ScreenDimming::new(Some(Box::new(PanickingRestore {
            brightness: h.brightness.clone(),
            broken: Arc::clone(&broken),
        })));
        h.start();
        h.advance(150);
        assert!(h.brightness.level() < 0.7 && h.volume.level() < 0.5);
        assert!(h.engine.step(Some(Command::Cancel)));
        close(h.volume.level(), 0.6);
        assert_eq!(h.engine.snapshot().state, TimerState::Idle);
        assert!(h.engine.dimming.restore_pending());

        broken.store(false, Ordering::Relaxed);
        h.clock.advance(RESTORE_RETRY);
        assert!(h.engine.step(None));
        close(h.brightness.level(), 0.8);
        assert_eq!(h.engine.next_tick(), None);
    }

    #[test]
    fn a_panicking_backend_ends_the_timer_restored_and_the_engine_keeps_working() {
        // Fails partway through the fade, or in the restore as well.
        for panics_below in [0.4, 2.0] {
            let mut h = Harness::new(preferences(), true);
            h.engine.volume = VolumeFade::new(Some(Box::new(PanickingVolume {
                volume: h.volume.clone(),
                panics_below,
            })));
            assert!(h.engine.step(Some(Command::Start {
                duration: Duration::from_secs(180),
            })));
            // Past the timer's length, and past the last retry of a restore.
            for _ in 0..360 {
                h.clock.advance(Duration::from_secs(1));
                assert!(h.engine.step(None));
            }
            let snapshot = h.engine.snapshot();
            assert_eq!(snapshot.state, TimerState::Idle);
            assert!(snapshot.last_error.unwrap().contains("internal error"));
            close(h.brightness.level(), 0.8);
            close(h.volume.level(), 0.6);
            assert!(h.power.state.lock().unwrap().calls.is_empty());
            assert_eq!(h.engine.next_tick(), None);
            // Commands still work, and Shutdown still stops the worker.
            assert!(h.engine.step(Some(Command::Start {
                duration: Duration::from_secs(600),
            })));
            assert_eq!(h.engine.snapshot().state, TimerState::Running);
            assert!(!h.engine.step(Some(Command::Shutdown)));
        }
    }

    #[test]
    fn shutdown_during_fade_restores_without_performing_power_action() {
        let mut h = Harness::at(150);
        assert!(h.brightness.level() < 0.8 && h.volume.level() < 0.6);
        assert!(!h.engine.command(Command::Shutdown));
        close(h.brightness.level(), 0.8);
        close(h.volume.level(), 0.6);
        assert!(h.power.state.lock().unwrap().calls.is_empty());
    }
}
