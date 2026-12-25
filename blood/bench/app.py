#!/usr/bin/env python3
"""Measures whole Nightcap builds: start-up, memory and processor time.

    bench/app.py rust=../target/release/nightcap blood=app/nightcap-blood

Run it inside a Sway session with Xwayland, a tray (swaybar) and a session bus, with no
Nightcap running. Every copy gets the same new settings file (defaults, update checks off)
and runs at normal speed with NIGHTCAP_DRY_RUN=1. No timer runs long enough to dim the screen
or lower the volume. Prints one JSON line per measurement, and stops at the first surprise.

start-up   STARTS launches per build on Wayland, taking turns, after one that is not counted:
           from exec until Sway reports the window, which needs its first frame.
use        One run per build on X11, where every build can hide. After 3 s to settle, each
           phase waits 1.5 s and is then watched for SECONDS: window shown and idle; a
           45-minute timer in its first half minute, before any fade; the same, hidden; and
           hidden and idle. Memory is read at the end of a phase.
           `renderer_ms_per_s` is the share of Mesa's llvmpipe threads, or null when the
           renderer thread set changes during a sample. Total CPU uses Linux’s process CPU clock.

One lowest-priority loop on the last core keeps the processor's clock speed steady.
"""

import contextlib
import json
import math
import os
import re
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

STARTS = int(os.environ.get("STARTS", "15"))
SECONDS = float(os.environ.get("SECONDS_PER_PHASE", "6"))
SETTINGS = {"last_duration_min": 45, "check_for_updates": False}
WATCHER = ["org.kde.StatusNotifierWatcher", "/StatusNotifierWatcher", "org.kde.StatusNotifierWatcher"]
BUS = ["org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus"]
MENU = ["/MenuBar", "com.canonical.dbusmenu"]


def output(*command):
    """What a tool printed; an error if it failed."""
    return subprocess.run(command, capture_output=True, text=True, check=True).stdout


def bus(*arguments):
    return output("busctl", "--address=" + os.environ["DBUS_SESSION_BUS_ADDRESS"], *arguments)


def tray_item(app):
    """The bus name of the tray item that belongs to `app`, once there is one."""
    until = time.monotonic() + 5
    while time.monotonic() < until:
        if app.poll() is not None:
            sys.exit("the app ended by itself; is another Nightcap running?")
        items = bus("get-property", *WATCHER, "RegisteredStatusNotifierItems")
        for name in re.findall(r'"([^"/]+)', items):
            # An item that is just going away has no process any more.
            with contextlib.suppress(subprocess.CalledProcessError):
                if bus("call", *BUS, "GetConnectionUnixProcessID", "s", name).split() == ["u", str(app.pid)]:
                    return name
        time.sleep(0.03)
    sys.exit("no tray item appeared")


def click(item, label):
    """Clicks a tray menu row; false without such a row."""
    layout = bus("call", "--", item, *MENU, "GetLayout", "iias", "0", "-1", "0")
    for row in re.finditer(r'\(ia\{sv\}av\) (\d+) \d ((?:"[a-z-]+" [a-z]+ (?:"[^"]*"|\w+) )*)', layout):
        if f'"label" s "{label}' in row[2]:
            bus("call", "--", item, *MENU, "Event", "isvu", row[1], "clicked", "s", "", "0")
            return True
    return False


def expect(pid, item, shown, running):
    """Stops the benchmark unless the app is in the state a phase is named after."""
    tip = bus("get-property", item, "/StatusNotifierItem", "org.kde.StatusNotifierItem", "ToolTip")
    wanted = r'"Nightcap" "Sleeping in (45:00|44:[345]\d)"$' if running else r'"Nightcap" "Nightcap"$'
    if not re.search(wanted, tip.strip()):
        sys.exit(f"expected a timer {'just started' if running else 'stopped'}, but the tray says {tip.strip()!r}")
    if (window(pid, "Nightcap") is not None) != shown:
        sys.exit(f"expected the window to be {'shown' if shown else 'hidden'}")


def window(pid, title):
    """Find the test process's unique window, including floating containers."""
    def matching(node):
        if node.get("pid") == pid and node.get("name") == title:
            yield node["id"]
        for child in node["nodes"] + node["floating_nodes"]:
            yield from matching(child)

    ids = list(matching(json.loads(output("swaymsg", "-r", "-t", "get_tree"))))
    if len(ids) > 1:
        sys.exit(f"multiple {title} windows for process {pid}")
    return ids[0] if ids else None


def close_window(pid, title):
    handle = window(pid, title)
    if handle is None:
        sys.exit(f"{title} is missing")
    output("swaymsg", f"[con_id={handle} pid={pid}] kill")


def stat(path):
    # The command field may itself contain spaces and closing parentheses.
    return (path / "stat").read_text().rsplit(")", 1)[1].split()


def processor(pid):
    """Process time (including exited threads) and renderer time in nanoseconds."""
    root = Path(f"/proc/{pid}")
    # Linux clock_getcpuclockid(pid) encodes the process ID and CPUCLOCK_SCHED (2).
    total = time.clock_gettime_ns((~pid << 3) | 2)
    renderer = {}
    for task in (root / "task").iterdir():
        try:
            if (task / "comm").read_text().startswith("llvmpipe"):
                start = stat(task)[19]
                renderer[task.name, start] = int((task / "schedstat").read_text().split()[0])
        except (FileNotFoundError, ProcessLookupError):
            continue
    return total, renderer


def cpu_rates(before, after, took):
    first, last = before[1], after[1]
    renderer = None
    if first.keys() == last.keys() and all(last[key] >= first[key] for key in first):
        renderer = round((sum(last.values()) - sum(first.values())) / 1e6 / took, 2)
    return {"cpu_ms_per_s": round((after[0] - before[0]) / 1e6 / took, 2), "renderer_ms_per_s": renderer}


def watch(app, item, shown, running):
    pid = app.pid
    time.sleep(1.5)
    expect(pid, item, shown, running)
    before, began = processor(pid), time.monotonic()
    time.sleep(SECONDS)
    after, took = processor(pid), time.monotonic() - began
    expect(pid, item, shown, running)
    kb = {line.split()[0]: int(line.split()[1]) for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines()[1:]}
    return {
        **cpu_rates(before, after, took),
        "pss_mb": round(kb["Pss:"] / 1024, 1),
        "private_dirty_mb": round(kb["Private_Dirty:"] / 1024, 1),
        "threads": len(os.listdir(f"/proc/{pid}/task")),
    }


class Windows:
    """Says when Sway reports a new Nightcap window."""

    def __init__(self):
        self.shown, self.at = threading.Event(), 0.0
        self.events = subprocess.Popen(
            ["swaymsg", "-t", "subscribe", "-m", '["window"]'], stdout=subprocess.PIPE, text=True
        )
        threading.Thread(target=self.read, daemon=True).start()
        time.sleep(0.3)

    def read(self):
        for line in self.events.stdout:
            now, event = time.monotonic(), json.loads(line)
            if event["change"] in ("new", "title") and event["container"].get("name") == "Nightcap" and not self.shown.is_set():
                self.at = now
                self.shown.set()


@contextlib.contextmanager
def launched(path, without):
    """Runs a build, and ends it however the measurement goes."""
    environment = {k: v for k, v in os.environ.items() if k != without}
    app = subprocess.Popen([path], env=environment, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        yield app
    finally:
        end(app)


def end(app, patience=10):
    """Ends the app whatever fails on the way, even a second Ctrl+C."""
    try:
        # Quit restores anything the app changed. Signals are for an app that doesn't answer.
        with contextlib.suppress(Exception, SystemExit):
            if app.poll() is None and click(tray_item(app), "Quit"):
                app.wait(patience)
    finally:
        try:
            if app.poll() is None:
                app.terminate()
                with contextlib.suppress(subprocess.TimeoutExpired):
                    app.wait(patience)
        finally:
            if app.poll() is None:
                app.kill()
            app.wait()


def start_up(builds, windows):
    times = {name: [] for name in builds}
    for turn in range(STARTS + 1):
        for name, path in builds.items():
            windows.shown.clear()
            began = time.monotonic()
            with launched(path, without="DISPLAY") as app:
                if not windows.shown.wait(10):
                    sys.exit(f"{name} showed no window")
                if turn > 0:
                    times[name].append((windows.at - began) * 1000)
                tray_item(app)
                time.sleep(0.1)
            time.sleep(0.1)
    for name, taken in times.items():
        print(json.dumps({"build": name, "start_ms": {"median": round(statistics.median(taken)), "min": round(min(taken)), "max": round(max(taken))}}), flush=True)


def use(name, path):
    phases = {}
    with launched(path, without="WAYLAND_DISPLAY") as app:
        time.sleep(3)
        item = tray_item(app)
        phases["idle_shown"] = watch(app, item, shown=True, running=False)
        click(item, "45 Min")
        phases["running_shown"] = watch(app, item, shown=True, running=True)
        close_window(app.pid, "Nightcap")
        phases["running_hidden"] = watch(app, item, shown=False, running=True)
        click(item, "Cancel")
        phases["idle_hidden"] = watch(app, item, shown=False, running=False)
    for phase, seen in phases.items():
        print(json.dumps({"build": name, "phase": phase, **seen}), flush=True)


def main():
    if STARTS < 1 or not math.isfinite(SECONDS) or SECONDS <= 0:
        sys.exit("STARTS and SECONDS_PER_PHASE must be positive and finite")
    builds = {name: str(Path(path).resolve()) for name, path in (word.split("=", 1) for word in sys.argv[1:])}
    if not builds:
        sys.exit(__doc__)
    core = str(os.cpu_count() - 1)
    loop = subprocess.Popen(["taskset", "-c", core, "nice", "-n", "19", "sh", "-c", "while :; do :; done"])
    try:
        with tempfile.TemporaryDirectory() as config:
            (Path(config) / "nightcap").mkdir()
            (Path(config) / "nightcap" / "settings.json").write_text(json.dumps(SETTINGS))
            os.environ.update(XDG_CONFIG_HOME=config, NIGHTCAP_DRY_RUN="1", NIGHTCAP_SPEED="1", RUST_LOG="off")
            windows = Windows()
            try:
                start_up(builds, windows)
            finally:
                windows.events.kill()
            for name, path in builds.items():
                use(name, path)
    finally:
        loop.kill()
        loop.wait()


if __name__ == "__main__":
    main()
