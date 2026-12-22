"""Tests for app.py that need no session: python3 bench/test_app.py"""

import json
import subprocess
import unittest
from unittest import mock

import app

IDLE = '(sa(iiay)ss) "" 0 "Nightcap" "Nightcap"\n'
RUNNING = '(sa(iiay)ss) "" 0 "Nightcap" "Sleeping in 44:45"\n'


def tree(*titles):
    windows = [{"name": title, "pid": 1, "nodes": [], "floating_nodes": []} for title in titles]
    return json.dumps({"name": "root", "nodes": windows, "floating_nodes": []})


class CleanUp(unittest.TestCase):
    def test_the_app_ends_when_the_tray_cannot_be_asked(self):
        for error in (KeyError("DBUS_SESSION_BUS_ADDRESS"), FileNotFoundError("busctl"), SystemExit("no tray item")):
            with self.subTest(error=error):
                with mock.patch.object(app, "tray_item", side_effect=error), app.launched("/usr/bin/yes", without="") as child:
                    pass
                self.assertIsNotNone(child.returncode)

    def test_an_interrupted_clean_up_still_ends_the_app(self):
        child = subprocess.Popen(["sleep", "60"])
        with mock.patch.object(app, "tray_item", side_effect=KeyboardInterrupt), self.assertRaises(KeyboardInterrupt):
            app.end(child)
        self.assertIsNotNone(child.returncode)

    def test_an_app_that_ignores_sigterm_is_killed(self):
        child = subprocess.Popen(["sh", "-c", "trap '' TERM; echo ready; while :; do sleep 0.1; done"], stdout=subprocess.PIPE)
        child.stdout.readline()
        with mock.patch.object(app, "tray_item", side_effect=SystemExit):
            app.end(child, patience=0.3)
        child.stdout.close()
        self.assertEqual(child.returncode, -9)


class Expectations(unittest.TestCase):
    def check(self, tip, titles, shown, running):
        with mock.patch.object(app, "bus", return_value=tip), mock.patch.object(app, "output", return_value=tree(*titles)):
            app.expect("item", shown, running)

    def test_the_four_phases_are_recognized(self):
        self.check(IDLE, ["Nightcap", "Other"], shown=True, running=False)
        self.check(RUNNING, ["Nightcap"], shown=True, running=True)
        self.check(RUNNING, ["Other"], shown=False, running=True)
        for left in ("45:00", "44:30"):
            self.check(RUNNING.replace("44:45", left), [], shown=False, running=True)
        self.check(IDLE, [], shown=False, running=False)

    def test_anything_else_stops_the_benchmark(self):
        for tip in ("", '"Nightcap" "Paused"', '"Nightcap" "Timer finished"', '"Nightcap" "Sleeping in 39:00"', '"Nightcap" "Sleeping in 44:29"', '"Nightcap" "Sleeping in 45:99"', '"Nightcap" "Sleeping in 4:00"'):
            for running in (True, False):
                with self.subTest(tip=tip, running=running), self.assertRaises(SystemExit):
                    self.check(tip, [], shown=False, running=running)
        with self.assertRaises(SystemExit):
            self.check(IDLE, ["Nightcap"], shown=False, running=False)

    def test_a_failed_tool_is_an_error(self):
        with self.assertRaises(subprocess.CalledProcessError):
            app.output("false")


if __name__ == "__main__":
    unittest.main()
