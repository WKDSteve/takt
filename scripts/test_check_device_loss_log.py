#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""The log of a lost device is read right: python -m unittest discover -s scripts -p "test_check_device_loss_log.py"."""

import pathlib
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts" / "check-device-loss-log.py"
LOST = "the GPU device was lost (destroyed); the window cannot draw without it and closes"


class Log(unittest.TestCase):
    def check(self, *lines):
        """The exit code for a log of (age in seconds, message)."""
        now = int(time.time())
        with tempfile.TemporaryDirectory() as folder:
            log = pathlib.Path(folder) / "takt-player.log"
            log.write_text("".join(f"{now - age} takt-player 0.1.0: {text}\n" for age, text in lines), encoding="utf-8")
            call = [sys.executable, str(SCRIPT), "--log", str(log)]
            return subprocess.run(call, capture_output=True, timeout=30, check=False).returncode

    def test_the_loss_alone_is_right(self):
        self.assertEqual(self.check((20, LOST)), 0)

    def test_a_panic_is_wrong_also_when_it_names_the_loss(self):
        self.assertEqual(self.check((20, f"{LOST}; panic at a.rs:1: staging buffer")), 1)
        self.assertEqual(self.check((20, LOST), (19, "panic at a.rs:1: staging buffer")), 1)

    def test_only_the_lines_of_this_run_count(self):
        self.assertEqual(self.check((7200, "panic at a.rs:1: an old one"), (20, LOST)), 0)
        self.assertEqual(self.check((7200, LOST)), 1)

    def test_a_message_of_several_lines_is_one(self):
        self.assertEqual(self.check((20, f"{LOST}\nthread 'main' panic")), 1)
        self.assertEqual(self.check((7200, "old\npanic"), (20, LOST)), 0)

    def test_no_log_is_told_apart(self):
        call = [sys.executable, str(SCRIPT), "--log", str(ROOT / "no-such.log")]
        self.assertEqual(subprocess.run(call, capture_output=True, timeout=30, check=False).returncode, 2)

    def test_the_player_still_writes_what_is_looked_for(self):
        app = ROOT / "apps" / "takt-player" / "src"
        self.assertIn('"the GPU device was lost ({reason});', (app / "render" / "loss.rs").read_text(encoding="utf-8"))
        self.assertIn('"{secs} takt-player {}: {message}"', (app / "startlog.rs").read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
