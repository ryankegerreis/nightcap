# Nightcap architecture

Nightcap is a single Rust binary (eframe/egui 0.36). The design source of truth is
`docs/design/mockup.html` (open it, read its CSS/JS) plus `docs/design/*.png`.
Follow the system light/dark appearance, as the mockup does.
Windows selects eframe's OpenGL renderer for transparent and hidden viewports.

## Modules (one owner per file during parallel work)

```
src/
  main.rs            app entry: builds NativeOptions, wires engine + tray + UI
  instance.rs        one Nightcap per session on Windows, and per user on Linux (a lock
                     and socket in $XDG_RUNTIME_DIR): a later launch shows the running
                     copy's window and exits
  settings.rs        Settings struct (serde), load/save JSON in the OS config dir
  fade.rs            pure fade math: level at time t for a fade plan (unit tested), and
                     FadeTrack, one level's original, starting and last-applied levels
  dimming.rs         screen dimming: picks native brightness or the overlay, carries the fade
  volume.rs          volume fade: captures the output's original level, fades and restores it
  restore.rs         restore retry: when a failed restore is tried again or given up
  engine.rs          timer engine thread: state machine, drives fades, fires the end action
  platform/
    mod.rs           traits Brightness, Volume, Power + `fn backends() -> Backends`
    display_group.rs one brightness fade across the captured displays: per-display
                     values, partial failure and restore retries, for every OS
    macos.rs         macOS impls
    windows.rs       Windows impls
    linux.rs         Linux impls
    process.rs       bounded execution of external OS tools (enforced via clippy.toml)
    fallback.rs      no-op / unsupported impls used when a backend is unavailable
  testing.rs         shared test kit, built only for tests (see Testing below)
  tray.rs            system tray / menu bar icon + menu
  updates.rs         update notice: a background thread runs the system curl against
                     GitHub's /releases/latest redirect 10 s after launch, then daily
                     (hourly retry after a failure; wall-clock deadlines survive sleep).
                     UpdateStatus: checking, available release, checked, failed (manual)
  ui/
    mod.rs           NightcapApp: eframe::App, routes between main window and settings
    window_lifecycle.rs  when the windows open, hide and close, and when the app quits
    theme.rs         colors, fonts, spacing tokens taken from the mockup (light + dark)
    widgets.rs       custom widgets: progress ring, segmented control, toggle switch,
                     grouped list rows, stepper/select rows, round Start/Cancel buttons
    main_window.rs   the main timer window
    settings_window.rs  Settings window (separate viewport, opened by gear icon / Cmd+,).
                     On macOS it opens leaving a strip of the main window showing when the
                     screen has room: drawing a newly covered window can stall the UI
                     thread for about a second in Metal
    overlay.rs       fallback dimming overlay: fullscreen, borderless, transparent,
                     always-on-top, mouse-passthrough black viewport with variable alpha.
                     Windows uses a native black layered popup instead, with the alpha
                     as its window opacity, covering the root window's monitor
    x11_overlay.rs   native Linux overlay on composited X11 with a verified empty
                     input region, independent of egui's renderer
```

## Core types (in `settings.rs` / `engine.rs`)

- `Settings { dim: FadeSettings, volume: FadeSettings, end_action: EndAction,
  restore_on_cancel_or_wake: bool, show_time_in_menu_bar: bool, last_duration_min: u32,
  check_for_updates: bool }` (missing fields load their defaults; update checks default on)
- `FadeSettings { enabled: bool, start_before_min: u32, over_min: u32, target_percent: u8 }`
  Defaults: dim = enabled, 20 min before, over 15 min, to 10 %; volume = enabled,
  15 min before, over 10 min, to 20 %.
- `EndAction { Sleep, Hibernate, Shutdown }` (default Sleep).
- Fades start at `end - start_before` and run for `min(over, start_before)`, then hold at
  target until the end. If the timer is shorter than `start_before`, the fade starts
  immediately and its length is scaled to fit. Interpolation is linear in perceived
  level from the level captured when the fade begins down to the target.

## Engine

`Engine` runs on its own thread so fades and the end action happen even when the
window is hidden and egui is not repainting. It owns the power backend and hands
brightness to `ScreenDimming` and volume to `VolumeFade`. The engine keeps the timer
state, orders cancel, wake and restore, honors the restore setting, and publishes the
snapshot from each module's status.

- Commands (via `std::sync::mpsc`): `Start { duration }`, `Pause`, `Resume`, `Cancel`,
  `AddMinutes(u32)`, `UpdateSettings(Settings)`, `OverlayAvailable(bool)`, `SystemWoke`,
  `Shutdown`.
- Shared snapshot (`Arc<Mutex<Snapshot>>`): `state: Idle | Running | Paused | Finishing`,
  `total`, `remaining`, `ends_at` (wall clock, for "10:20 PM"), current brightness /
  volume percent applied, `dimming: DimStatus` (the dimming method, level and overlay
  alpha), backend capability flags (`volume_supported`, `hibernate_supported`), last error string.
  Hibernate availability is checked once at startup and includes permission to request it.
- Ticks about every 250 ms. Uses `Instant` for remaining time; captures original
  brightness/volume when a fade begins and restores them on Cancel (if the restore
  setting is on), and after the end action when the machine wakes (detect a wall-clock
  gap over 5 s while Finishing (30 s while Running/Paused), plus native macOS workspace wake notifications).
- `dimming.rs` owns screen dimming. It prefers native brightness and otherwise drives
  `overlay_alpha` (max alpha 0.9 at target 0 %, mapped linearly). The UI thread owns the
  overlay's window and reports whether it can draw with `OverlayAvailable`. With neither
  method working, `DimMethod::Unavailable` tells the UI to say so; the alpha keeps following
  the fade, so an overlay that returns resumes at the level the fade has reached.
  The Linux UI requires a composited X11 display with RandR and X Shape support
  before mapping its unmanaged ARGB window. The root monitor is selected with
  RandR. Native Wayland reports overlay dimming as unavailable.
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
- Calls a `repaint: Box<dyn Fn() + Send>` hook after each snapshot change so the UI and
  tray refresh. The hook and tray actions go through `ui::RootWaker`. On Windows, a
  redraw requested as the tray menu's modal loop starts can be lost, after which egui
  ignores further requests; the waker then also posts a native paint to the root.

## Platform traits (`platform/mod.rs`)

```rust
pub trait Brightness: Send { fn get(&mut self) -> Result<f32>; fn set(&mut self, level: f32) -> Result<()>; fn restore(&mut self, level: f32) -> Result<()>; }
pub trait Volume: Send { fn get(&mut self) -> Result<f32>; fn set(&mut self, level: f32) -> Result<()>; }
pub trait Power: Send { fn perform(&mut self, action: EndAction) -> Result<()>; }
```
Levels are `0.0..=1.0`. `Result` is `anyhow::Result`. Native OS APIs are preferred;
well-known OS command-line tools are an acceptable fallback (e.g. `pmset sleepnow`,
`wpctl`/`pactl`/`amixer`, `/sys/class/backlight`). Tools run with a deadline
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

## Tray

`tray-icon` on macOS and Windows. On Linux use `ksni` (StatusNotifierItem over D-Bus)
so no GTK is required. Menu matches the mockup: "Start Timer" header, 15/30/45 Minutes,
1 Hour, 90 Minutes; while running also Pause/Resume, +15 Minutes, Cancel; then
Download Nightcap X.Y.Z (only while a newer release is known and update checks are on),
Open Nightcap, Settings…, Quit Nightcap. Download opens the release asset with
`webbrowser`, which works while every window is hidden. Title shows remaining time (macOS menu bar)
when `show_time_in_menu_bar` is on. Closing the main window hides it; the app keeps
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
  Where the platforms' old tests drove the hardware differently, the platform's
  `PlatformChecks::plan` chooses: whether to wait for a paused tick, the clock steps
  the resumed timer runs before cancel, the end actions, whether a restore-off
  timer also completes and wakes, how the guard writes the originals back mid-run,
  how often it retries on drop, and how long to wait for the worker (15 s on
  Windows, as its old test waited; 60 s on Linux and macOS, whose old tests ticked
  the engine themselves with no limit). The scenario waits for each engine state and
  asserts only what every platform's test asserted (the overlay clears on each
  return to idle, the worker stops on quit). At each `Checkpoint`, at each `Hold`,
  after each `Restoration`, after each restore-off cancel or wake, at discovery and
  on quit it calls the platform's checks, which make every other assertion on the
  engine's state and recorded end actions, and read native levels through a
  `Probe` exactly as that platform's test always did: once (`read`), polling for up
  to five seconds until a comparison passes (`settle`), or not at all. The kit's
  helpers hold only comparisons that two callers make identically: `Levels::within`
  (Linux and Windows) and `check_overlay` (Windows and the mock checks).
  `mock_traffic` runs the scenario on mocks and reports the observer's readings and
  each control's writes.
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
