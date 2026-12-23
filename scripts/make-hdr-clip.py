#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Makes the HDR10 test file with metadata: apps/takt-player/tests/data/hdr10-metadata.mkv.

    python scripts/make-hdr-clip.py [OUT_FILE]

160x96, 10 bit, BT.2020 PQ, limited range, five equal frames, HEVC without loss, so every code value is the one
written here. From top to bottom, 32 rows each:

    eight colour bars at 203 nits (white, yellow, cyan, green, magenta, red, blue, black)
    the same bars at 1000 nits
    a grey wedge of sixteen steps from black to 2000 nits, equal steps of the PQ signal

What the file says about itself: mastered on a display of 0.005 to 4000 nits (SMPTE ST 2086), brightest pixel 2000
nits, brightest frame average 400 nits (CTA-861.3), chroma samples on the top left luma pixel (H.273
ChromaLocType 2). All of it is in the bitstream (SEI, VUI) and in the header of the Matroska file.

The file is kept in the repository, so the tests need no encoder: this script is how it was made and how it is made
again. Needs ffmpeg in PATH (libx265). Exit 1 when ffmpeg fails.
"""

import pathlib
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
DEFAULT = ROOT / "apps" / "takt-player" / "tests" / "data" / "hdr10-metadata.mkv"
WIDTH, HEIGHT, FRAMES = 160, 96, 5
BARS = [(1, 1, 1), (1, 1, 0), (0, 1, 1), (0, 1, 0), (1, 0, 1), (1, 0, 0), (0, 0, 1), (0, 0, 0)]
WEDGE = 16


def pq(nits):
    """Light in nits to the PQ signal 0..1 (SMPTE ST 2084)."""
    p = (nits / 10000) ** 0.1593017578125
    return ((0.8359375 + 18.8515625 * p) / (1 + 18.6875 * p)) ** 78.84375


def codes(rgb):
    """R'G'B' to the 10-bit limited codes of BT.2020 with non-constant luminance."""
    kr, kb = 0.2627, 0.0593
    red, green, blue = rgb
    luma = kr * red + (1 - kr - kb) * green + kb * blue
    return (
        round(64 + 876 * luma),
        round(512 + 896 * (blue - luma) / (2 * (1 - kb))),
        round(512 + 896 * (red - luma) / (2 * (1 - kr))),
    )


def pixel(x, y):
    if y < HEIGHT // 3 * 2:
        level = pq(203 if y < HEIGHT // 3 else 1000)
        return codes([c * level for c in BARS[x * len(BARS) // WIDTH]])
    step = x * WEDGE // WIDTH
    return codes([pq(2000) * step / (WEDGE - 1)] * 3)


def picture():
    """The planes of one frame; a chroma sample is the one of its top left luma pixel."""
    rows = [[pixel(x, y) for x in range(WIDTH)] for y in range(HEIGHT)]
    planes = [[p[0] for row in rows for p in row]]
    for plane in (1, 2):
        planes.append([p[plane] for row in rows[::2] for p in row[::2]])
    return b"".join(v.to_bytes(2, "little") for plane in planes for v in plane)


def ffmpeg(arguments, data=None):
    """Runs ffmpeg with an argument list: no shell reads the parameters."""
    command = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", *arguments]
    return subprocess.run(command, input=data, check=False).returncode == 0


def main():
    out = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else DEFAULT
    out.parent.mkdir(parents=True, exist_ok=True)
    shared = "log-level=error:lossless=1:repeat-headers=1:chromaloc=2"
    metadata = (
        "hdr10=1:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:range=limited"
        ":master-display=G(8500,39850)B(6550,2300)R(35400,14600)WP(15635,16450)L(40000000,50):max-cll=2000,400"
    )
    raw = ["-f", "rawvideo", "-pix_fmt", "yuv420p10le", "-s", f"{WIDTH}x{HEIGHT}", "-r", "25"]
    tags = ["-color_primaries", "bt2020", "-color_trc", "smpte2084", "-colorspace", "bt2020nc", "-color_range", "tv"]
    with tempfile.TemporaryDirectory() as scratch:
        first = str(pathlib.Path(scratch) / "first.mkv")
        # The first pass puts the metadata into the bitstream. The second decodes it, and only what a decoder hands
        # to the encoder reaches the header of the container as well.
        encode = ["-c:v", "libx265", "-x265-params"]
        done = ffmpeg([*raw, *tags, "-i", "-", *encode, f"{shared}:{metadata}", first], picture() * FRAMES)
        if not done or not ffmpeg(["-i", first, *encode, shared, "-bitexact", str(out)]):
            return 1
    print(f"{out} ({out.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
