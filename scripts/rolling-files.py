#!/usr/bin/env python3
"""Decide which files the rolling build publishes, and say on its page when macOS is missing.

Windows, Linux and macOS are built for every rolling build. GitHub sometimes has no Mac for a job: it gives up in
the end and marks the job cancelled, without a runner and without a step. Only then `latest` goes up with the Windows
and the Linux file alone. A macOS job that ran and is not green stops the publish, whatever it ended as (a job that
ran into its time limit is `cancelled` too), and so does a missing Windows or Linux file, a file nobody expects, or a
list of jobs that does not say it. A queued macOS job that the build of a newer run cancels looks the same; that newer
run then publishes all three again.

The jobs of the run come in on stdin. `expect=<number of files>` and `macos=<true|false>` go to stdout, for
$GITHUB_OUTPUT; the words of the page go to --notes-out. What is on `latest` from an earlier build and not part of this
one is taken off by release-kit/publish, which also makes SHA256SUMS of exactly the files it is given.

Exit 0: publish these. Exit 1: publish nothing (the reasons are listed). Exit 2: the input cannot be read.
"""

import argparse
import json
import pathlib
import sys

FILES = {
    "windows": "takt-windows-x86_64.zip",
    "linux": "takt-linux-x86_64.tar.gz",
    "macos": "takt-macos-aarch64.tar.gz",
}

NO_MAC = """> **There is no macOS file in this build.** GitHub had no Mac to build it on, so this page holds Windows and Linux only.
> An installed player stays as it is. A later build brings the file back; what is said about macOS below holds from then on.

"""


def never_started(job):
    """Whether GitHub gave the job up before any runner took it: cancelled, no runner and not one step."""
    return job.get("conclusion") == "cancelled" and job.get("runner_id") in (0, None) and job.get("steps") == []


def decide(present, jobs):
    """(whether macOS is part of the build, the reasons not to publish) for the names in dist and the jobs of the run."""
    legs = {leg: [j for j in jobs if j.get("name") == f"build ({leg})"] for leg in FILES}
    reasons = [f"unexpected file {name}" for name in sorted(set(present) - set(FILES.values()))]
    for leg, name in FILES.items():
        if len(legs[leg]) != 1:
            reasons.append(f"{len(legs[leg])} jobs are called build ({leg}) instead of one")
            continue
        job = legs[leg][0]
        if leg == "macos" and name not in present and never_started(job):
            continue
        if job.get("conclusion") != "success":
            reasons.append(f"build ({leg}) ended as {job.get('conclusion')}")
        if name not in present:
            reasons.append(f"{name} is missing")
    return FILES["macos"] in present, reasons


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--dist", required=True, type=pathlib.Path)
    parser.add_argument("--notes", required=True, type=pathlib.Path)
    parser.add_argument("--notes-out", required=True, type=pathlib.Path)
    args = parser.parse_args()
    try:
        jobs = json.loads(sys.stdin.buffer.read().decode("utf-8"))["jobs"]
        present = [entry.name for entry in args.dist.iterdir()]
        notes = args.notes.read_text(encoding="utf-8")
        macos, reasons = decide(present, jobs)
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as error:
        print(f"rolling-files: cannot read the input: {type(error).__name__}: {error}", file=sys.stderr)
        return 2
    if reasons:
        for reason in reasons:
            print(f"::error::rolling-files: {reason}", file=sys.stderr)
        return 1
    if not macos:
        print("::warning::rolling-files: GitHub had no Mac for this build, it goes up without a macOS file", file=sys.stderr)
    args.notes_out.write_text(notes if macos else NO_MAC + notes, encoding="utf-8", newline="")
    sys.stdout.reconfigure(newline="\n")  # Windows: no carriage return in $GITHUB_OUTPUT
    print(f"expect={len(present)}")
    print(f"macos={'true' if macos else 'false'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
