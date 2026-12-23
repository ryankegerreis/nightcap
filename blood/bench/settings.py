"""Check that two idle Blood windows sleep and that Settings can wake the app.

Run in an idle Sway session with Xwayland and a tray, as for bench/app.py.
"""

import json
import os
import sys
import tempfile
import time
from pathlib import Path

import app


def find_window(node, pid, title):
    if node.get("pid") == pid and node.get("name") == title:
        return node["id"]
    for child in node["nodes"] + node["floating_nodes"]:
        found = find_window(child, pid, title)
        if found is not None:
            return found
    return None


def window(pid, title):
    return find_window(json.loads(app.output("swaymsg", "-r", "-t", "get_tree")), pid, title)


def open_settings(item, pid):
    if not app.click(item, "Settings"):
        sys.exit("no Settings menu item")
    time.sleep(0.5)
    handle = window(pid, "Settings")
    if handle is None:
        sys.exit("Settings did not open")
    return handle


def close_window(pid, title):
    handle = window(pid, title)
    if handle is None:
        sys.exit(f"{title} is missing")
    # Target only the test process. A sleeping window must wake on the close
    # event itself, without waiting for the next two-second clock check.
    app.output("swaymsg", f"[con_id={handle}] kill")
    deadline = time.monotonic() + 0.2
    while window(pid, title) is not None:
        if time.monotonic() >= deadline:
            sys.exit(f"{title} did not respond to close")
        time.sleep(0.01)


def check(path, protocol, without):
    with app.launched(path, without) as child:
        item = app.tray_item(child)
        time.sleep(0.5)
        app.expect(item, shown=True, running=False)
        handle = open_settings(item, child.pid)

        # schedstat's third field counts timeslices. The old 16 ms poll
        # scheduled the window thread about 62 times per second at rest.
        stat = Path(f"/proc/{child.pid}/schedstat")
        before = int(stat.read_text().split()[2])
        start = time.monotonic()
        time.sleep(3)
        rate = (int(stat.read_text().split()[2]) - before) / (time.monotonic() - start)
        if window(child.pid, "Settings") != handle:
            sys.exit("Settings disappeared during the idle sample")
        print(f"{protocol}: {rate:.1f} main-thread timeslices/s")
        if rate >= 20:
            sys.exit("frequent wakeups with Settings open")

        for _ in range(2):
            close_window(child.pid, "Settings")
            app.expect(item, shown=True, running=False)
            open_settings(item, child.pid)
        for label, running in [("45 Min", True), ("Cancel", False)]:
            if not app.click(item, label):
                sys.exit(f"missing tray action {label}")
            time.sleep(0.4)
            app.expect(item, shown=True, running=running)
        close_window(child.pid, "Nightcap")
        app.expect(item, shown=False, running=False)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: python bench/settings.py app/nightcap-blood")
    with tempfile.TemporaryDirectory() as config:
        (Path(config) / "nightcap").mkdir()
        settings = dict(app.SETTINGS, dim={"enabled": False}, volume={"enabled": False})
        (Path(config) / "nightcap/settings.json").write_text(json.dumps(settings))
        os.environ.update(XDG_CONFIG_HOME=config, NIGHTCAP_DRY_RUN="1", NIGHTCAP_SPEED="1", RUST_LOG="off")
        check(sys.argv[1], "Wayland", "DISPLAY")
        check(sys.argv[1], "Xwayland", "WAYLAND_DISPLAY")
