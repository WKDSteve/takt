"""Tests of scripts/load-test.py: `python -m unittest discover -s scripts -p "test_load_test.py"`."""

import importlib.util
import os
import pathlib
import subprocess
import sys
import tempfile
import time
import unittest

SCRIPT = pathlib.Path(__file__).with_name("load-test.py")
spec = importlib.util.spec_from_file_location("load_test", SCRIPT)
load_test = importlib.util.module_from_spec(spec)
spec.loader.exec_module(load_test)

GREEN = "test a::b ... ok\\ntest result: ok. 1 passed; 0 failed; 0 ignored\\n"
RED = "test a::b ... FAILED\\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\\n"


def script(body, *options):
    """Runs the script over a stand-in for `cargo test`, which appends to `count` on every run."""
    with tempfile.TemporaryDirectory() as folder:
        count = pathlib.Path(folder, "count")
        fake = pathlib.Path(folder, "fake.py")
        fake.write_text(
            f"import sys, time\nwith open({str(count)!r}, 'a+') as f:\n    f.write('x')\n    f.seek(0)\n"
            f"    run = len(f.read())\n{body}\n",
            encoding="utf-8",
        )
        env = {key: value for key, value in os.environ.items() if key != "GITHUB_STEP_SUMMARY"}
        env["GITHUB_STEP_SUMMARY"] = str(pathlib.Path(folder, "summary"))
        done = subprocess.run(
            [sys.executable, str(SCRIPT), "--workers", "2", *options, "--", sys.executable, str(fake)],
            capture_output=True,
            text=True,
            env=env,
        )
        said = pathlib.Path(folder, "summary")
        return done, len(count.read_text()), said.read_text(encoding="utf-8") if said.exists() else ""


class LoadTest(unittest.TestCase):
    def test_green_runs_are_counted_after_one_without_load(self):
        done, runs, said = script(f"print({GREEN!r}.replace(chr(92) + 'n', chr(10)))", "--repeat", "3")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(runs, 4)
        self.assertIn("0 of 3 runs red, 1 tests each, 2 workers", said)

    def test_a_red_run_is_named_counted_and_fails(self):
        body = (
            "red = run in (2, 4)\n"
            f"print(({RED!r} if red else {GREEN!r}).replace(chr(92) + 'n', chr(10)))\n"
            "print('why it failed') if red else None\nsys.exit(101 if red else 0)"
        )
        done, runs, said = script(body, "--repeat", "4")
        self.assertEqual(done.returncode, 1, done.stderr)
        self.assertEqual(runs, 5, "a red run does not end the others")
        self.assertIn("2 of 4 runs red", said)
        self.assertIn("- 2 times: `a::b`", said)
        self.assertEqual(done.stdout.count("why it failed"), 1)

    def test_a_command_that_runs_no_test_or_is_red_without_load_proves_nothing(self):
        for body in ["print('test result: ok. 0 passed; 0 failed; 0 ignored')", "sys.exit(101)"]:
            done, runs, said = script(body, "--repeat", "2")
            self.assertEqual((done.returncode, runs, said), (2, 1, ""), body)

    def test_a_run_that_hangs_is_red(self):
        body = f"print({GREEN!r}.replace(chr(92) + 'n', chr(10)), flush=True)\nif run > 1: time.sleep(60)"
        done, _, said = script(body, "--repeat", "1", "--timeout", "1")
        self.assertEqual(done.returncode, 1, done.stderr)
        self.assertIn("(no end within 1 s)", said)

    def test_the_workers_end_with_the_block_and_with_their_parent(self):
        with load_test.Load(2) as load:
            self.assertEqual(load.dead(), 0)
        self.assertEqual(load.dead(), 2)
        # Killed, the parent cannot clean up: the closed pipe ends the worker.
        parent = subprocess.Popen(
            [
                sys.executable,
                "-c",
                "import importlib.util, sys, time\n"
                f"s = importlib.util.spec_from_file_location('l', {str(SCRIPT)!r})\n"
                "l = importlib.util.module_from_spec(s); s.loader.exec_module(l)\n"
                "load = l.Load(1).__enter__()\nprint(load.workers[0].pid, flush=True)\ntime.sleep(60)",
            ],
            stdout=subprocess.PIPE,
            text=True,
        )
        with parent:
            pid = int(parent.stdout.readline())
            self.assertTrue(alive(pid))
            parent.kill()
        end = time.monotonic() + 20
        while alive(pid):
            self.assertLess(time.monotonic(), end, "the worker outlived its parent")
            time.sleep(0.1)


def alive(pid):
    if os.name == "nt":
        listed = subprocess.run(["tasklist", "/FI", f"PID eq {pid}", "/NH"], capture_output=True)
        return str(pid).encode() in listed.stdout
    # A worker whose parent is gone may stay a zombie until somebody reaps it.
    state = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    return bool(state) and not state.startswith("Z")


if __name__ == "__main__":
    unittest.main()
