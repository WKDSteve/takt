#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Builds the LGPL FFmpeg 9.0 the demux and decode helpers link on macOS, and the dav1d it decodes AV1 with, from
# their sources at commits pinned by the caller (no vorgebautes LGPL archive exists for macOS; Homebrew's FFmpeg is a
# GPL build and its major version moves without a change in this repository). Used by the job `ffmpeg` of ci.yml,
# part 3, and by hand (docs/BUILD.md, section macOS).
#
#   FFMPEG_COMMIT=<40 hex> DAV1D_COMMIT=<40 hex> sh scripts/build-ffmpeg-macos.sh <prefix>
#
# <prefix> becomes the FFMPEG_DIR: include/, lib/ (libavutil.dylib ...) and bin/ (ffmpeg, ffprobe, which the tests
# compare with). FFmpeg is configured without --enable-gpl and without --enable-nonfree, with --enable-version3 (the
# state the BtbN builds report: "LGPL version 3 or later"), shared, with libdav1d and zlib and nothing else the build
# machine happens to have (--disable-autodetect). Needs git, a C compiler, make, meson, ninja, nasm (x86_64 only) and
# pkg-config. Both sources are cloned at the tag the caller names and used only when HEAD is the pinned commit.

set -eu

prefix=${1:?usage: build-ffmpeg-macos.sh <prefix>}
: "${FFMPEG_COMMIT:?}" "${FFMPEG_TAG:?}" "${DAV1D_COMMIT:?}" "${DAV1D_TAG:?}"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
jobs=$(sysctl -n hw.ncpu 2>/dev/null || echo 4)

# A clone of <url> at <tag>, refused unless its HEAD is exactly <commit>.
fetch_pinned() {
    url=$1 tag=$2 commit=$3 dir=$4
    git clone --quiet --depth 1 --branch "$tag" "$url" "$dir"
    head=$(git -C "$dir" rev-parse HEAD)
    if [ "$head" != "$commit" ]; then
        echo "$url $tag is at $head, pinned is $commit: not used" >&2
        exit 1
    fi
}

fetch_pinned https://code.videolan.org/videolan/dav1d.git "$DAV1D_TAG" "$DAV1D_COMMIT" "$work/dav1d"
fetch_pinned https://github.com/FFmpeg/FFmpeg.git "$FFMPEG_TAG" "$FFMPEG_COMMIT" "$work/ffmpeg"

mkdir -p "$prefix"
meson setup "$work/dav1d-build" "$work/dav1d" --prefix="$prefix" --libdir=lib --default-library=shared \
    --buildtype=release -Denable_tools=false -Denable_tests=false
ninja -C "$work/dav1d-build" install

cd "$work/ffmpeg"
PKG_CONFIG_PATH="$prefix/lib/pkgconfig" ./configure --prefix="$prefix" --enable-shared --disable-static \
    --disable-autodetect --disable-doc --disable-debug --enable-version3 --enable-libdav1d --enable-zlib \
    --extra-ldflags="-Wl,-rpath,$prefix/lib"
make -j"$jobs"
make install

# What the helper checks at start and the tests assert: a build that is not LGPL must not come out of here.
if "$prefix/bin/ffmpeg" -version | grep -q -- "--enable-gpl\|--enable-nonfree"; then
    echo "the FFmpeg built here is a GPL or nonfree build" >&2
    exit 1
fi
"$prefix/bin/ffmpeg" -hide_banner -version | head -n 3
"$prefix/bin/ffmpeg" -hide_banner -decoders | grep -q libdav1d
