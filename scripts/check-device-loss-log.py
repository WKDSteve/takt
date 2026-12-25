#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""What the sheet device-loss-window cannot read: did the player say why it closed, and not panic?

    testing sheets step device-loss-window --run
    python scripts/check-device-loss-log.py

Reads takt-player.log in the folder for temporary files (apps/takt-player/src/startlog.rs: one line per failure,
"<seconds since 1970> takt-player <version>: <message>") and looks at the lines of the last `--minutes` (default 10).
Exit 0: one of them names the lost device, none a panic. Exit 1: neither holds, with the lines. Exit 2: no log.
"""

import argparse
import pathlib
import re
import sys
import tempfile
import time

LOST = "the GPU device was lost (destroyed)"
LINE = re.compile(r"(\d+) takt-player \S+: (.*)")


def recent(text, since):
    """The messages written at `since` or later; what follows a line without a time of its own belongs to it."""
    messages, taken = [], False
    for line in text.splitlines():
        match = LINE.fullmatch(line)
        if match:
            taken = int(match[1]) >= since
            if taken:
                messages.append(match[2])
        elif taken:
            messages[-1] += "\n" + line
    return messages


def problems(messages):
    """What is wrong with the messages of the run, nothing when it ended as it should."""
    found = [f"a panic: {message}" for message in messages if "panic" in message]
    if not any(LOST in message for message in messages):
        found.append(f'no line says "{LOST}"')
    return found


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--log", type=pathlib.Path, default=pathlib.Path(tempfile.gettempdir()) / "takt-player.log")
    parser.add_argument("--minutes", type=float, default=10, help="how far back a line counts (default 10)")
    args = parser.parse_args()
    try:
        text = args.log.read_text(encoding="utf-8", errors="replace")
    except OSError as e:
        print(f"check-device-loss-log: {args.log}: {e.strerror}", file=sys.stderr)
        return 2
    messages = recent(text, time.time() - args.minutes * 60)
    found = problems(messages)
    for problem in found:
        print(f"check-device-loss-log: {problem}", file=sys.stderr)
    if not found:
        print(f"ok: {messages[-1]}")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
