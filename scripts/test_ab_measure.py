#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""The side load of ab-measure.py is bounded: python -m unittest discover -s scripts -p "test_ab_measure.py"."""

import importlib.util
import pathlib
import subprocess
import sys
import time
import unittest

SCRIPT = pathlib.Path(__file__).resolve().parent / "ab-measure.py"
LOAD = f"""
import importlib.util, time
spec = importlib.util.spec_from_file_location("ab_measure", {str(SCRIPT)!r})
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
load = module.start_load(1, 20)
print("started", flush=True)
time.sleep(60)
"""


def module():
    spec = importlib.util.spec_from_file_location("ab_measure", SCRIPT)
    loaded = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(loaded)
    return loaded


class SideLoad(unittest.TestCase):
    def test_a_busy_process_ends_when_the_script_is_killed(self):
        script = subprocess.Popen([sys.executable, "-c", LOAD], stdout=subprocess.PIPE)
        self.assertEqual(script.stdout.readline().strip(), b"started")
        # Long enough for the busy process to be up; then no `finally` of the script runs.
        time.sleep(1)
        script.kill()
        # The busy process holds the output of the script as well: it ends with the last of them.
        try:
            script.communicate(timeout=10)
        except subprocess.TimeoutExpired:
            self.fail("the busy process outlived the script")

    def test_a_busy_process_ends_at_its_limit(self):
        (busy,) = module().start_load(1, 1)
        try:
            self.assertEqual(busy.wait(timeout=15), 0)
        finally:
            busy.kill()
            busy.stdin.close()

    def test_a_long_measurement_under_load_is_refused_before_anything_starts(self):
        call = [sys.executable, str(SCRIPT), "--file", "none.mkv", "--fps", "60", "--player", "none", "--load", "12"]
        done = subprocess.run(call, capture_output=True, text=True, timeout=30, check=False)
        self.assertEqual(done.returncode, 2)
        self.assertIn("the runs take 1800 s, --load-limit is 300 s", done.stderr)


if __name__ == "__main__":
    unittest.main()
