#!/bin/bash
# The bridge's pipeline archive (VICTORY_METAL_CACHE) without the game: builds the bridge into
# target/bridge-archive, compiles N compute programs with D3DMetal's DXC (dxc-d3dmetal), and runs
# archive_test twice on a new cache folder. The first run must add N and save at exit; the second must
# find all N ("hits N, misses 0"). Then the same after a failed save. Needs this checkout's target/wine-cx (CrossOver's wine) and
# target/dxc-d3dmetal (tools/macos/dxc-d3dmetal.sh builds it).
# Usage: tools/metal/bridge-archive/run.sh [N]   (default 6; ARCHIVE_TEST_THREADS, default 4, makes them side by side)
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../.." && pwd)
OUT="$ROOT/target/bridge-archive"
N=${1:-6}
if pgrep -qf 'victory\.exe run '; then echo "the game is running; run this when it isn't" >&2; exit 1; fi
RES="$ROOT/target/wine-cx/lib/external/D3DMetal.framework/Versions/A/Resources"
export DXC_LIB="$RES/libdxcompiler.dylib" VICTORY_MSC_LIB="$RES/libmetalirconverter.dylib"
rm -rf "$OUT/cache" "$OUT/dxil"
mkdir -p "$OUT/dxil" "$OUT/cache"
sh "$ROOT/tools/macos/metal-bridge.sh" "$OUT/bridge" "$ROOT/tools/macos/gnullvm-cc.sh" >/dev/null
abi=$(sed -n 's/^#define ABI \([0-9]*\)$/\1/p' "$ROOT/tools/macos/metal-bridge.sh")
for k in $(seq 1 "$N"); do
    sed "s/@K@/$((k * 2 + 1))/" "$HERE/cs.hlsl" > "$OUT/dxil/cs_$k.hlsl"
    "$ROOT/target/dxc-d3dmetal" -T cs_6_6 -E main -Fo "$OUT/dxil/cs_$k.dxil" "$OUT/dxil/cs_$k.hlsl"
done
clang -arch x86_64 -O2 -fobjc-arc -framework Foundation -o "$OUT/archive_test" "$HERE/archive_test.m"
export VICTORY_METAL_CACHE="$OUT/cache" ARCHIVE_TEST_THREADS=${ARCHIVE_TEST_THREADS:-4}
for run in 1 2; do
    echo "== run $run"
    "$OUT/archive_test" "$OUT/bridge/x86_64-unix/victory_metal.so" "$abi" "$OUT"/dxil/cs_*.dxil 2>&1 | grep -E 'pipeline archive|made|FAILED|device'
done
ls -l "$OUT"/cache/*/pipelines*.metallib
# A failed save (the first, VICTORY_METAL_ARCHIVE_FAIL=1) on a new folder: its adds go to a new segment, saved at
# exit; the run after it must find all N.
rm -rf "$OUT/cache"
mkdir -p "$OUT/cache"
for run in failed after; do
    echo "== $run"
    [ $run = failed ] && export VICTORY_METAL_ARCHIVE_FAIL=1 || unset VICTORY_METAL_ARCHIVE_FAIL
    "$OUT/archive_test" "$OUT/bridge/x86_64-unix/victory_metal.so" "$abi" "$OUT"/dxil/cs_*.dxil 2>&1 | grep 'pipeline archive' | tail -1
done
