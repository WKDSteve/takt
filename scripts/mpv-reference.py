#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Makes the picture mpv shows of the HDR10 test file: apps/takt-player/tests/data/hdr10-metadata-mpv.ppm.

    python scripts/mpv-reference.py [CLIP [OUT_FILE]]

The reference of the test `an_hdr10_file_comes_out_as_mpv_shows_it` (apps/takt-player/src/compare.rs): the first
frame of the clip, rendered by `--vo=gpu-next` (libplacebo) for a BT.709 display of 203 nits and gamma 2.4, tone mapped
with the curve of Report ITU-R BT.2390 and the peak the file states. The knee of that curve is where the report has it
(`--tone-mapping-param=0.5`; the default of libplacebo is 1.0), colours outside BT.709 are clipped as in takt-gpu, and
nothing is dithered.

mpv renders into a window only: a minimised one without focus is open for about two seconds. Needs mpv and ffmpeg in
PATH and a GPU. Exit 1 when one of them fails.
"""

import pathlib
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
DATA = ROOT / "apps" / "takt-player" / "tests" / "data"

SHOT = """
mp.register_event("file-loaded", function()
  mp.add_timeout(1.0, function()
    mp.commandv("screenshot-to-file", mp.get_opt("out"), "video")
    mp.commandv("quit")
  end)
end)
"""

OPTIONS = [
    "--no-config",
    "--window-minimized=yes",
    "--focus-on=never",
    "--no-border",
    "--no-input-default-bindings",
    "--input-cursor=no",
    "--osc=no",
    "--pause",
    "--vo=gpu-next",
    "--tone-mapping=bt.2390",
    "--tone-mapping-param=0.5",
    "--hdr-compute-peak=no",
    "--target-prim=bt.709",
    "--target-trc=gamma2.4",
    "--target-peak=203",
    "--gamut-mapping-mode=clip",
    "--cscale=bilinear",
    "--dither=no",
    "--screenshot-format=png",
    "--screenshot-tag-colorspace=no",
]


def run(command):
    return subprocess.run(command, stdout=subprocess.DEVNULL, timeout=60, check=False).returncode == 0


def main():
    clip = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else DATA / "hdr10-metadata.mkv"
    out = pathlib.Path(sys.argv[2]) if len(sys.argv) > 2 else DATA / "hdr10-metadata-mpv.ppm"
    with tempfile.TemporaryDirectory() as scratch:
        script = pathlib.Path(scratch) / "shot.lua"
        script.write_text(SHOT, encoding="utf-8")
        png = pathlib.Path(scratch) / "shot.png"
        if not run(["mpv", *OPTIONS, f"--script={script}", f"--script-opts=out={png.as_posix()}", str(clip)]):
            return 1
        ppm = ["-frames:v", "1", "-pix_fmt", "rgb24", "-f", "image2pipe", "-c:v", "ppm"]
        if not png.is_file() or not run(["ffmpeg", "-loglevel", "error", "-y", "-i", str(png), *ppm, str(out)]):
            return 1
    print(f"{out} ({out.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
