# Linux verification

## Omarchy 4.6.2 — 2026-12-22

The Rust app was exercised under Hyprland with two 3840×2160 displays at
scale 2. Power requests were disabled and no physical volume or brightness
levels were written.

- On a private PipeWire server with two virtual sinks, switching the default
  mid-fade left the first sink at 45% and raised the second from 19% to 72%
  on restore. After the fix, both `wpctl` and the `pactl` fallback continued
  fading the first sink to 30%, restored it to 72% and left the second at 19%.
  The next capture read 19%. With the second sink still selected, removing
  and recreating the first under a new ID also restored the first to 72%
  on both paths. The opt-in lifecycle test passed on the private server
  with display tools excluded. Physical unplugging and server restarts
  were not tested. A PipeWire device could still change between the separate
  inspect and write commands.
- Native discovery failed intermittently. One monitor timed out and the
  other sometimes failed preliminary DDC checks. On the latter, 12 consecutive
  direct reads with longer sleeps returned 40/100. Retries now alternate
  normal and direct calls within the existing deadline. Writes and restore
  verification start with the mode that read the original level. A simulated
  monitor that only answered direct calls passed capture, fade and restore.
  A monitor that never answers still sits out the fade.
- The native Wayland overlay test passed on Hyprland. The compositor reported
  a mapped, blank Settings window at startup. After the fix it mapped only
  Nightcap. Both monitors reported DPMS off during the session and requests
  needing a new frame (including tray Quit and a second launch) stalled.
  This was fixed on 2026-12-23; see the performance pass below.
- In a separate headless Sway session with active frames, a second launch,
  tray Start, Pause, Extend, Resume, Cancel, Settings and Quit all worked.
  Closing and reopening Settings removed and recreated its window. A virtual
  pointer toggled dimming on in Settings. The settings file reflected the
  edit while the pointer stayed in Settings.
  The earlier Ubuntu X11 finding below was not retested on X11.
- Closing the main window on Sway originally left a solid dark window in
  the compositor tree. After the fix, both native Close and Ctrl+W removed
  the window. Reopening from the tray or a second launch reused the running
  process. With the window closed, the tray could start, pause, extend and
  resume a timer, and Nightcap saved the duration. Closing with Settings
  open removed both windows. Tray Quit exited cleanly. In a separate D-Bus
  session without a tray host, Close exited the app.

## Performance pass — 2026-12-23

Both release builds of 0.3.1 ran in a private headless Sway session on an Intel
i5-10500T with Ubuntu 26.04. There was no GPU access, so **Mesa's software renderer drew
both**, and its threads and memory count too. Expect different numbers on a real GPU.
`blood/bench/app.py` took the measurements on Wayland.

| | Before | After |
|---|---|---|
| Program size as built | 34.5 MB | 10.3 MB |
| Start to first window, median of 6 | 129 ms | 76 ms |
| Processor time per second: shown, idle | 5.2 ms | 0.05 ms |
| Processor time per second: shown, timer running | 64 ms | 12 ms |
| Processor time per second: hidden, timer running | 7.2 ms | 0.2 ms |
| Processor time per second: hidden, idle | 0.02 ms | 0.02 ms |
| Memory, window shown, idle (PSS) | 108 MiB | 79 MiB |
| Memory only this app uses, hidden (private dirty) | 58 MiB | 36 MiB |
| Threads, hidden | 64 | 36 |

Behaviour was checked on both Wayland and Xwayland under Sway. The earlier build failed
the first two on Wayland.

- With the output powered off, and with the window on another workspace, the countdown,
  tray Pause and tray Resume kept working. Vsync had blocked the UI thread there.
- Settings closed from its title bar, and a second launch showed the running copy.
- Closing to the tray, reopening ten times and opening Settings while hidden all worked.
  Memory levelled off by the third reopening instead of growing each time.
- SIGTERM or SIGINT during a volume fade restored the original level and exited with
  status 0 within 100 ms, with the window open or closed to the tray. The earlier build
  left the volume where the fade had reached. Both builds restored it when Sway exited.
  A stand-in `amixer` recorded the levels.
- On Xvfb without the Composite extension, where OpenGL offers only opaque windows, the
  app started.
- The native overlay tests passed: Wayland on Sway, and X11 on Xvfb without a compositor
  and with a stand-in client owning the compositor selection.

Sway centers a floating window each time it opens, so the restored place could not be
seen there. It is covered by a unit test only. A real GPU, a full desktop and
physical audio and display devices were not tested. The macOS and Windows changes were
only checked with Clippy from Linux.

## Ubuntu verification run — 2026-10-19

Nightcap builds and its engine and tray commands work on this host. Desktop
verification remains incomplete. The initial native X11 run reproduced blocked
pointer input under the overlay and delayed Settings propagation. The overlay
update below addresses the click-through issue. The Settings issue remains open.

## Environment

- Ubuntu 26.04.1 LTS, x86_64, kernel 7.0.0-38-generic; Rust 1.99.1.
- The agent account has no access to the logged-in user's graphical session or
  GPU devices. Native GUI tests used a separate Xvfb display, Openbox 3.6.1,
  xcompmgr, and Mesa llvmpipe software Vulkan rendering. These checks exercised
  the compiled egui app, not the HTML design mockup.
- No `/sys/class/backlight` devices were present. Hardware brightness could not
  be tested; dimming used the overlay fallback.
- PipeWire 1.6.2 exposed only **Dummy Output** to this account. Volume API writes
  and read-back were tested, but no physical audio device or audible output was
  tested. The initial level was 1.00 and was restored to 1.00 after testing.
- logind's `CanHibernate` returned `s "na"`; Hibernate was unavailable.
- The account's session bus had no StatusNotifier host. Tray protocol tests used
  a temporary Gio D-Bus StatusNotifierWatcher advertising a registered host.
  This tests Nightcap's native service/menu dispatch, not a visible GNOME/KDE tray.

Rust was installed for the agent account. X11 tools and extra library packages
were downloaded from Ubuntu and extracted locally without privileged package
installation. `XDG_CONFIG_HOME` isolated test preferences from existing settings.
Every completion used `NIGHTCAP_DRY_RUN=1` or recorded `DryRunPower`; no actual
suspend, hibernation, or shutdown was requested.

## Executed checks

```sh
cargo test --locked --all-targets
cargo test --locked --test linux_runtime -- --ignored --nocapture --test-threads=1
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
```

- Default suite: **81 passed, zero failed**, one native test intentionally ignored.
  Other platforms' native tests are compiled out on Linux.
- Opt-in Linux suite: **one passed**. `tests/linux_runtime.rs` adds read-only native
  discovery and transfer to a worker thread, plus an ignored test that changes
  available native levels with an independent restoration guard.
- The opt-in test verified volume falling from 1.00 to 0.75, logical overlay
  opacity 0.225, pause, extension, resume, cancellation, dry-run Sleep/Shutdown
  dispatch, synthetic wake, restoration disabled, and engine shutdown.
  Restoration read back 1.00. Hibernate completion was skipped as unavailable.
  This test drives the engine directly with a controlled clock; separate GUI/tray
  checks exercise its background worker and accelerated real clock.
- Formatting and Clippy passed. Initial Clippy failed on Linux tray icon packing
  (`chunks_exact_to_as_chunks`); using `as_chunks::<4>().0.iter()` fixed the lint
  without changing pixel order.
- The optimized build passed. The executable, README and both licenses were
  packaged using the release workflow's tarball layout, extracted, and the
  extracted executable launched successfully. Its directly linked libraries
  resolved. Local package: `target/linux-qa/Nightcap-Linux-x86_64.tar.gz`.

## Review follow-up

Claude's review identified three issues in the initial opt-in test. The restore
guard now captures its own backend once; assertion reads use a separate observer
so partial or zero readings cannot replace the guard's per-device baselines.
A deterministic regression checks cleanup after both partial and zero fades.
Temporarily restoring the old recapture behavior made that regression fail with
the second display left at 0.15 instead of its original 0.2.

Brightness assertions now allow half a native step, derived from sysfs
`max_brightness`, in addition to percentage rounding. ALSA assertions allow a 5%
mapped-mixer tolerance; PipeWire/PulseAudio retain 1.5%. A fixture with 15 native
brightness steps verifies that a 50% request reading back as 8/15 is accepted
while a 75% reading is rejected.

Before creating the restore guard or writing levels, the test checks raw
PipeWire/PulseAudio volume and refuses amplification above 100%, invalid levels,
or missing raw readings. This avoids restoring an amplified output to the
backend's clamped 100%. Regression checks cover amplification in either channel,
negative/non-finite values, and empty readings. Linux CI still runs only in the
release workflow; a Linux pull-request job is outside this change.

## Native desktop checks

- With dimming disabled, the main window accepted duration selection, Start,
  Pause, Resume and Cancel. The paused view displayed Resume; Cancel returned to
  Idle and restored volume. Settings opened in a separate native window and its
  dimming toggle changed visually.
- Without a StatusNotifier host, startup reported that closing the window would
  quit. Closing the main window exited the packaged app without leaving a hidden
  background process.
- With the test StatusNotifier host, native D-Bus menu commands exercised Start,
  Pause, an unchanged paused countdown, +15 Minutes, Resume and Cancel. Closing
  the main window hid it. A new 15-minute timer completed while hidden at
  `NIGHTCAP_SPEED=60`, logging a dry-run Sleep. Open Nightcap restored the window;
  Settings and Quit commands worked. Volume was restored after Quit.
- The extracted optimized executable reproduced the overlay failure below.
  Tray Cancel cleared the overlay, restored volume and allowed graceful quit.

## Overlay input regression and fix

With default dimming enabled, start a 15-minute timer using:

```sh
NIGHTCAP_DRY_RUN=1 NIGHTCAP_SPEED=60 target/release/nightcap
```

Once the fullscreen overlay appears, pointer Pause/Resume and Cancel clicks do
not reach the main window. This reproduced in the debug executable and extracted
optimized package. In the package check, pausing through the native tray and
clicking the main window's Resume left the tray state Paused.

Native XShape inspection found zero input rectangles on the overlay client but
one on its Openbox parent. This supports the explanation that the window manager's
parent intercepts input despite the client's mouse-passthrough setting. Keyboard
Ctrl+Q and D-Bus tray commands still worked and restored levels.

The old overlay also depended on WGPU surface transparency, which was unavailable
in that software-rendered session.

The Linux fallback now uses an unmanaged 32-bit X11 window. Nightcap verifies an
empty X Shape input region before mapping it and requires an active compositor to
blend its alpha. The overlay does not use the WGPU surface. On native Wayland it
uses wlr-layer-shell surfaces over every output instead (see below). Without those
capabilities, including on GNOME Wayland, Nightcap keeps the overlay hidden and
shows that screen dimming is unavailable in the main window and Settings when
hardware brightness cannot be used.

- On Xvfb with Openbox and xcompmgr, synthesized clicks reached both application
  windows beneath the overlay. The overlay was a direct child of the X root,
  had an empty input region, and contained the requested nonzero alpha.
- In the running Nightcap app on the same X11 session, a pointer click on Cancel
  cleared the visible overlay. During a new fade, exiting xcompmgr hid the
  overlay, and restarting xcompmgr brought it back.
- The X11 regression also checks that the overlay sits above both click targets
  and remaps after a simulated gap with no active monitors.
- With Openbox and no compositor, the overlay stayed unmapped and both windows
  received clicks.
- In a headless GNOME Shell 50.1 Wayland session, the timer started and canceled
  through the isolated tray host. The Wayland protocol trace showed no overlay
  window. The main-window test covers the unavailable-dimming message.
- KDE and GNOME X11 were unavailable on this host. The X11 and Wayland sessions
  used software rendering, so physical GPU rendering remains unverified.

On an isolated test X11 display, run the native regression with the environment
variable set to `1` for a composited display or `0` for one without a compositor.

```sh
NIGHTCAP_X11_TEST_COMPOSITED=1 cargo test --lib native_overlay_checks_input_alpha_and_cleanup -- --ignored
```

### Wayland layer-shell overlay

On Hyprland (Wayland) with two 3840×2160 monitors at scale 2 and no backlight:

- The main window said the screen would be dimmed with an overlay instead of
  reporting dimming unavailable.
- During a fade started from the tray, `hyprctl layers` showed one
  `nightcap-overlay` layer on the overlay level of each monitor, covering its whole
  logical area (1920×1080 at 0,0 and at 1920,0), and the screen visibly dimmed.
- Cancel removed both layers. Quitting from the tray mid-fade removed them, and so
  did `SIGKILL` mid-fade, since the compositor drops a dead client's surfaces.
- Both the main and Settings windows reported the `Nightcap` app_id.

Click-through was not checked by synthesizing input; the empty input region is set
before the layer's first commit. Fullscreen windows, output hot-plug, KDE and Sway
were not exercised. Inside a Wayland session with layer shell, this regression
briefly shows a faint overlay on every output, checks it hides at zero and after
teardown, and on Hyprland checks each layer's level and geometry with `hyprctl`:

```sh
cargo test --lib native_overlay_covers_outputs_hides_and_cleans_up -- --ignored
```

## Unresolved findings

### Settings changes wait for a main-window event

While Idle, open Settings and toggle dimming from off to on. The toggle changed
visually, but `settings.json` still contained `dim.enabled: false` after more than
five seconds, and the main window still showed Off. Moving the pointer into the
main window caused the change to propagate and save with `dim.enabled: true`.

Reliable immediate propagation and persistence of independent Settings changes
while the main window receives no events were therefore not verified.

## Remaining coverage

Actual power actions, OS wake delivery, physical backlight/audio devices,
disconnect/reconnect, output switching, multiple monitors, hardware rendering,
Wayland compositors other than Hyprland, native GNOME/KDE tray interaction and native light appearance still need
desktop/hardware testing. Screenshots in this run used dark appearance. This run kept the
default sink fixed. See the Omarchy follow-up above for output switching.

Logs and screenshots are under `target/linux-qa/` (ignored by Git).

To repeat the opt-in native test, close other Nightcap instances, keep displays
and the selected audio output stable, and run the ignored-test command above
alone. It changes real brightness/volume when available and attempts to restore
captured levels even when an assertion fails. Power is always dry-run.
