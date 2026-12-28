#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Puts the files of a test sheet into the folder of its run (.testing.lua, `prepare`).

    python scripts/sheet-prepare.py film <folder>       # film.mkv: the test clip, a minute long
    python scripts/sheet-prepare.py two <folder>        # the same, and second.mkv: the clip, half as long
    python scripts/sheet-prepare.py broken <folder>     # the same, and broken.mkv: a text with the ending of a film
    python scripts/sheet-prepare.py sidecar <folder>    # the same, and film.srt beside the film
    python scripts/sheet-prepare.py hdr10|hlg|sd <folder>  # film.mkv: colour bars with the tags of that kind of file
    python scripts/sheet-prepare.py list <folder>       # film.mkv, second.mkv and list.m3u: both and an address
    python scripts/sheet-prepare.py folder <folder>     # media/a.mkv (half as long), media/b.mkv and a text file
    python scripts/sheet-prepare.py chapters <folder>   # film.mkv and film.chapters.vtt beside it

What a hand run did by dropping files: the folder is the `${temp}` of the run, removed afterwards, and the app of the
sheet is started with the files in it. The clip is the one of the tests (scripts/make-test-clip.py: the pattern, a
tone, the subtitle tracks "deu" and "eng"), but a minute long: the three seconds of the file in the repository are
over before a window that starts on a busy machine is paused, and a file at its end has no tracks.

Needs ffmpeg in PATH, as make-test-clip.py does. Exit 1 when the clip cannot be made, 2 for another call.
"""

import pathlib
import subprocess
import sys

SCRIPTS = pathlib.Path(__file__).resolve().parent
SECONDS = 60
# Another length than the film: the bar of the player shows it, so a sheet sees which of the two plays.
SECOND_SECONDS = 30
# One line over the whole clip, so that a picture taken at any time shows it.
SIDECAR = "1\n00:00:00,000 --> 00:01:00,000\nbeside the film\n"


# Two lines that are files of the folder, one that is an address and is skipped.
PLAYLIST = "film.mkv\nsecond.mkv\nhttp://example.test/third.mkv\n"
CHAPTERS = (
    "WEBVTT\n\n"
    "00:00:00.000 --> 00:00:20.000\nOpening\n\n"
    "00:00:20.000 --> 00:00:40.000\nMiddle\n\n"
    "00:00:40.000 --> 00:01:00.000\nEnd\n"
)


def make_clip(path, seconds):
    """True when scripts/make-test-clip.py made the clip."""
    made = subprocess.run(
        [sys.executable, str(SCRIPTS / "make-test-clip.py"), str(path), str(seconds)],
        check=False,
    )
    return made.returncode == 0


# What the colour sheets play: the bars of lavfi, tagged in the bitstream like a file of that kind (x264 writes the
# tags into the headers, the picture is the same). 10 bit for the two HDR kinds. The stream states no mastering display
# and no MaxCLL: the pipeline takes 1000 nits then, and the overlay says "not stated".
COLOUR = {
    "hdr10": ("yuv420p10le", "colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc"),
    "hlg": ("yuv420p10le", "colorprim=bt2020:transfer=arib-std-b67:colormatrix=bt2020nc"),
    "sd": ("yuv420p", "colorprim=bt470bg:transfer=smpte170m:colormatrix=bt470bg"),
}


def make_colour_clip(path, kind):
    """True when ffmpeg made the colour bars of `kind`, a minute long (SECONDS, like the test clip)."""
    pixel_format, tags = COLOUR[kind]
    made = subprocess.run(
        [
            "ffmpeg", "-hide_banner", "-loglevel", "error", "-y",
            "-f", "lavfi", "-i", "smptebars=size=320x180:rate=25",
            "-t", str(SECONDS), "-pix_fmt", pixel_format,
            "-c:v", "libx264", "-x264-params", tags, str(path),
        ],
        check=False,
    )
    return made.returncode == 0


def main():
    if len(sys.argv) != 3 or sys.argv[1] not in ("film", "two", "broken", "sidecar", "list", "folder", "chapters", *COLOUR):
        print(__doc__, file=sys.stderr)
        return 2
    kind = sys.argv[1]
    folder = pathlib.Path(sys.argv[2])
    folder.mkdir(parents=True, exist_ok=True)
    if kind in COLOUR:
        return 0 if make_colour_clip(folder / "film.mkv", kind) else 1
    if kind == "folder":
        media = folder / "media"
        media.mkdir(exist_ok=True)
        (media / "notes.txt").write_text("no film\n", encoding="utf-8", newline="\n")
        made = make_clip(media / "a.mkv", SECOND_SECONDS) and make_clip(media / "b.mkv", SECONDS)
        return 0 if made else 1
    if not make_clip(folder / "film.mkv", SECONDS):
        return 1
    if kind == "list":
        if not make_clip(folder / "second.mkv", SECOND_SECONDS):
            return 1
        (folder / "list.m3u").write_text(PLAYLIST, encoding="utf-8", newline="\n")
    if kind == "chapters":
        (folder / "film.chapters.vtt").write_text(CHAPTERS, encoding="utf-8", newline="\n")
    if kind == "two" and not make_clip(folder / "second.mkv", SECOND_SECONDS):
        return 1
    if kind == "broken":
        (folder / "broken.mkv").write_text("this is no film\n", encoding="utf-8", newline="\n")
    if kind == "sidecar":
        (folder / "film.srt").write_text(SIDECAR, encoding="utf-8", newline="\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
