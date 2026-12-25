#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run a test command many times while every core of the machine is taken.

A test with a short deadline can be green on a quiet machine and red on a busy one: the helper of
takt-ipc missed its heartbeat in 18 of 20 runs under load and never without it. This script makes the
load (one endless loop per worker, eight workers per core) and runs the command `--repeat` times:

    python scripts/load-test.py --repeat 20 -- cargo test -p takt-ipc --test helper

Eight, because two per core did not show that fault once put back in: 0 of 20 runs red on a hosted
machine and 0 of 8 on a desktop, against 7 of 20 and 8 of 8 with eight and six per core.

The command runs once without load first, so that nothing is built under load and a test that is red
anyway is not taken for a matter of load.

Exit 0: every run was green and ran at least one test. Exit 1: a run was red; its failed tests are
counted and the output of the first red run is printed. Exit 2: wrong usage, the quiet run was red, or a
run ran no test at all (a filter that matches nothing is no evidence, rule TST-16).

The workers end with this script, also when it is killed: each one watches a pipe that closes then.
"""

import argparse
import collections
import os
import re
import subprocess
import sys
import time

RESULT = re.compile(r"^test result: \w+\. (\d+) passed; (\d+) failed;", re.MULTILINE)
FAILED = re.compile(r"^test (\S+)(?: - should panic)? \.\.\. FAILED$", re.MULTILINE)
WORKER = """
import os, sys, threading
def watch():
    sys.stdin.buffer.read()
    os._exit(0)
threading.Thread(target=watch, daemon=True).start()
print("on", flush=True)
while True:
    pass
"""


class Load:
    """`count` endless loops while the block runs."""

    def __init__(self, count):
        self.count = count
        self.workers = []

    def __enter__(self):
        try:
            for _ in range(self.count):
                self.workers.append(
                    subprocess.Popen(
                        [sys.executable, "-c", WORKER], stdin=subprocess.PIPE, stdout=subprocess.PIPE
                    )
                )
            for worker in self.workers:
                worker.stdout.readline()
        except BaseException:
            self.stop()
            raise
        return self

    def __exit__(self, *_):
        self.stop()

    def stop(self):
        for worker in self.workers:
            worker.kill()
        for worker in self.workers:
            worker.communicate()

    def dead(self):
        """Workers that ended on their own: the load was smaller than said."""
        return sum(worker.poll() is not None for worker in self.workers)


def run(command, timeout):
    """One run: (green, passed tests, names of the failed ones, output)."""
    try:
        done = subprocess.run(
            command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout
        )
    except subprocess.TimeoutExpired as late:
        output = (late.stdout or b"").decode("utf-8", "replace")
        return False, 0, [f"(no end within {timeout} s)"], output
    output = done.stdout.decode("utf-8", "replace").replace("\r\n", "\n")
    passed = sum(int(count) for count, _ in RESULT.findall(output))
    failed = FAILED.findall(output)
    if done.returncode != 0 and not failed:
        failed = [f"(exit {done.returncode})"]
    return done.returncode == 0, passed, failed, output


def summary(lines):
    print("\n".join(lines), flush=True)
    path = os.environ.get("GITHUB_STEP_SUMMARY")
    if path:
        with open(path, "a", encoding="utf-8") as file:
            file.write("\n".join(lines) + "\n\n")


def positive(text):
    number = int(text)
    if number < 1:
        raise argparse.ArgumentTypeError("must be at least 1")
    return number


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--repeat", type=positive, default=20, help="runs under load (default 20)")
    parser.add_argument(
        "--workers", type=positive, default=8 * (os.cpu_count() or 1), help="endless loops (default: 8 per core)"
    )
    parser.add_argument("--timeout", type=positive, default=600, help="seconds one run may take (default 600)")
    parser.add_argument("command", nargs="+", metavar="-- command")
    args = parser.parse_args(argv)

    green, passed, failed, output = run(args.command, 3600)
    if not green or passed == 0:
        print(output)
        print(f"load-test: without load: {'no test ran' if green else ', '.join(failed)}; nothing measured", file=sys.stderr)
        return 2

    red = collections.Counter()
    red_runs = 0
    first = None
    began = time.monotonic()
    with Load(args.workers) as load:
        for number in range(1, args.repeat + 1):
            green, ran, failed, output = run(args.command, args.timeout)
            if green and ran == 0:
                print(f"load-test: run {number} ran no test", file=sys.stderr)
                return 2
            print(f"run {number}/{args.repeat}: {'green' if green else 'RED ' + ', '.join(failed)}", flush=True)
            if not green:
                red_runs += 1
                red.update(failed)
                first = first or output
        dead = load.dead()
    if dead:
        print(f"load-test: {dead} of {args.workers} workers ended on their own; the load was not there", file=sys.stderr)
        return 2
    if first:
        print(f"output of the first red run:\n{first}")
    lines = [
        f"### Under load: {' '.join(args.command)}",
        "",
        f"{red_runs} of {args.repeat} runs red, {passed} tests each, {args.workers} workers on "
        f"{os.cpu_count()} cores, {time.monotonic() - began:.0f} s",
    ]
    lines += [f"- {count} times: `{name}`" for name, count in red.most_common()]
    summary(lines)
    return 1 if red_runs else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
