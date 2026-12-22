# Nightcap in Blood

A trial rewrite of Nightcap in [Blood](https://github.com/anomalyco/blood), kept beside the
Rust app to compare the two. It does what the Rust app does on Linux and reads the same
settings file. It is not released: Blood is an early pre-alpha, and this copy is pinned to
v0.0.19.

The two copies share one single-instance guard, so only one can run at a time. Starting the
other shows the window of the one already running.

## Building

You need the `blood` 0.0.19 compiler, clang 21, GNU patch, and the development files for wgpu-native,
Wayland, xkbcommon, XCB, HarfBuzz, FontConfig, FreeType and D-Bus.

```sh
cd blood
./setup.sh                      # fetches and patches the pinned UI packages in pkg/
blood check app
blood lint core app
blood test core app
cd app && blood build -o nightcap-blood
./nightcap-blood
```

`blood lint` exits with 1 on its 8 warnings, all known: six failures that need no answer, and
two about a test that waits for real ticks.

`NIGHTCAP_DRY_RUN=1` and `NIGHTCAP_SPEED` work as in the Rust app. `RUST_LOG` takes only a
level, such as `debug` or `nightcap=debug`, and applies it to the whole app.

## Layout

- `core/` is everything without a window: timer engine, fades, settings, displays, audio,
  power, updates, the single-instance guard, the tray (D-Bus) and the dimming overlay (X11
  and Wayland). Blood has no libraries for the last three, so they speak those protocols
  directly.
- `app/` is the windows and the entry point. `hub.blood` is where the tasks meet the
  window's thread.
- `bench/` compares the two copies: the timer engine alone, and the whole app.
- `pkg/` is Blood's own UI toolkit, fetched by `setup.sh` and ignored by git. Blood 0.0.19
  has no package registry, so UI code can only be used from the same workspace.
  Rerun setup after a change to `linux-ui.patch`. It folds an opaque full-window background
  into the renderer's clear, skips pixels outside the ring before calculating angles, and
  uploads only populated rows of the zeroed glyph atlas at startup.

After a release, copy the new version from `Cargo.toml` to `VERSION` in
`core/src/updates.blood`; `setup.sh` warns when they differ. CI does not build this copy.

## What differs from the Rust app

- Linux only. macOS and Windows are not ported.
- The dimming overlay on Wayland also needs `wp_single_pixel_buffer_manager_v1`. Without it
  the overlay is reported as unavailable, where the Rust app falls back to shared memory.
- The display server and D-Bus must be reachable through a socket file; TCP and abstract
  addresses are not supported.
- **Open** cannot bring an already visible window to the front, because the toolkit has no
  call for it.
- Hiding closes the window and frees its graphics memory; showing it opens a new one. The
  Rust app keeps its window. On Wayland the Rust app cannot hide it at all, and its Settings
  window is visible from the start; this copy has neither problem.
- The Rust app's windows both have the application ID or class `Nightcap`. Here the toolkit
  picks them: on Wayland from each window's title (`nightcap` and `settings`), on X11 from the
  program's file name for both. Window manager rules need changing to match.
- On X11, the overlay follows a hidden window's last known place, noted every 2 seconds while
  the window is shown.
- The selected length does not slide between presets.

## Performance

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

`bench/app.py` measures start-up, memory and processor time; its opening comment gives the
phases and timings, and `bench/test_app.py` tests it. It needs a Sway session with Xwayland,
a tray and a session bus:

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
