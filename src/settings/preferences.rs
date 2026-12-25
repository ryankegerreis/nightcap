//! The one live copy of the person's preferences while Nightcap runs.
//!
//! `Preferences` loads the settings file, holds this machine's capabilities against
//! every value that comes in, publishes each change to its subscribers (the engine
//! and the update checker), and saves the change `SAVE_DELAY` after the last edit
//! in a burst, or at once on exit. Surfaces read and edit through it and never
//! save, send or limit anything themselves. A UI frame can hold its edits back and
//! publish them as one change (`edit_held`, `publish`), so a running fade never
//! sees half of a frame's settings. The parent module is the file format.

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::anyhow;

use super::{EndAction, MAX_DURATION_MIN, MIN_DURATION_MIN, Settings};
use crate::{
    engine::{Command, EngineHandle, TimerStarted},
    updates::UpdateChecker,
};

/// How long after the last edit a change is written, so a burst of edits (a slider
/// drag) is saved once.
pub const SAVE_DELAY: Duration = Duration::from_millis(300);

/// What this machine can do, which bounds what the preferences may ask for.
/// Checked once at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// Hibernate is available, including permission to request it.
    pub hibernate: bool,
}

/// Something that follows the preferences. It starts from the settings it was
/// created with, then hears each change, already within the capability limits.
pub trait Subscriber {
    fn changed(&mut self, settings: &Settings);
}

impl Subscriber for EngineHandle {
    fn changed(&mut self, settings: &Settings) {
        if let Err(error) = self.send(Command::UpdateSettings(settings.clone())) {
            log::warn!("Could not update the timer settings: {error}");
        }
    }
}

impl Subscriber for UpdateChecker {
    fn changed(&mut self, settings: &Settings) {
        self.set_enabled(settings.check_for_updates);
    }
}

/// When a save falls due, and how `Preferences` asks to be polled then.
pub trait SaveClock {
    fn now(&self) -> Instant;
    /// A save is pending: make sure `Preferences::poll` runs again after `delay`.
    fn wake_after(&self, delay: Duration);
}

/// The clock `Preferences` loads with: real time, and no way to ask for a poll.
/// A save pending before `with_clock` attaches a real one waits for that.
struct UnattachedClock;

impl SaveClock for UnattachedClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wake_after(&self, _delay: Duration) {}
}

pub struct Preferences {
    settings: Settings,
    /// What the subscribers last heard; `settings` differs while an edit is held.
    published: Settings,
    /// Where the settings file lives, or why there is none.
    path: Result<PathBuf, String>,
    capabilities: Capabilities,
    clock: Box<dyn SaveClock>,
    subscribers: Vec<Box<dyn Subscriber>>,
    save_after: Option<Instant>,
}

impl Preferences {
    /// Loads and normalizes the file at `path`, falling back to defaults, then holds
    /// it to `capabilities`. A value the machine cannot honour is replaced and the
    /// replacement saved at once, so the file stops asking for it. This needs no UI:
    /// attach the clock that wakes it with `with_clock` once there is one.
    pub fn load(path: anyhow::Result<PathBuf>, capabilities: Capabilities) -> Self {
        let path = path.map_err(|error| format!("{error:#}"));
        let settings = match &path {
            Ok(path) => Settings::load_from(path),
            Err(error) => {
                log::warn!("Using default settings: {error}");
                Settings::default()
            }
        };
        let mut preferences = Self {
            published: settings.clone(),
            settings,
            path,
            capabilities,
            clock: Box::new(UnattachedClock),
            subscribers: Vec::new(),
            save_after: None,
        };
        if preferences.limit() {
            preferences.published = preferences.settings.clone();
            if let Err(error) = preferences.write() {
                log::warn!("Could not save the fallback end action: {error:#}");
            }
        }
        preferences
    }

    /// Times saves with `clock`, which can wake the app to poll; a save already
    /// pending asks it for a poll when due.
    pub fn with_clock(mut self, clock: Box<dyn SaveClock>) -> Self {
        self.clock = clock;
        self.poll();
        self
    }

    /// Adds a subscriber, which already holds the current settings.
    pub fn subscribe(&mut self, subscriber: impl Subscriber + 'static) {
        self.subscribers.push(Box::new(subscriber));
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Lets `edit` change the settings in place. If, within the capability limits,
    /// they differ afterwards, the change is scheduled for saving and published,
    /// together with any held one.
    pub fn edit<R>(&mut self, edit: impl FnOnce(&mut Settings) -> R) -> R {
        let result = self.edit_held(edit);
        self.publish();
        result
    }

    /// Like `edit`, but holds the change back from the subscribers until the next
    /// `publish` or `edit`, so several edits reach them as one change. It is
    /// scheduled for saving at once either way.
    pub fn edit_held<R>(&mut self, edit: impl FnOnce(&mut Settings) -> R) -> R {
        let before = self.settings.clone();
        let result = edit(&mut self.settings);
        self.limit();
        if self.settings != before {
            self.schedule_save();
        }
        result
    }

    /// Tells the subscribers about every change they have not heard yet, as one.
    pub fn publish(&mut self) {
        if self.settings != self.published {
            for subscriber in &mut self.subscribers {
                subscriber.changed(&self.settings);
            }
            self.published = self.settings.clone();
        }
    }

    /// Records a started timer's length as the one the next launch offers, and
    /// returns it in whole minutes, bounded like the duration picker. Extending a
    /// timer is not a start, so only `TimerStarted` events come here.
    pub fn record_start(&mut self, started: TimerStarted) -> u32 {
        let minutes = start_minutes(started);
        self.edit(|settings| settings.last_duration_min = minutes);
        minutes
    }

    /// On exit, once the subscribers have stopped: records `last_start` like
    /// `record_start`, and saves anything pending now. It publishes nothing and asks
    /// for no wake, since nothing is left to hear or to poll.
    pub fn finish(&mut self, last_start: Option<TimerStarted>) {
        if let Some(started) = last_start {
            let minutes = start_minutes(started);
            if std::mem::replace(&mut self.settings.last_duration_min, minutes) != minutes {
                self.save_after = Some(self.clock.now());
            }
        }
        self.flush();
    }

    /// Saves a pending change once `SAVE_DELAY` has passed since the last edit, or
    /// asks to be polled again when it will have. The app's wake can come early, and
    /// a pass in between can drop the one asked for, so every early poll re-asks.
    pub fn poll(&mut self) {
        let Some(deadline) = self.save_after else {
            return;
        };
        let now = self.clock.now();
        if now >= deadline {
            self.save();
        } else {
            self.clock.wake_after(deadline - now);
        }
    }

    /// Saves a pending change now, however recent. Dropping `Preferences` does too.
    pub fn flush(&mut self) {
        if self.save_after.is_some() {
            self.save();
        }
    }

    /// The only place capability limits apply. Returns whether a value changed.
    fn limit(&mut self) -> bool {
        if self.settings.end_action == EndAction::Hibernate && !self.capabilities.hibernate {
            log::warn!("Hibernate is unavailable on this machine; using Sleep instead");
            self.settings.end_action = EndAction::Sleep;
            return true;
        }
        false
    }

    fn schedule_save(&mut self) {
        self.save_after = Some(self.clock.now() + SAVE_DELAY);
        self.clock.wake_after(SAVE_DELAY);
    }

    fn save(&mut self) {
        self.save_after = None;
        if let Err(error) = self.write() {
            log::warn!("Could not save settings: {error:#}");
        }
    }

    fn write(&self) -> anyhow::Result<()> {
        match &self.path {
            Ok(path) => self.settings.save_to(path),
            Err(error) => Err(anyhow!("{error}")),
        }
    }
}

/// A start's length in whole minutes, bounded like the duration picker.
fn start_minutes(started: TimerStarted) -> u32 {
    (started.length.as_secs() / 60).clamp(u64::from(MIN_DURATION_MIN), u64::from(MAX_DURATION_MIN))
        as u32
}

impl Drop for Preferences {
    fn drop(&mut self) {
        self.flush();
    }
}

/// A clock tests move by hand, which records each requested wake.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct FakeClock(std::sync::Arc<std::sync::Mutex<FakeTime>>);

#[cfg(test)]
pub(crate) struct FakeTime {
    now: Instant,
    pub(crate) wakes: Vec<Duration>,
}

#[cfg(test)]
impl FakeClock {
    pub(crate) fn new() -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(FakeTime {
            now: Instant::now(),
            wakes: Vec::new(),
        })))
    }

    pub(crate) fn advance(&self, by: Duration) {
        self.0.lock().unwrap().now += by;
    }

    pub(crate) fn wakes(&self) -> Vec<Duration> {
        std::mem::take(&mut self.0.lock().unwrap().wakes)
    }
}

#[cfg(test)]
impl SaveClock for FakeClock {
    fn now(&self) -> Instant {
        self.0.lock().unwrap().now
    }

    fn wake_after(&self, delay: Duration) {
        self.0.lock().unwrap().wakes.push(delay);
    }
}

/// A subscriber that records every change it hears.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct Heard(std::sync::Arc<std::sync::Mutex<Vec<Settings>>>);

#[cfg(test)]
impl Heard {
    pub(crate) fn take(&self) -> Vec<Settings> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[cfg(test)]
impl Subscriber for Heard {
    fn changed(&mut self, settings: &Settings) {
        self.0.lock().unwrap().push(settings.clone());
    }
}

/// Writes a settings file for tests that seed Preferences without going through a
/// live Preferences instance.
#[cfg(test)]
pub(crate) fn write_file(path: &std::path::Path, settings: &Settings) {
    settings.save_to(path).unwrap();
}

/// Reads a settings file in tests that assert what Preferences flushed to disk.
#[cfg(test)]
pub(crate) fn read_file(path: &std::path::Path) -> Settings {
    Settings::load_from(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        controls::{TimerControls as _, TimerRequest},
        engine::{Engine, TimerState},
        platform::Backends,
        testing::MockPower,
    };

    const HIBERNATE: Capabilities = Capabilities { hibernate: true };
    const NO_HIBERNATE: Capabilities = Capabilities { hibernate: false };

    struct Harness {
        dir: tempfile::TempDir,
        clock: FakeClock,
        heard: Heard,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                clock: FakeClock::new(),
                heard: Heard::default(),
            }
        }

        fn path(&self) -> PathBuf {
            self.dir.path().join("settings.json")
        }

        fn write(&self, settings: &Settings) {
            settings.save_to(&self.path()).unwrap();
        }

        fn load(&self, capabilities: Capabilities) -> Preferences {
            let mut preferences = Preferences::load(Ok(self.path()), capabilities)
                .with_clock(Box::new(self.clock.clone()));
            preferences.subscribe(self.heard.clone());
            preferences
        }

        /// What the file holds now, or `None` when nothing was written.
        fn saved(&self) -> Option<Settings> {
            let path = self.path();
            path.exists().then(|| Settings::load_from(&path))
        }
    }

    #[test]
    fn edits_in_a_burst_are_published_at_once_and_saved_once_after_the_delay() {
        let h = Harness::new();
        let mut preferences = h.load(HIBERNATE);
        assert_eq!(preferences.settings(), &Settings::default());
        assert_eq!(h.saved(), None, "loading defaults writes nothing");

        preferences.edit(|settings| settings.dim.target_percent = 30);
        assert_eq!(h.clock.wakes(), [SAVE_DELAY], "asks to be polled when due");
        h.clock.advance(SAVE_DELAY / 2);
        preferences.poll();
        preferences.edit(|settings| settings.dim.target_percent = 40);
        let heard: Vec<_> = h
            .heard
            .take()
            .iter()
            .map(|s| s.dim.target_percent)
            .collect();
        assert_eq!(heard, [30, 40], "every edit reaches subscribers at once");

        // The delay counts from the last edit of the burst.
        h.clock.advance(SAVE_DELAY - Duration::from_millis(1));
        preferences.poll();
        assert_eq!(h.saved(), None, "not saved before the delay");
        h.clock.advance(Duration::from_millis(1));
        preferences.poll();
        assert_eq!(h.saved().unwrap().dim.target_percent, 40);

        // Once saved, nothing is pending: a later file change is not overwritten.
        std::fs::remove_file(h.path()).unwrap();
        h.clock.advance(SAVE_DELAY);
        preferences.poll();
        preferences.flush();
        drop(preferences);
        assert_eq!(h.saved(), None);
    }

    #[test]
    fn an_early_poll_asks_again_for_the_time_left() {
        let h = Harness::new();
        let mut preferences = h.load(HIBERNATE);
        preferences.edit(|settings| settings.dim.target_percent = 30);
        assert_eq!(h.clock.wakes(), [SAVE_DELAY]);
        // egui wakes a little early, and a pass in between can drop the wake: each
        // poll before the deadline asks again for what is left.
        h.clock.advance(Duration::from_millis(100));
        preferences.poll();
        assert_eq!(h.clock.wakes(), [SAVE_DELAY - Duration::from_millis(100)]);
        preferences.poll();
        assert_eq!(h.clock.wakes(), [SAVE_DELAY - Duration::from_millis(100)]);
        assert_eq!(h.saved(), None);
        // A due poll saves and asks for nothing more.
        h.clock.advance(SAVE_DELAY);
        preferences.poll();
        assert_eq!(h.saved().unwrap().dim.target_percent, 30);
        assert!(h.clock.wakes().is_empty());
        preferences.poll();
        assert!(
            h.clock.wakes().is_empty(),
            "nothing pending, nothing to ask"
        );
    }

    #[test]
    fn held_edits_reach_subscribers_once_as_one_change() {
        let h = Harness::new();
        let mut preferences = h.load(HIBERNATE);
        preferences.edit_held(|settings| settings.dim.enabled = false);
        preferences.edit_held(|settings| settings.dim.target_percent = 80);
        assert!(h.heard.take().is_empty(), "held");
        assert_eq!(
            h.clock.wakes(),
            [SAVE_DELAY, SAVE_DELAY],
            "saving is not held"
        );
        preferences.publish();
        let heard = h.heard.take();
        assert_eq!(heard.len(), 1);
        assert!(!heard[0].dim.enabled);
        assert_eq!(heard[0].dim.target_percent, 80);
        preferences.publish();
        assert!(h.heard.take().is_empty(), "already heard");

        // An `edit` publishes a held change along with its own.
        preferences.edit_held(|settings| settings.volume.enabled = false);
        preferences.edit(|settings| settings.show_time_in_menu_bar = false);
        let heard = h.heard.take();
        assert_eq!(heard.len(), 1);
        assert!(!heard[0].volume.enabled && !heard[0].show_time_in_menu_bar);

        // A held change undone before publishing was never news.
        preferences.edit_held(|settings| settings.dim.enabled = true);
        preferences.edit_held(|settings| settings.dim.enabled = false);
        preferences.publish();
        assert!(h.heard.take().is_empty());
    }

    #[test]
    fn finishing_saves_the_last_start_without_publishing_or_waking() {
        let h = Harness::new();
        let mut preferences = h.load(HIBERNATE);
        preferences.finish(Some(TimerStarted {
            length: Duration::from_secs(90 * 60),
        }));
        assert!(h.heard.take().is_empty(), "the subscribers have stopped");
        assert!(h.clock.wakes().is_empty(), "nothing is left to poll");
        assert_eq!(h.saved().unwrap().last_duration_min, 90);

        // The same length again, with nothing else pending, writes nothing.
        std::fs::remove_file(h.path()).unwrap();
        preferences.finish(Some(TimerStarted {
            length: Duration::from_secs(90 * 60),
        }));
        assert_eq!(h.saved(), None);
        // A pending edit is saved with it.
        preferences.edit(|settings| settings.dim.enabled = false);
        h.heard.take();
        h.clock.wakes();
        preferences.finish(None);
        assert!(!h.saved().unwrap().dim.enabled);
        assert!(h.heard.take().is_empty() && h.clock.wakes().is_empty());
    }

    #[test]
    fn without_a_settings_file_defaults_load_and_edits_still_publish() {
        let clock = FakeClock::new();
        let heard = Heard::default();
        let mut preferences =
            Preferences::load(Err(anyhow!("no configuration directory")), HIBERNATE)
                .with_clock(Box::new(clock.clone()));
        preferences.subscribe(heard.clone());
        assert_eq!(preferences.settings(), &Settings::default());
        preferences.edit(|settings| settings.dim.enabled = false);
        assert_eq!(heard.take().len(), 1);
        // Saving fails quietly, now or later.
        preferences.poll();
        clock.advance(SAVE_DELAY);
        preferences.poll();
        preferences.edit(|settings| settings.dim.enabled = true);
        preferences.flush();
        preferences.finish(Some(TimerStarted {
            length: Duration::from_secs(60 * 60),
        }));
        drop(preferences);
    }

    #[test]
    fn a_clock_attached_after_loading_is_asked_to_wake_for_a_pending_save() {
        let h = Harness::new();
        // Read before the edit, so a stalled runner cannot make the save due early.
        let clock = FakeClock::new();
        let mut preferences = Preferences::load(Ok(h.path()), HIBERNATE);
        preferences.edit(|settings| settings.dim.enabled = false);
        let preferences = preferences.with_clock(Box::new(clock.clone()));
        let wakes = clock.wakes();
        assert_eq!(wakes.len(), 1);
        assert!(wakes[0] >= SAVE_DELAY);
        drop(preferences);
        assert!(!h.saved().unwrap().dim.enabled);
    }

    #[test]
    fn an_edit_that_changes_nothing_is_neither_published_nor_saved() {
        let h = Harness::new();
        let mut preferences = h.load(HIBERNATE);
        let result = preferences.edit(|settings| {
            settings.dim.enabled = !settings.dim.enabled;
            settings.dim.enabled = !settings.dim.enabled;
            7
        });
        assert_eq!(result, 7, "the edit's result comes back");
        assert!(h.heard.take().is_empty());
        assert!(h.clock.wakes().is_empty());
        preferences.flush();
        assert_eq!(h.saved(), None);
    }

    #[test]
    fn a_pending_save_is_written_on_exit_or_drop() {
        let h = Harness::new();
        let mut preferences = h.load(HIBERNATE);
        preferences.edit(|settings| settings.show_time_in_menu_bar = false);
        preferences.flush();
        assert!(!h.saved().unwrap().show_time_in_menu_bar, "flushed on exit");

        preferences.edit(|settings| settings.restore_on_cancel_or_wake = false);
        drop(preferences);
        let saved = h.saved().unwrap();
        assert!(!saved.restore_on_cancel_or_wake, "flushed on drop");
        assert!(!saved.show_time_in_menu_bar);
    }

    #[test]
    fn the_file_gets_the_same_contents_the_codec_writes() {
        let h = Harness::new();
        let mut preferences = h.load(HIBERNATE);
        preferences.edit(|settings| settings.end_action = EndAction::Shutdown);
        let expected = preferences.settings().clone();
        drop(preferences);
        let reference = h.dir.path().join("reference.json");
        expected.save_to(&reference).unwrap();
        assert_eq!(
            std::fs::read(h.path()).unwrap(),
            std::fs::read(reference).unwrap()
        );
    }

    #[test]
    fn loading_normalizes_the_file_without_saving_it() {
        let h = Harness::new();
        std::fs::write(h.path(), r#"{"last_duration_min": 5000}"#).unwrap();
        let preferences = h.load(HIBERNATE);
        assert_eq!(preferences.settings().last_duration_min, MAX_DURATION_MIN);
        drop(preferences);
        assert_eq!(
            std::fs::read_to_string(h.path()).unwrap(),
            r#"{"last_duration_min": 5000}"#
        );
    }

    #[test]
    fn unavailable_hibernate_loads_as_sleep_and_saves_that_at_once() {
        let h = Harness::new();
        let hibernate = Settings {
            end_action: EndAction::Hibernate,
            ..Settings::default()
        };
        h.write(&hibernate);

        let preferences = h.load(NO_HIBERNATE);
        assert_eq!(preferences.settings().end_action, EndAction::Sleep);
        assert_eq!(
            h.saved().unwrap().end_action,
            EndAction::Sleep,
            "saved before any edit"
        );
        assert!(h.clock.wakes().is_empty(), "nothing left pending");
        drop(preferences);

        // Where hibernate works, the saved choice stays.
        h.write(&hibernate);
        let preferences = h.load(HIBERNATE);
        assert_eq!(preferences.settings().end_action, EndAction::Hibernate);
        drop(preferences);
        assert_eq!(h.saved().unwrap().end_action, EndAction::Hibernate);
    }

    #[test]
    fn unavailable_hibernate_cannot_be_reintroduced_by_an_edit() {
        let h = Harness::new();
        let mut preferences = h.load(NO_HIBERNATE);
        preferences.edit(|settings| {
            settings.end_action = EndAction::Hibernate;
            settings.dim.enabled = false;
        });
        let heard = h.heard.take();
        assert_eq!(heard.len(), 1);
        assert_eq!(heard[0].end_action, EndAction::Sleep);
        assert!(!heard[0].dim.enabled, "the rest of the edit stands");
        assert_eq!(preferences.settings().end_action, EndAction::Sleep);
        preferences.flush();
        assert_eq!(h.saved().unwrap().end_action, EndAction::Sleep);

        // An edit the limits undo entirely changes nothing.
        std::fs::remove_file(h.path()).unwrap();
        preferences.edit(|settings| settings.end_action = EndAction::Hibernate);
        assert!(h.heard.take().is_empty());
        drop(preferences);
        assert_eq!(h.saved(), None);
    }

    #[test]
    fn a_started_timer_is_recorded_as_the_next_length_and_saved() {
        let h = Harness::new();
        let mut preferences = h.load(HIBERNATE);
        let minutes = |value: u64| TimerStarted {
            length: Duration::from_secs(value * 60),
        };
        assert_eq!(preferences.record_start(minutes(90)), 90);
        assert_eq!(h.heard.take().len(), 1);
        assert_eq!(h.clock.wakes(), [SAVE_DELAY]);
        h.clock.advance(SAVE_DELAY);
        preferences.poll();
        assert_eq!(h.saved().unwrap().last_duration_min, 90);

        // The same length again changes nothing.
        assert_eq!(preferences.record_start(minutes(90)), 90);
        assert!(h.heard.take().is_empty());
        // Lengths are bounded like the picker; part minutes round down.
        assert_eq!(preferences.record_start(minutes(900)), MAX_DURATION_MIN);
        let started = TimerStarted {
            length: Duration::from_secs(119),
        };
        assert_eq!(preferences.record_start(started), 1);
        assert_eq!(preferences.record_start(minutes(0)), MIN_DURATION_MIN);
        drop(preferences);
        assert_eq!(h.saved().unwrap().last_duration_min, MIN_DURATION_MIN);
    }

    #[test]
    fn the_engine_and_the_update_checker_follow_each_change() {
        let h = Harness::new();
        let mut preferences =
            Preferences::load(Ok(h.path()), NO_HIBERNATE).with_clock(Box::new(h.clock.clone()));
        let power = MockPower::default();
        let backends = Backends {
            brightness: None,
            volume: None,
            power: Box::new(power.clone()),
            hibernate_supported: false,
        };
        let engine =
            Engine::spawn(preferences.settings().clone(), backends, Box::new(|| {})).unwrap();
        let (updates, requests) = UpdateChecker::recording_requests(true);
        preferences.subscribe(engine.clone());
        preferences.subscribe(updates);

        preferences.edit(|settings| settings.check_for_updates = false);
        preferences.edit(|settings| settings.dim.enabled = false);
        preferences.edit(|settings| settings.check_for_updates = true);
        assert_eq!(
            requests(),
            [false, true].map(crate::updates::Request::SetEnabled),
            "only changes to the switch"
        );

        // Sleep is the initial setting. Observe a different action first so
        // dropping every update cannot satisfy the fallback assertion.
        for (index, (chosen, expected)) in [
            (EndAction::Shutdown, EndAction::Shutdown),
            (EndAction::Hibernate, EndAction::Sleep),
        ]
        .into_iter()
        .enumerate()
        {
            preferences.edit(|settings| settings.end_action = chosen);
            engine.request(TimerRequest::Start(Duration::ZERO));
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(action) = power.state.lock().unwrap().calls.get(index).copied() {
                    assert_eq!(action, expected);
                    break;
                }
                assert!(Instant::now() < deadline, "the timer did not finish");
                std::thread::yield_now();
            }
            assert_eq!(engine.snapshot().state, TimerState::Finishing);
            engine.request(TimerRequest::Cancel);
        }
        engine.shutdown();
    }
}
