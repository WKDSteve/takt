#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Makes the test files for the side data of packets (takt-demux, takt-decode): apps/takt-player/tests/data/side-*.

    python scripts/make-side-data-clips.py [OUT_DIR]

    side-extradata.mp4  H.264 in MP4: ten pictures of 160x90, then 25 of 128x72. The track has two sample descriptions
                        (`stsd` entries), each with its own `avcC`, and the parameter sets are nowhere else: a decoder
                        that is not told of the change cannot decode the second part. A second track with a tenth of
                        a second of AAC starts at 0.8 s: libavformat reads that far while it opens the file, past
                        the change.
    side-skip.mkv       Opus in Matroska, 24500 samples at 48 kHz: the codec delay at the start and the padding of the
                        last packet are samples to throw away.

ffmpeg's muxer writes one sample description per track, so the first file is put together here: ffmpeg encodes the two
parts as two MP4 files, and this script joins their sample tables and their data under one track.

The files are kept in the repository (a few kB each), so the tests need no encoder: this script is how they were made
and how they are made again. Needs ffmpeg in PATH (lavfi, libx264, libopus). Exit 1 when ffmpeg fails.
"""

import pathlib
import shutil
import struct
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
DEFAULT = ROOT / "apps" / "takt-player" / "tests" / "data"
FPS = 25
FRAMES = (10, 25)
SIZES = ("160x90", "128x72")
CONTAINERS = {b"moov", b"trak", b"mdia", b"minf", b"stbl", b"edts"}
BITEXACT = ["-fflags", "+bitexact", "-flags:v", "+bitexact", "-flags:a", "+bitexact"]


def ffmpeg(args, out):
    """Runs ffmpeg with an argument list: no shell reads the filter expressions."""
    command = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", *args, *BITEXACT, str(out)]
    done = subprocess.run(command, check=False)
    if done.returncode != 0 or not out.is_file():
        raise RuntimeError(f"ffmpeg failed for {out.name} ({done.returncode})")


def half(size, frames, out):
    """`frames` pictures of a moving test picture with B-frames and one keyframe."""
    source = ["-f", "lavfi", "-i", f"testsrc2=size={size}:rate={FPS}", "-frames:v", str(frames)]
    colour = "colorprim=bt709:transfer=bt709:colormatrix=bt709:range=limited"
    codec = ["-c:v", "libx264", "-preset", "slow", "-crf", "24", "-bf", "2", "-g", str(FPS), "-x264-params", colour]
    ffmpeg([*source, *codec, "-pix_fmt", "yuv420p"], out)


def boxes(data):
    """The boxes in `data` as a list of [type, payload]; the payload of a container is such a list again."""
    out, at = [], 0
    while at < len(data):
        size, kind = struct.unpack_from(">I4s", data, at)
        if size < 8:
            raise RuntimeError(f"box {kind} of size {size}: not a file of this script")
        payload = data[at + 8 : at + size]
        out.append([kind, boxes(payload) if kind in CONTAINERS else payload])
        at += size
    return out


def write(tree):
    out = b""
    for kind, payload in tree:
        body = write(payload) if isinstance(payload, list) else payload
        out += struct.pack(">I4s", len(body) + 8, kind) + body
    return out


def find(tree, *path):
    """The box at `path`, to be read and changed in place."""
    box = next(b for b in tree if b[0] == path[0])
    return find(box[1], *path[1:]) if path[1:] else box


def rows(table, width):
    """The rows of a sample table (version and flags, a count, then rows of `width` numbers)."""
    count = struct.unpack_from(">I", table, 4)[0]
    numbers = struct.unpack_from(f">{count * width}I", table, 8)
    return [numbers[i : i + width] for i in range(0, len(numbers), width)]


def table(content):
    return struct.pack(">II", 0, len(content)) + b"".join(struct.pack(f">{len(r)}I", *r) for r in content)


def longer(payload, more, offset):
    """The version 0 box `payload` with the 32-bit duration at `offset` of the box `more` added to its own."""
    value = sum(struct.unpack_from(">I", box, offset)[0] for box in (payload, more))
    return payload[:offset] + struct.pack(">I", value) + payload[offset + 4 :]


def join(first, second, sound):
    """One MP4 whose video track is the track of `first` followed by that of `second`, next to that of `sound`."""
    one, two, three = boxes(first), boxes(second), boxes(sound)
    stbl = [find(tree, b"moov", b"trak", b"mdia", b"minf", b"stbl")[1] for tree in (one, two, three)]
    tables = [{kind: payload for kind, payload in s} for s in stbl]
    sizes = [struct.unpack_from(f">{len(t[b'stsz']) // 4 - 3}I", t[b"stsz"], 12) for t in tables]
    data = [find(tree, b"mdat")[1] for tree in (one, two, three)]
    if any(sum(s) > len(d) for s, d in zip(sizes, data)):
        raise RuntimeError("the samples do not lie in one piece")
    # The samples end the data; what lies before them is the note of the encoder ffmpeg may put there.
    data = [d[len(d) - sum(s) :] for s, d in zip(sizes, data)]
    count = len(sizes[0])

    def both(kind, width, shift=0):
        shifted = [(r[0] + shift, *r[1:]) for r in rows(tables[1][kind], width)]
        return table([*rows(tables[0][kind], width), *shifted])

    new = {
        b"stsd": struct.pack(">II", 0, 2) + tables[0][b"stsd"][8:] + tables[1][b"stsd"][8:],
        b"stts": both(b"stts", 2),
        b"ctts": both(b"ctts", 2),
        b"stss": both(b"stss", 1, count),
        # Two chunks: all samples of a half, with the description of that half.
        b"stsc": table([(1, count, 1), (2, len(sizes[1]), 2)]),
        b"stsz": struct.pack(">III", 0, 0, count + len(sizes[1])) + struct.pack(f">{count + len(sizes[1])}I", *sizes[0], *sizes[1]),
    }
    head = [box for box in one if box[0] == b"ftyp"]
    moov = find(one, b"moov")
    kept = [[kind, new.get(kind, payload)] for kind, payload in stbl[0] if kind in {*new, b"stco"}]
    find(one, b"moov", b"trak", b"mdia", b"minf", b"stbl")[1] = kept
    moov[1] = [box for box in moov[1] if box[0] != b"udta"]
    for path, offset in (((b"mvhd",), 16), ((b"trak", b"tkhd"), 20), ((b"trak", b"mdia", b"mdhd"), 16), ((b"trak", b"edts", b"elst"), 8)):
        box = find(moov[1], *path)
        box[1] = longer(box[1], find(two, b"moov", *path)[1], offset)
    track = find(three, b"moov", b"trak")
    number = find(track[1], b"tkhd")
    number[1] = number[1][:12] + struct.pack(">I", 2) + number[1][16:]
    late = find(track[1], b"mdia", b"minf", b"stbl", b"stco")
    if len(rows(late[1], 1)) != 1:
        raise RuntimeError("the sound does not lie in one chunk")
    # The offsets of the chunks do not change the size of their table: measure, then fill them in.
    chunks = find(one, b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stco")
    chunks[1] = table([(0,), (0,)])
    moov[1].append(track)
    start = len(write([*head, moov])) + 8
    chunks[1] = table([(start,), (start + len(data[0]),)])
    late[1] = table([(start + len(data[0]) + len(data[1]),)])
    return write([*head, moov, [b"mdat", b"".join(data)]])


def main():
    out = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else DEFAULT
    if shutil.which("ffmpeg") is None:
        print("make-side-data-clips: ffmpeg not found in PATH", file=sys.stderr)
        return 1
    out.mkdir(parents=True, exist_ok=True)
    try:
        with tempfile.TemporaryDirectory() as temp:
            halves = [pathlib.Path(temp) / f"{size}.mp4" for size in SIZES]
            for size, frames, path in zip(SIZES, FRAMES, halves):
                half(size, frames, path)
            late = pathlib.Path(temp) / "late.mp4"
            tone = ["-itsoffset", "0.8", "-f", "lavfi", "-t", "0.1", "-i", "sine=frequency=440:sample_rate=48000"]
            # The edit list counts in the time scale of the film: that of the pictures.
            ffmpeg([*tone, "-c:a", "aac", "-b:a", "64k", "-movie_timescale", "1000"], late)
            parts = [path.read_bytes() for path in (*halves, late)]
            (out / "side-extradata.mp4").write_bytes(join(*parts))
        sound = ["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000", "-af", "atrim=end_sample=24500"]
        ffmpeg([*sound, "-c:a", "libopus", "-b:a", "32k"], out / "side-skip.mkv")
    except RuntimeError as err:
        print(f"make-side-data-clips: {err}", file=sys.stderr)
        return 1
    for name in ("side-extradata.mp4", "side-skip.mkv"):
        print(f"make-side-data-clips: {out / name} ({(out / name).stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
