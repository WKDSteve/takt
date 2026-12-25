#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""The measuring scripts end and leave nothing half done: python -m unittest discover -s scripts -p "test_ab_measure.py"."""

import importlib.util
import pathlib
import subprocess
import sys
import tempfile
import time
import unittest
import unittest.mock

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


TALK = f"""
import importlib.util, os, sys
spec = importlib.util.spec_from_file_location("ab_measure", {str(SCRIPT)!r})
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
player = "import sys; sys.stderr.write('x' * 1000000); print('takt-ab backend=own')"
print(module.run_file([sys.executable, "-c", player], dict(os.environ))[0]["backend"])
"""


def module(script=SCRIPT):
    spec = importlib.util.spec_from_file_location("ab_measure", script)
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


class Quiet(unittest.TestCase):
    def loads(self, shares):
        """A module whose machine shows these shares, one per look, and whose clock moves only by sleeping."""
        measure = module()
        clock = [0.0]
        looks = iter(shares)
        busy = [0.0]

        def times():
            if clock[0]:
                busy[0] += next(looks) * 10
            return busy[0], clock[0] * 100

        fake = unittest.mock.Mock()
        fake.monotonic = lambda: clock[0]
        fake.sleep = lambda seconds: clock.__setitem__(0, clock[0] + seconds)
        measure.time = fake
        measure.system_times = times
        return measure, clock

    def test_it_waits_for_a_quiet_stretch_that_is_not_broken(self):
        measure, clock = self.loads([90, 5, 5, 60, 5, 5, 5, 90])
        self.assertTrue(measure.wait_quiet(10, 1000))
        self.assertEqual(clock[0], 70)

    def test_it_gives_up_at_the_limit(self):
        measure, clock = self.loads([90] * 10)
        self.assertFalse(measure.wait_quiet(10, 45))
        self.assertEqual(clock[0], 40)

    def test_a_disturbed_run_is_kept_apart_and_done_again(self):
        measure, _ = self.loads([5] * 20)
        results = iter([{"other_load_percent": 30.0}, {"other_load_percent": 2.0}])
        measure.run_file = lambda command, env: (next(results), None)
        disturbed = []
        result, why = measure.quiet_run([], {}, 10, 1000, disturbed.append)
        self.assertIsNone(why)
        self.assertEqual(result, {"other_load_percent": 2.0})
        self.assertEqual(disturbed, [{"other_load_percent": 30.0}])

    def test_a_side_load_and_a_quiet_machine_contradict_each_other(self):
        call = [sys.executable, str(SCRIPT), "--file", "none.mkv", "--fps", "60", "--quiet", "10", "--load", "1"]
        call += ["--seconds", "1", "--player", "none"]
        done = subprocess.run(call, capture_output=True, text=True, timeout=30, check=False)
        self.assertEqual(done.returncode, 2)
        self.assertIn("contradict", done.stderr)


class Runs(unittest.TestCase):
    def test_a_player_that_says_a_lot_does_not_hang(self):
        done = subprocess.run([sys.executable, "-c", TALK], capture_output=True, text=True, timeout=30, check=False)
        self.assertEqual(done.stdout.strip(), "own", done.stderr[-400:])

    def test_an_interrupted_encode_leaves_no_clip_behind(self):
        clips = module(SCRIPT.with_name("ab-clips.py"))

        def interrupted(command, **_):
            pathlib.Path(command[-1]).write_bytes(b"half a clip")
            raise KeyboardInterrupt

        with tempfile.TemporaryDirectory() as folder:
            target = pathlib.Path(folder) / "clip.mkv"
            with unittest.mock.patch.object(clips.subprocess, "run", interrupted):
                with self.assertRaises(KeyboardInterrupt):
                    clips.make("ffmpeg", target, "2x2", "yuv420p", "none", [], 1)
            self.assertFalse(target.exists())


if __name__ == "__main__":
    unittest.main()
