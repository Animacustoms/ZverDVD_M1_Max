#!/bin/sh
# Compares what "i just want to play now" gives the game (play-now.txt through the launch script, HDR on) with a run
# that was approved: the output of that run's dry run (FORJAVI_DRY_RUN=1). Every VICTORY_ switch must be there on both
# sides with the same value, but the folders, which are each Mac's own, and the instruments, which the mode never has.
# Usage: tools/macos/zverdvd/compare-play-now.sh <the approved run's dry run, as a file>
# Exit 0: the same. 1: a difference, or play-now.txt is still marked provisional. 2: nothing to compare.
set -u
approved=${1:?a file with the output of the approved run\'s dry run}
here=$(cd "$(dirname "$0")" && pwd)
t=$(mktemp -d "${TMPDIR:-/tmp}/play-now.XXXXXX")
trap 'rm -rf "$t"' EXIT
# (The same names as PlayNow.instruments; a test compares the two.)
instruments='VICTORY_MEMORY_COUNT|VICTORY_MEMORY_LEDGER|VICTORY_METAL_ALIAS_REPORT|VICTORY_METAL_UPSCALER_CLAMP_COUNT|VICTORY_METAL_SHOT|VICTORY_METAL_MEMLOG'
folders='VICTORY_DATA_DIR|VICTORY_CACHE_DIR|VICTORY_METAL_CACHE|VICTORY_MSC_LIB|VICTORY_METAL_DLL|VICTORY_HELPER_DXC'
switches() { grep '^VICTORY_[A-Z0-9_]*=' "$1" | grep -vE "^($instruments|$folders)=" | sort -u; }
set --
while IFS= read -r line; do
    case $line in VICTORY_*=*) set -- "$@" "$line" ;; esac
done < "$here/play-now.txt"
env -i "HOME=$HOME" "PATH=$PATH" "TMPDIR=${TMPDIR:-/tmp}" FORJAVI_DRY_RUN=1 ZV_ALLOW_STALE=1 ${WINE:+"WINE=$WINE"} VICTORY_HDR=1 "$@" \
    sh "$here/../forjavi-play.sh" zverdvd X > "$t/mode.out" 2>&1
switches "$approved" > "$t/approved"
switches "$t/mode.out" > "$t/mode"
[ -s "$t/approved" ] || { echo "compare-play-now: no switches in $approved" >&2; exit 2; }
[ -s "$t/mode" ] || { echo "compare-play-now: the launch script gave no switches here:" >&2; tail -5 "$t/mode.out" >&2; exit 2; }
bad=0
if ! diff "$t/approved" "$t/mode" > "$t/diff"; then
    echo "compare-play-now: not the same (< the approved run, > the mode):"; cat "$t/diff"; bad=1
fi
if grep -q '^# PROVISIONAL' "$here/play-now.txt"; then echo "compare-play-now: play-now.txt is still marked PROVISIONAL"; bad=1; fi
[ "$bad" -eq 0 ] && echo "compare-play-now: the same, $(wc -l < "$t/mode" | tr -d ' ') switches"
exit "$bad"
