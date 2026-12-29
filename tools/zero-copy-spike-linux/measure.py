#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Measures the spike and `ffmpeg` (VA-API decode alone, the floor) over the same clips.

    python3 measure.py --out result.csv [--repeat 3] [--frames 1200] clip.mkv ...

CPU time is that of the process (user plus system, wait4), taken from outside in the same way for all. `other_cpu` is
what the rest of the machine used meanwhile (/proc/stat), both in percent of one core. The passes are interleaved, so
that a slow phase of the machine does not hit one path only. Needs the release build, TAKT_FFMPEG_DIR, and the library
path from README.md. No window, no sound.
"""

import argparse
import csv
import os
import re
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

SPIKE = Path(__file__).parent / "target/release/zero-copy-spike-linux"
TICK = os.sysconf("SC_CLK_TCK")
RUNS = {
    "zero-copy": ["--mode", "zero-copy"],
    "zero-copy, 3 in flight": ["--mode", "zero-copy", "--in-flight", "3"],
    "cpu copy": ["--mode", "cpu"],
    "decode only": ["--mode", "decode"],
}


def busy_seconds() -> float:
    """CPU seconds the whole machine has worked since boot (without idle and iowait)."""
    fields = [int(v) for v in Path("/proc/stat").read_text().split("\n", 1)[0].split()[1:]]
    return (sum(fields[:3]) + sum(fields[5:8])) / TICK


def command(run: str, clip: str, frames: int, fps: int | None) -> list[str]:
    if run != "ffmpeg":
        return [str(SPIKE), clip, *RUNS[run], "--frames", str(frames), *(["--fps", str(fps)] if fps else [])]
    ffmpeg = Path(os.environ["TAKT_FFMPEG_DIR"]) / "bin/ffmpeg"
    pace = ["-readrate", "1", "-readrate_initial_burst", "0"] if fps else []
    return [str(ffmpeg), "-nostdin", "-hide_banner", "-hwaccel", "vaapi", "-hwaccel_output_format", "vaapi", *pace,
            "-i", clip, "-an", "-frames:v", str(frames), "-f", "null", "-"]


def measure(run: str, cmd: list[str], frames: int) -> dict[str, object]:
    with tempfile.TemporaryFile("w+") as out:
        other = busy_seconds()
        start = time.monotonic()
        process = subprocess.Popen(cmd, stdout=out, stderr=subprocess.STDOUT)
        _, status, usage = os.wait4(process.pid, 0)
        wall = time.monotonic() - start
        process.returncode = os.waitstatus_to_exitcode(status)
        cpu = usage.ru_utime + usage.ru_stime
        other = busy_seconds() - other - cpu
        out.seek(0)
        text = out.read()
    if process.returncode != 0:
        sys.exit(f"{' '.join(cmd)}\n{text}")
    row = {
        "wall_s": round(wall, 2),
        "cpu_pct": round(cpu / wall * 100, 1),
        "cpu_ms_per_frame": round(cpu / frames * 1e3, 3),
        "fps": round(frames / wall, 1),
        "rss_mb": usage.ru_maxrss // 1024,
        "other_cpu": round(other / wall * 100, 1),
    }
    if run == "ffmpeg":
        return row
    # What the spike says about itself, without its start (devices, shader, surface pool).
    for key, pattern in {
        "fps": r" fps=([\d.]+)",
        "p50_ms": r"p50=([\d.]+)",
        "p99_ms": r"p99=([\d.]+)",
        "late": r"late=(\d+)",
        "render_ms": r"render=([\d.]+)",
        "video_ms": r"video=([\d.]+)",
    }.items():
        if found := re.search(pattern, text):
            row[key] = float(found[1])
    return row


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("clips", nargs="+")
    parser.add_argument("--out", required=True)
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--frames", type=int, default=1200)
    args = parser.parse_args()
    rows = []
    for number in range(1, args.repeat + 1):
        for clip in args.clips:
            for fps in (None, 60):
                for run in [*RUNS, "ffmpeg"]:
                    row = {"clip": Path(clip).stem, "pace": fps or "max", "run": run, "pass": number}
                    row |= measure(run, command(run, clip, args.frames, fps), args.frames)
                    rows.append(row)
                    print(row, flush=True)
                    time.sleep(1)
    columns = list(dict.fromkeys(key for row in rows for key in row))
    with open(args.out, "w", newline="", encoding="utf-8") as file:
        writer = csv.DictWriter(file, columns)
        writer.writeheader()
        writer.writerows(rows)
    print("\nmedian (lowest to highest)")
    keys = list(dict.fromkeys((row["clip"], row["pace"], row["run"]) for row in rows))
    for key in keys:
        same = [row for row in rows if (row["clip"], row["pace"], row["run"]) == key]
        cells = []
        for column in columns[4:]:
            values = [row[column] for row in same if column in row]
            if values:
                cells.append(f"{column} {statistics.median(values):g} ({min(values):g} to {max(values):g})")
        print(" | ".join([*map(str, key), *cells]))


if __name__ == "__main__":
    main()
