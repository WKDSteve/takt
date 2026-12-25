#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Makes the three clips of the table in docs/reviews/phase-1.md, from a test pattern and a sine tone.

    python scripts/ab-clips.py DIR                 # 30 s each, with the ffmpeg in PATH
    python scripts/ab-clips.py DIR --seconds 60 --ffmpeg C:/ffmpeg/bin/ffmpeg.exe

Writes `1080p60-h264.mkv`, `2160p60-hevc10.mkv` and `2160p60-av1.mkv` into DIR and prints, per clip, the encoder that
made it: an LGPL build of FFmpeg has no x264 and no x265, so the first encoder of a list that this ffmpeg has and that
works on this machine is taken (a hardware encoder needs its graphics processor). The clips only have to be decoded
the same way by every path that is measured; how they were encoded is named in the table, since it sets the bit rate
and with it the work of the decoder. A clip that exists is kept.

Exit 1 when a clip cannot be made with any encoder of its list.
"""

import argparse
import pathlib
import subprocess
import sys

# Per clip: name, size, pixel format of the source, and the encoders to try with their options.
CLIPS = [
    (
        "1080p60-h264.mkv",
        "1920x1080",
        "yuv420p",
        [
            ("libx264", ["-preset", "veryfast", "-b:v", "8M"]),
            ("libopenh264", ["-b:v", "8M"]),
            ("h264_nvenc", ["-b:v", "8M"]),
            ("h264_mf", ["-b:v", "8M"]),
        ],
    ),
    (
        "2160p60-hevc10.mkv",
        "3840x2160",
        "yuv420p10le",
        [
            ("libx265", ["-preset", "ultrafast", "-b:v", "20M"]),
            ("hevc_nvenc", ["-pix_fmt", "p010le", "-profile:v", "main10", "-b:v", "20M"]),
            ("hevc_amf", ["-pix_fmt", "p010le", "-profile:v", "main10", "-b:v", "20M"]),
            ("hevc_qsv", ["-pix_fmt", "p010le", "-profile:v", "main10", "-b:v", "20M"]),
        ],
    ),
    (
        "2160p60-av1.mkv",
        "3840x2160",
        "yuv420p",
        [
            ("libsvtav1", ["-preset", "12", "-b:v", "12M"]),
            ("av1_nvenc", ["-b:v", "12M"]),
            ("av1_amf", ["-b:v", "12M"]),
            ("av1_qsv", ["-b:v", "12M"]),
        ],
    ),
]


def encoders(ffmpeg):
    """The names of the encoders this ffmpeg was built with."""
    listed = subprocess.run([ffmpeg, "-hide_banner", "-encoders"], capture_output=True, text=True, check=True)
    return {line.split()[1] for line in listed.stdout.splitlines() if len(line.split()) > 1}


def make(ffmpeg, target, size, pix_fmt, encoder, options, seconds):
    """Runs one encode; True when the clip is there afterwards.

    It gets its name when it is whole: a clip that exists is kept, and half of one would be measured from then on.
    """
    part = target.with_name("part-" + target.name)
    command = [ffmpeg, "-hide_banner", "-loglevel", "error", "-y"]
    command += ["-f", "lavfi", "-i", f"testsrc2=size={size}:rate=60,format={pix_fmt}"]
    command += ["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"]
    command += ["-t", str(seconds), "-c:v", encoder, "-g", "120"] + options
    command += ["-c:a", "aac", "-b:a", "128k", str(part)]
    done = subprocess.run(command, capture_output=True, text=True)
    if done.returncode != 0 or not part.is_file() or part.stat().st_size == 0:
        part.unlink(missing_ok=True)
        return False
    part.replace(target)
    return True


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("dir", type=pathlib.Path, help="where the clips go")
    parser.add_argument("--seconds", type=int, default=30, help="length of each clip (default 30)")
    parser.add_argument("--ffmpeg", default="ffmpeg", help="ffmpeg binary (default: from PATH)")
    args = parser.parse_args()
    args.dir.mkdir(parents=True, exist_ok=True)
    have = encoders(args.ffmpeg)
    failed = False
    for name, size, pix_fmt, choices in CLIPS:
        target = args.dir / name
        if target.is_file():
            print(f"{name}: kept ({target.stat().st_size} bytes)")
            continue
        made = None
        for encoder, options in choices:
            if encoder in have and make(args.ffmpeg, target, size, pix_fmt, encoder, options, args.seconds):
                made = encoder
                break
        if made is None:
            print(f"{name}: no encoder of {[c[0] for c in choices]} works here", file=sys.stderr)
            failed = True
            continue
        print(f"{name}: {made}, {args.seconds} s, {target.stat().st_size} bytes")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
