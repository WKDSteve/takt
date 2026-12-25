#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Makes the test files of the software decoder (takt-decode): apps/takt-player/tests/data/decode-*.

    python scripts/make-decode-clips.py [OUT_DIR]

Two seconds of a moving test picture with edges, colour and noise-free gradients (ffmpeg's `testsrc2`, 25 fps, no
sound), so that a decoder that gets a picture wrong, or hands the pictures out in the wrong order, is seen in the
bytes:

    decode-h264.mp4        H.264 in MP4, 160x90, 8 bit, with B-frames (pictures leave the decoder reordered)
    decode-hevc.mp4        HEVC in MP4, 160x90, 8 bit, with B-frames
    decode-av1.mkv         AV1 in Matroska, 160x90, 8 bit
    decode-hevc-10bit.mp4  HEVC in MP4, 130x74, 10 bit (a chroma plane of odd width and height)
    decode-av1-10bit.mkv   AV1 in Matroska, 130x74, 10 bit
    decode-vp9.webm        VP9 in WebM, 160x90, 8 bit

    decode-h264-422-10bit.mp4  H.264 in MP4, 130x74, 4:2:2, 10 bit (what cameras record)
    decode-hevc-422.mp4        HEVC in MP4, 130x74, 4:2:2, 8 bit
    decode-hevc-422-12bit.mp4  HEVC in MP4, 130x74, 4:2:2, 12 bit
    decode-hevc-12bit.mp4      HEVC in MP4, 130x74, 4:2:0, 12 bit
    decode-av1-444-10bit.mkv   AV1 in Matroska, 130x74, 4:4:4, 10 bit
    decode-vp9-444-12bit.webm  VP9 in WebM, 130x74, 4:4:4, 12 bit
    decode-hevc-gray.mp4       HEVC in MP4, 130x74, luma alone: a pixel format Takt does not show

Every file has a keyframe every second and names the BT.709 matrix, primaries and transfer function and the
limited range: in the bitstream of the H.264 and HEVC files, in the container alone for AV1 and VP9 (so a frame
of those must take them from the container). The tests compare each decoded picture with what the `ffmpeg` program decodes from the same file, byte for byte, and with what libmpv shows of it (PSNR).

The files are kept in the repository (about 40 kB each), so the tests need no encoder: this script is how they were
made and how they are made again. Needs ffmpeg in PATH (lavfi, libx264, libx265 with 10 and 12 bit, libsvtav1,
libaom-av1, libvpx-vp9). Exit 1 when
ffmpeg fails.
"""

import pathlib
import shutil
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
DEFAULT = ROOT / "apps" / "takt-player" / "tests" / "data"
SECONDS = 2
FPS = 25
COLOUR = "colorprim=bt709:transfer=bt709:colormatrix=bt709:range=limited"
X265 = "log-level=error:bframes=2:keyint=25:min-keyint=25:scenecut=0:open-gop=0:" + COLOUR
SVTAV1 = "lp=1"
# name: size, pixel format, the encoder and its options.
CASES = {
    "decode-h264.mp4": ("160x90", "yuv420p", ["-c:v", "libx264", "-preset", "slow", "-crf", "20", "-bf", "2", "-x264-params", COLOUR]),
    "decode-hevc.mp4": ("160x90", "yuv420p", ["-c:v", "libx265", "-preset", "medium", "-crf", "22", "-x265-params", X265]),
    "decode-av1.mkv": ("160x90", "yuv420p", ["-c:v", "libsvtav1", "-preset", "6", "-crf", "28", "-svtav1-params", SVTAV1]),
    "decode-hevc-10bit.mp4": (
        "130x74",
        "yuv420p10le",
        ["-c:v", "libx265", "-preset", "medium", "-crf", "22", "-x265-params", X265],
    ),
    "decode-av1-10bit.mkv": (
        "130x74",
        "yuv420p10le",
        ["-c:v", "libsvtav1", "-preset", "6", "-crf", "28", "-svtav1-params", SVTAV1],
    ),
    "decode-vp9.webm": (
        "160x90",
        "yuv420p",
        ["-c:v", "libvpx-vp9", "-crf", "30", "-b:v", "0", "-row-mt", "0", "-threads", "1", "-keyint_min", "25"],
    ),
}


VP9 = ["-c:v", "libvpx-vp9", "-crf", "34", "-b:v", "0", "-row-mt", "0", "-threads", "1", "-keyint_min", "25"]
AOM = ["-c:v", "libaom-av1", "-crf", "34", "-b:v", "0", "-cpu-used", "4", "-threads", "1", "-keyint_min", "25"]


def hevc(pixel_format):
    return ("130x74", pixel_format, ["-c:v", "libx265", "-preset", "medium", "-crf", "26", "-x265-params", X265])


CASES |= {
    "decode-h264-422-10bit.mp4": (
        "130x74",
        "yuv422p10le",
        ["-c:v", "libx264", "-preset", "slow", "-crf", "24", "-bf", "2", "-x264-params", COLOUR],
    ),
    "decode-hevc-422.mp4": hevc("yuv422p"),
    "decode-hevc-422-12bit.mp4": hevc("yuv422p12le"),
    "decode-hevc-12bit.mp4": hevc("yuv420p12le"),
    "decode-av1-444-10bit.mkv": ("130x74", "yuv444p10le", AOM),
    "decode-vp9-444-12bit.webm": ("130x74", "yuv444p12le", VP9),
    "decode-hevc-gray.mp4": hevc("gray"),
}


def command(out, size, pixel_format, encoder):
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
        f"testsrc2=size={size}:rate={FPS}",
        "-t",
        str(SECONDS),
        *encoder,
        "-pix_fmt",
        pixel_format,
        "-g",
        str(FPS),
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-color_range",
        "tv",
        # No encoder version and no date in the file.
        "-fflags",
        "+bitexact",
        "-flags:v",
        "+bitexact",
        str(out),
    ]


def name_in_container(target):
    """Copies the file once more with the primaries and the transfer named in the container only.

    SVT-AV1 and libvpx-vp9 as ffmpeg drives them leave the primaries and the transfer out of the bitstream (the
    matrix and the range stay in it), so these files say them in the Matroska colour element alone: the frames must
    carry them anyway (`Intake::container_color`)."""
    named = target.with_name("named-" + target.name)
    call = [
        "ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", str(target), "-c", "copy",
        "-color_primaries", "bt709", "-color_trc", "bt709", "-fflags", "+bitexact", "-flags:v", "+bitexact",
        str(named),
    ]
    done = subprocess.run(call, check=False)
    if done.returncode != 0 or not named.is_file():
        return False
    named.replace(target)
    return True


def main():
    out = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else DEFAULT
    if shutil.which("ffmpeg") is None:
        print("make-decode-clips: ffmpeg not found in PATH", file=sys.stderr)
        return 1
    out.mkdir(parents=True, exist_ok=True)
    for name, (size, pixel_format, encoder) in CASES.items():
        target = out / name
        done = subprocess.run(command(target, size, pixel_format, encoder), check=False)
        if done.returncode != 0 or not target.is_file():
            print(f"make-decode-clips: ffmpeg failed for {name} ({done.returncode})", file=sys.stderr)
            return 1
        if target.suffix in (".mkv", ".webm") and not name_in_container(target):
            print(f"make-decode-clips: ffmpeg failed to name the colour of {name}", file=sys.stderr)
            return 1
        print(f"make-decode-clips: {target} ({target.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
