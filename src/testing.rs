//! Shared test kit: a fake clock, in-memory backends, a hardware restore guard and
//! the runtime lifecycle scenario every platform runs.
//!
//! Built for the library's own unit tests, and for integration tests through the
//! `testing` feature, which the crate's dev-dependency on itself turns on. The
//! shipped release builds (`cargo build --release --locked`) never include it.

use std::{
    cell::Cell,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};

use crate::{
    dimming::DimMethod,
    engine::{Clock, ClockReading, Command, Engine, EngineHandle, Snapshot, TimerState},
    platform::{AtMinimum, Backends, Brightness, Disconnected, Partial, Power, Volume},
    settings::{EndAction, Settings},
};

/// A poisoned lock only means another test thread panicked; its data is still usable.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A clock that moves only when a test moves it. Clones share one reading and
/// one count of reads, so a test can tell when the engine has looked at the time.
#[derive(Clone)]
pub struct FakeClock {
    reading: Arc<Mutex<ClockReading>>,
    reads: Arc<AtomicUsize>,
    pacing: Pacing,
}

impl Default for FakeClock {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeClock {
    pub fn new() -> Self {
        Self {
            reading: Arc::new(Mutex::new(ClockReading {
                monotonic: Duration::ZERO,
                wall: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            })),
            reads: Arc::new(AtomicUsize::new(0)),
            pacing: Pacing::Hardware,
        }
    }

    /// How many times the clock has been read.
    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    /// Real time passes: timer time and wall time move together.
    pub fn advance(&self, delta: Duration) {
        let mut reading = lock(&self.reading);
        reading.monotonic += delta;
        reading.wall += delta;
    }

    /// Timer time passes in one step while the wall clock moves a single tick, so
    /// a long step never looks like the system waking from sleep.
    pub fn fast_forward(&self, delta: Duration) {
        let mut reading = lock(&self.reading);
        reading.monotonic += delta;
        reading.wall += Duration::from_millis(250);
    }

    /// Only the wall clock moves, as it does across a system sleep.
    pub fn jump_wall(&self, delta: Duration) {
        lock(&self.reading).wall += delta;
    }

    /// The wall clock is set back, as by a manual or network time change.
    pub fn rewind_wall(&self, delta: Duration) {
        lock(&self.reading).wall -= delta;
    }
}

impl Clock for FakeClock {
    fn max_worker_wait(&self) -> Duration {
        match self.pacing {
            Pacing::Hardware => Duration::MAX,
            Pacing::Mock => Duration::from_millis(10),
        }
    }

    fn now(&self) -> ClockReading {
        self.reads.fetch_add(1, Ordering::SeqCst);
        *lock(&self.reading)
    }
}

#[derive(Debug, Default)]
pub struct MockLevelState {
    pub level: f32,
    pub get_calls: usize,
    pub set_calls: Vec<f32>,
    /// Levels that arrived through `Brightness::restore`, also listed in `set_calls`.
    pub restore_calls: Vec<f32>,
    pub fail_get: bool,
    pub fail_set: bool,
    /// Writes still apply but report that some displays failed.
    pub partial_set: bool,
    /// Writes fail because the captured device is gone.
    pub disconnected: bool,
}

macro_rules! mock_level {
    ($name:ident) => {
        /// An in-memory control. Clones share one state, so a test keeps a clone
        /// to inspect or break the control it handed to the engine.
        #[derive(Clone, Debug)]
        pub struct $name {
            pub state: Arc<Mutex<MockLevelState>>,
        }

        impl $name {
            pub fn new(level: f32) -> Self {
                Self {
                    state: Arc::new(Mutex::new(MockLevelState {
                        level,
                        ..Default::default()
                    })),
                }
            }

            /// The level the control holds now.
            pub fn level(&self) -> f32 {
                lock(&self.state).level
            }

            fn read(&mut self) -> Result<f32> {
                let mut state = lock(&self.state);
                state.get_calls += 1;
                if state.fail_get {
                    bail!("mock get failed");
                }
                Ok(state.level)
            }

            fn write(&mut self, level: f32) -> Result<()> {
                let mut state = lock(&self.state);
                state.set_calls.push(level);
                if state.disconnected {
                    return Err(Disconnected("mock device disconnected".into()).into());
                }
                if state.fail_set {
                    bail!("mock set failed");
                }
                state.level = level;
                if state.partial_set {
                    return Err(Partial("mock display failed".into()).into());
                }
                Ok(())
            }
        }
    };
}

mock_level!(MockBrightness);
mock_level!(MockVolume);

impl Brightness for MockBrightness {
    fn get(&mut self) -> Result<f32> {
        self.read()
    }

    fn set(&mut self, level: f32) -> Result<()> {
        self.write(level)
    }

    fn restore(&mut self, level: f32) -> Result<()> {
        lock(&self.state).restore_calls.push(level);
        self.write(level)
    }
}

impl Volume for MockVolume {
    fn get(&mut self) -> Result<f32> {
        self.read()
    }

    fn set(&mut self, level: f32) -> Result<()> {
        self.write(level)
    }
}

#[derive(Debug, Default)]
pub struct MockPowerState {
    pub calls: Vec<EndAction>,
    pub fail: bool,
}

/// Records end actions instead of performing them, so it is also the dry-run
/// power a hardware test hands the engine.
#[derive(Clone, Debug, Default)]
pub struct MockPower {
    pub state: Arc<Mutex<MockPowerState>>,
}

impl MockPower {
    /// The end actions requested so far.
    pub fn calls(&self) -> Vec<EndAction> {
        lock(&self.state).calls.clone()
    }
}

impl Power for MockPower {
    fn perform(&mut self, action: EndAction) -> Result<()> {
        let mut state = lock(&self.state);
        state.calls.push(action);
        if state.fail {
            bail!("mock power action failed");
        }
        Ok(())
    }
}

/// Mock backends whose levels live in shared memory, so every call builds fresh
/// backends that see the same display and output, as repeated native discovery does.
pub fn mock_backends(
    brightness: Option<&MockBrightness>,
    volume: Option<&MockVolume>,
    hibernate_supported: bool,
) -> impl FnMut() -> Backends {
    let brightness = brightness.cloned();
    let volume = volume.cloned();
    move || Backends {
        brightness: brightness
            .clone()
            .map(|control| Box::new(control) as Box<dyn Brightness>),
        volume: volume
            .clone()
            .map(|control| Box::new(control) as Box<dyn Volume>),
        power: Box::new(MockPower::default()),
        hibernate_supported,
    }
}

/// What a `QuirkyDisplay` does differently from an exact in-memory display.
#[derive(Clone, Copy, Debug, Default)]
pub struct DisplayQuirks {
    /// Writes round to the nearest of this many steps; zero takes any level.
    pub steps: u32,
    /// `set` fails while `restore` still succeeds, as a monitor that stops taking
    /// fade writes does, so dimming moves to the overlay.
    pub rejects_writes: bool,
    /// A zero level reads as `AtMinimum`, as a display group whose displays all
    /// reached their minimum does.
    pub zero_is_minimum: bool,
    /// Once `set` has been called this many times, the next read returns this level
    /// instead, once, as a control caught mid-change does.
    pub misread: Option<(usize, f32)>,
}

#[derive(Debug)]
struct QuirkyState {
    level: f32,
    lowest: f32,
    quirks: DisplayQuirks,
    writes: usize,
}

/// A display with real hardware's quirks, for checking how a platform's checks
/// treat them. Clones share one display.
#[derive(Clone, Debug)]
pub struct QuirkyDisplay {
    state: Arc<Mutex<QuirkyState>>,
}

impl QuirkyDisplay {
    pub fn new(level: f32, quirks: DisplayQuirks) -> Self {
        Self {
            state: Arc::new(Mutex::new(QuirkyState {
                level,
                lowest: level,
                quirks,
                writes: 0,
            })),
        }
    }

    /// The level the display holds now.
    pub fn level(&self) -> f32 {
        lock(&self.state).level
    }

    /// The lowest level the display has held.
    pub fn lowest(&self) -> f32 {
        lock(&self.state).lowest
    }

    /// Whether the misread is still to come.
    pub fn misread_pending(&self) -> bool {
        lock(&self.state).quirks.misread.is_some()
    }
}

impl QuirkyState {
    fn write(&mut self, level: f32) {
        let steps = self.quirks.steps as f32;
        self.level = if steps > 0.0 {
            (level * steps).round() / steps
        } else {
            level
        };
        self.lowest = self.lowest.min(self.level);
    }
}

impl Brightness for QuirkyDisplay {
    fn get(&mut self) -> Result<f32> {
        let mut state = lock(&self.state);
        if let Some((writes, level)) = state.quirks.misread
            && state.writes >= writes
        {
            state.quirks.misread = None;
            return Ok(level);
        }
        if state.quirks.zero_is_minimum && state.level == 0.0 {
            return Err(AtMinimum.into());
        }
        Ok(state.level)
    }

    fn set(&mut self, level: f32) -> Result<()> {
        let mut state = lock(&self.state);
        state.writes += 1;
        ensure!(!state.quirks.rejects_writes, "display rejected the write");
        state.write(level);
        Ok(())
    }

    fn restore(&mut self, level: f32) -> Result<()> {
        lock(&self.state).write(level);
        Ok(())
    }
}

/// Native brightness and volume, `None` where the control is unavailable.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Levels {
    pub brightness: Option<f32>,
    pub volume: Option<f32>,
}

impl Levels {
    /// Reads both controls; any failure or out-of-range level is an error.
    pub fn read(backends: &mut Backends) -> Result<Self> {
        let levels = Self {
            brightness: backends.brightness.as_mut().map(|b| b.get()).transpose()?,
            volume: backends.volume.as_mut().map(|v| v.get()).transpose()?,
        };
        levels.validate()?;
        Ok(levels)
    }

    /// Reads like `read`, except that displays faded to their minimum read as zero.
    pub fn observe(backends: &mut Backends) -> Result<Self> {
        let brightness = backends
            .brightness
            .as_mut()
            .map(|backend| match backend.get() {
                Err(error) if error.is::<AtMinimum>() => Ok(0.0),
                level => level,
            })
            .transpose()?;
        let volume = backends.volume.as_mut().map(|v| v.get()).transpose()?;
        let levels = Self { brightness, volume };
        levels.validate()?;
        Ok(levels)
    }

    fn validate(self) -> Result<()> {
        for level in [self.brightness, self.volume].into_iter().flatten() {
            ensure!(
                level.is_finite() && (0.0..=1.0).contains(&level),
                "native backend returned invalid level {level}"
            );
        }
        Ok(())
    }

    /// Each control is present in both or absent in both, and reads at most its
    /// tolerance away from `expected`.
    pub fn within(self, expected: Self, brightness: f32, volume: f32) -> bool {
        let close =
            |actual: Option<f32>, expected: Option<f32>, tolerance: f32| match (actual, expected) {
                (Some(actual), Some(expected)) => (actual - expected).abs() <= tolerance,
                (None, None) => true,
                _ => false,
            };
        close(self.brightness, expected.brightness, brightness)
            && close(self.volume, expected.volume, volume)
    }

    /// `within`, as an error that names both levels.
    pub fn ensure_within(self, expected: Self, brightness: f32, volume: f32) -> Result<()> {
        ensure!(
            self.within(expected, brightness, volume),
            "native levels {self:?}, expected {expected:?}"
        );
        Ok(())
    }

    /// The levels the engine reports applying, for the controls `original` has. A
    /// control the engine reports no level for is `None`, so it matches no reading.
    pub fn reported(snapshot: &Snapshot, original: Self) -> Self {
        Self {
            brightness: original
                .brightness
                .and(snapshot.dimming.percent.map(|v| v / 100.0)),
            volume: original
                .volume
                .and(snapshot.volume_percent.map(|v| v / 100.0)),
        }
    }
}

/// The overlay agrees with the dimming method: hidden while native brightness dims,
/// otherwise visible, at most 0.9, and dimming the reported level relative to
/// `reference`, the level native brightness last took.
pub fn check_overlay(snapshot: &Snapshot, reference: f32) -> Result<()> {
    let alpha = snapshot.dimming.overlay_alpha;
    if snapshot.dimming.method == DimMethod::Native {
        ensure!(alpha == 0.0, "native brightness unexpectedly used overlay");
        return Ok(());
    }
    ensure!(alpha > 0.0 && alpha <= 0.9, "missing dimming overlay");
    let level = snapshot
        .dimming
        .percent
        .context("overlay fade has no level")?
        / 100.0;
    let relative = if reference > 0.0 {
        level / reference
    } else {
        1.0
    };
    ensure!(
        (alpha - 0.9 * (1.0 - relative)).abs() < 0.0001,
        "overlay opacity {alpha} does not dim level {level} relative to {reference}"
    );
    Ok(())
}

/// Captures native levels and writes them back on drop, so a failed assertion
/// never leaves the machine dimmed or quiet.
pub struct RestoreHardware {
    // Reads recapture, so assertion reads go through other backends and never
    // disturb the capture that cleanup depends on.
    backends: Backends,
    original: Levels,
    attempts: usize,
}

impl RestoreHardware {
    /// Captures through `Levels::read`; drop tries once to write the originals back.
    pub fn capture(mut backends: Backends) -> Result<Self> {
        backends.power = Box::new(MockPower::default());
        let original = Levels::read(&mut backends)?;
        Ok(Self {
            backends,
            original,
            attempts: 1,
        })
    }

    /// Drop tries up to `attempts` times to write the originals back.
    pub fn with_attempts(mut self, attempts: usize) -> Self {
        self.attempts = attempts;
        self
    }

    pub fn original(&self) -> Levels {
        self.original
    }

    /// Writes brightness back through `restore` alone, then volume, stopping at the
    /// first failure.
    pub fn restore_only(&mut self) -> Result<()> {
        if let (Some(backend), Some(level)) =
            (self.backends.brightness.as_mut(), self.original.brightness)
        {
            backend.restore(level)?;
        }
        if let (Some(backend), Some(level)) = (self.backends.volume.as_mut(), self.original.volume)
        {
            backend.restore(level)?;
        }
        Ok(())
    }

    /// Writes both originals back as drop does, attempting each even if the other
    /// fails.
    pub fn restore(&mut self) -> Result<()> {
        let brightness = match (self.backends.brightness.as_mut(), self.original.brightness) {
            (Some(backend), Some(level)) => {
                // A fade step ends the restored state, so the restore writes every display again.
                let _ = backend.set(level);
                backend.restore(level)
            }
            _ => Ok(()),
        };
        let volume = match (self.backends.volume.as_mut(), self.original.volume) {
            (Some(backend), Some(level)) => backend.restore(level),
            _ => Ok(()),
        };
        brightness.context("restoring original brightness")?;
        volume.context("restoring original output volume")
    }
}

impl Drop for RestoreHardware {
    fn drop(&mut self) {
        for _ in 0..self.attempts {
            match self.restore() {
                Ok(()) => return,
                Err(error) => eprintln!("restoring native levels failed: {error:#}"),
            }
        }
    }
}

/// How the guard writes the original levels back after each restore-off run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardRestore {
    /// `RestoreHardware::restore`: brightness `set`, then `restore`, then volume.
    Rewrite,
    /// `RestoreHardware::restore_only`: brightness `restore`, then volume.
    RestoreOnly,
}

/// The parts of `lifecycle_scenario`'s sequence that differ between platforms, so
/// each platform sends the engine the commands and clock steps, and the guard the
/// writes, that its own test always did.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    /// After the paused timer's 120 s clock step, wait for the worker to tick and
    /// check that tick (`Hold::Ticked`) before extending. Otherwise extend at once.
    pub paused_tick: bool,
    /// The clock steps the resumed, extended timer runs, each checked at
    /// `Checkpoint::Resumed`, before it is cancelled. Empty cancels it as soon as it
    /// resumes.
    pub resumed: &'static [Duration],
    /// The end actions completed in turn, each followed by a wake. Hibernate is
    /// skipped where the platform does not support it.
    pub end_actions: &'static [EndAction],
    /// After the restore-off cancel, also complete a restore-off timer with the
    /// sleep action and wake.
    pub restore_off_wake: bool,
    /// How the guard returns the levels after each restore-off run.
    pub guard_restore: GuardRestore,
    /// How many times the guard tries to write the originals back on drop.
    pub cleanup_attempts: usize,
    /// How long to wait for the worker to reach each expected state or tick. A
    /// synchronous test stepped the engine itself and never timed out, so this must
    /// outlast every external tool a tick can run.
    pub settle: Duration,
}

/// Where the lifecycle run checks a fade, each while the engine holds still.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checkpoint {
    /// 300 s into the first 15-minute timer.
    Midpoint,
    /// After each of `Plan::resumed`'s clock steps, once that timer was paused,
    /// extended by 15 minutes and resumed.
    Resumed,
    /// A timer finished and requested its end action.
    Completed,
    /// 300 s into a timer with the restore setting off, before it is cancelled.
    RestoreOffMidpoint,
    /// With `Plan::restore_off_wake`, a timer with the restore setting off finished,
    /// before the system wakes.
    RestoreOffCompleted,
    /// 300 s into the last timer, before the app quits.
    BeforeQuit,
}

/// Where the first timer is held at its midpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    /// The pause took effect; the clock has not moved since.
    Paused,
    /// With `Plan::paused_tick`, the worker ticked 120 s later without fading.
    Ticked,
    /// Still paused, after the timer was extended by 15 minutes.
    Extended,
}

/// The first timer, held at its midpoint.
#[derive(Clone, Copy, Debug)]
pub struct Held<'a> {
    pub at: Hold,
    /// The engine's state at the midpoint, before the pause.
    pub faded: &'a Snapshot,
    /// The engine's state once the pause took effect.
    pub paused: &'a Snapshot,
    /// The engine's state at `at`.
    pub now: &'a Snapshot,
    /// The midpoint's reading.
    pub lowered: Levels,
}

/// What returned the levels to the original before a restored reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restoration {
    /// The engine, on cancel.
    Cancel,
    /// The engine, on the wake after each completion.
    Wake,
    /// The run's restore guard, after each restore-off step left the levels faded.
    Guard,
    /// The engine, when the worker quit mid-fade.
    Quit,
}

/// The levels were returned to the original.
#[derive(Clone, Copy, Debug)]
pub struct Restored<'a> {
    pub after: Restoration,
    /// The levels captured before the run.
    pub original: Levels,
    /// The end actions requested so far.
    pub actions: &'a [EndAction],
}

/// The worker quit mid-fade.
#[derive(Clone, Copy, Debug)]
pub struct Stopped<'a> {
    /// The engine's state at `Checkpoint::BeforeQuit`.
    pub faded: &'a Snapshot,
    /// What the worker published as it stopped.
    pub stopped: &'a Snapshot,
    /// The end actions requested over the whole run.
    pub actions: &'a [EndAction],
    /// The end actions the run's completions requested.
    pub expected: &'a [EndAction],
}

/// Which controls one discovery found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Controls {
    pub brightness: bool,
    pub volume: bool,
}

impl Controls {
    fn of(backends: &Backends) -> Self {
        Self {
            brightness: backends.brightness.is_some(),
            volume: backends.volume.is_some(),
        }
    }
}

/// Levels read at a checkpoint, with the dimming method the engine reported there.
#[derive(Clone, Copy, Debug)]
pub struct Observed {
    pub levels: Levels,
    pub method: DimMethod,
}

/// What a fade check compares against.
#[derive(Clone, Copy, Debug)]
pub struct Fade<'a> {
    /// The engine's state at the checkpoint.
    pub snapshot: &'a Snapshot,
    /// The settings this timer runs with.
    pub settings: &'a Settings,
    /// The levels captured before the run, which every restore returns to.
    pub original: Levels,
    /// What the overlay dims relative to: full brightness without a native control,
    /// otherwise the level native brightness last took in this timer, which is the
    /// original level until a fade step reaches the displays.
    pub overlay_reference: f32,
    /// The first midpoint's reading, at every later checkpoint.
    pub first: Option<Observed>,
}

#[derive(Clone, Copy)]
enum Pacing {
    Hardware,
    Mock,
}

/// A platform's access to the native levels at one step of the run. Nothing is read
/// until a check asks, so each platform reads as its own test always did: once,
/// polling until a comparison passes, or not at all.
pub struct Probe<'a> {
    observer: &'a mut Backends,
    reader: &'a dyn Fn(&mut Backends) -> Result<Levels>,
    pacing: Pacing,
}

impl<'a> Probe<'a> {
    fn new(
        observer: &'a mut Backends,
        reader: &'a dyn Fn(&mut Backends) -> Result<Levels>,
        pacing: Pacing,
    ) -> Self {
        Self {
            observer,
            reader,
            pacing,
        }
    }

    /// One reading, through the platform's `PlatformChecks::read`.
    pub fn read(&mut self) -> Result<Levels> {
        (self.reader)(self.observer)
    }

    /// Reads until `check` passes, returning that reading, or fails with the last
    /// error. Hardware can take five seconds to settle. Synchronous mocks can
    /// replay the same number of polls without sleeping between reads.
    pub fn settle(&mut self, check: impl Fn(Levels) -> Result<()>) -> Result<Levels> {
        const POLL: Duration = Duration::from_millis(100);
        let deadline = Instant::now() + LEVELS_SETTLE;
        let mut remaining = LEVELS_SETTLE;
        loop {
            let actual = self.read()?;
            match check(actual) {
                Ok(()) => return Ok(actual),
                Err(error) => match self.pacing {
                    Pacing::Hardware if Instant::now() < deadline => thread::sleep(POLL),
                    Pacing::Mock if !remaining.is_zero() => {
                        remaining = remaining.saturating_sub(POLL)
                    }
                    _ => return Err(error.context(format!("native levels {actual:?}"))),
                },
            }
        }
    }
}

/// One platform's run of `lifecycle_scenario`: the parts of the sequence that differ
/// (`plan`), and every assertion the platform makes. The scenario itself asserts
/// only what every platform's test asserted; each hook asserts the rest on the
/// engine's state, and reads the native levels through its `Probe` where, and as
/// often as, that platform's test read them.
pub trait PlatformChecks {
    /// The parts of the sequence this platform runs its own way.
    fn plan(&self) -> Plan;

    /// The settings the run starts from; each fade's target is then set to half of
    /// its original level (half strength for the overlay).
    fn settings(&self) -> Settings {
        Settings::default()
    }

    /// Reads the native levels a `Probe` hands out.
    fn read(&self, observer: &mut Backends) -> Result<Levels> {
        Levels::read(observer)
    }

    /// Every engine state the run waits through, including those it skips past.
    fn check_snapshot(&self, _snapshot: &Snapshot) -> Result<()> {
        Ok(())
    }

    /// The guard captured `original`, and a second discovery, the observer, can
    /// read the levels. The engine's own discovery has not run yet.
    fn check_discovered(&self, original: Levels, probe: &mut Probe<'_>) -> Result<()>;

    /// Which controls the guard's, the observer's and the engine's discoveries
    /// found, before anything fades.
    fn check_controls(&self, guard: Controls, observer: Controls, engine: Controls) -> Result<()>;

    /// The engine holds still at `at`. Returns the levels read there, if any; the
    /// `Midpoint` check must read, since later checks compare against it.
    fn check_faded(
        &self,
        at: Checkpoint,
        fade: &Fade<'_>,
        probe: &mut Probe<'_>,
    ) -> Result<Option<Levels>>;

    /// The first timer is held at its midpoint.
    fn check_held(&self, held: &Held<'_>, probe: &mut Probe<'_>) -> Result<()>;

    /// A cancel, wake, quit or the guard restored the original levels.
    fn check_restored(&self, restored: &Restored<'_>, probe: &mut Probe<'_>) -> Result<()>;

    /// With the restore setting off, the cancel after `RestoreOffMidpoint` or the
    /// wake after `RestoreOffCompleted` left the levels alone. `first` is the first
    /// midpoint's reading and `retained` what `check_faded` read at `at`, if anything.
    fn check_kept(
        &self,
        at: Checkpoint,
        first: Levels,
        retained: Option<Levels>,
        probe: &mut Probe<'_>,
    ) -> Result<()>;

    /// The worker quit mid-fade and stopped.
    fn check_stopped(&self, stopped: &Stopped<'_>) -> Result<()>;
}

const TIMER: Duration = Duration::from_secs(900);
const MIDPOINT: Duration = Duration::from_secs(300);
const PAUSED_STEP: Duration = Duration::from_secs(120);
const LEVELS_SETTLE: Duration = Duration::from_secs(5);

struct Runtime<'a, C> {
    handle: EngineHandle,
    repaints: mpsc::Receiver<()>,
    checks: &'a C,
    /// How long `wait` and `wait_tick` wait, from the plan.
    settle: Duration,
    /// The level native brightness last took in this timer, which the overlay dims
    /// relative to once a native write fails.
    native_level: Cell<Option<f32>>,
}

impl<C: PlatformChecks> Runtime<'_, C> {
    /// Every snapshot the run waits through is checked, and any level native
    /// brightness took in a running timer is remembered.
    fn observe(&self, snapshot: &Snapshot) -> Result<()> {
        self.checks.check_snapshot(snapshot)?;
        if snapshot.state != TimerState::Idle
            && snapshot.dimming.method == DimMethod::Native
            && let Some(percent) = snapshot.dimming.percent
        {
            self.native_level.set(Some(percent / 100.0));
        }
        Ok(())
    }

    /// Waits for the worker to publish a state; a synchronous test's step had
    /// reached it on return.
    fn wait(&self, predicate: impl Fn(&Snapshot) -> bool) -> Result<Snapshot> {
        let deadline = Instant::now() + self.settle;
        loop {
            let snapshot = self.handle.snapshot();
            self.observe(&snapshot)?;
            if predicate(&snapshot) {
                return Ok(snapshot);
            }
            ensure!(
                Instant::now() < deadline,
                "worker did not reach expected state: {snapshot:?}"
            );
            let _ = self.repaints.recv_timeout(Duration::from_millis(50));
        }
    }

    /// Sends nothing and waits for the worker to tick on its own after the clock
    /// moved. The worker alone reads the clock, so its second read starts the tick
    /// after one that saw the new time and has already published.
    fn wait_tick(&self, clock: &FakeClock) -> Result<Snapshot> {
        let reads = clock.reads();
        let deadline = Instant::now() + self.settle;
        while clock.reads() < reads + 2 {
            ensure!(Instant::now() < deadline, "worker did not tick");
            thread::sleep(Duration::from_millis(10));
        }
        let snapshot = self.handle.snapshot();
        self.observe(&snapshot)?;
        Ok(snapshot)
    }

    fn send(&self, command: Command) -> Result<()> {
        self.handle
            .send(command)
            .map_err(|_| anyhow::anyhow!("worker stopped early"))
    }

    fn start(&self) -> Result<()> {
        self.native_level.set(None);
        self.send(Command::Start { duration: TIMER })?;
        self.wait(|s| s.state == TimerState::Running && s.remaining == TIMER)?;
        Ok(())
    }

    fn overlay_reference(&self, original: Levels) -> f32 {
        match original.brightness {
            None => 1.0,
            Some(level) => self.native_level.get().unwrap_or(level),
        }
    }
}

/// Drives one engine worker through a whole timer life on the given backends: fade,
/// pause, extend, resume, cancel, each of the plan's end actions with a synthetic
/// wake, the restore setting turned off for a cancel (and, if planned, a wake), then
/// quit mid-fade. `checks.plan()` chooses where the platform's sequence differs.
///
/// The run waits for each state the engine must reach, and asserts only what every
/// platform's test asserted: each return to idle clears the overlay, and the worker
/// stops on quit. `checks` makes every other assertion, and reads the native levels
/// where its platform reads them.
///
/// `make_backends` is called for the restore guard, an observer and the engine, in
/// that order, so each must discover the same controls. End actions are only
/// recorded. Faded levels are restored however the run ends.
pub fn lifecycle_scenario(
    make_backends: impl FnMut() -> Backends,
    checks: &impl PlatformChecks,
) -> Result<()> {
    run_lifecycle(make_backends, checks, Pacing::Hardware)
}

/// Only for in-memory controls. Keep the worker's own ticks, but let it notice
/// fake clock advances promptly. Real hardware needs the normal polling interval.
pub fn mock_lifecycle_scenario(
    make_backends: impl FnMut() -> Backends,
    checks: &impl PlatformChecks,
) -> Result<()> {
    run_lifecycle(make_backends, checks, Pacing::Mock)
}

fn run_lifecycle(
    mut make_backends: impl FnMut() -> Backends,
    checks: &impl PlatformChecks,
    pacing: Pacing,
) -> Result<()> {
    let clock = FakeClock {
        pacing,
        ..FakeClock::new()
    };
    let plan = checks.plan();
    let mut restore =
        RestoreHardware::capture(make_backends())?.with_attempts(plan.cleanup_attempts);
    let original = restore.original();
    println!("original levels: {original:?}");
    let mut observer = make_backends();
    observer.power = Box::new(MockPower::default());
    let reader = |observer: &mut Backends| checks.read(observer);
    checks
        .check_discovered(original, &mut Probe::new(&mut observer, &reader, pacing))
        .context("hardware changed during discovery")?;
    let mut backends = make_backends();
    let power = MockPower::default();
    backends.power = Box::new(power.clone());
    // The guard can only restore controls it captured.
    checks
        .check_controls(
            Controls {
                brightness: original.brightness.is_some(),
                volume: original.volume.is_some(),
            },
            Controls::of(&observer),
            Controls::of(&backends),
        )
        .context("controls changed during discovery")?;
    let hibernate_supported = backends.hibernate_supported;

    let mut settings = checks.settings();
    for (fade, level) in [
        (&mut settings.dim, original.brightness),
        (&mut settings.volume, original.volume),
    ] {
        fade.target_percent = (level.unwrap_or(1.0) * 50.0).floor() as u8;
    }
    let (sender, repaints) = mpsc::channel();
    let runtime = Runtime {
        handle: Engine::spawn_with_clock(
            settings.clone(),
            backends,
            clock.clone(),
            Box::new(move || {
                let _ = sender.send(());
            }),
        )?,
        repaints,
        checks,
        settle: plan.settle,
        native_level: Cell::new(None),
    };
    let check_faded = |observer: &mut Backends,
                       at: Checkpoint,
                       snapshot: &Snapshot,
                       settings: &Settings,
                       first: Option<Observed>| {
        let fade = Fade {
            snapshot,
            settings,
            original,
            overlay_reference: runtime.overlay_reference(original),
            first,
        };
        checks
            .check_faded(at, &fade, &mut Probe::new(observer, &reader, pacing))
            .with_context(|| format!("at {at:?}: {snapshot:?}"))
    };
    let check_restored = |observer: &mut Backends, after: Restoration| {
        let actions = power.calls();
        checks
            .check_restored(
                &Restored {
                    after,
                    original,
                    actions: &actions,
                },
                &mut Probe::new(observer, &reader, pacing),
            )
            .with_context(|| format!("after {after:?}"))
    };

    // Fade partway, then pause and extend.
    runtime.start()?;
    clock.fast_forward(MIDPOINT);
    let faded = runtime.wait(|s| s.remaining == TIMER - MIDPOINT)?;
    let lowered = check_faded(&mut observer, Checkpoint::Midpoint, &faded, &settings, None)?
        .context("the midpoint check read no levels")?;
    let first = Some(Observed {
        levels: lowered,
        method: faded.dimming.method,
    });
    println!(
        "faded levels: {lowered:?}; overlay alpha={:.3}",
        faded.dimming.overlay_alpha
    );
    runtime.send(Command::Pause)?;
    let paused = runtime.wait(|s| s.state == TimerState::Paused)?;
    let mut check_held = |at: Hold, now: &Snapshot| {
        let held = Held {
            at,
            faded: &faded,
            paused: &paused,
            now,
            lowered,
        };
        checks
            .check_held(&held, &mut Probe::new(&mut observer, &reader, pacing))
            .with_context(|| format!("held {at:?}: {now:?}"))
    };
    check_held(Hold::Paused, &paused)?;
    clock.fast_forward(PAUSED_STEP);
    if plan.paused_tick {
        let ticked = runtime.wait_tick(&clock)?;
        check_held(Hold::Ticked, &ticked)?;
    }
    runtime.send(Command::AddMinutes(15))?;
    let extended = runtime.wait(|s| s.remaining == paused.remaining + TIMER)?;
    check_held(Hold::Extended, &extended)?;

    // Resume, run on as the platform's test did, then cancel.
    runtime.send(Command::Resume)?;
    if !plan.resumed.is_empty() {
        runtime.wait(|s| s.state == TimerState::Running)?;
    }
    let mut remaining = extended.remaining;
    for &step in plan.resumed {
        clock.fast_forward(step);
        remaining = remaining.saturating_sub(step);
        let resumed = runtime.wait(|s| s.remaining == remaining)?;
        check_faded(
            &mut observer,
            Checkpoint::Resumed,
            &resumed,
            &settings,
            first,
        )?;
    }
    runtime.send(Command::Cancel)?;
    let cancelled = runtime.wait(|s| s.state == TimerState::Idle)?;
    ensure!(
        cancelled.dimming.overlay_alpha == 0.0,
        "restoration left the dimming overlay visible"
    );
    check_restored(&mut observer, Restoration::Cancel)?;

    // Finish with each end action, then wake.
    let mut expected_actions = Vec::new();
    for &action in plan.end_actions {
        if action == EndAction::Hibernate && !hibernate_supported {
            println!("hibernate unavailable; skipping hibernate completion");
            continue;
        }
        settings.end_action = action;
        runtime.send(Command::UpdateSettings(settings.clone()))?;
        runtime.start()?;
        clock.fast_forward(TIMER);
        expected_actions.push(action);
        // The worker publishes `Finishing` just before it requests the action.
        let completed = runtime
            .wait(|s| s.state == TimerState::Finishing && power.calls() == expected_actions)?;
        check_faded(
            &mut observer,
            Checkpoint::Completed,
            &completed,
            &settings,
            first,
        )?;
        runtime.send(Command::SystemWoke)?;
        let woke = runtime.wait(|s| s.state == TimerState::Idle)?;
        ensure!(
            woke.dimming.overlay_alpha == 0.0,
            "restoration left the dimming overlay visible"
        );
        check_restored(&mut observer, Restoration::Wake)?;
    }

    // With the restore setting off, cancel (and wake) keep the faded levels but
    // still clear the overlay.
    settings.restore_on_cancel_or_wake = false;
    if plan.restore_off_wake {
        settings.end_action = EndAction::Sleep;
    }
    runtime.send(Command::UpdateSettings(settings.clone()))?;
    let restore_off: &[Checkpoint] = if plan.restore_off_wake {
        &[
            Checkpoint::RestoreOffMidpoint,
            Checkpoint::RestoreOffCompleted,
        ]
    } else {
        &[Checkpoint::RestoreOffMidpoint]
    };
    for &at in restore_off {
        let completes = at == Checkpoint::RestoreOffCompleted;
        runtime.start()?;
        let elapsed = if completes { TIMER } else { MIDPOINT };
        clock.fast_forward(elapsed);
        if completes {
            expected_actions.push(EndAction::Sleep);
        }
        let faded = runtime.wait(|s| {
            s.remaining == TIMER - elapsed
                && (!completes
                    || (s.state == TimerState::Finishing && power.calls() == expected_actions))
        })?;
        let retained = check_faded(&mut observer, at, &faded, &settings, first)
            .context("restore-off run did not fade")?;
        runtime.send(if completes {
            Command::SystemWoke
        } else {
            Command::Cancel
        })?;
        let idle = runtime.wait(|s| s.state == TimerState::Idle)?;
        ensure!(
            idle.dimming.overlay_alpha == 0.0,
            "restore-off left dimming overlay visible"
        );
        checks
            .check_kept(
                at,
                lowered,
                retained,
                &mut Probe::new(&mut observer, &reader, pacing),
            )
            .context("restore-off changed native levels")?;
        match plan.guard_restore {
            GuardRestore::Rewrite => restore.restore()?,
            GuardRestore::RestoreOnly => restore.restore_only()?,
        }
        check_restored(&mut observer, Restoration::Guard)?;
    }

    // Quit mid-fade restores and stops the worker.
    settings.restore_on_cancel_or_wake = true;
    runtime.send(Command::UpdateSettings(settings.clone()))?;
    runtime.start()?;
    clock.fast_forward(MIDPOINT);
    let faded = runtime.wait(|s| s.remaining == TIMER - MIDPOINT)?;
    check_faded(
        &mut observer,
        Checkpoint::BeforeQuit,
        &faded,
        &settings,
        first,
    )?;
    runtime.handle.shutdown();
    let stopped = runtime.handle.snapshot();
    ensure!(
        runtime.handle.send(Command::Pause).is_err(),
        "worker command receiver still open"
    );
    ensure!(
        stopped.dimming.overlay_alpha == 0.0,
        "restoration left the dimming overlay visible"
    );
    checks
        .check_stopped(&Stopped {
            faded: &faded,
            stopped: &stopped,
            actions: &power.calls(),
            expected: &expected_actions,
        })
        .with_context(|| format!("worker stopped as {stopped:?}"))?;
    check_restored(&mut observer, Restoration::Quit)?;
    println!(
        "fades, pause/resume/extend, cancel, recorded completion, wake, restore-off and worker shutdown verified"
    );
    Ok(())
}

/// A volume control that counts its reads, so a test can count the scenario's
/// observer readings.
struct CountedVolume {
    inner: Box<dyn Volume>,
    reads: Arc<AtomicUsize>,
}

impl Volume for CountedVolume {
    fn get(&mut self) -> Result<f32> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get()
    }

    fn set(&mut self, level: f32) -> Result<()> {
        self.inner.set(level)
    }

    fn restore(&mut self, level: f32) -> Result<()> {
        self.inner.restore(level)
    }
}

/// Wraps `make_backends` so that the second backends it builds, the scenario's
/// observer, count their volume reads: one per observer reading when volume is
/// controllable.
pub fn counting_observer(
    mut make_backends: impl FnMut() -> Backends,
) -> (impl FnMut() -> Backends, Arc<AtomicUsize>) {
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&reads);
    let mut built = 0;
    let make = move || {
        let mut backends = make_backends();
        built += 1;
        if built == 2 {
            backends.volume = backends.volume.take().map(|inner| {
                Box::new(CountedVolume {
                    inner,
                    reads: Arc::clone(&counter),
                }) as Box<dyn Volume>
            });
        }
        backends
    };
    (make, reads)
}

/// What one run did to mock controls: the observer's readings, brightness writes
/// with how many of them were restores, and volume writes. Each platform's old
/// test, run on the same mocks, made the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Traffic {
    pub readings: usize,
    /// `(writes, restores)`, or `None` without a brightness control.
    pub brightness: Option<(usize, usize)>,
    pub volume: usize,
}

/// Runs `lifecycle_scenario` on mocks, at `brightness` (or without one) and 60%
/// volume, and reports its traffic once both controls are back at their originals.
pub fn mock_traffic(
    brightness: Option<f32>,
    hibernate_supported: bool,
    checks: &impl PlatformChecks,
) -> Result<Traffic> {
    let display = brightness.map(MockBrightness::new);
    let volume = MockVolume::new(0.6);
    let (make_backends, readings) = counting_observer(mock_backends(
        display.as_ref(),
        Some(&volume),
        hibernate_supported,
    ));
    mock_lifecycle_scenario(make_backends, checks)?;
    if let (Some(display), Some(level)) = (&display, brightness) {
        ensure!(display.level() == level, "brightness not restored");
    }
    ensure!(volume.level() == 0.6, "volume not restored");
    Ok(Traffic {
        readings: readings.load(Ordering::SeqCst),
        brightness: display.map(|display| {
            let state = lock(&display.state);
            (state.set_calls.len(), state.restore_calls.len())
        }),
        volume: lock(&volume.state).set_calls.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{fade::FadePlan, settings::FadeSettings};

    #[test]
    fn mock_settling_checks_the_last_poll_and_stops_on_failure() -> Result<()> {
        let mut observer = mock_backends(None, None, false)();
        let mut probe = Probe::new(&mut observer, &Levels::read, Pacing::Mock);
        let polls = Cell::new(0);
        let check = |_: Levels| {
            polls.set(polls.get() + 1);
            ensure!(polls.get() == 51, "still settling");
            Ok(())
        };
        // Initial reading plus one every 100 ms through the five-second deadline.
        probe.settle(check)?;
        assert_eq!(polls.get(), 51);
        assert!(probe.settle(check).is_err());
        assert_eq!(polls.get(), 102);
        Ok(())
    }

    /// How far an exact mock may read from an expected level: float rounding only.
    const EXACT: f32 = 0.001;

    /// The kit's own checks for in-memory controls, as strict as the mocks allow: the
    /// engine follows its plan exactly, each control reads back the level last
    /// requested (to the nearest of its steps), and readings repeat exactly.
    struct MockChecks {
        /// The step a control rounds writes to, or zero when it takes any level.
        brightness_step: f32,
        volume_step: f32,
        /// A failed native brightness write may hand dimming to the overlay.
        brightness_may_fall_back: bool,
    }

    const STRICT: MockChecks = MockChecks {
        brightness_step: 0.0,
        volume_step: 0.0,
        brightness_may_fall_back: false,
    };

    /// Each reported level is the planned point between its original level and its
    /// target: brightness relative to full for the overlay, volume when controlled.
    fn check_planned(snapshot: &Snapshot, settings: &Settings, original: Levels) -> Result<()> {
        let elapsed = snapshot.total.saturating_sub(snapshot.remaining);
        let planned = |fade: &FadeSettings, from: f32| {
            FadePlan::new(snapshot.total, fade).level_at(
                elapsed,
                from,
                f32::from(fade.target_percent) / 100.0,
            )
        };
        // A failed native write moves the fade to the overlay without changing its
        // plan, so the dimming level follows the plan whichever method dims.
        if snapshot.dimming.method != DimMethod::Unavailable {
            let expected = planned(&settings.dim, original.brightness.unwrap_or(1.0));
            let level = snapshot.dimming.percent.context("no dimming level")? / 100.0;
            ensure!(
                (level - expected).abs() < EXACT,
                "dimming level {level}, planned {expected}"
            );
        }
        if let Some(original) = original.volume {
            let expected = planned(&settings.volume, original);
            let level = snapshot.volume_percent.context("no volume level")? / 100.0;
            ensure!(
                (level - expected).abs() < EXACT,
                "volume level {level}, planned {expected}"
            );
        }
        Ok(())
    }

    impl PlatformChecks for MockChecks {
        /// Every step any platform runs: a paused tick, two resumed steps, every
        /// end action and a restore-off wake.
        fn plan(&self) -> Plan {
            Plan {
                paused_tick: true,
                resumed: const { &[Duration::from_secs(60), Duration::from_secs(990)] },
                end_actions: &[EndAction::Sleep, EndAction::Hibernate, EndAction::Shutdown],
                restore_off_wake: true,
                guard_restore: GuardRestore::Rewrite,
                cleanup_attempts: 3,
                settle: Duration::from_secs(15),
            }
        }

        fn read(&self, observer: &mut Backends) -> Result<Levels> {
            Levels::observe(observer)
        }

        fn check_snapshot(&self, snapshot: &Snapshot) -> Result<()> {
            if let Some(error) = &snapshot.last_error {
                ensure!(
                    self.brightness_may_fall_back
                        && snapshot.dimming.method != DimMethod::Native
                        && error.starts_with("setting brightness:"),
                    "engine error: {snapshot:?}"
                );
            }
            Ok(())
        }

        fn check_discovered(&self, original: Levels, probe: &mut Probe<'_>) -> Result<()> {
            probe.read()?.ensure_within(original, EXACT, EXACT)
        }

        fn check_controls(
            &self,
            guard: Controls,
            observer: Controls,
            engine: Controls,
        ) -> Result<()> {
            ensure!(observer == guard && engine == guard);
            Ok(())
        }

        fn check_faded(
            &self,
            at: Checkpoint,
            fade: &Fade<'_>,
            probe: &mut Probe<'_>,
        ) -> Result<Option<Levels>> {
            let Fade {
                snapshot,
                settings,
                original,
                overlay_reference,
                first,
                ..
            } = *fade;
            let actual = probe.read()?;
            ensure!(snapshot.volume_supported == original.volume.is_some());
            match at {
                Checkpoint::Midpoint => ensure!(snapshot.state == TimerState::Running),
                Checkpoint::Completed | Checkpoint::RestoreOffCompleted => ensure!(
                    snapshot.remaining == Duration::ZERO && snapshot.ends_at.is_none(),
                    "completed with time left"
                ),
                _ => {}
            }
            // An extended timer holds the level it reached until its new plan
            // passes it, so only timers that ran unextended follow the plan.
            if at != Checkpoint::Resumed {
                check_planned(snapshot, settings, original)?;
            }
            // Native brightness reads what the engine applied; once the overlay
            // dims, it keeps the level it last took.
            let native = snapshot.dimming.method == DimMethod::Native;
            let reported = Levels::reported(snapshot, original);
            let expected = Levels {
                brightness: if native {
                    reported.brightness
                } else {
                    original.brightness.map(|_| overlay_reference)
                },
                ..reported
            };
            ensure!(
                actual.within(
                    expected,
                    self.brightness_step / 2.0 + EXACT,
                    self.volume_step / 2.0 + EXACT,
                ),
                "native levels {actual:?}, requested {expected:?}"
            );
            if at == Checkpoint::RestoreOffMidpoint
                && let Some(first) = first
            {
                // Native brightness repeats the first fade only when both fades
                // reached the displays; volume always does.
                let both_native = native && first.method == DimMethod::Native;
                let comparable = |levels: Levels| Levels {
                    brightness: levels.brightness.filter(|_| both_native),
                    ..levels
                };
                ensure!(
                    comparable(actual).within(comparable(first.levels), EXACT, EXACT),
                    "restore-off fade {actual:?} differs from the first fade {:?}",
                    first.levels
                );
            }
            check_overlay(snapshot, overlay_reference)?;
            Ok(Some(actual))
        }

        fn check_held(&self, held: &Held<'_>, probe: &mut Probe<'_>) -> Result<()> {
            let Held {
                at,
                faded,
                paused,
                now,
                lowered,
            } = *held;
            ensure!(now.state == TimerState::Paused, "not paused");
            match at {
                Hold::Paused => {
                    ensure!(paused.remaining == faded.remaining, "pause lost time");
                    ensure!(
                        paused.dimming.overlay_alpha == faded.dimming.overlay_alpha,
                        "pause changed overlay opacity"
                    );
                    return Ok(());
                }
                Hold::Ticked => {
                    ensure!(
                        now.remaining == paused.remaining,
                        "pause changed remaining time"
                    );
                    ensure!(
                        now.dimming == paused.dimming
                            && now.volume_percent == paused.volume_percent,
                        "fades continued while paused"
                    );
                }
                Hold::Extended => {
                    ensure!(now.total == paused.total + TIMER, "extension lost time");
                    ensure!(now.dimming == paused.dimming);
                    ensure!(now.volume_percent == paused.volume_percent);
                }
            }
            probe.read()?.ensure_within(lowered, EXACT, EXACT)
        }

        fn check_restored(&self, restored: &Restored<'_>, probe: &mut Probe<'_>) -> Result<()> {
            if restored.after == Restoration::Cancel {
                ensure!(
                    restored.actions.is_empty(),
                    "cancel performed an end action"
                );
            }
            probe.read()?.ensure_within(restored.original, EXACT, EXACT)
        }

        fn check_kept(
            &self,
            _at: Checkpoint,
            _first: Levels,
            retained: Option<Levels>,
            probe: &mut Probe<'_>,
        ) -> Result<()> {
            let retained = retained.context("no reading before the levels were kept")?;
            probe.read()?.ensure_within(retained, EXACT, EXACT)
        }

        fn check_stopped(&self, stopped: &Stopped<'_>) -> Result<()> {
            let Stopped {
                faded,
                stopped,
                actions,
                expected,
            } = *stopped;
            ensure!(stopped.state == TimerState::Idle, "worker did not stop");
            ensure!(stopped.last_error == faded.last_error);
            ensure!(actions == expected, "unexpected end action");
            self.check_snapshot(stopped)
        }
    }

    /// A display that takes its first `working` writes and fails every later one,
    /// while restores still succeed. Clones share the display and the count.
    #[derive(Clone)]
    struct FailsAfter {
        display: MockBrightness,
        working: usize,
        writes: Arc<AtomicUsize>,
    }

    impl FailsAfter {
        fn new(level: f32, working: usize) -> Self {
            Self {
                display: MockBrightness::new(level),
                working,
                writes: Arc::default(),
            }
        }

        fn backends(&self, volume: &MockVolume) -> impl FnMut() -> Backends {
            let display = self.clone();
            let volume = volume.clone();
            move || Backends {
                brightness: Some(Box::new(display.clone())),
                volume: Some(Box::new(volume.clone())),
                power: Box::new(MockPower::default()),
                hibernate_supported: false,
            }
        }
    }

    impl Brightness for FailsAfter {
        fn get(&mut self) -> Result<f32> {
            self.display.get()
        }

        fn set(&mut self, level: f32) -> Result<()> {
            if self.writes.fetch_add(1, Ordering::SeqCst) < self.working {
                self.display.set(level)
            } else {
                bail!("display stopped taking writes")
            }
        }

        fn restore(&mut self, level: f32) -> Result<()> {
            self.display.restore(level)
        }
    }

    /// A control that rounds every write to one of `steps` levels, as a coarse
    /// backlight or a whole-percent volume does. Clones share the level and the
    /// steps written.
    #[derive(Clone)]
    struct Stepped {
        step: Arc<Mutex<u32>>,
        written: Arc<Mutex<Vec<u32>>>,
        steps: u32,
    }

    impl Stepped {
        fn new(step: u32, steps: u32) -> Self {
            Self {
                step: Arc::new(Mutex::new(step)),
                written: Arc::default(),
                steps,
            }
        }

        fn level(&self) -> f32 {
            *lock(&self.step) as f32 / self.steps as f32
        }

        fn write(&self, level: f32) {
            let step = (level * self.steps as f32).round() as u32;
            *lock(&self.step) = step;
            lock(&self.written).push(step);
        }

        fn written(&self) -> Vec<u32> {
            lock(&self.written).clone()
        }
    }

    impl Brightness for Stepped {
        fn get(&mut self) -> Result<f32> {
            Ok(self.level())
        }

        fn set(&mut self, level: f32) -> Result<()> {
            self.write(level);
            Ok(())
        }

        fn restore(&mut self, level: f32) -> Result<()> {
            self.write(level);
            Ok(())
        }
    }

    impl Volume for Stepped {
        fn get(&mut self) -> Result<f32> {
            Ok(self.level())
        }

        fn set(&mut self, level: f32) -> Result<()> {
            self.write(level);
            Ok(())
        }
    }

    /// Reads 0.5 and refuses every write, counting each `restore`.
    struct RefusesRestore(Arc<AtomicUsize>);

    impl Brightness for RefusesRestore {
        fn get(&mut self) -> Result<f32> {
            Ok(0.5)
        }

        fn set(&mut self, _: f32) -> Result<()> {
            bail!("display rejected the write")
        }

        fn restore(&mut self, _: f32) -> Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            bail!("display rejected the restore")
        }
    }

    #[test]
    fn the_guard_restores_volume_even_when_the_percent_was_just_written() -> Result<()> {
        // CLI volume skips an unchanged whole percent on `set`. Cleanup that
        // used `set` after a fade step at the captured percent would leave the
        // machine at the faded level.
        for restore_only in [false, true] {
            let (volume, writes) = crate::platform::fake_percent_volume::volume(0.6);
            let mut guard = RestoreHardware::capture(Backends {
                brightness: None,
                volume: Some(Box::new(volume)),
                power: Box::new(MockPower::default()),
                hibernate_supported: false,
            })?;
            guard.backends.volume.as_mut().unwrap().set(0.6)?;
            assert_eq!(writes.percents(), [60]);
            if restore_only {
                guard.restore_only()?;
            } else {
                guard.restore()?;
            }
            assert_eq!(
                writes.percents(),
                [60, 60],
                "guard cleanup must write the captured percent"
            );
        }
        Ok(())
    }

    #[test]
    fn the_guard_retries_a_failed_restore_only_as_often_as_asked() -> Result<()> {
        for attempts in [1, 3] {
            let restores = Arc::new(AtomicUsize::new(0));
            let guard = RestoreHardware::capture(Backends {
                brightness: Some(Box::new(RefusesRestore(restores.clone()))),
                volume: None,
                power: Box::new(MockPower::default()),
                hibernate_supported: false,
            })?
            .with_attempts(attempts);
            drop(guard);
            assert_eq!(restores.load(Ordering::SeqCst), attempts);
        }
        Ok(())
    }

    #[test]
    fn runtime_lifecycle_matches_engine_in_native_and_overlay_modes() -> Result<()> {
        for (initial_brightness, hibernate_supported) in [(Some(0.8), true), (None, false)] {
            let brightness = initial_brightness.map(MockBrightness::new);
            let volume = MockVolume::new(0.6);
            mock_lifecycle_scenario(
                mock_backends(brightness.as_ref(), Some(&volume), hibernate_supported),
                &STRICT,
            )?;
            if let Some(brightness) = brightness {
                assert_eq!(brightness.level(), 0.8);
            }
            assert_eq!(volume.level(), 0.6);
        }
        Ok(())
    }

    #[test]
    fn overlay_dims_relative_to_the_last_native_level_after_a_failed_write() -> Result<()> {
        // The first fade step reaches the display; the next one fails and hands
        // the rest of the fade to the overlay, relative to that first step.
        let display = FailsAfter::new(0.8, 1);
        let volume = MockVolume::new(0.6);
        mock_lifecycle_scenario(
            display.backends(&volume),
            &MockChecks {
                brightness_may_fall_back: true,
                ..STRICT
            },
        )?;
        let writes = lock(&display.display.state).set_calls.clone();
        assert!(
            writes[0] < 0.8,
            "the first fade step was not native: {writes:?}"
        );
        assert!(display.writes.load(Ordering::SeqCst) > 1);
        assert_eq!(display.display.level(), 0.8);
        assert_eq!(volume.level(), 0.6);
        Ok(())
    }

    #[test]
    fn restore_off_compares_brightness_only_between_native_fades() -> Result<()> {
        // The first fade, its continuation and both completions reach the display;
        // from the restore-off fade on, the overlay takes over.
        let display = FailsAfter::new(0.8, 4);
        let volume = MockVolume::new(0.6);
        mock_lifecycle_scenario(
            display.backends(&volume),
            &MockChecks {
                brightness_may_fall_back: true,
                ..STRICT
            },
        )?;
        assert!(display.writes.load(Ordering::SeqCst) > 4);
        assert_eq!(display.display.level(), 0.8);
        assert_eq!(volume.level(), 0.6);
        Ok(())
    }

    #[test]
    fn coarse_backlight_fades_by_the_steps_it_has() -> Result<()> {
        // At 5 of 34 steps, the midpoint request of about 3.8 steps reads back as
        // 4/34, and each later request as the step nearest to it.
        let backlight = Stepped::new(5, 34);
        let volume = MockVolume::new(0.6);
        let make_backends = {
            let backlight = backlight.clone();
            let volume = volume.clone();
            move || Backends {
                brightness: Some(Box::new(backlight.clone())),
                volume: Some(Box::new(volume.clone())),
                power: Box::new(MockPower::default()),
                hibernate_supported: false,
            }
        };
        mock_lifecycle_scenario(
            make_backends,
            &MockChecks {
                brightness_step: 1.0 / 34.0,
                ..STRICT
            },
        )?;
        let written = backlight.written();
        assert!(written.contains(&4), "no one-step fade: {written:?}");
        assert_eq!(*lock(&backlight.step), 5);
        assert_eq!(volume.level(), 0.6);
        Ok(())
    }

    #[test]
    fn whole_percent_volume_rounds_requested_levels() -> Result<()> {
        // From 62%, the midpoint request of 46.5% reads back as a whole percentage.
        let output = Stepped::new(62, 100);
        let brightness = MockBrightness::new(0.8);
        let make_backends = {
            let output = output.clone();
            let brightness = brightness.clone();
            move || Backends {
                brightness: Some(Box::new(brightness.clone())),
                volume: Some(Box::new(output.clone())),
                power: Box::new(MockPower::default()),
                hibernate_supported: false,
            }
        };
        mock_lifecycle_scenario(
            make_backends,
            &MockChecks {
                volume_step: 0.01,
                ..STRICT
            },
        )?;
        let written = output.written();
        assert!(
            written.iter().any(|step| (46..=47).contains(step)),
            "no midpoint write: {written:?}"
        );
        assert_eq!(*lock(&output.step), 62);
        assert_eq!(brightness.level(), 0.8);
        Ok(())
    }

    #[test]
    fn guard_restores_each_original_backlight_after_partial_and_zero_observations() -> Result<()> {
        // A read captures each backlight's original level just as a display group
        // does. Only the hardware I/O is substituted so this failure-path check runs
        // by default.
        struct Backlights {
            levels: Arc<Mutex<[f32; 2]>>,
            originals: [f32; 2],
            reference: f32,
        }

        impl Brightness for Backlights {
            fn get(&mut self) -> Result<f32> {
                self.originals = *lock(&self.levels);
                self.reference = self.originals.into_iter().fold(0.0, f32::max);
                Ok(self.reference)
            }

            fn set(&mut self, level: f32) -> Result<()> {
                if self.reference > 0.0 {
                    let ratio = level / self.reference;
                    *lock(&self.levels) = self.originals.map(|value| value * ratio);
                }
                Ok(())
            }

            fn restore(&mut self, level: f32) -> Result<()> {
                self.set(level)
            }
        }

        for faded in [[0.8, 0.15], [0.0, 0.0]] {
            let levels = Arc::new(Mutex::new([0.8, 0.2]));
            let backends = || Backends {
                brightness: Some(Box::new(Backlights {
                    levels: Arc::clone(&levels),
                    originals: [0.0; 2],
                    reference: 0.0,
                })),
                volume: None,
                power: Box::new(MockPower::default()),
                hibernate_supported: false,
            };
            {
                let _guard = RestoreHardware::capture(backends())?;
                let mut observer = backends();
                *lock(&levels) = faded;
                Levels::read(&mut observer)?;
                // Drop models cleanup when a runtime assertion returns an error.
            }
            assert_eq!(*lock(&levels), [0.8, 0.2]);
        }
        Ok(())
    }

    #[test]
    fn fast_forward_moves_timer_time_without_looking_like_a_wake() {
        let clock = FakeClock::new();
        let start = clock.now();
        clock.fast_forward(Duration::from_secs(600));
        let after = clock.now();
        assert_eq!(after.monotonic - start.monotonic, Duration::from_secs(600));
        assert_eq!(
            after.wall.duration_since(start.wall).unwrap(),
            Duration::from_millis(250)
        );
    }
}
