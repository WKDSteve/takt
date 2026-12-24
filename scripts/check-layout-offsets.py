#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compares the offsets the FFmpeg bindings assert with the ones the C compiler reports for the real headers.

`crates/<crate>/layout/layout.c` prints `Type field offset` for the structures a helper reads directly; the helper's
`ffi.rs` asserts the same numbers with `offset_of!(Type, field) == N` at compile time. That pins the Rust side to
numbers, not to the headers: this script builds layout.c against `$FFMPEG_DIR/include` on the machine at hand and fails
when an asserted number differs from the printed one (the check the CI runs on macOS, where nobody measured them).

    python3 scripts/check-layout-offsets.py            # needs FFMPEG_DIR and a C compiler (cc)
    python3 scripts/check-layout-offsets.py --selftest # the comparison itself, with made-up text

Exit 0 when every asserted offset was printed and equal, 1 otherwise, 2 for wrong use.
"""
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
# (crate, the file with the asserts): every file is compared with what the layout.c of its crate prints
CRATES = [
    ("takt-demux", "src/bin/takt-demux-helper/ffi.rs"),
    ("takt-decode", "src/bin/takt-decode-helper/ffi.rs"),
    ("takt-decode", "src/bin/takt-audio-decode-helper/ffi.rs"),
]
# (type, field) as the Rust side names it -> the name layout.c prints: the Rust struct renames a reserved word, or
# names the first member of the union the C struct holds.
ALIASES = {
    ("AVCodec", "kind"): "type",
    ("AVPacketSideData", "kind"): "type",
    ("AVFrameSideData", "kind"): "type",
    ("AVChannelLayout", "mask"): "u",
}

ASSERT = re.compile(r"offset_of!\(\s*(\w+)\s*,\s*(\w+)\s*\)\s*==\s*(\d+)")
PRINTED = re.compile(r"^(AV\w+)\s+(\w+)\s+(\d+)\s*$")


CALL = re.compile(r"\boffset_of!\s*\(")
COMMENT = re.compile(r"//[^\n]*|/\*.*?\*/", re.DOTALL)


def asserted(text):
    """`{(type, field): offset}` of every `offset_of!(T, f) == N` in the text, comments left out.

    Raises ValueError when the text calls `offset_of!` more often than the pattern captured an assert: a form the
    pattern does not know (`<=`, a constant, a line break in the wrong place) would otherwise be compared with nothing.
    """
    code = COMMENT.sub("", text)
    found = ASSERT.findall(code)
    calls = len(CALL.findall(code))
    if calls != len(found):
        raise ValueError(f"{calls} offset_of! calls, but only {len(found)} are of the form offset_of!(T, f) == N")
    return {(t, f): int(n) for t, f, n in found}


def printed(text):
    """`{(type, field): offset}` of every `Type field offset` line of layout.c's output."""
    found = {}
    for line in text.splitlines():
        m = PRINTED.match(line)
        if m:
            found[(m.group(1), m.group(2))] = int(m.group(3))
    return found


def problems(asserts, real):
    """What does not hold: an asserted offset the compiler did not print, or printed differently."""
    out = []
    for (t, f), want in sorted(asserts.items()):
        key = (t, ALIASES.get((t, f), f))
        if key not in real:
            out.append(f"{t}.{f}: asserted {want}, but layout.c does not print {key[0]}.{key[1]}")
        elif real[key] != want:
            out.append(f"{t}.{f}: asserted {want}, the headers say {real[key]}")
    return out


def selftest():
    asserts = asserted("assert!(offset_of!(AVPacket, pts) == 8);\nassert!(offset_of!(AVCodec, kind) == 16);")
    assert asserts == {("AVPacket", "pts"): 8, ("AVCodec", "kind"): 16}, asserts
    real = printed("avformat 63\nAVPacket              pts                    8\nAVCodec              type 16\n")
    assert problems(asserts, real) == [], problems(asserts, real)
    # A detector that finds nothing needs a positive case: a wrong number and a missing line must both be reported.
    wrong = printed("AVPacket pts 12\nAVCodec type 16\n")
    assert len(problems(asserts, wrong)) == 1 and "headers say 12" in problems(asserts, wrong)[0]
    missing = printed("AVPacket pts 8\n")
    assert len(problems(asserts, missing)) == 1 and "does not print" in problems(asserts, missing)[0]
    # A commented-out assert is not counted, and a call the pattern does not know is an error, not a silent skip.
    commented = asserted("// assert!(offset_of!(AVPacket, dts) == 16);\nassert!(offset_of!(AVPacket, pts) == 8); /* offset_of!(A, b) == 1 */")
    assert commented == {("AVPacket", "pts"): 8}, commented
    for odd in ("assert!(offset_of!(AVPacket, pts) <= 8);", "const N: usize = offset_of!(AVPacket, pts);", "offset_of!(AVPacket, pts) == 8 && offset_of!(AVPacket, dts) >= 1"):
        try:
            asserted(odd)
        except ValueError:
            pass
        else:
            raise AssertionError(f"not reported: {odd}")
    print("selftest ok")
    return 0


def run():
    root = os.environ.get("FFMPEG_DIR")
    if not root:
        print("FFMPEG_DIR is not set", file=sys.stderr)
        return 2
    failed = False
    for crate, ffi in CRATES:
        try:
            asserts = asserted((ROOT / "crates" / crate / ffi).read_text(encoding="utf-8"))
        except ValueError as err:
            print(f"{crate}: {ffi}: {err}", file=sys.stderr)
            return 1
        if not asserts:
            print(f"{crate}: no offset_of! assert found in {ffi}: the check would pass on nothing", file=sys.stderr)
            return 1
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "layout"
            src = ROOT / "crates" / crate / "layout" / "layout.c"
            subprocess.run(["cc", f"-I{root}/include", str(src), "-o", str(exe)], check=True)
            out = subprocess.run([str(exe)], check=True, capture_output=True, text=True).stdout
        bad = problems(asserts, printed(out))
        print(f"{crate} ({Path(ffi).parent.name}): {len(asserts)} offsets asserted, {len(bad)} not as the headers say")
        for line in bad:
            print(f"  {line}")
            failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    if sys.argv[1:] == ["--selftest"]:
        sys.exit(selftest())
    if sys.argv[1:]:
        print(__doc__, file=sys.stderr)
        sys.exit(2)
    sys.exit(run())
