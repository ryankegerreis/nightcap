# Nightcap in Blood

A trial rewrite of Nightcap in [Blood](https://github.com/anomalyco/blood), kept beside the
Rust app to compare the two. Blood is an early pre-alpha. This copy is pinned to
v0.0.19 and is built locally. The update checker offers the published Rust app.

## Building on Apple silicon

Use the macOS arm64 Blood 0.0.19 compiler and Xcode with Apple clang 21. Put the
compiler on your PATH. The build script fetches the pinned toolkit and creates
an ad-hoc signed app in this checkout.

```sh
cd blood
./build-macos.sh
blood check app
blood lint core app
blood test core app
clang -Wall -Werror -fobjc-arc -framework AppKit app/tests/mac_wake.m -o .blood/test-wake
.blood/test-wake
clang -Wall -Werror -fobjc-arc -framework AppKit app/tests/mac_desktop.m -o .blood/test-desktop
.blood/test-desktop
```

The desktop test briefly shows its own menu bar item and a 1% dimming overlay.
It dispatches simulated quit events within the test process. It leaves hardware
brightness, volume and system power alone.

For a quick test with isolated preferences, disabled fades and simulated power actions,
run this from the same directory. Start the one-minute timer and use Cancel after
it reaches zero. In dry run there is no actual wake to end the timer.

```sh
profile=$(mktemp -d)
mkdir "$profile/nightcap"
echo '{"dim":{"enabled":false},"volume":{"enabled":false},"check_for_updates":false,"last_duration_min":1}' > "$profile/nightcap/settings.json"
XDG_CONFIG_HOME="$profile" NIGHTCAP_DRY_RUN=1 NIGHTCAP_SPEED=10 RUST_LOG=info \
  ".blood/Nightcap Blood.app/Contents/MacOS/nightcap-blood"
```

Dry run alone still changes brightness and volume. Opening the bundle normally
enables real sleep and shutdown. Shutdown uses System Events and can require
Automation permission. Sleep uses pmset. Neither request is retried.
The timer requests background execution through the first restore after wake
while still allowing idle sleep.
The engine checks for macOS wake notifications each tick, including after
brief sleeps that the wall clock alone cannot distinguish from a slow tick.

On macOS the app reads the main display through the optional DisplayServices framework
and the default output through CoreAudio. It keeps each captured device ID for the fade
and restore. If brightness control fails or the display is already at minimum,
Nightcap dims the timer window's screen with a click-through overlay. To try it
without changing hardware brightness, add `NIGHTCAP_FORCE_OVERLAY=1` to the
test command above and enable Dim screen in the app. Keep Lower volume off.
Hibernate is unavailable on Mac.

The moon in the menu bar lets you start a preset, pause, resume, add time,
cancel, reopen Nightcap, open Settings or quit. Settings can show the time
remaining beside the moon. Closing the main window hides Nightcap and keeps
the timer and fades running. Use Quit Nightcap (⌘Q) to stop and restore.
If the menu bar item cannot be created, closing the main window quits.

The Mac build stores settings in `~/.config/nightcap/settings.json` unless
`XDG_CONFIG_HOME` overrides it. It checks for another Blood copy in the user's
private `TMPDIR`. The Rust app on Mac has separate settings and no shared guard.
Run only one version at a time so a second timer cannot capture faded levels.

## Building on Linux

On Linux the two copies share the settings file and the single-instance guard.
Starting the other shows the window of the one already running.
The Linux audio backend captures the PipeWire node or PulseAudio sink name
at the start of a fade. Changing the default output leaves restoration on the
captured output. External brightness control checks the EDID on the DRM
connector or, when unavailable, the monitor serial reported by `ddcutil`.
Monitors with neither identifier are skipped.

You need the `blood` 0.0.19 compiler, Git, GNU patch, clang 21, libclang,
Rust 1.87 or newer with Cargo on your PATH, and the development files for
Wayland, xkbcommon, XCB, HarfBuzz, FontConfig, FreeType and D-Bus.

```sh
cd blood
./setup.sh                      # prepares the UI packages and builds the Linux renderer
blood check app
blood lint core app
blood test core app
cd app && blood build -o nightcap-blood
./nightcap-blood
```

If you already have a checkout, rerun `./setup.sh` and rebuild the app to pick up
the VRAM fix. Setup builds wgpu-native v29.0.1.1 from a pinned commit with its
locked dependencies and caches the library and headers under `pkg/`. The Linux
executable links this library statically. You can move it without installing
wgpu-native or setting a library path. Rerun setup after either Linux patch changes.

`NIGHTCAP_DRY_RUN=1` and `NIGHTCAP_SPEED` work as in the Rust app. `RUST_LOG` takes only a
level, such as `debug` or `nightcap=debug`, and applies it to the whole app.

## Layout

- `core/src/` owns the timer, fades, preferences, update checks and shared menu.
  `fades.blood` coordinates restore retries. Each fade keeps its own original level.
  `menu.blood` assigns click IDs and invalidates stale clicks on both desktops.
- `core/src/platform/` contains Linux devices, power, D-Bus tray, X11 and Wayland
  overlays, Mac power and the Unix socket code both systems use for later launches.
- `app/src/main.blood` selects a platform at startup and runs the shared session.
  `controller.blood` handles each turn, `desktop.blood` drives the windows and
  `hub.blood` exchanges events with the background tasks.
- `app/src/platform/linux/` owns the tray and overlay tasks and their sockets.
  Losing the tray reveals a hidden timer. Close quits while the tray is unavailable.
  A replacement tray can take over on the same session bus. If the bus disconnects
  or startup finds no tray, restart Nightcap to enable the tray again.
- `app/src/platform/macos/` handles AppKit events on the window thread, including
  when the main window is hidden. The native device, wake and desktop bridges live
  in `app/platform/macos/`.
- `bench/` compares the timer engines and whole applications.
- `pkg/` is Blood's own UI toolkit, fetched by `setup.sh` and ignored by git. Blood 0.0.19
  has no package registry, so UI code can only be used from the same workspace.
  On Linux only, `linux-ui.patch` adds `WindowHost.wait_pair` so the runner can
  wait for both windows. It also folds the window background into the renderer's
  clear, skips pixels outside the ring before calculating angles and uploads only
  populated rows of the glyph atlas at startup.

After a release, copy the new version from `Cargo.toml` to `VERSION` in
`core/src/updates.blood`; `setup.sh` warns when they differ. CI does not build this copy.

## What differs from the Rust app

- Windows is not ported. Mac limitations are listed above.
- The dimming overlay on Wayland also needs `wp_single_pixel_buffer_manager_v1`. Without it
  the overlay is reported as unavailable, where the Rust app falls back to shared memory.
- The display server and D-Bus must be reachable through a socket file; TCP and abstract
  addresses are not supported.
- On Linux, **Open** cannot bring an already visible window to the front, because the toolkit has no
  call for it.
- The Rust app's windows both have the application ID or class `Nightcap`. Here the toolkit
  picks them: on Wayland from each window's title (`nightcap` and `settings`), on X11 from the
  program's file name for both. Window manager rules need changing to match.
- On X11, the overlay follows a hidden window's last known place, noted every 2 seconds while
  the window is shown.
- The selected length does not slide between presets.

## Performance

### Linux idle CPU and graphics memory

With Settings open, the Linux shell waits on both display connections and both
notification pipes. Either window can wake the app. The toolkit then drains each
window's events as usual. This removes the 16 ms idle poll while preserving short
waits for animation, key repeat and cases where a shared wait is unavailable.
Long waits still let Blood park the window thread so its scheduler can stop
sampling CPU limits. The shell checks the clock at least every two seconds.

Setup enables only Vulkan and WGSL in wgpu-native. The Linux toolkit already
requests a Vulkan adapter and supplies WGSL shaders. This avoids loading a
second graphics driver for OpenGL ES when creating the instance.

`linux-wgpu.patch` sets wgpu's `MemoryHints::MemoryUsage`, matching the Rust app.
The default performance policy reserves more GPU memory than the small timer needs.
On a Radeon RX 9070 XT, the memory hint alone reduced median resident VRAM
during a visible Wayland countdown from 225.6 to 45.6 MiB. With the Vulkan-only
build it fell to 33.1 MiB. The exact savings depend on the GPU and driver.
Hiding the window still releases the graphics device.

To check idle performance, run `bench/app.py` with the old and new executables.
Repeat across several minute boundaries because the end clock redraws once a
minute. Check that opening Settings, closing both windows and reopening from the
tray still work promptly. Test both Wayland and X11.

In an isolated Sway session with Xwayland, a tray and no running Nightcap,
run `python bench/settings.py app/nightcap-blood` from `blood/`. Leave both
windows idle. The check counts main-thread timeslices on Wayland and Xwayland,
then verifies the response to tray commands and closing either window. It uses
temporary settings with fades and power actions disabled.

### Countdown rendering

The timer and fades still tick every 250 ms. The ring advances with the displayed second.
State changes, errors, capability changes and new whole percentages can wake the window
sooner. The overlay receives every opacity change directly. Settings stays still during a
countdown unless its own content changes.

On Mesa software rendering, Nightcap defaults to one raster worker per pool for its small
windows. To choose another count, set `LP_NUM_THREADS` before launch. This default stays
local to Nightcap and leaves the environment passed to external tools alone.

The following run compares Blood at `824b56f` and this build on the same i5-10500T with
Mesa software rendering in headless Sway. Both used the default 340 × 560 window.
`SECONDS_PER_PHASE=9 bench/app.py before=/path/to/original after=app/nightcap-blood`
measures startup on Wayland and the other phases on Xwayland.

| Metric | Original Blood | Optimized Blood |
|---|---:|---:|
| CPU time per second, visible countdown | 76.66 ms | 6.50 ms |
| Memory (PSS), visible countdown | 120.2 MiB | 111.3 MiB |
| Private dirty memory, visible countdown | 63.6 MiB | 52.6 MiB |
| Threads, visible countdown | 60 | 16 |
| CPU time per second, hidden countdown | 0.60 ms | 0.62 ms |
| Memory (PSS), hidden countdown | 62.0 MiB | 61.7 MiB |
| CPU time per second, visible and idle | 1.13 ms | 1.68 ms |
| Median startup over 15 launches | 171 ms | 174 ms |

The visible countdown used about one twelfth of the CPU time. This measures the first
seconds of a 45-minute timer, before fades begin. Startup and hidden CPU time were similar.
Short idle samples can include a clock redraw at the minute boundary. Hardware GPU results
may differ.

When changing the toolkit pin or renderer patch, compare screenshots of both builds in
the same Xwayland session at the same window size and scale. With the benchmark settings,
capture idle, just after starting 45 minutes, two seconds later, Settings open, and after
canceling. Check that the digits advance and that matching frames agree pixel for pixel,
allowing for the end clock if the runs cross a minute boundary.

### Original comparison with Rust

The Rust app has since become much lighter, so these figures no longer describe it. See
“Performance pass” in [`docs/linux-hardening.md`](../docs/linux-hardening.md).

This comparison predates the switch to static linking on Linux. Its build time
and executable size exclude the separate wgpu-native build.

Measured on 2026-12-22 with Nightcap 0.3.1, both as default release builds, on an Intel
i5-10500T (6 cores) running Ubuntu 26.04. There was no GPU access, so **both apps were drawn
by Mesa's software renderer**. With the window shown and a timer running, its threads used 89%
of the Rust app's processor time and 95% of this one's. Its memory counts too. Expect
different numbers on a real GPU.

| | Rust | Blood |
|---|---|---|
| Memory, window shown, idle (PSS) | 114 MB | 117 MB |
| Memory, hidden in the tray, timer running (PSS) | 114 MB | 68 MB |
| Memory only this app uses, hidden (private dirty) | 50 MB | 12 MB |
| Start to first window, median of 15 (Wayland) | 126 ms | 160 ms |
| Processor time per second: shown, idle | 13.4 ms | 1.1 ms |
| Processor time per second: shown, timer running | 105 ms | 131 ms |
| Processor time per second: hidden, timer running | 11.7 ms | 0.5 ms |
| Processor time per second: hidden, idle | 0.02 ms | 0.04 ms |
| Threads, hidden | 64 | 7 |
| Timer engine, per tick, median of 5 | 255 ns | 87 ns |
| Program size, stripped | 24.9 MB | 2.3 MB + 9.3 MB `libwgpu_native.so` |
| Release build from nothing, once, no compiler cache | 118 s | 22 s |
| Release build after an edit, once | 10.4 s | 2.4 s |

- The engine ticks four times a second, so its speed makes no difference anyone could notice.
- Building Rust with full link-time optimization and one codegen unit gives 208 ns per tick
  and a 20.3 MB program (stripped), and takes longer to build.
- The Blood program also loads the system's FreeType, HarfBuzz, FontConfig, D-Bus, XCB and
  Wayland libraries. The Rust one has its equivalents built in.
- PSS shares out library memory among the programs using it, so it moves by several MB with
  what else is running. Compare the two apps within one run of the script.

`bench/app.py` measures start-up, memory and processor time. The tables above
predate the switch from summing live threads to Linux’s cumulative process CPU clock,
which includes exited threads and reports nanoseconds. Renderer time is reported
as null when the observed thread set changes. Use a positive `STARTS` and
`SECONDS_PER_PHASE`. Run `python3 bench/test_app.py` without a desktop session,
or run the benchmark in Sway with Xwayland, a tray and a session bus.

```sh
bench/app.py rust=../target/release/nightcap blood=app/nightcap-blood
```

The engine comparison can be repeated anywhere. The figures above are from `RUNS=300`. Both
programs print the same tick count, write count and level sum when they have done the same
work:

```sh
(cd bench/engine-blood && blood build -o nightcap-bench && RUNS=300 ./nightcap-bench)
(cd bench/engine-rust && cp ../../../Cargo.lock . && RUNS=300 cargo run --release)
```
