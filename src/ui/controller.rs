//! What the app does on each eframe pass, and in which order.
//!
//! `AppController` decides; `NightcapApp` gathers its inputs, renders the windows
//! and performs the `Effect`s it returns, in order. Nothing here touches egui, the
//! engine, the tray or the preferences, so every ordering rule is tested without
//! them. The ordering rules, all encoded here:
//!
//! - Logic pass: tray actions, then Cmd/Ctrl+Q, then the native close and
//!   Cmd/Ctrl+W, then launch requests, then the overlay. Launches are taken and
//!   answered only after this pass's Quit and close are performed, so a quitting app
//!   refuses them, a request that expired meanwhile is dropped, and one that arrived
//!   meanwhile is answered this pass. A launch it accepts is shown before it is told
//!   so. The overlay updates last, with the visibility this pass's windows decided.
//! - Shortcuts are read only while they can act: Quit and Close only while the root
//!   is visible (hidden input retains the last UI pass's keys), and Close not when a
//!   new native close already counts. Settings is read on every UI pass.
//! - UI pass: the main window, then the Settings window. A frame's settings reach
//!   subscribers as one publish, except that a Pause, Resume, Extend or Cancel is
//!   sent between the windows, after the main window's settings are published.
//!   Start goes last, after the Settings window's settings are published. The
//!   Settings window's update check and download come before that publish, so a
//!   manual check is queued before automatic checks are switched on.
//! - Exit: the engine stops, then the tray goes, then the last start is recorded.

use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

use crate::controls::TimerRequest;
use crate::tray::TrayAction;

use super::main_window::MainOutcome;
use super::settings_window::SettingsOutcome;
use super::window_lifecycle::{Activation, WindowLifecycle, WindowRequest};

pub(super) const NOTICE_DURATION: Duration = Duration::from_millis(4500);

/// One thing the app does, returned in the order it must be done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Effect {
    Window(WindowRequest),
    /// Reply to this pass's launch requests. An accepted one follows the
    /// `ShowRoot` that shows it.
    AnswerLaunches {
        accepted: bool,
    },
    /// Update the overlay for a root that is now visible or hidden, and report its
    /// availability to the engine when that changed.
    UpdateOverlay {
        root_visible: bool,
    },
    /// Send the settings held since the last publish, as one change.
    PublishSettings,
    Timer(TimerRequest),
    CheckForUpdates,
    OpenDownload(String),
    RepaintAfter(Duration),
    /// Stop the engine and wait for it.
    ShutdownEngine,
    DropTray,
    /// Record the last start the stopped engine handled, and save.
    FinishPreferences,
}

/// A keyboard shortcut the controller may read, which consumes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Shortcut {
    /// Cmd/Ctrl+Q.
    Quit,
    /// Cmd/Ctrl+W.
    Close,
    /// Cmd/Ctrl+,.
    Settings,
}

pub(super) trait Shortcuts {
    /// Consumes `shortcut` and returns whether it was pressed.
    fn take(&mut self, shortcut: Shortcut) -> bool;
}

/// What a logic pass hears besides the shortcuts.
#[derive(Debug, Default)]
pub(super) struct LogicInputs {
    pub tray: Vec<TrayAction>,
    /// The root's native close button, as egui retains it.
    pub close_requested: bool,
}

/// A logic pass whose tray, Quit and close effects come first: take the launch
/// requests once they are performed, then answer them with `answer_launches`.
#[must_use]
pub(super) struct LaunchStep(());

/// A UI pass whose root is visible: the main window comes next.
#[must_use]
pub(super) struct MainStep {
    notice: Option<String>,
}

impl MainStep {
    /// The status notice the main window shows.
    pub(super) fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }
}

/// The Settings window comes next, holding back the main window's Start.
#[must_use]
pub(super) struct SettingsStep {
    start: Option<TimerRequest>,
}

pub(super) enum UiStep {
    Main(MainStep),
    /// A hidden root shows no main window, only Settings (hidden with it).
    Settings(SettingsStep),
}

struct StatusNote {
    text: String,
    until: Instant,
}

pub(super) struct AppController {
    windows: WindowLifecycle,
    notice: Option<StatusNote>,
}

impl AppController {
    pub(super) fn new(has_tray: bool) -> Self {
        Self {
            windows: WindowLifecycle::new(has_tray),
            notice: None,
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn quitting(&self) -> bool {
        self.windows.quitting()
    }

    pub(super) fn root_visible(&self) -> bool {
        self.windows.root_visible()
    }

    /// The `open` and `opening` flags that `settings_window::show` updates.
    pub(super) fn settings_flags(&mut self) -> (&mut bool, &mut bool) {
        self.windows.settings_flags()
    }

    pub(super) fn open_settings(&mut self) -> Vec<Effect> {
        windows(self.windows.open_settings())
    }

    /// A logic pass, which runs whether or not the root is visible: its tray
    /// actions, Quit and close. Launches come next, in `answer_launches`.
    pub(super) fn logic(
        &mut self,
        inputs: LogicInputs,
        shortcuts: &mut impl Shortcuts,
    ) -> (LaunchStep, Vec<Effect>) {
        let mut requests = Vec::new();
        for action in inputs.tray {
            requests.extend(match action {
                TrayAction::OpenWindow => self.windows.show_root(true),
                TrayAction::OpenSettings => self.windows.open_settings_from_tray(),
                TrayAction::Quit => self.windows.quit(),
            });
        }
        // Native app-menu shortcuts arrive as tray actions above.
        if self.windows.root_visible() && shortcuts.take(Shortcut::Quit) {
            requests.extend(self.windows.quit());
        }
        requests.extend(
            self.windows
                .close(inputs.close_requested, || shortcuts.take(Shortcut::Close)),
        );
        (LaunchStep(()), windows(requests))
    }

    /// The rest of a logic pass, once its first effects are performed: the
    /// `launches` unexpired requests taken since, then the overlay. A quitting app
    /// refuses them.
    pub(super) fn answer_launches(&mut self, _step: LaunchStep, launches: usize) -> Vec<Effect> {
        let mut effects = Vec::new();
        if launches > 0 {
            let shown = self.windows.accept_launch();
            let accepted = shown.is_some();
            effects.extend(windows(shown.unwrap_or_default()));
            effects.push(Effect::AnswerLaunches { accepted });
        }
        effects.push(Effect::UpdateOverlay {
            root_visible: self.windows.root_visible(),
        });
        effects
    }

    /// Starts a UI pass: the Settings shortcut, and the notice's lifetime.
    pub(super) fn begin_ui(
        &mut self,
        now: Instant,
        shortcuts: &mut impl Shortcuts,
    ) -> (UiStep, Vec<Effect>) {
        if self.notice.as_ref().is_some_and(|note| now >= note.until) {
            self.notice = None;
        }
        let mut effects = Vec::new();
        if shortcuts.take(Shortcut::Settings) {
            effects.extend(self.open_settings());
        }
        if !self.windows.root_visible() {
            return (UiStep::Settings(SettingsStep { start: None }), effects);
        }
        if let Some(note) = &self.notice {
            effects.push(Effect::RepaintAfter(
                note.until.saturating_duration_since(now),
            ));
        }
        let notice = self.notice.as_ref().map(|note| note.text.clone());
        (UiStep::Main(MainStep { notice }), effects)
    }

    /// After the main window, whose edits are held: everything it asked for but
    /// Start, which waits for the Settings window.
    pub(super) fn main_window_shown(
        &mut self,
        _step: MainStep,
        outcome: MainOutcome,
        now: Instant,
    ) -> (SettingsStep, Vec<Effect>) {
        let mut effects = Vec::new();
        if outcome.open_settings {
            effects.extend(self.open_settings());
        }
        if let Some(text) = outcome.notice {
            self.notice = Some(StatusNote {
                text: text.to_owned(),
                until: now + NOTICE_DURATION,
            });
            effects.push(Effect::RepaintAfter(NOTICE_DURATION));
        }
        let start = match outcome.timer {
            Some(start @ TimerRequest::Start(_)) => {
                self.notice = None;
                Some(start)
            }
            Some(request) => {
                // Cancel uses the restore setting its notice showed.
                effects.push(Effect::PublishSettings);
                effects.push(Effect::Timer(request));
                None
            }
            None => None,
        };
        (SettingsStep { start }, effects)
    }

    /// After the Settings window, whose edits are held too: its requests, its
    /// focus, the frame's one publish, then Start.
    pub(super) fn settings_window_shown(
        &mut self,
        step: SettingsStep,
        outcome: SettingsOutcome,
    ) -> Vec<Effect> {
        let mut effects = Vec::new();
        if outcome.check_now {
            effects.push(Effect::CheckForUpdates);
        }
        if let Some(url) = outcome.download {
            effects.push(Effect::OpenDownload(url));
        }
        effects.extend(windows(self.windows.settings_frame_shown()));
        effects.push(Effect::PublishSettings);
        effects.extend(step.start.map(Effect::Timer));
        effects
    }

    /// On exit. The engine stops first, so the last start it handled is in the
    /// stream; the tray's callbacks go before the last `EngineHandle` joins its
    /// worker. Nothing is published to the stopped engine.
    pub(super) fn exit(&mut self) -> Vec<Effect> {
        vec![
            Effect::ShutdownEngine,
            Effect::DropTray,
            Effect::FinishPreferences,
        ]
    }
}

fn windows(requests: Vec<WindowRequest>) -> Vec<Effect> {
    requests.into_iter().map(Effect::Window).collect()
}

/// Takes every pending launch request, dropping expired ones: their launch has
/// already given up waiting, so it must not open the window afterwards.
pub(super) fn pending_launches(
    activations: &mpsc::Receiver<Activation>,
    now: Instant,
) -> Vec<mpsc::Sender<bool>> {
    activations
        .try_iter()
        .filter(|&(_, expires)| now <= expires)
        .map(|(reply, _)| reply)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use Effect::*;
    use WindowRequest::*;

    /// Shortcuts pressed this pass; reading one that was not offered panics, so a
    /// test also checks which shortcuts are left unread.
    #[derive(Default)]
    struct Keys {
        pressed: Vec<Shortcut>,
        readable: Option<Vec<Shortcut>>,
        read: Vec<Shortcut>,
    }

    impl Keys {
        fn pressed(pressed: &[Shortcut]) -> Self {
            Self {
                pressed: pressed.to_vec(),
                ..Self::default()
            }
        }

        /// Panics if the controller reads any shortcut but `readable`.
        fn only_reads(mut self, readable: &[Shortcut]) -> Self {
            self.readable = Some(readable.to_vec());
            self
        }
    }

    impl Shortcuts for Keys {
        fn take(&mut self, shortcut: Shortcut) -> bool {
            if let Some(readable) = &self.readable {
                assert!(readable.contains(&shortcut), "read {shortcut:?}");
            }
            self.read.push(shortcut);
            let pressed = self.pressed.contains(&shortcut);
            self.pressed.retain(|&key| key != shortcut);
            pressed
        }
    }

    fn none() -> Keys {
        Keys::default()
    }

    /// A logic pass's inputs, with the launch requests taken after its first effects.
    #[derive(Debug, Default)]
    struct Inputs {
        tray: Vec<TrayAction>,
        close_requested: bool,
        launches: usize,
    }

    /// One logic pass, in both steps.
    fn run(app: &mut AppController, inputs: Inputs, keys: &mut Keys) -> Vec<Effect> {
        let logic = LogicInputs {
            tray: inputs.tray,
            close_requested: inputs.close_requested,
        };
        let (step, mut effects) = app.logic(logic, keys);
        effects.extend(app.answer_launches(step, inputs.launches));
        effects
    }

    fn overlay(root_visible: bool) -> Effect {
        UpdateOverlay { root_visible }
    }

    fn tray(actions: &[TrayAction]) -> Inputs {
        Inputs {
            tray: actions.to_vec(),
            ..Inputs::default()
        }
    }

    fn close() -> Inputs {
        Inputs {
            close_requested: true,
            ..Inputs::default()
        }
    }

    fn launches(count: usize) -> Inputs {
        Inputs {
            launches: count,
            ..Inputs::default()
        }
    }

    fn hidden(has_tray: bool) -> AppController {
        let mut app = AppController::new(has_tray);
        run(&mut app, close(), &mut none());
        // The native close stays retained until a UI pass; let it go.
        run(&mut app, Inputs::default(), &mut none());
        assert!(!app.root_visible());
        app
    }

    #[test]
    fn logic_passes_decide_in_order() {
        use Shortcut::{Close as W, Quit as Q};
        struct Case {
            name: &'static str,
            has_tray: bool,
            hidden: bool,
            inputs: Inputs,
            keys: &'static [Shortcut],
            expected: Vec<Effect>,
        }
        let case = |name, has_tray, hidden, inputs, keys, expected| Case {
            name,
            has_tray,
            hidden,
            inputs,
            keys,
            expected,
        };
        let cases = [
            case(
                "an idle pass only updates the overlay",
                true,
                false,
                Inputs::default(),
                &[],
                vec![overlay(true)],
            ),
            case(
                "Quit and a launch in one pass: the launch is refused",
                true,
                false,
                Inputs {
                    tray: vec![TrayAction::Quit],
                    launches: 1,
                    ..Inputs::default()
                },
                &[],
                vec![
                    Window(StopEngine),
                    Window(CloseRoot),
                    AnswerLaunches { accepted: false },
                    overlay(true),
                ],
            ),
            case(
                "Cmd+Q and a launch in one pass: the launch is refused",
                true,
                false,
                launches(2),
                &[Q],
                vec![
                    Window(StopEngine),
                    Window(CloseRoot),
                    AnswerLaunches { accepted: false },
                    overlay(true),
                ],
            ),
            case(
                "a launch shows and focuses the window before it is answered",
                true,
                true,
                launches(1),
                &[],
                vec![
                    Window(ShowRoot { focus: true }),
                    AnswerLaunches { accepted: true },
                    overlay(true),
                ],
            ),
            case(
                "a launch closed in the same pass is still accepted",
                true,
                false,
                Inputs {
                    close_requested: true,
                    launches: 1,
                    ..Inputs::default()
                },
                &[],
                vec![
                    Window(HideRoot {
                        and_settings: false,
                    }),
                    Window(ShowRoot { focus: true }),
                    AnswerLaunches { accepted: true },
                    overlay(true),
                ],
            ),
            case(
                "a launch in the pass whose close quits without a tray is refused",
                false,
                false,
                Inputs {
                    close_requested: true,
                    launches: 1,
                    ..Inputs::default()
                },
                &[],
                vec![
                    Window(StopEngine),
                    Window(CloseRoot),
                    AnswerLaunches { accepted: false },
                    overlay(true),
                ],
            ),
            case(
                "Cmd+W hides the window with a tray",
                true,
                false,
                Inputs::default(),
                &[W],
                vec![
                    Window(HideRoot {
                        and_settings: false,
                    }),
                    overlay(false),
                ],
            ),
            case(
                "Cmd+W quits without a tray",
                false,
                false,
                Inputs::default(),
                &[W],
                vec![Window(StopEngine), Window(CloseRoot), overlay(true)],
            ),
            case(
                "the close button hides the window with a tray",
                true,
                false,
                close(),
                &[],
                vec![
                    Window(HideRoot {
                        and_settings: false,
                    }),
                    overlay(false),
                ],
            ),
            case(
                "the close button quits without a tray",
                false,
                false,
                close(),
                &[],
                vec![Window(StopEngine), Window(CloseRoot), overlay(true)],
            ),
            case(
                "a tray Quit then the close button finishes quitting",
                true,
                false,
                Inputs {
                    tray: vec![TrayAction::Quit],
                    close_requested: true,
                    ..Inputs::default()
                },
                &[],
                vec![
                    Window(StopEngine),
                    Window(CloseRoot),
                    Window(CloseRoot),
                    overlay(true),
                ],
            ),
            case(
                "tray Quit then Cmd+Q stops the engine once",
                true,
                false,
                tray(&[TrayAction::Quit]),
                &[Q],
                vec![
                    Window(StopEngine),
                    Window(CloseRoot),
                    Window(CloseRoot),
                    overlay(true),
                ],
            ),
            case(
                "Open Nightcap while hidden shows and focuses the window",
                true,
                true,
                tray(&[TrayAction::OpenWindow]),
                &[],
                vec![Window(ShowRoot { focus: true }), overlay(true)],
            ),
            case(
                "Settings from the tray while hidden shows the window unfocused",
                true,
                true,
                tray(&[TrayAction::OpenSettings]),
                &[],
                vec![
                    Window(ShowRoot { focus: false }),
                    Window(RepaintRoot),
                    overlay(true),
                ],
            ),
            case(
                "Settings from the tray while visible only opens Settings",
                true,
                false,
                tray(&[TrayAction::OpenSettings]),
                &[],
                vec![Window(RepaintRoot), overlay(true)],
            ),
            case(
                "a tray reopen makes this pass's Cmd+Q count",
                true,
                true,
                tray(&[TrayAction::OpenWindow]),
                &[Q],
                vec![
                    Window(ShowRoot { focus: true }),
                    Window(StopEngine),
                    Window(CloseRoot),
                    overlay(true),
                ],
            ),
            case(
                "a hidden window's retained Cmd+Q and Cmd+W do nothing",
                true,
                true,
                Inputs::default(),
                &[Q, W],
                vec![overlay(false)],
            ),
        ];
        for Case {
            name,
            has_tray,
            hidden: start_hidden,
            inputs,
            keys,
            expected,
        } in cases
        {
            let mut app = if start_hidden {
                hidden(has_tray)
            } else {
                AppController::new(has_tray)
            };
            let mut keys = Keys::pressed(keys);
            assert_eq!(run(&mut app, inputs, &mut keys), expected, "{name}");
        }
    }

    #[test]
    fn shortcuts_are_read_only_while_they_can_act() {
        // Hidden: retained keys stay unread.
        let mut app = hidden(true);
        let mut keys = Keys::pressed(&[Shortcut::Quit, Shortcut::Close]).only_reads(&[]);
        run(&mut app, Inputs::default(), &mut keys);
        assert!(keys.read.is_empty());

        // A new native close counts alone, leaving Cmd+W unread.
        let mut app = AppController::new(true);
        let mut keys = none();
        run(&mut app, close(), &mut keys);
        assert_eq!(keys.read, [Shortcut::Quit]);

        // Visible: Quit, then Close.
        let mut app = AppController::new(true);
        let mut keys = none();
        run(&mut app, Inputs::default(), &mut keys);
        assert_eq!(keys.read, [Shortcut::Quit, Shortcut::Close]);

        // A Quit by shortcut has closed nothing yet, so Close is still read.
        let mut app = AppController::new(true);
        let mut keys = Keys::pressed(&[Shortcut::Quit]);
        run(&mut app, Inputs::default(), &mut keys);
        assert_eq!(keys.read, [Shortcut::Quit, Shortcut::Close]);
    }

    #[test]
    fn a_retained_close_counts_once_so_a_reopen_stays_open() {
        let mut app = AppController::new(true);
        assert_eq!(
            run(&mut app, close(), &mut none()),
            [
                Window(HideRoot {
                    and_settings: false
                }),
                overlay(false)
            ]
        );
        let reopened = run(
            &mut app,
            Inputs {
                tray: vec![TrayAction::OpenWindow],
                close_requested: true,
                ..Inputs::default()
            },
            &mut none(),
        );
        assert_eq!(
            reopened,
            [Window(ShowRoot { focus: true }), overlay(true)],
            "the stale close hid the reopened root"
        );
    }

    #[test]
    fn closing_hides_an_open_settings_window_with_the_root() {
        let mut app = AppController::new(true);
        app.open_settings();
        assert_eq!(
            run(
                &mut app,
                Inputs::default(),
                &mut Keys::pressed(&[Shortcut::Close])
            ),
            [Window(HideRoot { and_settings: true }), overlay(false)]
        );
    }

    #[test]
    fn launches_after_quitting_are_refused_and_never_show_the_window() {
        let mut app = AppController::new(true);
        run(&mut app, tray(&[TrayAction::Quit]), &mut none());
        for _ in 0..2 {
            assert_eq!(
                run(&mut app, launches(1), &mut none()),
                [AnswerLaunches { accepted: false }, overlay(true)]
            );
        }
    }

    fn start() -> TimerRequest {
        TimerRequest::Start(Duration::from_secs(60))
    }

    fn main(timer: Option<TimerRequest>) -> MainOutcome {
        MainOutcome {
            timer,
            ..MainOutcome::default()
        }
    }

    /// One visible UI pass: the main window's outcome, then the Settings window's.
    fn frame(
        app: &mut AppController,
        now: Instant,
        main_outcome: MainOutcome,
        settings: SettingsOutcome,
    ) -> Vec<Effect> {
        let (step, mut effects) = app.begin_ui(now, &mut none());
        let UiStep::Main(step) = step else {
            panic!("the root is hidden")
        };
        let (step, after_main) = app.main_window_shown(step, main_outcome, now);
        effects.extend(after_main);
        effects.extend(app.settings_window_shown(step, settings));
        effects
    }

    #[test]
    fn frames_send_a_timer_request_and_settings_in_order() {
        let check_now = || SettingsOutcome {
            check_now: true,
            ..SettingsOutcome::default()
        };
        let cases = [
            (
                "nothing asked: the frame's one publish",
                main(None),
                SettingsOutcome::default(),
                vec![PublishSettings],
            ),
            (
                "Cancel goes between the main window's settings and Settings'",
                main(Some(TimerRequest::Cancel)),
                SettingsOutcome::default(),
                vec![
                    PublishSettings,
                    Timer(TimerRequest::Cancel),
                    PublishSettings,
                ],
            ),
            (
                "Pause goes there too",
                main(Some(TimerRequest::Pause)),
                SettingsOutcome::default(),
                vec![PublishSettings, Timer(TimerRequest::Pause), PublishSettings],
            ),
            (
                "Resume goes there too",
                main(Some(TimerRequest::Resume)),
                SettingsOutcome::default(),
                vec![
                    PublishSettings,
                    Timer(TimerRequest::Resume),
                    PublishSettings,
                ],
            ),
            (
                "Extend goes there too",
                main(Some(TimerRequest::Extend)),
                SettingsOutcome::default(),
                vec![
                    PublishSettings,
                    Timer(TimerRequest::Extend),
                    PublishSettings,
                ],
            ),
            (
                "Start goes after both windows' settings",
                main(Some(start())),
                SettingsOutcome::default(),
                vec![PublishSettings, Timer(start())],
            ),
            (
                "a manual check is queued before the publish that may enable checks",
                main(Some(start())),
                SettingsOutcome {
                    check_now: true,
                    download: Some("https://example.invalid/nightcap".into()),
                },
                vec![
                    CheckForUpdates,
                    OpenDownload("https://example.invalid/nightcap".into()),
                    PublishSettings,
                    Timer(start()),
                ],
            ),
            (
                "a manual check with Cancel",
                main(Some(TimerRequest::Cancel)),
                check_now(),
                vec![
                    PublishSettings,
                    Timer(TimerRequest::Cancel),
                    CheckForUpdates,
                    PublishSettings,
                ],
            ),
            (
                "the gear opens Settings",
                MainOutcome {
                    open_settings: true,
                    ..MainOutcome::default()
                },
                SettingsOutcome::default(),
                vec![Window(RepaintRoot), PublishSettings],
            ),
        ];
        for (name, main_outcome, settings, expected) in cases {
            let mut app = AppController::new(true);
            assert_eq!(
                frame(&mut app, Instant::now(), main_outcome, settings),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn a_hidden_root_shows_only_settings_and_still_publishes() {
        let mut app = hidden(true);
        app.open_settings();
        // Settings has opened, so only the hidden root holds back its focus, for as
        // many frames as a visible root would wait.
        *app.settings_flags().1 = false;
        for _ in 0..2 {
            let (step, effects) = app.begin_ui(Instant::now(), &mut none());
            assert!(effects.is_empty());
            let UiStep::Settings(step) = step else {
                panic!("showed the main window while hidden")
            };
            let outcome = SettingsOutcome {
                check_now: true,
                download: None,
            };
            assert_eq!(
                app.settings_window_shown(step, outcome),
                [CheckForUpdates, PublishSettings],
                "no focus while hidden"
            );
        }
    }

    #[test]
    fn the_settings_shortcut_works_on_every_ui_pass() {
        for mut app in [AppController::new(true), hidden(true)] {
            let mut keys = Keys::pressed(&[Shortcut::Settings]);
            let (_, effects) = app.begin_ui(Instant::now(), &mut keys);
            assert_eq!(effects, [Window(RepaintRoot)]);
        }
    }

    #[test]
    fn settings_takes_focus_after_it_opens_and_before_the_frame_publishes() {
        let mut app = AppController::new(true);
        let now = Instant::now();
        let gear = MainOutcome {
            open_settings: true,
            ..MainOutcome::default()
        };
        frame(&mut app, now, gear, SettingsOutcome::default());
        *app.settings_flags().1 = false;
        let frames: Vec<_> = (0..3)
            .map(|_| frame(&mut app, now, main(None), SettingsOutcome::default()))
            .collect();
        assert_eq!(
            frames,
            [
                vec![Window(RepaintRoot), PublishSettings],
                vec![Window(FocusSettings), Window(RepaintRoot), PublishSettings],
                vec![PublishSettings],
            ]
        );
    }

    #[test]
    fn a_notice_shows_until_it_expires_or_a_timer_starts() {
        let now = Instant::now();
        let notice = |timer| MainOutcome {
            notice: Some("Brightness restored"),
            timer,
            ..MainOutcome::default()
        };
        let main_notice = |app: &mut AppController, at| {
            let (step, effects) = app.begin_ui(at, &mut none());
            let UiStep::Main(step) = step else {
                panic!("hidden")
            };
            let text = step.notice().map(str::to_owned);
            let (step, _) = app.main_window_shown(step, main(None), at);
            app.settings_window_shown(step, SettingsOutcome::default());
            (text, effects)
        };

        let mut app = AppController::new(true);
        let effects = frame(
            &mut app,
            now,
            notice(Some(TimerRequest::Cancel)),
            SettingsOutcome::default(),
        );
        assert_eq!(effects[0], RepaintAfter(NOTICE_DURATION));
        let second = Duration::from_secs(1);
        assert_eq!(
            main_notice(&mut app, now + second),
            (
                Some("Brightness restored".into()),
                vec![RepaintAfter(NOTICE_DURATION - second)]
            )
        );
        assert_eq!(main_notice(&mut app, now + NOTICE_DURATION), (None, vec![]));

        // A Start in the frame that showed it clears it at once.
        let mut app = AppController::new(true);
        frame(
            &mut app,
            now,
            notice(Some(start())),
            SettingsOutcome::default(),
        );
        assert_eq!(main_notice(&mut app, now), (None, vec![]));

        // A hidden root keeps the notice but asks for no repaint.
        let mut app = AppController::new(true);
        frame(&mut app, now, notice(None), SettingsOutcome::default());
        run(&mut app, close(), &mut none());
        let (step, effects) = app.begin_ui(now, &mut none());
        assert!(matches!(step, UiStep::Settings(_)) && effects.is_empty());
        run(&mut app, tray(&[TrayAction::OpenWindow]), &mut none());
        assert_eq!(
            main_notice(&mut app, now).0.as_deref(),
            Some("Brightness restored")
        );
    }

    #[test]
    fn exit_stops_the_engine_then_the_tray_then_records_the_last_start() {
        assert_eq!(
            AppController::new(true).exit(),
            [ShutdownEngine, DropTray, FinishPreferences]
        );
    }

    #[test]
    fn pending_launches_drop_expired_requests() {
        let now = Instant::now();
        let (requests, activations) = mpsc::channel();
        let request = |expires| {
            let (reply, answer) = mpsc::channel();
            requests.send((reply, expires)).unwrap();
            answer
        };
        let live = request(now + Duration::from_secs(5));
        let expired = request(now - Duration::from_millis(1));
        let just_due = request(now);
        let pending = pending_launches(&activations, now);
        assert_eq!(pending.len(), 2);
        for reply in pending {
            reply.send(true).unwrap();
        }
        assert_eq!(live.try_recv(), Ok(true));
        assert_eq!(just_due.try_recv(), Ok(true));
        assert!(
            expired.try_recv().is_err(),
            "an expired launch was answered"
        );
        assert!(pending_launches(&activations, now).is_empty(), "taken once");
    }
}
