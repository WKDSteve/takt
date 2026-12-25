#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""The A/B protocol of docs/reviews/phase-0.md: presentation errors per path, as a Markdown table.

Runs the same test source (a moving pattern, 1920x1080) at each frame rate, one run after the other, and prints one
table row per run:

    cargo build --release -p takt-player
    python scripts/ab-measure.py                      # NullBackend, headless: 23.976, 25, 50, 60 fps on 60 Hz, 5 min each
    python scripts/ab-measure.py --hz 60 120          # the same on two simulated displays
    python scripts/ab-measure.py --mpv-sw             # MpvBackend (libmpv, software renderer), headless (needs libmpv)
    python scripts/ab-measure.py --mpv-sw --mpv-early 0   # the same without the lead of the backend
    python scripts/ab-measure.py --mpv                # mpv itself, display-resample and audio: needs a real screen
    python scripts/ab-measure.py --file a.mkv --fps 60 --seconds 60 --runs 5 --raw runs.jsonl
                                                      # a file through the own pipeline and through MpvBackend
    python scripts/ab-measure.py --clips DIR --seconds 300 --runs 3 --raw runs.jsonl
                                                      # the table of docs/reviews/phase-1.md in one command

Paths:

  null   `takt-player --headless`: the scheduler of takt on NullBackend against the audio master clock. The display is
         simulated (one pass per period, no vsync), so the numbers say what the scheduler decides, not what a screen
         shows. `--device NAME` plays the silence of the run on that output device (TAKT_AUDIO_DEVICE); without a
         device the clock is simulated and the row says so.
  mpv-sw `takt-player --headless --mpv`: the MpvBackend on the same pattern (from lavfi, with a silent sound track).
         libmpv decodes and renders into memory; the error is the clock of the backend (the sound position of mpv)
         minus the timestamp of the frame at the pass that takes it, and the row names what rendering a frame into
         its pooled frame costs. mpv hands a frame out half a display period early unless
         `--mpv-early MICROS` names another lead. Silent (ao=null) unless `--device NAME` names a device. Needs a
         player built with TAKT_LIBMPV_DIR (docs/BUILD.md) and the libmpv library in PATH.
  mpv    `mpv --video-sync=<mode>` on the same pattern from lavfi, with scripts/ab-mpv-stats.lua. mpv opens a window
         and measures against the real refresh of the screen it is on; `--ao=null` keeps it silent. mpv has no
         histogram of presentation errors: its row holds the vsync jitter and its own counters instead.

File mode (`--file FILE ...`, the table of docs/reviews/phase-1.md): each file runs `--runs` times through every
path of `--paths` (default `own mpv-sw`), headless, without a window and without sound, and one row per file and path
holds the median of the runs with the smallest and the largest value behind it.

  own    `takt-player --headless --own FILE`: the own pipeline (demux and decode helpers, the session of the window,
         the simulated sound path). Needs a player built with FFMPEG_DIR and the FFmpeg libraries in PATH.
  mpv-sw `takt-player --headless --mpv FILE`, as above, on the file.

  The row also names the processor time of the whole process tree (the player and its helper processes, sampled four
  times a second) as a share of all logical processors, what else ran on the machine in that time, and the side load
  asked for with `--load N` (N busy processes of this script). A number measured on a busy machine says so in its
  row; it is no number for a gate. The side load takes the processor from everything else on the machine, so it is
  bounded: a measurement that would take longer than `--load-limit` seconds (default 300) is refused, the busy
  processes end by themselves at that limit, and at once when this script ends, also when it is killed.
  `--raw FILE` appends one JSON line per run, with everything the row is made of.
  The processor time is read on Windows only; elsewhere the cells say "nicht gemessen".
  `--quiet PERCENT` measures only while the machine is quiet: before each run the script waits until everything on
  it takes less than that share of the processors for half a minute, and a run next to which something else took
  more is not counted and done again (`--raw` keeps it, with `"disturbed": true`). All the waiting and repeating
  ends `--quiet-limit` seconds after the start (default 7200): then the rows of the runs done so far are printed
  and the exit code is 1. Windows only.

  `--clips DIR` is the file mode over the three clips of `scripts/ab-clips.py` (1080p60 H.264, 4K60 HEVC 10 bit,
  4K60 AV1), made in `DIR/<seconds>s` with the ffmpeg of `--ffmpeg` when they are not there yet, `--seconds` long.

The rows go to stdout, the raw `takt-ab` lines to stderr. Exit 1 when a run fails or prints no result line.
"""

import argparse
import ctypes
import datetime
import json
import os
import pathlib
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
RATES = ["24000/1001", "25", "50", "60"]
MPV_MODES = ["display-resample", "audio"]
HEADER = (
    "| Datum | Hardware | Quelle | Pfad | Anzeige | Mittel | p99 | wiederholt/min | erwartet/min | verworfen/min |\n"
    "|---|---|---|---|---|---|---|---|---|---|"
)


# A busy process: it ends at its limit, and as soon as nobody holds the other end of its input, which the system
# closes with the script, however that ends.
BUSY = """
import os, sys, threading, time

def watch():
    os.read(0, 1)
    os._exit(0)

threading.Thread(target=watch, daemon=True).start()
end = time.monotonic() + float(sys.argv[1])
while time.monotonic() < end:
    pass
# At once: the interpreter would trip over the thread that still reads.
os._exit(0)
"""


def start_load(count, limit):
    """`count` busy processes for `limit` seconds at most."""
    return [
        subprocess.Popen([sys.executable, "-c", BUSY, str(limit)], stdin=subprocess.PIPE) for _ in range(count)
    ]


def fraction(text):
    """A rate `N`, `N/D` or `N.NNN` as a float; only for the expected count and the labels, never fed back."""
    num, _, den = text.partition("/")
    return float(num) / float(den or "1")


def comma(text):
    """A number with the decimal comma of the German table."""
    return text.replace(".", ",")


def pattern(fps):
    """The test pattern of lavfi with a silent sound track, as mpv and libmpv open it."""
    return f"av://lavfi:testsrc2=size=1920x1080:rate={fps}[out0];anullsrc=r=48000:cl=stereo[out1]"


def result_line(output):
    """The key=value pairs of the last `takt-ab` line of a run, None without one."""
    # mpv puts the name of the script in front of the line.
    lines = [line[line.index("takt-ab ") :] for line in output.splitlines() if "takt-ab " in line]
    if not lines:
        return None
    return dict(pair.split("=", 1) for pair in lines[-1].split()[1:] if "=" in pair)


def per_minute(count, seconds):
    return comma(f"{float(count) * 60 / float(seconds):.1f}")


def millis(micros):
    return comma(f"{float(micros) / 1000:.2f} ms")


def null_row(result, date, hardware):
    """One table row of a headless run of takt-player."""
    seconds = float(result["elapsed_ms"]) / 1000
    fps, hz = fraction(result["fps"]), fraction(result["hz"])
    # A pass without a new frame is no fault when the display is faster than the source: (hz - fps) per second.
    expected = max(hz - fps, 0) * 60
    if result["backend"] == "mpv-sw":
        # The quantile of this path is exact, the render time an upper bound of its class.
        lead = millis(result.get("offset_us", "0"))
        path = (
            f"MpvBackend, kopflos (Uhr von mpv, Vorlauf {lead}; "
            f"Rendern p99 < {millis(result['render_p99_us'])})"
        )
        bound = ""
    else:
        clock = "Gerät" if result["audio"] == "device" else "Uhr simuliert"
        path = f"NullBackend, kopflos ({clock})"
        bound = "< "

    def error(key):
        return "–" if result[key] == "-" else millis(result[key])

    dropped = "–" if result["dropped"] == "-" else per_minute(result["dropped"], seconds)
    return (
        f"| {date} | {hardware} | Testbild {comma(f'{fps:.3f}')} fps, {result['seconds']} s | {path} "
        f"| {hz:g} Hz simuliert | {error('mean_us')} | {bound}{error('p99_us')} "
        f"| {per_minute(result['repeated'], seconds)} | {comma(f'{expected:.1f}')} | {dropped} |"
    )


def mpv_row(result, date, hardware):
    """One table row of an mpv run: jitter and counters in place of the error columns."""

    def number(key):
        return None if result.get(key, "-") == "-" else float(result[key])

    seconds = number("seconds") or 0
    if seconds <= 0:
        return None
    fps, hz, jitter = number("fps"), number("hz"), number("jitter")

    def count(key):
        # mpv counts mistimed frames only with a display-* mode.
        return "–" if number(key) is None else per_minute(number(key), seconds)

    source = "Testbild" if fps is None else f"Testbild {comma(f'{fps:.3f}')} fps"
    return (
        f"| {date} | {hardware} | {source}, {seconds:.0f} s | mpv `--video-sync={result.get('mode', '?')}` "
        f"| {'?' if hz is None else comma(f'{hz:.3f}')} Hz "
        f"| vsync-jitter {'–' if jitter is None else comma(f'{jitter:.4f}')} | – "
        f"| verspätet {count('delayed')}, falsch getaktet {count('mistimed')} | – | {count('dropped')} |"
    )


def run(command, env=None):
    """Runs one measurement; (result, None) or (None, why)."""
    print("+ " + " ".join(str(part) for part in command), file=sys.stderr)
    done = subprocess.run(command, capture_output=True, text=True, encoding="utf-8", errors="replace", env=env)
    result = result_line(done.stdout)
    if done.returncode != 0 or result is None:
        return None, f"exit {done.returncode}, no takt-ab line\n{done.stdout[-400:]}{done.stderr[-400:]}"
    print("takt-ab " + " ".join(f"{key}={value}" for key, value in result.items()), file=sys.stderr)
    return result, None


FILE_HEADER = (
    "| Datum | Hardware | Datei | Pfad | Läufe | Mittel | p99 | wiederholt/min | erwartet/min | verworfen/min "
    "| CPU Prozessbaum | übrige Last | Nebenlast |\n"
    "|---|---|---|---|---|---|---|---|---|---|---|---|---|"
)


class ProcessEntry(ctypes.Structure):
    """PROCESSENTRY32W of the Windows tool help API."""

    _fields_ = [
        ("size", ctypes.c_uint32),
        ("usage", ctypes.c_uint32),
        ("pid", ctypes.c_uint32),
        ("heap", ctypes.c_void_p),
        ("module", ctypes.c_uint32),
        ("threads", ctypes.c_uint32),
        ("parent", ctypes.c_uint32),
        ("priority", ctypes.c_int32),
        ("flags", ctypes.c_uint32),
        ("name", ctypes.c_wchar * 260),
    ]


def file_time(value):
    """A FILETIME (two 32 bit halves) as a count of 100 ns."""
    return (value[1] << 32) | value[0]


class ProcessTree:
    """The processor time of a process and of everything it started, on Windows.

    A handle is kept for every process once seen, so its time stays readable after it has ended and its id is not
    given to another process in between. `sample` has to be called while the processes live: a child that starts and
    ends between two calls is missed.
    """

    def __init__(self, pid):
        self.kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        self.kernel.OpenProcess.restype = ctypes.c_void_p
        self.kernel.OpenProcess.argtypes = [ctypes.c_uint32, ctypes.c_int, ctypes.c_uint32]
        self.kernel.CreateToolhelp32Snapshot.restype = ctypes.c_void_p
        self.kernel.CreateToolhelp32Snapshot.argtypes = [ctypes.c_uint32, ctypes.c_uint32]
        self.kernel.Process32FirstW.argtypes = [ctypes.c_void_p, ctypes.POINTER(ProcessEntry)]
        self.kernel.Process32NextW.argtypes = [ctypes.c_void_p, ctypes.POINTER(ProcessEntry)]
        self.kernel.GetProcessTimes.argtypes = [ctypes.c_void_p] + [ctypes.c_void_p] * 4
        self.kernel.CloseHandle.argtypes = [ctypes.c_void_p]
        self.root = pid
        self.handles = {}
        self.born = {}
        self.times = {}
        self.names = {}

    def descendants(self):
        """Takes the root and every process below it that lives now into the tree."""
        snapshot = self.kernel.CreateToolhelp32Snapshot(0x2, 0)  # TH32CS_SNAPPROCESS
        if not snapshot or snapshot == ctypes.c_void_p(-1).value:
            return
        children, names = {}, {}
        entry = ProcessEntry()
        entry.size = ctypes.sizeof(ProcessEntry)
        more = self.kernel.Process32FirstW(snapshot, ctypes.byref(entry))
        while more:
            children.setdefault(entry.parent, []).append(entry.pid)
            names[entry.pid] = entry.name
            more = self.kernel.Process32NextW(snapshot, ctypes.byref(entry))
        self.kernel.CloseHandle(snapshot)
        if self.root not in names:
            return
        todo = [(self.root, None)]
        while todo:
            pid, parent = todo.pop()
            if not self.adopt(pid, names.get(pid, "?"), parent):
                continue
            todo.extend((child, pid) for child in children.get(pid, []))

    def adopt(self, pid, name, parent):
        """Takes a process into the tree; False when it is none of ours.

        A process names its parent by an id, and the id of a parent that has ended is given out again: a process that
        is older than the one that now holds the id of its parent was started by somebody else.
        """
        if pid in self.handles:
            return True
        handle = self.kernel.OpenProcess(0x1000, 0, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
        if not handle:
            return False
        parts = [(ctypes.c_uint32 * 2)() for _ in range(4)]
        ok = self.kernel.GetProcessTimes(handle, *parts)
        born = file_time(parts[0])
        if not ok or (parent is not None and born < self.born[parent]):
            self.kernel.CloseHandle(handle)
            return False
        self.handles[pid], self.born[pid], self.names[pid] = handle, born, name
        return True

    def sample(self):
        self.descendants()
        for pid, handle in self.handles.items():
            parts = [(ctypes.c_uint32 * 2)() for _ in range(4)]
            if self.kernel.GetProcessTimes(handle, *parts):
                self.times[pid] = file_time(parts[2]) + file_time(parts[3])

    def seconds(self):
        """Processor seconds of the tree so far, and the same per program name."""
        per_name = {}
        for pid, ticks in self.times.items():
            per_name[self.names[pid]] = per_name.get(self.names[pid], 0) + ticks / 1e7
        return sum(per_name.values()), per_name

    def close(self):
        for handle in self.handles.values():
            self.kernel.CloseHandle(handle)
        self.handles = {}


def system_times():
    """(busy, total) processor time of the whole machine in 100 ns, None where it is not read."""
    if os.name != "nt":
        return None
    parts = [(ctypes.c_uint32 * 2)() for _ in range(3)]
    if not ctypes.windll.kernel32.GetSystemTimes(*parts):
        return None
    idle, kernel, user = (file_time(part) for part in parts)
    # The kernel time of the system holds its idle time.
    return kernel + user - idle, kernel + user


def wait_quiet(percent, until, window=10, windows=3):
    """Waits until the machine is below `percent` in `windows` stretches of `window` seconds in a row.

    False when that has not come by `until` (of time.monotonic).
    """
    calm = 0
    before = system_times()
    while calm < windows:
        if time.monotonic() + window > until:
            return False
        time.sleep(window)
        now = system_times()
        share = (now[0] - before[0]) * 100 / max(now[1] - before[1], 1)
        before = now
        if share >= percent and calm:
            print(f"ab-measure: busy again, {share:.0f} %", file=sys.stderr)
        calm = calm + 1 if share < percent else 0
    return True


def quiet_run(command, env, percent, until, disturbed):
    """A run on a quiet machine, as run_file; every run that was disturbed goes to `disturbed` and is done again."""
    while True:
        if not wait_quiet(percent, until):
            return None, "the machine was not quiet before --quiet-limit"
        result, why = run_file(command, env)
        if result is None:
            return None, why
        other = result.get("other_load_percent")
        if other is None:
            return None, "the load next to the run could not be read"
        if other < percent:
            return result, None
        print(f"ab-measure: not counted, {other} % of other load next to the run", file=sys.stderr)
        disturbed(result)


def run_file(command, env):
    """One run on a file: (result with the load figures, None) or (None, why)."""
    print("+ " + " ".join(str(part) for part in command), file=sys.stderr)
    before = system_times()
    started = time.monotonic()
    # Files, not pipes: nobody reads while the player runs, and a full pipe would stop it for ever.
    with tempfile.TemporaryFile() as out_file, tempfile.TemporaryFile() as err_file:
        child = subprocess.Popen(command, stdout=out_file, stderr=err_file, env=env)
        try:
            tree = ProcessTree(child.pid) if os.name == "nt" else None
            while child.poll() is None:
                if tree:
                    tree.sample()
                time.sleep(0.25)
        finally:
            # Still there only when the script was interrupted.
            if child.poll() is None:
                child.kill()
                child.wait()
        out_file.seek(0)
        err_file.seek(0)
        out = out_file.read().decode("utf-8", "replace")
        err = err_file.read().decode("utf-8", "replace")
    wall = time.monotonic() - started
    after = system_times()
    result = result_line(out)
    if child.returncode != 0 or result is None:
        if tree:
            tree.close()
        return None, f"exit {child.returncode}, no takt-ab line: {out[-400:]}{err[-400:]}"
    print("takt-ab " + " ".join(f"{key}={value}" for key, value in result.items()), file=sys.stderr)
    cores = os.cpu_count() or 1
    if tree and before and after and after[1] > before[1]:
        tree.sample()
        seconds, per_name = tree.seconds()
        tree.close()
        # Shares of all logical processors over the life of the player, start and report included.
        result["tree_cpu_percent"] = round(seconds * 100 / (wall * cores), 2)
        result["tree_cpu_seconds"] = {name: round(value, 2) for name, value in sorted(per_name.items())}
        busy = (after[0] - before[0]) * 100 / (after[1] - before[1])
        result["system_busy_percent"] = round(busy, 2)
        result["other_load_percent"] = round(max(busy - result["tree_cpu_percent"], 0), 2)
    result["wall_seconds"] = round(wall, 2)
    result["cores"] = cores
    return result, None


def spread(values, digits=1, unit=""):
    """The median of the runs, with the smallest and the largest behind it when they differ."""
    if not values:
        return "–"
    def text(value):
        return comma(f"{value:.{digits}f}")
    middle, low, high = statistics.median(values), min(values), max(values)
    if len(values) == 1 or text(low) == text(high):
        return f"{text(middle)}{unit}"
    return f"{text(middle)}{unit} ({text(low)} bis {text(high)})"


def file_row(runs, date, hardware, name, path, load):
    """One table row for the runs of one file through one path."""
    def numbers(key, scale=1.0):
        return [float(run[key]) * scale for run in runs if run.get(key, "-") != "-"]
    def rate(key):
        return [float(run[key]) * 60000 / float(run["elapsed_ms"]) for run in runs if run.get(key, "-") != "-"]
    first = runs[0]
    fps, hz = fraction(first["fps"]), fraction(first["hz"])
    expected = max(hz - fps, 0) * 60
    loop = "Schleife mit Echtzeitpriorität" if first.get("priority") == "rt" else "Schleife normal"
    if path == "own":
        label = f"eigene Pipeline, kopflos (Uhr simuliert, {loop})"
    else:
        label = f"MpvBackend, kopflos (Vorlauf {millis(first.get('offset_us', '0'))}, {loop})"
    measured = "tree_cpu_percent" in first
    cpu = spread(numbers("tree_cpu_percent"), 1, " %") if measured else "nicht gemessen"
    other = spread(numbers("other_load_percent"), 1, " %") if measured else "nicht gemessen"
    side = "keine" if load == 0 else f"{load} Prozesse"
    return (
        f"| {date} | {hardware} | {name}, {comma(f'{fps:.3f}')} fps, {first['seconds']} s | {label} "
        f"| {len(runs)} | {spread(numbers('mean_us', 0.001), 2, ' ms')} | {spread(numbers('p99_us', 0.001), 2, ' ms')} "
        f"| {spread(rate('repeated'))} | {comma(f'{expected:.1f}')} | {spread(rate('dropped'))} "
        f"| {cpu} | {other} | {side} |"
    )


def measure_files(args, date):
    """The file mode: every file through every path, `--runs` times; True when a run failed."""
    if len(args.fps) not in (1, len(args.file)):
        raise SystemExit("--file: --fps takes one rate for all files or one per file")
    rates = args.fps * len(args.file) if len(args.fps) == 1 else args.fps
    until = time.monotonic() + args.load_limit
    quiet_until = time.monotonic() + args.quiet_limit
    busy = start_load(args.load, args.load_limit)
    failed = False
    try:
        if args.load:
            time.sleep(1)
        if not args.no_header:
            print(FILE_HEADER, flush=True)
        for file, fps in zip(args.file, rates):
            for path in args.paths:
                option = "--own" if path == "own" else "--mpv"
                command = [args.player, "--headless", option, file, "--fps", fps, "--hz", args.hz[0]]
                command += ["--seconds", str(args.seconds)]
                if path == "mpv-sw" and args.mpv_early is not None:
                    command += ["--mpv-early", str(args.mpv_early)]
                runs = []

                def keep(result, number, disturbed=False):
                    if not args.raw:
                        return
                    record = {"date": date, "hardware": args.hardware, "file": file, "path": path}
                    record.update({"run": number + 1, "side_load": args.load, "result": result})
                    # Empty: what the player does by itself.
                    record["pump_priority"] = os.environ.get("TAKT_PUMP_PRIORITY", "")
                    if disturbed:
                        record["disturbed"] = True
                    with open(args.raw, "a", encoding="utf-8") as raw:
                        raw.write(json.dumps(record, ensure_ascii=False) + "\n")

                for number in range(args.runs):
                    if args.load and time.monotonic() + args.seconds > until:
                        print(f"ab-measure: {path} {file} run {number + 1}: over --load-limit", file=sys.stderr)
                        failed = True
                        break
                    if args.quiet is None:
                        result, why = run_file(command, dict(os.environ))
                    else:
                        result, why = quiet_run(
                            command, dict(os.environ), args.quiet, quiet_until, lambda run: keep(run, number, True)
                        )
                    if result is None:
                        print(f"ab-measure: {path} {file} run {number + 1}: {why}", file=sys.stderr)
                        failed = True
                        continue
                    runs.append(result)
                    keep(result, number)
                if runs:
                    name = pathlib.Path(file).name
                    print(file_row(runs, date, args.hardware, name, path, args.load), flush=True)
    finally:
        # Only the processes this script started, by their handles.
        for process in busy:
            process.kill()
    return failed


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--seconds", type=int, default=300, help="length of each run (default 300)")
    parser.add_argument("--fps", nargs="+", default=RATES, help="frame rates as N or N/D")
    parser.add_argument("--hz", nargs="+", default=["60"], help="refresh rates of the simulated display (null path)")
    parser.add_argument("--device", help="output device of the null path, a part of its name")
    parser.add_argument("--hardware", default=platform.node(), help="text of the hardware column")
    parser.add_argument("--player", default=str(ROOT / "target" / "release" / "takt-player"), help="takt-player binary")
    parser.add_argument("--mpv", action="store_true", help="measure mpv itself instead (opens a window)")
    parser.add_argument("--mpv-sw", action="store_true", help="measure libmpv through takt-player --headless --mpv")
    parser.add_argument(
        "--mpv-early",
        type=int,
        help="mpv-sw: microseconds mpv hands a frame out before its time (default: half the display period)",
    )
    parser.add_argument("--mpv-path", default="mpv", help="mpv binary (default: from PATH)")
    parser.add_argument("--no-header", action="store_true", help="rows only")
    parser.add_argument("--file", nargs="+", help="file mode: measure these files instead of the test pattern")
    parser.add_argument(
        "--paths", nargs="+", default=["own", "mpv-sw"], choices=["own", "mpv-sw"], help="file mode: the paths to run"
    )
    parser.add_argument("--clips", type=pathlib.Path, help="file mode over the clips of ab-clips.py in this folder")
    parser.add_argument("--ffmpeg", default="ffmpeg", help="--clips: ffmpeg binary that makes them (default: from PATH)")
    parser.add_argument("--runs", type=int, default=3, help="file mode: runs per file and path (default 3)")
    parser.add_argument("--load", type=int, default=0, help="file mode: busy processes next to every run (default 0)")
    parser.add_argument(
        "--load-limit", type=int, default=300, help="seconds the busy processes live at most, all runs together"
    )
    parser.add_argument(
        "--quiet", type=float, metavar="PERCENT", help="file mode: count only runs next to less other load than this"
    )
    parser.add_argument(
        "--quiet-limit", type=int, default=7200, help="--quiet: seconds after which no further run starts (default 7200)"
    )
    parser.add_argument("--raw", help="file mode: append one JSON line per run to this file")
    args = parser.parse_args()
    if not all(re.fullmatch(r"\d+(/\d+)?", rate) for rate in args.fps + args.hz):
        parser.error("--fps and --hz take rates as N or N/D")
    files = len(args.file) if args.file else 3 if args.clips else 0
    needed = files * len(args.paths) * args.runs * args.seconds
    if args.load > 0 and needed > args.load_limit:
        parser.error(f"--load: the runs take {needed} s, --load-limit is {args.load_limit} s")
    if args.quiet is not None:
        if not files:
            parser.error("--quiet belongs to the file mode (--file or --clips)")
        if args.load:
            parser.error("--quiet and --load contradict each other")
        if not 0 < args.quiet <= 100:
            parser.error("--quiet takes a share of the processors, above 0 and up to 100")
        if system_times() is None:
            parser.error("--quiet: the load of this system is not read here")

    # The rows hold umlauts; a Windows console or pipe would take its own code page.
    sys.stdout.reconfigure(encoding="utf-8")
    date = datetime.date.today().isoformat()
    failed = False
    if args.clips:
        if args.file:
            parser.error("--clips and --file: one of them names the files")
        folder = args.clips / f"{args.seconds}s"
        maker = [sys.executable, str(ROOT / "scripts" / "ab-clips.py"), str(folder)]
        made = subprocess.run(maker + ["--seconds", str(args.seconds), "--ffmpeg", args.ffmpeg], stdout=sys.stderr)
        if made.returncode != 0:
            return 1
        args.file = [str(folder / name) for name in ("1080p60-h264.mkv", "2160p60-hevc10.mkv", "2160p60-av1.mkv")]
        args.fps = ["60"]
    if args.file:
        if args.fps == RATES:
            parser.error("--file needs --fps, the rate of the files")
        if args.runs < 1 or args.load < 0:
            parser.error("--runs is at least 1, --load at least 0")
        return 1 if measure_files(args, date) else 0
    if not args.no_header:
        print(HEADER, flush=True)
    if args.mpv:
        if shutil.which(args.mpv_path) is None:
            parser.error(f"{args.mpv_path} not found")
        script = ROOT / "scripts" / "ab-mpv-stats.lua"
        for fps in args.fps:
            for mode in MPV_MODES:
                result, why = run(
                    [
                        args.mpv_path,
                        "--no-config",
                        # Only errors and the line of the script; no status line.
                        "--msg-level=all=error,ab_mpv_stats=info",
                        "--term-status-msg=",
                        f"--script={script}",
                        f"--video-sync={mode}",
                        "--ao=null",
                        "--hwdec=no",
                        "--fullscreen",
                        f"--length={args.seconds}",
                        # With a sound track: display-resample steers the audio speed.
                        pattern(fps),
                    ]
                )
                row = result and mpv_row(result, date, args.hardware)
                if row is None:
                    print(f"ab-measure: mpv {fps} {mode}: {why or 'no playback time'}", file=sys.stderr)
                    failed = True
                    continue
                print(row, flush=True)
    else:
        env = dict(os.environ)
        if args.device:
            env["TAKT_AUDIO_DEVICE"] = args.device
        for hz in args.hz:
            for fps in args.fps:
                command = [args.player, "--headless", "--fps", fps, "--hz", hz, "--seconds", str(args.seconds)]
                if args.mpv_sw:
                    command += ["--mpv", pattern(fps)]
                    if args.mpv_early is not None:
                        command += ["--mpv-early", str(args.mpv_early)]
                result, why = run(command, env)
                if result is None:
                    print(f"ab-measure: null {fps} at {hz} Hz: {why}", file=sys.stderr)
                    failed = True
                    continue
                print(null_row(result, date, args.hardware), flush=True)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
