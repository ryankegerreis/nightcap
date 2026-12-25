# Nightcap architecture

Nightcap is a single Rust binary (eframe/egui 0.36). The design source of truth is
`docs/design/mockup.html` (open it, read its CSS/JS) plus `docs/design/*.png`.
Follow the system light/dark appearance, as the mockup does.
Windows and Linux select eframe's OpenGL renderer: Windows for transparent and hidden
viewports, Linux because it started faster and took less memory and program size than
wgpu there. macOS, where OpenGL is deprecated, uses wgpu. Vsync is off on Linux. On
Wayland it would block the UI thread while the screen is off or the window is out of
sight.

`blood/` holds an experimental Blood build for Linux and Apple silicon Macs, kept for
comparison and not released. It is built and documented separately: see `blood/README.md`. The rest
of this document describes the Rust app.

## Modules (one owner per file during parallel work)

```
src/
  main.rs            app entry: builds NativeOptions, wires engine + tray + UI
  instance.rs        one Nightcap per session on Windows, and per user on Linux (a lock
                     and socket in $XDG_RUNTIME_DIR): a later launch shows the running
                     copy's window and exits
  settings/
    mod.rs           the settings file: Settings struct (serde), defaults, per-field
                     recovery, and private JSON load/save by path in the OS config dir
    preferences.rs   `Preferences`, the one live copy of the settings: loads them, holds
                     them to the machine's capabilities, publishes each change to the
                     engine and the update checker, and saves after a short delay.
                     Re-exported as `crate::preferences`; the only caller of the file codec
  fade.rs            pure fade math: level at time t for a fade plan (unit tested), and
                     FadeTrack, one level's original, starting and last-applied levels
  dimming.rs         screen dimming: picks native brightness or the overlay, carries the fade
  volume.rs          volume fade: captures the output's original level, fades and restores it
  restore.rs         restore retry: when a failed restore is tried again or given up
  engine.rs          timer engine thread: state machine, drives fades, fires the end action
  controls.rs        `TimerRequest` and `TimerControls`: the start/pause/resume/extend/cancel
                     requests the tray and the main window share; `EngineHandle` sends them
  platform/
    mod.rs           traits Brightness, Volume, Power + `fn backends() -> Backends`
    display_group.rs one brightness fade across the captured displays: per-display
                     values, partial failure and restore retries, for every OS
    percent_volume.rs command-line volume (Linux tools, macOS AppleScript fallback):
                     skips fade steps that round to the whole percent last written
    macos.rs         macOS impls
    windows.rs       Windows impls
    linux.rs         Linux impls: backlights and DDC/CI displays in one display group
    ddcutil.rs       Linux external displays over DDC/CI via the `ddcutil` CLI: detection,
                     VCP 0x10 parsing, retries, writes to every display at once
    process.rs       bounded execution of external OS tools (enforced via clippy.toml)
    fallback.rs      no-op / unsupported impls used when a backend is unavailable
  testing.rs         shared test kit, built only for tests (see Testing below)
  tray.rs            system tray / menu bar icon + menu
  terminate.rs       Linux and macOS: restores levels and quits on SIGTERM, SIGINT or SIGHUP
  updates.rs         update notice: a background thread runs the system curl against
                     GitHub's /releases/latest redirect 10 s after launch, then daily
                     (hourly retry after a failure; wall-clock deadlines survive sleep).
                     UpdateStatus: checking, available release, checked, failed (manual)
  ui/
    mod.rs           NightcapApp: the eframe::App adapter. Gathers each pass's inputs,
                     renders the main and Settings windows, and performs the
                     controller's effects in order; edits settings only through
                     `Preferences`
    controller.rs    `AppController`: what each pass does and in which order, as
                     `Effect`s, with no egui, engine, tray or preferences
    window_lifecycle.rs  when the windows open, hide and close, and when the app quits;
                     `perform` carries out a `WindowRequest` on the real windows
    linux_window.rs  runs the same app with or without native windows on Linux: closing
                     to the tray releases them and their graphics memory
    theme.rs         colors, fonts, spacing tokens taken from the mockup (light + dark)
    widgets.rs       custom widgets: progress ring, segmented control, toggle switch,
                     grouped list rows, stepper/select rows, round Start/Cancel buttons
    main_window.rs   the main timer window
    settings_window.rs  Settings window (separate viewport, opened by gear icon / Cmd+,).
                     On macOS it opens leaving a strip of the main window showing when the
                     screen has room: drawing a newly covered window can stall the UI
                     thread for about a second in Metal
    overlay/         the overlay, behind the `OverlaySurface` seam
      mod.rs         `Overlay`, the portable driver: follows the fade's alpha, retries a
                     failed surface with backoff, schedules the repaints that keep it
                     going while the root is hidden, and returns only availability
                     changes for `Command::OverlayAvailable`. Selects the platform's
                     adapter; each adapter supplies its timings as a `Cadence`
      viewport.rs    macOS and others: fullscreen, borderless, transparent,
                     always-on-top, mouse-passthrough black egui viewport with
                     variable alpha
      layered.rs     Windows: a native black layered popup with the alpha as its window
                     opacity, covering the root window's monitor
      linux.rs       Linux: picks `x11` or `wayland` from the root window's raw handle
      session.rs     Linux: the thread that drives either overlay, and its hand-off of
                     targets, availability and failures with the app
      x11.rs         Linux: a native, unmanaged window on composited X11 with a
                     verified empty input region, independent of egui's renderer
      wayland.rs     Linux: wlr-layer-shell surfaces on every output for a native
                     Wayland root, over Nightcap's own Wayland connection and thread
```

## Core types (in `settings/` / `engine.rs`)

- `Settings { dim: FadeSettings, volume: FadeSettings, end_action: EndAction,
  restore_on_cancel_or_wake: bool, show_time_in_menu_bar: bool, last_duration_min: u32,
  check_for_updates: bool }` (missing fields load their defaults; update checks default on)
- `FadeSettings { enabled: bool, start_before_min: u32, over_min: u32, target_percent: u8 }`
  Defaults: dim = enabled, 20 min before, over 15 min, to 10 %; volume = enabled,
  15 min before, over 10 min, to 20 %.
- `EndAction { Sleep, Hibernate, Shutdown }` (default Sleep).
- `Capabilities { hibernate: bool }`: what this machine can honour, checked once at
  startup.
- Fades start at `end - start_before` and run for `min(over, start_before)`, then hold at
  target until the end. If the timer is shorter than `start_before`, the fade starts
  immediately and its length is scaled to fit. Interpolation is linear in perceived
  level from the level captured when the fade begins down to the target.

## Preferences (`settings/preferences.rs`)

`Preferences` owns the one live copy of `Settings`. Nothing else loads, saves,
limits or sends settings; `settings/mod.rs` is only the file codec it calls, and
`Settings::{load_from,save_to}` are private to the `settings` module tree so other
modules cannot bypass it.

```rust
impl Preferences {
    pub fn load(path: anyhow::Result<PathBuf>, capabilities: Capabilities) -> Self;
    pub fn with_clock(self, clock: Box<dyn SaveClock>) -> Self;
    pub fn subscribe(&mut self, subscriber: impl Subscriber + 'static);
    pub fn settings(&self) -> &Settings;
    pub fn edit<R>(&mut self, edit: impl FnOnce(&mut Settings) -> R) -> R;
    pub fn edit_held<R>(&mut self, edit: impl FnOnce(&mut Settings) -> R) -> R;
    pub fn publish(&mut self);  // sends held changes to subscribers, as one
    pub fn record_start(&mut self, started: TimerStarted) -> u32; // minutes, bounded
    pub fn poll(&mut self);   // saves once SAVE_DELAY has passed, or re-asks for a wake
    pub fn flush(&mut self);  // saves a pending change now; Drop does too
    pub fn finish(&mut self, last_start: Option<TimerStarted>); // on exit: record, save
}
pub trait Subscriber { fn changed(&mut self, settings: &Settings); }
pub trait SaveClock { fn now(&self) -> Instant; fn wake_after(&self, delay: Duration); }
```

- Load: `main` passes `Settings::config_path()` and the backends' capabilities
  before eframe starts. The file is read and normalized (missing or broken values
  take their defaults). A saved Hibernate the machine cannot do becomes Sleep and is
  saved at once, even if the window then fails to open. Once egui exists, `main`
  attaches the app's `ui::RepaintClock` with `with_clock`. Without a config path,
  defaults load, edits still publish, and saves fail with a warning.
- Capability limits apply in one place, to the loaded value and after every edit,
  so subscribers never hear a value the machine cannot honour. The engine trusts
  what it is sent and does not check again; the UI also offers only available
  actions.
- Edit: surfaces change settings in place inside `edit`. Only a real change (the
  value differs afterwards) is published, to `EngineHandle` (`UpdateSettings`) and
  `UpdateChecker` (`set_enabled`), and schedules a save `SAVE_DELAY` (300 ms) after
  the last edit of a burst. `edit_held` schedules the save but holds the change back
  until the next `publish` or `edit`, so a root frame's edits in both windows reach
  the engine as one `UpdateSettings` (see Engine). `SaveClock::wake_after` makes sure
  a pass runs then; the app's `ui::RepaintClock` repaints the root. egui can wake a
  little early and a pass in between can drop the request, so `poll`, which
  `NightcapApp` calls every pass, asks again for the time left whenever it runs
  before the deadline. A hidden window's change is therefore saved on time.
- Exit: `NightcapApp::stop` shuts the engine down, then calls `finish` with the last
  start the engine handled on its way down. `finish` records it and saves without
  publishing to the stopped engine or asking for a wake.
- Timer starts: `NightcapApp` passes the last `TimerStarted` of a pass to
  `record_start`, which stores its length as `last_duration_min` and returns the
  minutes for the duration picker.
- The engine and the update checker start from `settings()` and are subscribed
  after; they are not told the starting value again. `UpdateChecker` clones share
  whether checks were last switched on, so the UI's clone and the subscribed one
  never disagree about it. Tests use a temp-dir path, a
  fake clock and a recording subscriber, with no egui.

## Engine

`Engine` runs on its own thread so fades and the end action happen even when the
window is hidden and egui is not repainting. It owns the power backend and hands
brightness to `ScreenDimming` and volume to `VolumeFade`. The engine keeps the timer
state, orders cancel, wake and restore, honors the restore setting, and publishes the
snapshot from each module's status.

- Commands (via `std::sync::mpsc`): `Start { duration }`, `Pause`, `Resume`,
  `Cancel`, `AddMinutes(u32)`, `UpdateSettings(Settings)`,
  `OverlayAvailable(bool)`, `SystemWoke`, `Shutdown`.
- The engine alone decides whether a timer command applies, when it handles it, and
  ignores it otherwise: `Start` while idle, `Pause` while running with time left,
  `Resume` while paused, `AddMinutes` while running or paused, `Cancel` while not idle
  (finishing included). So when two surfaces send before the engine handles either:
  two Pauses pause, and two Resumes resume; of two Starts the first runs and the
  second is ignored, so the timer people see start is never swapped out a moment
  later; a second Cancel is ignored, and a restore that failed keeps its 5 s retry
  schedule.
- Surfaces send `controls::TimerRequest`s through `controls::TimerControls` instead of
  building commands:

  ```rust
  pub enum TimerRequest {
      Start(Duration),
      Pause,
      Resume,
      Extend,   // adds EXTEND_MINUTES (15), the only place "+15" is defined
      Cancel,
  }
  pub trait TimerControls {
      fn request(&self, request: TimerRequest);
  }
  ```

  A surface reads the state only to draw itself. Each control sends the request its
  label shows (the Pause/Resume button sends Pause or Resume, whichever it displays)
  and never checks whether it may still apply. Sending returns nothing: the result
  shows up in the snapshot and the repaint hook, so the tray's event thread never
  waits on the engine. Tests use `controls::Recorder` in place of the engine.
- The main window returns its request in `MainOutcome::timer`. Both windows edit
  through `Preferences::edit_held`, and `AppController` (see App controller) publishes the
  frame's settings once: the engine re-evaluates a running fade on every
  `UpdateSettings`, and a fade never brightens back, so half of a frame's change
  (Dim screen turned on before its target is raised) would leave the screen too dark.
  The exception is a Pause, Resume, Extend or Cancel: the main window's settings are
  published first, then the request, before the Settings window runs, so Cancel uses
  the restore setting in effect at the click. The notice confirms cancellation alone. Start goes last, after the frame's settings
  are published, so a timer started in the frame that changed a setting runs under
  the new setting. This intentionally differs from Nightcap 0.2.3 and earlier,
  which sent the main window's Start with its other commands, before the Settings
  window's changes reached the engine.
- `EngineHandle::starts()` returns an `mpsc::Receiver<TimerStarted>`, carrying
  `TimerStarted { length }` for every timer the engine starts from then on, from any
  surface, in order. Extending a timer is not a start. On `Shutdown` the engine closes
  every stream: receivers drain the starts already sent and then disconnect, and one
  taken after shutdown is disconnected at once. Unread starts queue without bound, one
  small value per timer a person started; a subscriber that wants only the latest
  takes the last one queued. `NightcapApp` subscribes before the tray exists, sets the
  duration picker, and through `Preferences::record_start` `last_duration_min`, from
  the latest start on each logic pass. On exit it drains the stream once more after
  shutdown and hands the last start to `Preferences::finish`, so a timer started just
  before Quit is still offered next launch.
- Shared snapshot (`Arc<Mutex<Snapshot>>`): `state: Idle | Running | Paused | Finishing`,
  `total` (including added minutes), `remaining`, `ends_at` (wall clock, for "10:20 PM"), current brightness /
  volume percent applied, `dimming: DimStatus` (the dimming method, level and overlay
  alpha), backend capability flags (`volume_supported`, `hibernate_supported`), last error string.
  Hibernate availability is checked once at startup and includes permission to request it.
- Ticks only when something can change: as the displayed second turns, when a fade
  begins, every 250 ms while a fade moves or the end action runs, and every second
  while paused or while a failed restore waits to be retried. Idle, it waits for a
  command. Uses `Instant` for remaining time; captures original
  brightness/volume when a fade begins and restores them on Cancel (if the restore
  setting is on), and after the end action when the machine wakes (detect a wall-clock
  gap over 5 s while Finishing (30 s while Running/Paused), plus native macOS workspace wake notifications).
- `dimming.rs` owns screen dimming. It prefers native brightness and otherwise drives
  `overlay_alpha` (max alpha 0.9 at target 0 %, mapped linearly). The UI thread owns the
  overlay's window and reports whether it can draw with `OverlayAvailable`, sent only
  when that changes. With neither
  method working, `DimMethod::Unavailable` tells the UI to say so; the alpha keeps following
  the fade, so an overlay that returns resumes at the level the fade has reached.
  On an X11 root, the Linux UI requires a composited X11 display with RandR and X
  Shape support before mapping its unmanaged ARGB window. The root monitor is
  selected with RandR. On a native Wayland root it needs `zwlr_layer_shell_v1` and
  `wp_viewporter` (Hyprland, Sway, KDE, most wlroots compositors) and covers every
  output; GNOME lacks layer shell, so there overlay dimming is unavailable, and a GNOME
  Wayland desktop dims only through native brightness, including DDC/CI monitors.
  A failed native write rebases overlay opacity against the last successful native
  level, avoiding an abrupt absolute-brightness jump while retaining restoration.
  A `platform::Partial` error means some displays took the level, so native fading
  continues on those displays instead.
- `volume.rs` owns the volume fade. A failed read or write stops it and reports
  volume as unsupported until the next timer; an original it captured is still restored.
  `ScreenDimming` and `VolumeFade` share one interface: `fade(plan, elapsed, target)`,
  `restore()`, `restore_pending()`, `abandon_restore()`, `end_fade(keep_original)`,
  `begin_timer()`, plus their status. Each keeps its levels in a `FadeTrack`.
- A failed restore keeps its original and retries every 5 s, for up to 24 attempts.
  `restore.rs` holds that policy (`RestoreRetry`) on the engine's wall clock: after each
  restore the engine reports whether any original is still owed, and on the last attempt
  it abandons the restore of both controls. A `platform::Disconnected` error drops that
  original, so the next fade captures the new device. A timer started while a restore
  is pending fades from the original.
- A device whose restore panics counts as a failed restore, so the other device still
  returns. A panic in a command or tick ends the timer: the engine restores levels, goes idle,
  reports the error and keeps taking commands. Release builds must therefore unwind.
- Calls a `repaint: Box<dyn Fn() + Send>` hook when a change shows, so the UI and tray
  refresh (`Snapshot::looks_different`). Every repaint redraws the whole window, so a
  change nobody can see, such as a fade step below 1/1024 of overlay opacity, or a
  level that only the hidden window displays, does not call it. The hook and tray actions go through `ui::RootWaker`. On Windows, a
  redraw requested as the tray menu's modal loop starts can be lost, after which egui
  ignores further requests; the waker then also posts a native paint to the root.

## App controller (`ui/controller.rs`)

`AppController` decides everything `NightcapApp` does on a pass and returns it as
`Effect`s in the order they must happen. It owns `WindowLifecycle` and the status
notice, and touches nothing else, so its tests are tables of inputs and effects
without egui. `NightcapApp` is the adapter: it gathers inputs, renders the windows
between the UI steps, and performs each effect in order.

```rust
impl AppController {
    fn logic(&mut self, inputs: LogicInputs, shortcuts: &mut impl Shortcuts) -> (LaunchStep, Vec<Effect>);
    fn answer_launches(&mut self, step: LaunchStep, launches: usize) -> Vec<Effect>;
    fn begin_ui(&mut self, now: Instant, shortcuts: &mut impl Shortcuts) -> (UiStep, Vec<Effect>);
    fn main_window_shown(&mut self, step: MainStep, outcome: MainOutcome, now: Instant)
        -> (SettingsStep, Vec<Effect>);
    fn settings_window_shown(&mut self, step: SettingsStep, outcome: SettingsOutcome) -> Vec<Effect>;
    fn open_settings(&mut self) -> Vec<Effect>;
    fn exit(&mut self) -> Vec<Effect>;
}
struct LogicInputs { tray: Vec<TrayAction>, close_requested: bool, root_minimized: bool }
trait Shortcuts { fn take(&mut self, shortcut: Shortcut) -> bool; } // Quit, Close, Settings
enum Effect { Window(WindowRequest), AnswerLaunches { accepted }, UpdateOverlay { root_visible },
              PublishSettings, Timer(TimerRequest), CheckForUpdates, OpenDownload(String),
              RepaintAfter(Duration), ShutdownEngine, DropTray, FinishPreferences }
```

A logic pass is two steps because launch requests are taken from their channel
only after its tray, Quit and close effects are performed: a request that expired
meanwhile is dropped unanswered, and one that arrived meanwhile is answered this
pass. A UI pass is three steps because the windows render inside it and effects
must land between them. `begin_ui` returns `UiStep::Main` while the root is visible
and `UiStep::Settings` while it is hidden. Each step consumes the token the
previous one returned, so the steps cannot run out of order, and the adapter fails
debug builds when an effect reaches a pass that cannot perform it.

Every pass first installs the theme, syncs the engine's window visibility and polls
`Preferences`. A logic pass then reads the snapshot, follows timer starts and
refreshes the tray before asking the controller; it takes the unexpired launch
requests between its two steps. A UI pass runs `begin_ui` (the notice's expiry and
Cmd/Ctrl+,) before it reads the snapshot, paints the background and registers the
overlay, then renders the windows.

Ordering rules, each covered by a controller test (launch timing by `ui` adapter tests):

- Logic pass: tray actions, then Cmd/Ctrl+Q, then the native close and Cmd/Ctrl+W,
  then launch requests, taken once those are performed, then the overlay. A launch
  in the pass that quits is refused; an accepted one is shown and focused before
  its reply. The overlay updates last, with the visibility this pass decided.
- Shortcuts are consumed only while they can act: Quit and Close only while the
  root is visible (hidden input retains the last UI pass's keys), Close not when a
  new native close already counts, and a retained native close counts once.
  Settings is read on every UI pass.
- Closing hides the root (and Settings) with a tray, quits without one, and
  finishes the quit once quitting. Settings from the tray restores a hidden or minimized root
  without focus.
- UI pass: the main window's Pause, Resume, Extend or Cancel goes after its
  settings are published and before the Settings window; the Settings window's
  update check, download and focus come before the frame's one publish; Start goes
  after it. An accepted start from either window or tray clears the notice. A notice requests a repaint at expiry.
- Exit: `ShutdownEngine`, `DropTray`, then `FinishPreferences`.

On Linux, hiding closes the windows. winit cannot hide a Wayland window, and eframe
keeps drawing a hidden X11 one. The runner in `linux_window.rs` lets eframe close
the windows when the root is still hidden at the end of a logic pass, then returns
their memory to the system. It keeps the app and event loop alive, so repaint
requests still drive the timer, tray, overlay and settings saves. Opening Nightcap
again creates a new window with the last size, place and maximized state, and
redirects wakeups to its egui context. Only quitting the app shuts down the engine.

SIGTERM, SIGINT and SIGHUP on Linux and macOS first shut the engine down, which
restores levels without the UI, then quit the app as the tray does. If the UI has
not finished within 2 s, or a second signal arrives, the process ends as the signal
would have ended it.

## Overlay (`ui/overlay/`)

`Overlay` is the only overlay type `NightcapApp` sees. It calls `update` on every logic
pass, which returns `Some(available)` only when the engine has not heard it yet, and
`register` on every root UI pass. `App::clear_color` must return `[0.0; 4]`, and except
on Linux, whose overlays are native, the root viewport must be transparent. Each platform implements the seam:

```rust
pub(crate) trait OverlaySurface {
    fn cadence(&self) -> Cadence;                                  // retry timings
    fn follow(&mut self, ctx: &egui::Context, root: &eframe::Frame) -> bool { false } // true: a new root window
    fn attached(&self) -> bool { true }                            // false: nothing to try
    fn apply(&mut self, alpha: f32) -> anyhow::Result<bool>;       // Ok(false): cannot dim now
    fn cannot_dim_ends_failure(&self) -> bool { true }             // false: Ok(false) still failing
    fn register(&mut self, ctx: &egui::Context) {}                 // every root UI pass
}
```

The driver normalizes the alpha and always applies the current pass's value, so an
overlay that returns resumes at the alpha the fade has reached. A failed `apply` backs
off from `retry_first`, doubling to `retry_cap`, counted from when the attempt failed:
Linux waits out 2 s up to 60 s, while the Windows
popup tries again on every pass and wakes a paused, hidden app every 2 s. The driver
logs only the first failure of a failing run. The run ends when `follow` reports a new
root (Linux switching display servers) or an attempt works,
even one that cannot dim, except on Windows, where a failed popup that hides still
counts as failing until it shows again. Scheduled retries wake the app only while the
overlay dims or the root window is visible. The driver never polls: on Linux a change in
availability repaints at once, whatever the root's visibility. The viewport always dims,
so it never retries.

On Linux, `LinuxSurface` delegates to the adapter for the root window's display
server, read from its raw window handle: Xlib or XCB selects `x11`, Wayland selects
`wayland`, and anything else (or no handle) leaves the overlay detached. A different
display server counts as a new root window. Both adapters open their own connection and
hand it to a `Session` thread. Opening it is the only time the UI waits on the display
server; after that `apply` stores the target, wakes the thread and returns the
availability it last reported.

The X11 thread hears about compositors (XFixes) and monitors (RandR) from the server.
It wakes by itself only while the overlay shows, every 250 ms, to go back above windows
opened since. The overlay covers the monitor under the middle of the main window, or
under the place it last was while it is closed to the tray.

The Wayland adapter differs from X11 in what it covers:

- A mapped surface can overlap several outputs. The overlay covers all outputs
  consistently, including while the root is hidden. It binds each `wl_output` as the registry announces it and drops the
  output's layer when the global goes away; a hot-plugged output is covered on the
  next pass. A layer the compositor closes stays closed until the overlay next hides.
- Each output gets a `zwlr_layer_surface_v1` on the `overlay` layer (above fullscreen
  windows on Hyprland), anchored to all edges, exclusive zone -1, no keyboard
  interactivity and an empty input region set before the first commit. A one-pixel
  premultiplied black buffer, from `wp_single_pixel_buffer_manager_v1` (32-bit alpha)
  or a `wl_shm` ARGB8888 pixel (8-bit alpha), is stretched over the output with
  `wp_viewport`. Alpha 0 destroys the layers; the next nonzero alpha opens new ones.
  The namespace is `nightcap-overlay`.
- Pending layers count as available until configured. A zero axis reuses its last
  usable size. A layer with no usable size drops out until configured again.
  A pending hide resets closed layers even if the next fade has already started.
- A compositor without layer shell, viewporter, or a pixel source makes the adapter
  detached for the rest of the run, logged once at info level. A failed connection or
  a thread stopped by a protocol error is an `Err`: the session is dropped and
  reopened on the driver's backoff (2 s to 60 s), as on X11.
- Dropping the session tells the thread to destroy its layers, flush and exit, and
  joins it. If the process dies instead, the compositor removes the layers when the
  socket closes.

`cfg(target_os)` is confined to the adapters and the `PlatformSurface` selection, and
the driver is unit tested with a fake surface on every OS.

## Platform traits (`platform/mod.rs`)

```rust
pub trait Brightness: Send { fn get(&mut self) -> Result<f32>; fn set(&mut self, level: f32) -> Result<()>; fn restore(&mut self, level: f32) -> Result<()>; }
pub trait Volume: Send { fn get(&mut self) -> Result<f32>; fn set(&mut self, level: f32) -> Result<()>; fn restore(&mut self, level: f32) -> Result<()>; }
pub trait Power: Send { fn perform(&mut self, action: EndAction) -> Result<()>; }
```
Levels are `0.0..=1.0`. `Result` is `anyhow::Result`. Native OS APIs are preferred;
well-known OS command-line tools are an acceptable fallback (e.g. `pmset sleepnow`,
`wpctl`/`pactl`/`amixer`, `/sys/class/backlight`, `ddcutil`). Tools run with a deadline
(`platform/process.rs`), so one that hangs cannot stall the engine. A Linux end action
is exactly one request, never retried another way, since a failed one may still have
been accepted: logind's Manager method through `busctl` on systemd hosts, elogind's
`loginctl` otherwise. Without that client the end action fails and levels are restored.

Every OS implements `Brightness` through `DisplayGroup`. Its adapters implement
`DisplayDriver`: they capture each display's level and native range, and write the
native values for a pass. The group owns proportional fading, skips unchanged values,
keeps healthy displays fading when another fails (`Partial`), and lets a retried restore
write only the displays that have not returned. The first restore always writes. A display whose fade write failed sits out the
rest of that fade; one whose restore failed is tried again by the next fade. A display already at its minimum is left out
of a fade, and a fade with every display at its minimum falls back to the overlay.
Each `DisplayWrite` says whether it is part of a restore, so a driver may check a
restore more carefully than a fade step.

Linux's `LinuxDisplays` driver puts backlights and external DDC/CI displays in one
group, so a laptop panel and an external monitor fade together. Without DDC/CI
displays at launch it reads and writes only the backlights, as before. DDC/CI goes
through `ddcutil` (`platform/ddcutil.rs`) on each display's I2C bus. The engine
writes on its own thread once per fade step, and DDC/CI is slow (measured per read:
one monitor 44–450 ms, usually about 45 ms; another 113–277 ms, failing about one
read in six within a few milliseconds), so:

- The group's unchanged-value skip means a display is written only when its integer
  VCP value changes: once per value a fade passes, plus its first step and the
  restore, however long the fade. This also bounds wear on monitors that store
  brightness in non-volatile memory on every write.
- Every DDC/CI display is read and written on its own scoped thread, so a pass
  takes as long as the slowest display.
- A failed VCP command is tried again after 100 ms, up to five tries, while the first try
  is under a second old. Each brightness command has a 2 s deadline. Before a write
  the driver compares the DRM connector’s EDID with the capture. For monitors
  identified by serial, one shared `ddcutil detect` runs before the parallel
  writes, outside the retry window. This can add up to 10 s to a pass. To bound
  that delay, the driver scans once. If a scan fails or loses a monitor’s serial,
  that monitor sits out the rest of the fade. Restoration checks identity again
  and uses the engine’s normal retry schedule.
- There is no other rate limit: a held-back value would need a later write, and the
  engine stops calling once a fade holds at its target.
- Fade steps skip ddcutil's read-back (`--noverify`); a restore reads the display
  back and accepts it within one percent, since some monitors round.
- Each capture runs `ddcutil detect` again, so monitors connected or moved since
  launch join the next fade. Detection sometimes reports a monitor that dropped a
  request as invalid. Those displays are tried if identifiable. Built-in panels
  (eDP, LVDS, DSI) are left to the backlight.

The Linux volume backend captures the PipeWire node or PulseAudio sink name
before fading. PulseAudio and ALSA keep channel values, apply a common scale
to the engine’s average level and restore native steps where available.

## Tray

`tray-icon` on macOS and Windows. On Linux use `ksni` (StatusNotifierItem over D-Bus)
so no GTK is required. Menu matches the mockup: "Start Timer" header, 15/30/45 Minutes,
1 Hour, 90 Minutes; while running also Pause/Resume, +15 Minutes, Cancel; then
Download Nightcap X.Y.Z (only while a newer release is known and update checks are on),
Open Nightcap, Settings…, Quit Nightcap. Timer items send a `TimerRequest` through
`TimerControls` and then wake the UI; the menu enables and labels items from the last
snapshot for display only, the Pause/Resume item sends whichever its label shows, and
the engine ignores a request the state no longer allows. Disabled items do nothing.
On Linux ksni keeps an item's D-Bus ID while the menu's length stays the same. Each
time ksni rebuilds the menu, `Tray::menu` compares what every item would do against
the menu it last returned (the one ksni holds); if any item would do something else
(Pause becoming Resume, a different release offered, an item turning off) it adds or
leaves out a trailing hidden item so the length differs and ksni expires every ID. A
host still showing the old menu then cannot run the new action. Deciding at rebuild
time, not when the display changes, matters because a menu-open refresh can change the
display between a UI update and ksni's rebuild. Download opens the release asset with
`webbrowser`, which works while every window is hidden. Title shows remaining time (macOS menu bar)
when `show_time_in_menu_bar` is on. Only macOS exposes that preference.
The running status names the selected power action. After dispatch, the tray
says “Timer finished” and the main window says “Finishing…” because the
editable preference may already have changed. Closing the main window hides it; the app keeps
running in the tray. On Windows the menu opens on right-click and a left-click opens
the main window.

## Testing

`testing.rs` is the one test kit every test shares. It is compiled for the library's
unit tests (`cfg(test)`) and behind the `testing` feature, which the crate's
dev-dependency on itself enables for integration tests. The shipped release builds
(`cargo build --release --locked`) never include it, though `--all-features` would.

- `FakeClock`: moves only when a test calls `advance` (timer and wall time together),
  `fast_forward` (timer time, with one 250 ms wall step so no wake is detected),
  `jump_wall` or `rewind_wall`. It counts its reads, so a test can wait for the
  engine worker to tick on its own.
- `MockBrightness`, `MockVolume`, `MockPower`: in-memory controls whose clones share
  state, with failure switches; `MockPower` records end actions and never performs
  them. `mock_backends` builds fresh `Backends` over the same mocks. `QuirkyDisplay`
  adds real panels' quirks: coarse steps, rejected fade writes, `AtMinimum` at zero
  and a single misread.
- `RestoreHardware` captures native levels and writes them back on drop, trying a
  given number of times.
- `lifecycle_scenario(make_backends, &checks)` drives an engine worker through fade,
  pause, extend, resume, cancel, end actions with wake, restore-off, and quit.
  `PlatformChecks::plan` selects the timing, end actions and cleanup policy.
  Before any fade, Linux requires matching devices across the guard, observer
  and engine. It checks raw levels on the selected audio backend and refuses
  amplified channels. Windows requires an initial reading above minimum but
  accepts a panel that reaches zero while fading.
  Each platform checks its checkpoints through a `Probe`, reading once or
  waiting up to five seconds for the observed level to settle.
  `mock_lifecycle_scenario` caps the worker's timed waits at 10 ms so it sees
  fake clock advances promptly. Idle workers still block until a command arrives.
  Mock level checks retry without sleeping. Hardware runs retain their real waits.
  `mock_traffic` runs the mock scenario and reports the observer's readings
  and each control's writes.
- `tests/{linux,macos,windows}_runtime.rs` each implement `PlatformChecks` with the
  plan and assertions that platform's runtime test has always made. Their
  mock-backed tests run on every OS and pin the readings and writes to those the
  old test made on the same mocks; native discovery and the `#[ignore]`d hardware
  test are gated to their own OS. Kit unit tests run every step any platform runs,
  on mocks on every OS, with strict mock checks: the engine follows its fade plan
  and holds still while paused, each control reads back the level last requested to
  the nearest of its steps, and readings repeat exactly. They cover native and
  overlay modes, a native write failing mid-fade and from the restore-off fade on,
  a coarse backlight and a whole-percent volume.
