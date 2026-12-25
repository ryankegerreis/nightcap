//! Native tray controls. Construct on the event-loop thread and retain for the app lifetime.
//!
//! This module owns the process-wide muda/tray-icon event handlers. Their weak registrations
//! let the tray (and its engine handle) be dropped without leaving a worker alive.

#[cfg(any(target_os = "macos", target_os = "windows", test))]
use std::sync::Mutex;
use std::{
    sync::{Arc, mpsc},
    time::Duration,
};

use crate::controls::{EXTEND_MINUTES, TimerControls, TimerRequest};
use crate::engine::{EngineHandle, Snapshot, TimerState};
use crate::settings::EndAction;
use crate::updates::Release;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    OpenWindow,
    OpenSettings,
    Quit,
}

pub struct Tray {
    native: native::NativeTray,
    actions: mpsc::Receiver<TrayAction>,
    display: Display,
}

impl Tray {
    /// Must be called on the main thread after the event loop exists.
    /// `wake` can be called from any thread; request a root viewport repaint from it.
    pub fn new(engine: EngineHandle, wake: Arc<dyn Fn() + Send + Sync>) -> anyhow::Result<Self> {
        let display = Display::new(&engine.snapshot(), false, None, None);
        let (sender, actions) = mpsc::channel();
        let dispatch = Arc::new(Dispatch {
            #[cfg(target_os = "linux")]
            snapshot: {
                let engine = engine.clone();
                Box::new(move || engine.snapshot())
            },
            timer: Box::new(engine),
            sender,
            wake,
            #[cfg(any(target_os = "macos", target_os = "windows", test))]
            pause: Mutex::new(display.pause_item().1),
            #[cfg(any(target_os = "macos", target_os = "windows", test))]
            download: Mutex::new(None),
            open: Arc::new(crate::updates::open_in_browser),
        });
        let native = native::NativeTray::new(dispatch, &display)?;
        Ok(Self {
            native,
            actions,
            display,
        })
    }

    /// Refreshes the tray with a neutral countdown when the end action is unknown.
    pub fn update(
        &mut self,
        snapshot: &Snapshot,
        show_time_in_menu_bar: bool,
        update: Option<&Release>,
    ) {
        self.update_with_action(snapshot, show_time_in_menu_bar, None, update);
    }

    pub(crate) fn update_with_action(
        &mut self,
        snapshot: &Snapshot,
        show_time_in_menu_bar: bool,
        end_action: Option<EndAction>,
        update: Option<&Release>,
    ) {
        let display = Display::new(
            snapshot,
            show_time_in_menu_bar,
            end_action,
            update.map(|release| Offer {
                version: release.version.to_string(),
                url: release.download_url(),
            }),
        );
        #[cfg(not(target_os = "linux"))]
        let changed = self.display != display;
        #[cfg(target_os = "linux")]
        let changed = self
            .native
            .menu_refreshed
            .needs_update(&self.display, &display);
        if changed {
            self.native.update(&display);
            self.display = display;
        }
    }

    /// Timer commands are dispatched by native callbacks, independently of this drain.
    pub fn poll(&mut self) -> Vec<TrayAction> {
        self.actions.try_iter().collect()
    }
}

const PRESETS: [(u32, &str); 5] = [
    (15, "15 Minutes"),
    (30, "30 Minutes"),
    (45, "45 Minutes"),
    (60, "1 Hour"),
    (90, "90 Minutes"),
];

fn preset(minutes: u32) -> TimerRequest {
    TimerRequest::Start(Duration::from_secs(u64::from(minutes) * 60))
}

#[derive(Clone, Copy)]
enum Action {
    Timer(TimerRequest),
    /// Pause or Resume, whichever the item's label showed when it was clicked.
    /// ksni builds its item with that request instead.
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    PauseOrResume,
    /// Opens the download that the menu item showed when it was clicked.
    /// ksni builds its item with the URL in the closure instead.
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    Download,
    Ui(TrayAction),
}

struct Dispatch {
    /// Timer actions go straight here; the engine ignores those the state does not allow.
    timer: Box<dyn TimerControls + Send + Sync>,
    /// The ksni menu reads the timer as it opens, between UI passes.
    #[cfg(target_os = "linux")]
    snapshot: Box<dyn Fn() -> Snapshot + Send + Sync>,
    sender: mpsc::Sender<TrayAction>,
    wake: Arc<dyn Fn() + Send + Sync>,
    /// The request the pause item's label currently shows, set with that label.
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    pause: Mutex<TimerRequest>,
    /// The download URL of the update item currently in the native menu. Set on
    /// the thread that delivers its clicks, together with the item's label.
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    download: Mutex<Option<String>>,
    open: Arc<dyn Fn(&str) + Send + Sync>,
}

impl Dispatch {
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    fn set_download(&self, url: Option<String>) {
        *self.download.lock().unwrap_or_else(|e| e.into_inner()) = url;
    }

    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    fn set_pause(&self, request: TimerRequest) {
        *self.pause.lock().unwrap_or_else(|e| e.into_inner()) = request;
    }

    fn run(&self, action: Action) {
        match action {
            #[cfg(any(target_os = "macos", target_os = "windows", test))]
            Action::Download => {
                let url = self
                    .download
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(url) = url {
                    (self.open)(&url);
                }
                return;
            }
            Action::Ui(action) => {
                if self.sender.send(action).is_ok() {
                    (self.wake)();
                }
                return;
            }
            Action::Timer(request) => self.timer.request(request),
            #[cfg(any(target_os = "macos", target_os = "windows", test))]
            Action::PauseOrResume => {
                let request = *self.pause.lock().unwrap_or_else(|e| e.into_inner());
                self.timer.request(request);
            }
        }
        // Wake even when the engine ignores the request: a redraw costs little,
        // and the tray cannot know without reading the state.
        (self.wake)();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Offer {
    version: String,
    url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Display {
    state: TimerState,
    time: String,
    show_time: bool,
    end_action: Option<EndAction>,
    /// A newer release, offered above Open Nightcap.
    update: Option<Offer>,
}

impl Display {
    fn new(
        snapshot: &Snapshot,
        show_time: bool,
        end_action: Option<EndAction>,
        update: Option<Offer>,
    ) -> Self {
        let seconds = snapshot.menu_seconds();
        Self {
            state: snapshot.state,
            time: if snapshot.state == TimerState::Idle {
                String::new()
            } else {
                format!("{}:{:02}", seconds / 60, seconds % 60)
            },
            show_time,
            end_action,
            update,
        }
    }

    fn update_label(&self) -> Option<String> {
        self.update
            .as_ref()
            .map(|offer| format!("Download Nightcap {}", offer.version))
    }

    fn active(&self) -> bool {
        self.state != TimerState::Idle
    }

    fn controllable(&self) -> bool {
        matches!(self.state, TimerState::Running | TimerState::Paused)
    }

    fn status(&self) -> String {
        match self.state {
            TimerState::Idle => "Nightcap".into(),
            TimerState::Running => {
                let action = match self.end_action {
                    Some(EndAction::Sleep) => "Sleeping",
                    Some(EndAction::Shutdown) => "Shutting down",
                    Some(EndAction::Hibernate) => "Hibernating",
                    None => "Timer ends",
                };
                format!("{action} in {}", self.time)
            }
            TimerState::Paused => format!("Paused, {} left", self.time),
            TimerState::Finishing => "Timer finished".into(),
        }
    }

    /// The pause item's label and the request it sends: a click asks for what the
    /// person read, so two quick Pause clicks never resume.
    fn pause_item(&self) -> (&'static str, TimerRequest) {
        if self.state == TimerState::Paused {
            ("Resume", TimerRequest::Resume)
        } else {
            ("Pause", TimerRequest::Pause)
        }
    }
}

fn extend_label() -> String {
    format!("+{EXTEND_MINUTES} Minutes")
}

/// Four-by-four supersampling gives a clean crescent at menu-bar sizes.
pub(crate) fn moon_rgba(size: u32) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let mut covered = 0_u8;
            for sy in 0..4 {
                for sx in 0..4 {
                    let px = (x as f32 + (sx as f32 + 0.5) / 4.0) / size as f32;
                    let py = (y as f32 + (sy as f32 + 0.5) / 4.0) / size as f32;
                    let outer = (px - 0.5).hypot(py - 0.5) <= 0.41;
                    let cutout = (px - 0.69).hypot(py - 0.33) <= 0.37;
                    covered += u8::from(outer && !cutout);
                }
            }
            // Template images use only alpha on macOS; a light moon suits dark system trays.
            let shade = if cfg!(target_os = "macos") { 0 } else { 230 };
            rgba.extend_from_slice(&[shade, shade, shade, (u16::from(covered) * 255 / 16) as u8]);
        }
    }
    rgba
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod native {
    use std::sync::{Mutex, Once, OnceLock, Weak};

    use anyhow::Context as _;
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent, TrayIconId,
        menu::{
            IsMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem,
            accelerator::{Accelerator, Code, Modifiers},
        },
    };

    use super::*;

    struct Events {
        dispatch: Arc<Dispatch>,
        tray_id: TrayIconId,
        items: Vec<(MenuId, Action)>,
    }

    fn registrations() -> &'static Mutex<Vec<Weak<Events>>> {
        static REGISTRY: OnceLock<Mutex<Vec<Weak<Events>>>> = OnceLock::new();
        REGISTRY.get_or_init(Mutex::default)
    }

    fn targets() -> Vec<Arc<Events>> {
        let mut registry = registrations().lock().unwrap_or_else(|e| e.into_inner());
        registry.retain(|entry| entry.strong_count() != 0);
        registry.iter().filter_map(Weak::upgrade).collect()
    }

    fn install_handlers() {
        static INSTALL: Once = Once::new();
        INSTALL.call_once(|| {
            MenuEvent::set_event_handler(Some(|event: MenuEvent| {
                for target in targets() {
                    if let Some((_, action)) = target.items.iter().find(|(id, _)| *id == event.id) {
                        target.dispatch.run(*action);
                        break;
                    }
                }
            }));
            TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| {
                // Menu clicks on macOS/Windows are handled by muda. On Windows the
                // menu opens with the right button; a left click restores the window.
                if cfg!(target_os = "windows")
                    && let TrayIconEvent::Click {
                        id,
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                {
                    for target in targets() {
                        if target.tray_id == id {
                            target.dispatch.run(Action::Ui(TrayAction::OpenWindow));
                            break;
                        }
                    }
                }
            }));
        });
    }

    pub(super) struct NativeTray {
        icon: TrayIcon,
        menu: Menu,
        presets: Vec<MenuItem>,
        status: MenuItem,
        pause: MenuItem,
        add: MenuItem,
        cancel: MenuItem,
        active_separator: PredefinedMenuItem,
        active_visible: bool,
        update_item: MenuItem,
        update_visible: bool,
        events: Arc<Events>,
        #[cfg(target_os = "macos")]
        _app_menu: Menu,
    }

    impl NativeTray {
        pub(super) fn new(dispatch: Arc<Dispatch>, display: &Display) -> anyhow::Result<Self> {
            install_handlers();
            let menu = Menu::new();
            menu.append(&MenuItem::new("Start Timer", false, None))?;
            let mut items = Vec::new();
            let mut presets = Vec::new();
            for (minutes, label) in PRESETS {
                let item = MenuItem::new(label, true, None);
                items.push((item.id().clone(), Action::Timer(preset(minutes))));
                menu.append(&item)?;
                presets.push(item);
            }
            let status = MenuItem::new(display.status(), false, None);
            let pause = MenuItem::new(display.pause_item().0, false, None);
            let add = MenuItem::new(extend_label(), false, None);
            let cancel = MenuItem::new("Cancel Timer", false, None);
            items.extend([
                (pause.id().clone(), Action::PauseOrResume),
                (add.id().clone(), Action::Timer(TimerRequest::Extend)),
                (cancel.id().clone(), Action::Timer(TimerRequest::Cancel)),
            ]);
            let update_item = MenuItem::new("", true, None);
            items.push((update_item.id().clone(), Action::Download));
            menu.append(&PredefinedMenuItem::separator())?;
            let modifier = if cfg!(target_os = "macos") {
                Modifiers::META
            } else {
                Modifiers::CONTROL
            };
            for (label, action, accelerator) in [
                ("Open Nightcap", TrayAction::OpenWindow, None),
                (
                    "Settings…",
                    TrayAction::OpenSettings,
                    Some(Accelerator::new(modifier, Code::Comma)),
                ),
                (
                    "Quit Nightcap",
                    TrayAction::Quit,
                    Some(Accelerator::new(modifier, Code::KeyQ)),
                ),
            ] {
                if action == TrayAction::Quit {
                    menu.append(&PredefinedMenuItem::separator())?;
                }
                let item = MenuItem::new(label, true, accelerator);
                items.push((item.id().clone(), Action::Ui(action)));
                menu.append(&item)?;
            }
            // Route native Cmd+Q through the same graceful shutdown as tray Quit.
            // AppKit's default terminate: can otherwise end the process before restore.
            #[cfg(target_os = "macos")]
            let app_menu = {
                use tray_icon::menu::Submenu;
                let app_menu = Menu::new();
                let application = Submenu::new("Nightcap", true);
                let settings = MenuItem::new(
                    "Settings…",
                    true,
                    Some(Accelerator::new(Modifiers::META, Code::Comma)),
                );
                let quit = MenuItem::new(
                    "Quit Nightcap",
                    true,
                    Some(Accelerator::new(Modifiers::META, Code::KeyQ)),
                );
                items.push((settings.id().clone(), Action::Ui(TrayAction::OpenSettings)));
                items.push((quit.id().clone(), Action::Ui(TrayAction::Quit)));
                application.append_items(&[
                    &settings,
                    &PredefinedMenuItem::separator(),
                    &PredefinedMenuItem::hide(Some("Hide Nightcap")),
                    &PredefinedMenuItem::hide_others(None),
                    &PredefinedMenuItem::show_all(None),
                    &PredefinedMenuItem::separator(),
                    &quit,
                ])?;
                let window = Submenu::new("Window", true);
                window.append(&PredefinedMenuItem::close_window(None))?;
                app_menu.append_items(&[&application, &window])?;
                app_menu.init_for_nsapp();
                app_menu
            };
            let icon_data = Icon::from_rgba(moon_rgba(32), 32, 32)?;
            let builder = TrayIconBuilder::new().with_menu(Box::new(menu.clone()));
            #[cfg(target_os = "macos")]
            let builder = builder.with_icon_templated(icon_data);
            // tray-icon opens Windows menus on left clicks too, and the menu's modal
            // loop would swallow the click that restores the window.
            #[cfg(target_os = "windows")]
            let builder = builder.with_icon(icon_data).with_menu_on_left_click(false);
            let icon = builder
                .with_tooltip("Nightcap")
                .build()
                .context("creating the Nightcap tray icon")?;
            let events = Arc::new(Events {
                dispatch,
                tray_id: icon.id().clone(),
                items,
            });
            registrations()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(Arc::downgrade(&events));
            let mut tray = Self {
                icon,
                menu,
                presets,
                status,
                pause,
                add,
                cancel,
                active_separator: PredefinedMenuItem::separator(),
                active_visible: false,
                update_item,
                update_visible: false,
                events,
                #[cfg(target_os = "macos")]
                _app_menu: app_menu,
            };
            tray.update(display);
            Ok(tray)
        }

        pub(super) fn update(&mut self, display: &Display) {
            if display.active() != self.active_visible {
                let active: [&dyn IsMenuItem; 5] = [
                    &self.active_separator,
                    &self.status,
                    &self.pause,
                    &self.add,
                    &self.cancel,
                ];
                if display.active() {
                    if let Err(error) = self.menu.insert_items(&active, 6) {
                        log::warn!("Updating tray menu failed: {error}");
                        return;
                    }
                } else {
                    for item in active {
                        if let Err(error) = self.menu.remove(item) {
                            log::warn!("Removing tray menu item failed: {error}");
                        }
                    }
                }
                self.active_visible = display.active();
            }
            let update = display.update_label();
            if let Some(label) = &update {
                self.update_item.set_text(label);
            }
            // Menu clicks arrive on this thread, so a click opens what the label showed.
            self.events
                .dispatch
                .set_download(display.update.as_ref().map(|offer| offer.url.clone()));
            if update.is_some() != self.update_visible {
                if update.is_some() {
                    // Just after the separator above Open Nightcap: the header,
                    // five presets, and the active items when they are shown.
                    let index = 7 + if self.active_visible { 5 } else { 0 };
                    if let Err(error) = self.menu.insert(&self.update_item, index) {
                        log::warn!("Adding the update menu item failed: {error}");
                    } else {
                        self.update_visible = true;
                    }
                } else {
                    if let Err(error) = self.menu.remove(&self.update_item) {
                        log::warn!("Removing the update menu item failed: {error}");
                    }
                    self.update_visible = false;
                }
            }
            for preset in &self.presets {
                preset.set_enabled(!display.active());
            }
            self.status.set_text(display.status());
            // Like the download URL: a click sends what this label shows.
            let (pause_label, pause) = display.pause_item();
            self.pause.set_text(pause_label);
            self.events.dispatch.set_pause(pause);
            self.pause.set_enabled(display.controllable());
            self.add.set_enabled(display.controllable());
            self.cancel.set_enabled(display.active());
            if let Err(error) = self.icon.set_tooltip(Some(display.status())) {
                log::warn!("Updating tray tooltip failed: {error}");
            }
            #[cfg(target_os = "macos")]
            self.icon
                .set_title(Some(if display.show_time && display.controllable() {
                    display.time.as_str()
                } else {
                    ""
                }));
        }
    }
}

#[cfg(target_os = "linux")]
mod native {
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use ksni::{
        blocking::{Handle, TrayMethods},
        menu::{MenuItem, StandardItem},
    };

    use super::*;

    /// What activating a row does. Disabled rows do nothing, so a host that
    /// activates one anyway changes nothing.
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Effect {
        None,
        Timer(TimerRequest),
        /// Bound to the URL the row showed, not whatever is offered when clicked.
        Download(String),
        Ui(TrayAction),
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Row {
        Item {
            label: String,
            enabled: bool,
            shortcut: Option<&'static str>,
            effect: Effect,
        },
        Separator,
    }

    impl Row {
        fn item(label: impl Into<String>, enabled: bool, effect: Effect) -> Self {
            Self::Item {
                label: label.into(),
                enabled,
                shortcut: None,
                effect: if enabled { effect } else { Effect::None },
            }
        }

        fn effect(&self) -> Option<&Effect> {
            match self {
                Self::Item { effect, .. } => Some(effect),
                Self::Separator => None,
            }
        }
    }

    /// The menu for `display`, in order. Each row does what its label shows: Pause
    /// pauses and Resume resumes, so two quick Pause clicks never resume.
    fn rows(display: &Display) -> Vec<Row> {
        let mut rows = vec![Row::item("Start Timer", false, Effect::None)];
        rows.extend(PRESETS.map(|(minutes, label)| {
            Row::item(label, !display.active(), Effect::Timer(preset(minutes)))
        }));
        if display.active() {
            let (pause_label, pause) = display.pause_item();
            let controllable = display.controllable();
            rows.extend([
                Row::Separator,
                Row::item(display.status(), false, Effect::None),
                Row::item(pause_label, controllable, Effect::Timer(pause)),
                Row::item(
                    extend_label(),
                    controllable,
                    Effect::Timer(TimerRequest::Extend),
                ),
                Row::item("Cancel Timer", true, Effect::Timer(TimerRequest::Cancel)),
            ]);
        }
        rows.push(Row::Separator);
        if let (Some(label), Some(offer)) = (display.update_label(), &display.update) {
            rows.push(Row::item(label, true, Effect::Download(offer.url.clone())));
        }
        rows.push(Row::item(
            "Open Nightcap",
            true,
            Effect::Ui(TrayAction::OpenWindow),
        ));
        for (label, action, key) in [
            ("Settings…", TrayAction::OpenSettings, "comma"),
            ("Quit Nightcap", TrayAction::Quit, "Q"),
        ] {
            if action == TrayAction::Quit {
                rows.push(Row::Separator);
            }
            rows.push(Row::Item {
                label: label.into(),
                enabled: true,
                shortcut: Some(key),
                effect: Effect::Ui(action),
            });
        }
        rows
    }

    /// The menu `Tray::menu` last returned: what each row did, and whether a
    /// hidden row followed them.
    type Published = (Vec<Option<Effect>>, bool);

    /// A menu open can change the service between UI passes. Even if the timer
    /// returns to the last UI display, the next pass must resync the service.
    #[derive(Clone, Default)]
    pub(super) struct MenuRefresh(Arc<AtomicBool>);

    impl MenuRefresh {
        pub(super) fn needs_update(&self, previous: &Display, next: &Display) -> bool {
            self.0.swap(false, Ordering::Relaxed) || previous != next
        }
    }

    struct Service {
        dispatch: Arc<Dispatch>,
        display: Display,
        menu_refreshed: MenuRefresh,
        icon: ksni::Icon,
        /// The menu ksni holds. ksni calls `Tray::menu` only to build the menu it
        /// keeps (`Service::new` and `update_menu`), so this is what its next
        /// `update_menu` compares against. See `menu`.
        published: Mutex<Option<Published>>,
    }

    impl Service {
        /// Whether the menu with `effects` ends with the hidden row, given the
        /// menu ksni holds, and records it as the menu ksni now holds.
        ///
        /// A host can still click a row from an older menu, and ksni gives a row
        /// the same D-Bus ID at the same position until the menu's length changes.
        /// So when any row would do something else (Pause becoming Resume, a
        /// different release offered), the new menu's length must differ from the
        /// held one, and the hidden row is added or left out to make sure it does;
        /// ksni then expires every ID and ignores the stale click. Deciding here,
        /// rather than when the display changes, compares against exactly what
        /// ksni holds: displays set between two `update_menu` calls (a UI update,
        /// then a menu-open refresh before ksni rebuilds) can't cancel each other.
        fn hidden_row(&self, effects: Vec<Option<Effect>>) -> bool {
            let mut published = self.published.lock().unwrap_or_else(|e| e.into_inner());
            let hidden = match published.as_ref() {
                None => false,
                Some((held, hidden)) if *held == effects => *hidden,
                Some((held, hidden)) => effects.len() == held.len() + usize::from(*hidden),
            };
            *published = Some((effects, hidden));
            hidden
        }

        fn run(&mut self, effect: &Effect) {
            match effect {
                Effect::None => {}
                Effect::Timer(request) => self.dispatch.run(Action::Timer(*request)),
                Effect::Download(url) => (self.dispatch.open)(url),
                Effect::Ui(action) => self.dispatch.run(Action::Ui(*action)),
            }
        }
    }

    impl ksni::Tray for Service {
        fn id(&self) -> String {
            "nightcap".into()
        }
        fn title(&self) -> String {
            "Nightcap".into()
        }
        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            vec![self.icon.clone()]
        }
        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: "Nightcap".into(),
                description: self.display.status(),
                ..Default::default()
            }
        }
        fn activate(&mut self, _x: i32, _y: i32) {
            self.dispatch.run(Action::Ui(TrayAction::OpenWindow));
        }
        fn menu_about_to_show(&mut self) {
            // The window may have changed the timer since the last UI pass.
            let next = Display::new(
                &(self.dispatch.snapshot)(),
                self.display.show_time,
                self.display.end_action,
                self.display.update.clone(),
            );
            if self.display != next {
                self.display = next;
                self.menu_refreshed.0.store(true, Ordering::Relaxed);
            }
        }
        fn menu(&self) -> Vec<MenuItem<Self>> {
            let rows = rows(&self.display);
            let hidden = self.hidden_row(rows.iter().map(|row| row.effect().cloned()).collect());
            let mut menu: Vec<MenuItem<Self>> = rows
                .into_iter()
                .map(|row| match row {
                    Row::Separator => MenuItem::Separator,
                    Row::Item {
                        label,
                        enabled,
                        shortcut,
                        effect,
                    } => StandardItem {
                        label,
                        enabled,
                        shortcut: shortcut
                            .map(|key| vec![vec!["Control".into(), key.into()]])
                            .unwrap_or_default(),
                        activate: Box::new(move |service: &mut Self| service.run(&effect)),
                        ..Default::default()
                    }
                    .into(),
                })
                .collect();
            if hidden {
                menu.push(
                    StandardItem {
                        visible: false,
                        enabled: false,
                        ..Default::default()
                    }
                    .into(),
                );
            }
            menu
        }
    }

    pub(super) struct NativeTray {
        handle: Handle<Service>,
        pub(super) menu_refreshed: MenuRefresh,
    }

    impl NativeTray {
        pub(super) fn new(dispatch: Arc<Dispatch>, display: &Display) -> anyhow::Result<Self> {
            let rgba = moon_rgba(32);
            let data = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[3], p[0], p[1], p[2]])
                .collect();
            let menu_refreshed = MenuRefresh::default();
            Ok(Self {
                handle: Service {
                    dispatch,
                    display: display.clone(),
                    menu_refreshed: menu_refreshed.clone(),
                    published: Mutex::new(None),
                    icon: ksni::Icon {
                        width: 32,
                        height: 32,
                        data,
                    },
                }
                .spawn()?,
                menu_refreshed,
            })
        }
        pub(super) fn update(&mut self, display: &Display) {
            let display = display.clone();
            self.handle.update(|service| service.display = display);
        }
    }

    impl Drop for NativeTray {
        fn drop(&mut self) {
            self.handle.shutdown();
        }
    }

    #[cfg(test)]
    mod tests {
        use std::sync::Mutex;

        use super::*;
        use crate::controls::Recorder;
        use ksni::Tray as _;

        /// What each row of the menu does when activated, as ksni would run it.
        struct Probe {
            service: Service,
            timer: Recorder,
            actions: mpsc::Receiver<TrayAction>,
            opened: mpsc::Receiver<String>,
            snapshot: Arc<Mutex<Snapshot>>,
        }

        impl Probe {
            fn new(display: Display) -> Self {
                let timer = Recorder::default();
                let (sender, actions) = mpsc::channel();
                let (opened_tx, opened) = mpsc::channel();
                let snapshot = Arc::new(Mutex::new(Snapshot::default()));
                let current = Arc::clone(&snapshot);
                let dispatch = Dispatch {
                    timer: Box::new(timer.clone()),
                    snapshot: Box::new(move || current.lock().unwrap().clone()),
                    sender,
                    wake: Arc::new(|| {}),
                    pause: Mutex::new(TimerRequest::Pause),
                    download: Mutex::new(None),
                    open: Arc::new(move |url| opened_tx.send(url.into()).unwrap()),
                };
                Self {
                    service: Service {
                        dispatch: Arc::new(dispatch),
                        display,
                        menu_refreshed: MenuRefresh::default(),
                        icon: ksni::Icon {
                            width: 0,
                            height: 0,
                            data: Vec::new(),
                        },
                        published: Mutex::new(None),
                    },
                    timer,
                    actions,
                    opened,
                    snapshot,
                }
            }

            /// Activates every row of `menu` in turn and records what each did.
            fn effects(&mut self, menu: Vec<MenuItem<Service>>) -> Vec<String> {
                menu.into_iter()
                    .map(|item| match item {
                        MenuItem::Standard(item) => {
                            (item.activate)(&mut self.service);
                            format!(
                                "{} {:?} {:?} {:?}",
                                if item.enabled { "on" } else { "off" },
                                self.timer.take(),
                                self.actions.try_iter().collect::<Vec<_>>(),
                                self.opened.try_iter().collect::<Vec<_>>(),
                            )
                        }
                        MenuItem::Separator => "separator".into(),
                        _ => unreachable!("Nightcap's menu is flat"),
                    })
                    .collect()
            }

            /// Moves the menu to `next` the way `apply` does, and checks what ksni
            /// would do with it: either the menu's length changes, so every D-Bus ID
            /// from the old menu expires, or each ID still does what it did.
            /// Returns whether the IDs expired.
            fn transition(&mut self, apply: impl FnOnce(&mut Service)) -> bool {
                let before = self.service.menu();
                let before_len = before.len();
                let before = self.effects(before);
                apply(&mut self.service);
                let after = self.service.menu();
                let expired = after.len() != before_len;
                let after = self.effects(after);
                if !expired {
                    // IDs that stay live must do exactly what the host last
                    // showed, enabled or not.
                    assert_eq!(
                        before, after,
                        "an ID kept its index but changed what it does"
                    );
                }
                expired
            }

            /// Starts as if ksni held the current menu, with or without the hidden
            /// row.
            fn published(mut self, hidden: bool) -> Self {
                let effects = rows(&self.service.display)
                    .iter()
                    .map(|row| row.effect().cloned())
                    .collect();
                *self.service.published.get_mut().unwrap() = Some((effects, hidden));
                self
            }
        }

        fn offer(version: &str) -> Option<Offer> {
            Some(Offer {
                version: version.into(),
                url: format!("https://example.invalid/{version}"),
            })
        }

        fn snapshot(state: TimerState) -> Snapshot {
            Snapshot {
                state,
                remaining: Duration::from_secs(600),
                ..Default::default()
            }
        }

        fn display(state: TimerState, update: Option<Offer>) -> Display {
            Display::new(&snapshot(state), false, Some(EndAction::Sleep), update)
        }

        const STATES: [TimerState; 4] = [
            TimerState::Idle,
            TimerState::Running,
            TimerState::Paused,
            TimerState::Finishing,
        ];

        #[test]
        fn no_display_change_rebinds_a_live_item_id() {
            let offers = [None, offer("0.2.0"), offer("0.3.0")];
            let displays: Vec<Display> = STATES
                .iter()
                .flat_map(|&state| offers.iter().map(move |o| display(state, o.clone())))
                .collect();
            for epoch in [false, true] {
                for from in &displays {
                    for to in &displays {
                        let mut probe = Probe::new(from.clone()).published(epoch);
                        probe.transition(|service| service.display = to.clone());
                    }
                }
            }
        }

        #[test]
        fn a_pause_flip_with_an_offer_appearing_or_leaving_expires_ids() {
            // The pause flip adds or removes the hidden row, and the offer removes
            // or adds one: the lengths must still differ.
            for epoch in [false, true] {
                for (from, to) in [
                    (
                        display(TimerState::Running, None),
                        display(TimerState::Paused, offer("0.2.0")),
                    ),
                    (
                        display(TimerState::Paused, None),
                        display(TimerState::Running, offer("0.2.0")),
                    ),
                    (
                        display(TimerState::Running, offer("0.2.0")),
                        display(TimerState::Paused, None),
                    ),
                    (
                        display(TimerState::Paused, offer("0.2.0")),
                        display(TimerState::Running, None),
                    ),
                ] {
                    let mut probe = Probe::new(from).published(epoch);
                    assert!(probe.transition(|service| service.display = to));
                }
            }
        }

        #[test]
        fn a_ui_update_and_a_menu_open_before_ksni_rebuilds_never_cancel_out() {
            // ksni's `Handle::update` sets the display under the service lock,
            // releases it, and rebuilds the menu after re-locking. A menu open can
            // refresh the display in that gap, so two displays reach one rebuild.
            for (published, hidden, ui, timer) in [
                // The offer leaves (one row shorter), then the timer is seen paused.
                (
                    display(TimerState::Running, offer("0.2.0")),
                    false,
                    display(TimerState::Running, None),
                    TimerState::Paused,
                ),
                // A different release is offered, then the timer is seen paused.
                (
                    display(TimerState::Running, offer("0.2.0")),
                    false,
                    display(TimerState::Running, offer("0.3.0")),
                    TimerState::Paused,
                ),
                // An offer appears while the hidden row is on, then the timer is
                // seen paused.
                (
                    display(TimerState::Running, None),
                    true,
                    display(TimerState::Running, offer("0.2.0")),
                    TimerState::Paused,
                ),
            ] {
                let mut probe = Probe::new(published).published(hidden);
                *probe.snapshot.lock().unwrap() = snapshot(timer);
                assert!(probe.transition(|service| {
                    service.display = ui;
                    service.menu_about_to_show();
                }));
                assert_eq!(probe.service.display.pause_item().1, TimerRequest::Resume);
            }
        }

        #[test]
        fn opening_the_menu_shows_the_timer_and_the_ui_pass_after_keeps_its_ids() {
            let mut probe = Probe::new(display(TimerState::Running, None));
            // Paused from the window; the menu opens before the next UI pass.
            *probe.snapshot.lock().unwrap() = snapshot(TimerState::Paused);
            assert!(probe.transition(ksni::Tray::menu_about_to_show));
            assert_eq!(probe.service.display.pause_item().1, TimerRequest::Resume);
            // That UI pass shows the same thing: the open menu's IDs stay live.
            let paused = display(TimerState::Paused, None);
            assert!(!probe.transition(|service| service.display = paused.clone()));
            // Opening again with nothing changed keeps them too.
            assert!(!probe.transition(ksni::Tray::menu_about_to_show));
            // Resumed before the next pass, then paused and resumed again: each
            // change of meaning expires the menu's IDs.
            *probe.snapshot.lock().unwrap() = snapshot(TimerState::Running);
            assert!(probe.transition(ksni::Tray::menu_about_to_show));
            assert!(probe.transition(|service| service.display = paused));
            assert!(
                probe.transition(|service| service.display = display(TimerState::Running, None))
            );
            assert_eq!(probe.service.display.pause_item().1, TimerRequest::Pause);
        }

        #[test]
        fn a_menu_refresh_invalidates_the_same_second_paused_display() {
            let mut paused = display(TimerState::Paused, None);
            paused.end_action = Some(EndAction::Shutdown);
            let mut probe = Probe::new(paused.clone());
            let refresh = probe.service.menu_refreshed.clone();
            *probe.snapshot.lock().unwrap() = snapshot(TimerState::Running);
            assert!(probe.transition(ksni::Tray::menu_about_to_show));
            assert_eq!(
                probe.service.tool_tip().description,
                "Shutting down in 10:00"
            );
            // Paused again before the next UI pass, matching its cached display.
            assert!(refresh.needs_update(&paused, &paused));
            assert!(probe.transition(|service| service.display = paused.clone()));
            assert_eq!(probe.service.tool_tip().description, "Paused, 10:00 left");
            assert_eq!(probe.service.display.pause_item().1, TimerRequest::Resume);
            assert!(!refresh.needs_update(&paused, &paused));
        }

        #[test]
        fn disabled_rows_do_nothing() {
            for state in STATES {
                let mut probe = Probe::new(display(state, offer("0.2.0")));
                let menu = probe.service.menu();
                let disabled = match state {
                    TimerState::Idle => 1,                         // Start Timer header
                    TimerState::Running | TimerState::Paused => 7, // plus five presets and status
                    TimerState::Finishing => 9,                    // plus Pause and Extend
                };
                let effects = probe.effects(menu);
                let off: Vec<_> = effects
                    .iter()
                    .filter(|row| row.starts_with("off"))
                    .collect();
                assert_eq!(off.len(), disabled, "{state:?}");
                for effect in off {
                    assert_eq!(effect, "off [] [] []", "{state:?}");
                }
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod native {
    use super::*;
    pub(super) struct NativeTray;
    impl NativeTray {
        pub(super) fn new(_dispatch: Arc<Dispatch>, _display: &Display) -> anyhow::Result<Self> {
            anyhow::bail!("Nightcap's tray is unsupported on this platform")
        }
        pub(super) fn update(&mut self, _display: &Display) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controls::Recorder;
    use crate::{engine::Engine, platform::fallback, settings::Settings};

    #[test]
    fn display_rounds_up_and_distinguishes_paused_and_finishing() {
        let mut snapshot = Snapshot {
            state: TimerState::Running,
            remaining: Duration::from_millis(754_001),
            ..Default::default()
        };
        let mut previous = Display::new(&snapshot, true, None, None);
        assert_eq!(previous.status(), "Timer ends in 12:35");
        // Editing the action must update the menu even within the same second.
        for (action, status) in [
            (EndAction::Sleep, "Sleeping in 12:35"),
            (EndAction::Shutdown, "Shutting down in 12:35"),
            (EndAction::Hibernate, "Hibernating in 12:35"),
        ] {
            let next = Display::new(&snapshot, true, Some(action), None);
            assert_ne!(previous, next);
            assert_eq!(next.status(), status);
            previous = next;
        }
        assert_eq!(
            Display::new(&snapshot, true, None, None).pause_item(),
            ("Pause", TimerRequest::Pause)
        );
        snapshot.state = TimerState::Paused;
        assert_eq!(
            Display::new(&snapshot, true, None, None).pause_item(),
            ("Resume", TimerRequest::Resume)
        );
        snapshot.state = TimerState::Finishing;
        assert!(!Display::new(&snapshot, true, None, None).controllable());
        snapshot.state = TimerState::Idle;
        assert_eq!(Display::new(&snapshot, true, None, None).time, "");
    }

    #[test]
    fn display_offers_an_available_update() {
        let snapshot = Snapshot::default();
        assert_eq!(
            Display::new(&snapshot, true, None, None).update_label(),
            None
        );
        let update = Display::new(
            &snapshot,
            true,
            None,
            Some(Offer {
                version: "0.2.0".into(),
                url: "https://example.invalid/0.2.0".into(),
            }),
        );
        assert_eq!(
            update.update_label().as_deref(),
            Some("Download Nightcap 0.2.0")
        );
        assert_ne!(update, Display::new(&snapshot, true, None, None));
    }

    #[test]
    fn icon_has_transparent_opaque_and_antialiased_pixels() {
        let icon = moon_rgba(32);
        assert_eq!(icon.len(), 32 * 32 * 4);
        assert!(icon.as_chunks::<4>().0.iter().any(|pixel| pixel[3] == 0));
        assert!(icon.as_chunks::<4>().0.iter().any(|pixel| pixel[3] == 255));
        assert!(
            icon.as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] > 0 && pixel[3] < 255)
        );
    }

    fn dispatch(
        timer: impl TimerControls + Send + Sync + 'static,
        sender: mpsc::Sender<TrayAction>,
        wake: Arc<dyn Fn() + Send + Sync>,
        open: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Dispatch {
        Dispatch {
            timer: Box::new(timer),
            #[cfg(target_os = "linux")]
            snapshot: Box::new(Snapshot::default),
            sender,
            wake,
            pause: Mutex::new(TimerRequest::Pause),
            download: Mutex::new(None),
            open,
        }
    }

    #[test]
    fn callback_commands_work_without_ui_polling() {
        let timer = Recorder::default();
        let (sender, receiver) = mpsc::channel();
        let wakes = Arc::new(Mutex::new(0));
        let woken = Arc::clone(&wakes);
        let (opened_tx, opened) = mpsc::channel::<String>();
        let dispatch = dispatch(
            timer.clone(),
            sender,
            Arc::new(move || *woken.lock().unwrap() += 1),
            Arc::new(move |url| opened_tx.send(url.to_owned()).unwrap()),
        );
        // Each timer item asks the controls without reading the timer, and wakes the
        // UI. The pause item asks for what its label last showed, each time.
        let pause = Action::PauseOrResume;
        for (shown, action, expected) in [
            (None, Action::Timer(preset(30)), preset(30)),
            (None, Action::Timer(preset(90)), preset(90)),
            (Some(TimerRequest::Pause), pause, TimerRequest::Pause),
            (None, pause, TimerRequest::Pause),
            (Some(TimerRequest::Resume), pause, TimerRequest::Resume),
            (None, pause, TimerRequest::Resume),
            (
                None,
                Action::Timer(TimerRequest::Extend),
                TimerRequest::Extend,
            ),
            (
                None,
                Action::Timer(TimerRequest::Cancel),
                TimerRequest::Cancel,
            ),
        ] {
            if let Some(request) = shown {
                dispatch.set_pause(request);
            }
            let before = *wakes.lock().unwrap();
            dispatch.run(action);
            assert_eq!(timer.take(), [expected]);
            assert_eq!(*wakes.lock().unwrap(), before + 1);
        }
        assert_eq!(
            preset(90),
            TimerRequest::Start(Duration::from_secs(90 * 60))
        );
        dispatch.run(Action::Ui(TrayAction::OpenSettings));
        assert_eq!(receiver.try_recv().unwrap(), TrayAction::OpenSettings);
        // Download opens the URL the item showed, without a UI round trip.
        dispatch.run(Action::Download);
        assert!(opened.try_recv().is_err());
        dispatch.set_download(Some("https://example.invalid/0.2.0".into()));
        dispatch.run(Action::Download);
        assert_eq!(opened.try_recv().unwrap(), "https://example.invalid/0.2.0");
        assert!(receiver.try_recv().is_err());
        assert!(timer.take().is_empty());
    }

    #[test]
    fn tray_items_drive_the_engine_and_announce_their_starts() {
        let (changed_tx, changed_rx) = mpsc::channel();
        let engine = Engine::spawn(
            Settings::default(),
            fallback::backends(),
            Box::new(move || {
                let _ = changed_tx.send(());
            }),
        )
        .unwrap();
        let starts = engine.starts();
        let dispatch = dispatch(
            engine.clone(),
            mpsc::channel().0,
            Arc::new(|| {}),
            Arc::new(|_: &str| {}),
        );
        let extend = Action::Timer(TimerRequest::Extend);
        for (action, expected) in [
            (Action::Timer(preset(30)), TimerState::Running),
            (Action::PauseOrResume, TimerState::Paused),
            (extend, TimerState::Paused),
            (Action::PauseOrResume, TimerState::Running),
            (Action::Timer(TimerRequest::Cancel), TimerState::Idle),
        ] {
            // As the native menu does when it relabels the item.
            dispatch.set_pause(
                Display::new(&engine.snapshot(), false, None, None)
                    .pause_item()
                    .1,
            );
            dispatch.run(action);
            // Repaints can be queued by the countdown itself.
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                let snapshot = engine.snapshot();
                if snapshot.state == expected
                    && (!matches!(action, Action::Timer(TimerRequest::Extend))
                        || (snapshot.total == Duration::from_secs(45 * 60)
                            && snapshot.remaining > Duration::from_secs(44 * 60)))
                {
                    break;
                }
                changed_rx
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("timer command did not take effect");
            }
        }
        // One start, of the preset's length; the extension is not one.
        let started: Vec<_> = starts.try_iter().map(|started| started.length).collect();
        assert_eq!(started, [Duration::from_secs(30 * 60)]);
    }
}
