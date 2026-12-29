#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Builds the two stand-ins of this folder into target/compat (README.md, "Alte Systembibliotheken").
set -eu
cd "$(dirname "$0")/.."
out=$PWD/target/compat
real=$(ldconfig -p | sed -n 's/.*libva\.so\.2 .*x86-64.* => //p' | head -n 1)
[ -n "$real" ] || { echo "no libva.so.2" >&2; exit 1; }
mkdir -p "$out"
# libva.so.2 here = vaMapBuffer2 + the real one, which has to be needed under another name than its own. The linker
# records the name of the file for a library without a SONAME, so it is shown an empty one.
ln -sf "$real" "$out/libva-real.so"
mkdir -p "$out/stub"
cc -shared -nostdlib -o "$out/stub/libva-real.so" -x c /dev/null
cc -shared -fPIC -O2 -Wall -Wextra -o "$out/libva.so.2" compat/libva.c -Wl,-soname,libva.so.2 \
    -Wl,--no-as-needed "-L$out/stub" -l:libva-real.so
cc -shared -fPIC -O2 -Wall -Wextra -o "$out/libtakt_icd.so" compat/icd.c -ldl
cat >"$out/icd.json" <<JSON
{"file_format_version": "1.0.1", "ICD": {"library_path": "$out/libtakt_icd.so", "api_version": "1.4.318"}}
JSON
echo "$out"
