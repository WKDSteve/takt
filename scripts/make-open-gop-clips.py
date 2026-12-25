#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Makes the test files with open groups of pictures: apps/takt-player/tests/data/open-gop-{hevc,h264}.mkv.

    python scripts/make-open-gop-clips.py [OUT-DIR]

Six seconds of a flat grey picture (64x64, 30 fps, three B-frames) with a keyframe every 30 pictures and silence
next to it (FLAC, stereo, 48 kHz). The groups are open: every keyframe but the first is no IDR picture (HEVC: a CRA
picture, H.264: an I picture with a recovery point), and the pictures that follow it in the file but come before it
in time refer to the group before. A reader that leaves out groups and goes on from such a keyframe hands the
decoder pictures whose references are gone; the test of takt-decode checks that none of them is shown wrong.

The grey of a frame is its number modulo 23: frame N is written as 16 + (N mod 23) * 9 in full range. 23 shares no
factor with the 30 pictures of a group, so a picture predicted from the same place in another group has another grey.

The files are kept in the repository, so the tests need no encoder: this script is how they were made and how they
are made again. Needs ffmpeg in PATH (lavfi, libx264, libx265). Exit 1 when ffmpeg fails.
"""

import pathlib
import shutil
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
DEFAULT = ROOT / "apps" / "takt-player" / "tests" / "data"
SECONDS = 6
FPS = 30
GOP = 30
PERIOD = 23
STEP = 9

SHAPE = f"open-gop=1:keyint={GOP}:min-keyint={GOP}:bframes=3:b-adapt=0:scenecut=0"
CODECS = {
    "open-gop-hevc.mkv": ["-c:v", "libx265", "-preset", "medium", "-crf", "8", "-x265-params", SHAPE + ":log-level=error"],
    "open-gop-h264.mkv": ["-c:v", "libx264", "-preset", "medium", "-crf", "8", "-x264-params", SHAPE],
}


def command(out, codec):
    """The ffmpeg call as an argument list: no shell reads the filter expressions."""
    return [
        "ffmpeg",
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        f"nullsrc=size=64x64:rate={FPS},format=gray,geq=lum='16+mod(N,{PERIOD})*{STEP}',format=yuv420p",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=channel_layout=stereo:sample_rate=48000",
        "-t",
        str(SECONDS),
        *codec,
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "flac",
        # No encoder version and no date in the file: two runs give the same bytes with the same ffmpeg.
        "-fflags",
        "+bitexact",
        "-flags:v",
        "+bitexact",
        "-flags:a",
        "+bitexact",
        str(out),
    ]


def main():
    out = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else DEFAULT
    if shutil.which("ffmpeg") is None:
        print("make-open-gop-clips: ffmpeg not found in PATH", file=sys.stderr)
        return 1
    out.mkdir(parents=True, exist_ok=True)
    for name, codec in CODECS.items():
        done = subprocess.run(command(out / name, codec), check=False)
        if done.returncode != 0:
            print(f"make-open-gop-clips: ffmpeg failed for {name}", file=sys.stderr)
            return 1
        print(out / name)
    return 0


if __name__ == "__main__":
    sys.exit(main())
