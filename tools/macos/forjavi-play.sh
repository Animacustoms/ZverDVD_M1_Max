#!/bin/sh
# Plays with a ZverDVD profile (native Metal).
# Usage: tools/macos/forjavi-play.sh zverdvd|zverdvd_eco '<Windows path of the game executable>' [series-s|series-x]
#   the profile: zverdvd (tools/macos/profile-zverdvd.txt: a flat list, a switch a line), or zverdvd_eco for Macs
#   with 16 GB and chips that are not a Max: the same list with the few lines of profile-zverdvd_eco.txt over it
#   the console: the third argument, else VICTORY_CONSOLE, else series-s
# Run from the repository root after the build and bridge steps of docs/USAGE.md. It builds nothing itself unless
# ZV_REBUILD=1, and does not start a stale build unless ZV_ALLOW_STALE=1 (see "What runs is what was built" below).
# Any switch you set yourself before running this wins over the profile's (set to nothing counts as set): the
# output size (VICTORY_OUTPUT and VICTORY_UI_SIZE, 1280x720 for 720p), a pad's switches, anything else.
# The log is runs/<date>_<time>_<profile>[_<tag>].log, and runs/<profile>.log links to the newest one.
#   FORJA_LOG_DIR=<folder> writes the logs there instead of runs/; FORJA_TAG=<word> names the run in the file name.
# It begins with what was run: the commit, when victory.exe and the Metal bridge were built, the switches given
# from outside; the game then prints every VICTORY_ variable it was started with ("switch         NAME=value").
# It does not start without a Wine and Apple's shader converter in it (exit 4; VICTORY_MSC_LIB names another).
# FORJAVI_DRY_RUN=1 prints the game's environment and command and starts nothing. WINE, WINEPREFIX and
# FORJAVI_BRIDGE (the bridge's folder in target/, metal-forja) are taken from outside too.
set -e
R=$(cd "$(dirname "$0")/../.." && pwd)
profile=${1:-zverdvd}; exe=$2
[ -n "$exe" ] || { sed -n 3,17p "$0"; exit 2; }
case "$profile" in
    zverdvd|zverdvd_eco) ;;
    recomendado|balanceado|baja|ultra-calidad)
        echo "forjavi-play: profile \"$profile\" is gone: the profiles are zverdvd and zverdvd_eco (the output size and a pad's switches are set from outside: see the head of this script)" >&2; exit 2 ;;
    *) echo "forjavi-play: unknown profile: $profile (the profiles are zverdvd and zverdvd_eco)" >&2; exit 2 ;;
esac
console=${3:-${VICTORY_CONSOLE:-series-s}}
case "$console" in series-s|series-x) ;; *) echo "unknown console: $console (series-s or series-x)"; exit 2 ;; esac
# The switches given from outside, for the log, before the profile is added.
given=$(env | grep '^VICTORY_' | sort | tr '\n' ' ')
# Sets a variable unless it is set already.
d() { eval "[ -n \"\${$1+x}\" ]" || export "$1=$2"; }
# The profile: one flat list, a switch a line with its value written out, and no instrument in it (a switch that only
# logs, counts or checks: tools/macos/zverdvd's tests look for any). zverdvd_eco is a second, short list read before
# it, so that its lines win. A switch set from outside wins over either. The first run after a change of build
# translates every shader again (minutes of stutter): see README.md.
list="$R/tools/macos/profile-zverdvd.txt"
# `take <list>`: sets every line of it that is not set yet.
take() {
    [ -r "$1" ] || { echo "forjavi-play: the profile's list is not there: $1" >&2; exit 2; }
    while IFS= read -r line || [ -n "$line" ]; do
        case "$line" in ''|'#'*) continue ;; esac
        name=${line%%=*}
        case "$name" in
            ''|*[!A-Z0-9_]*|"$line") echo "forjavi-play: $1: not NAME=value: $line" >&2; exit 2 ;;
            # - The world's plane shown, with the subtitles drawn over it, is the Series S profile's: these two lines
            #   are not for series-x.
            VICTORY_PRESENT_PLANE|VICTORY_PRESENT_COMPOSITE) [ "$console" = series-s ] || continue ;;
        esac
        d "$name" "${line#*=}"
    done < "$1"
}
# What zverdvd_eco sets otherwise: before the rules below and the list, so that it wins over both.
if [ "$profile" = zverdvd_eco ]; then
    # - Its render size for the 1280x720 output: half of it, 640x360 (its list's share would make 682x384).
    [ "${VICTORY_OUTPUT:-}" != 1280x720 ] || d VICTORY_FFX_SCALE 0.5
    take "$R/tools/macos/profile-zverdvd_eco.txt"
fi
mem=$(sysctl -n hw.memsize 2>/dev/null || echo 0)
# Rules, not lines of the list: what depends on this Mac or on another switch.
# - 24 GB or less: the 2 finest mip levels of large sampled textures are left out (the world's textures otherwise
#   fill the GPU working set); above, as the list says. Before the list, so that it wins over the list's line.
[ "$mem" -le 0 ] || [ "$mem" -gt 25769803776 ] || d VICTORY_METAL_TEX_MIP_DROP 2
take "$list"
# - 32 GB or less: empty Metal heaps go back once the device holds more than 45% of the Mac's memory. (LC_ALL=C: in
#   a locale with a decimal comma awk wrote "14,4", which the bridge's atof read as 14.)
if [ "$mem" -gt 0 ] && [ "$mem" -le 34359738368 ]; then
    d VICTORY_METAL_BUDGET_GB "$(LC_ALL=C awk -v m="$mem" 'BEGIN{printf "%.1f", m/1073741824*0.45}')"
fi
# - Without the recording threads (VICTORY_RECORD_THREADS unset or empty) the title's own compute queues are not
#   run beside them: VICTORY_TITLE_ASYNC_COMPUTE=0.
[ -n "${VICTORY_RECORD_THREADS:-}" ] || d VICTORY_TITLE_ASYNC_COMPUTE 0
# - 48 GB or more: runs may slow down partway until the limit of wired memory is raised (needs root, so only said).
[ "$mem" -lt 51539607552 ] || [ "$(sysctl -n vm.global_user_wire_limit 2>/dev/null || echo 0)" -ge 68719476736 ] ||
    echo "forjavi-play: on 48 GB and more a run may slow down partway: sudo sysctl vm.global_user_wire_limit=68719476736 before it (till the next restart)" >&2
# The console the game is told (its --console below), in the environment for the log.
export VICTORY_CONSOLE="$console"
B=${FORJAVI_BRIDGE:-metal-forja}
cd "$R"
# Paths of this checkout's build (not the profile's).
d VICTORY_METAL_DLL "Z:$(echo "$R" | tr '/' '\\')\\target\\$B\\x86_64-windows\\victory_metal.dll"
export WINEDLLPATH="$R/target/$B:${WINEDLLPATH:-}"
# The Wine that will run, chosen as tools/macos/victory.sh chooses it: WINE (a relative one is from the repository root),
# else this checkout's own, else the one behind the link in ~/Library/Caches/victory-macos.
wine=${WINE:-}
case "$wine" in ''|/*) ;; *) wine="$R/$wine" ;; esac
if [ -z "$wine" ]; then
    wine="$R/target/wine-cx/bin/wine"
    [ -x "$wine" ] || wine="$HOME/Library/Caches/victory-macos/target/wine-cx/bin/wine"
fi
# Apple's shader converter: the one of that Wine. (It was looked for in this checkout alone: runs from a checkout that
# has no Wine of its own went without it on 23 December, and every shader not in the cache yet was not drawn.)
msc_given=${VICTORY_MSC_LIB+x}
d VICTORY_MSC_LIB "$(dirname "$(dirname "$wine")")/lib/external/D3DMetal.framework/Versions/A/Resources/libmetalirconverter.dylib"
# Ends (exit 4) if the Wine or the converter is not there. In one line each: ZverDVD shows the last one.
installed() {
    [ -x "$wine" ] || { echo "forjavi-play: NOT STARTED: no Wine at $wine: run ./setup.sh in $R" >&2; exit 4; }
    [ "${VICTORY_GPU:-}" = metal ] && [ ! -f "$VICTORY_MSC_LIB" ] || return 0
    if [ -n "$msc_given" ]; then
        echo "forjavi-play: NOT STARTED: Apple's shader converter is not at the place VICTORY_MSC_LIB names: \"$VICTORY_MSC_LIB\": correct it, or leave it unset for the one of the Wine that runs" >&2
    else
        echo "forjavi-play: NOT STARTED: Apple's shader converter is missing: $VICTORY_MSC_LIB: without it new shaders would not be drawn. It comes with Apple's Game Porting Toolkit: put its .dmg into Downloads and run ./setup.sh in $R" >&2
    fi
    exit 4
}

# What runs is what was built (mac). Nothing is built here unless ZV_REBUILD=1: then victory.exe (through
# tools/macos/victory.sh, FORJAVI_BUILD_ONLY=1, as a run builds it) and the Metal bridge, before the log begins; each
# build leaves a stamp beside what it built (the commit and whether its sources were clean). victory.exe or the
# bridge built before the last change to its sources, or from sources with uncommitted changes, is not started (exit
# 3) unless ZV_ALLOW_STALE=1; then the log begins with a WARNING block. One built without a stamp (by hand) is stale if a
# file of its sources was written after it. FORJAVI_DRY_RUN=1 prints the same verdict and ends as a run would.
exe_built="$R/target/x86_64-pc-windows-gnullvm/release/victory.exe"
dll_built="$R/target/$B/x86_64-windows/victory_metal.dll"
so_built="$R/target/$B/x86_64-unix/victory_metal.so"
exe_stamp="$exe_built.stamp"
so_stamp="$R/target/$B/build.stamp"
built() { [ -e "$1" ] && stat -f '%Sm' -t '%Y-%m-%d %H:%M:%S' "$1" || echo MISSING; }
g() { git -C "$R" "$@"; }
# `with_sources exe|bridge <command>...`: the command with the sources of victory.exe or of the bridge appended (examples
# are not part of victory.exe).
with_sources() {
    k=$1; shift
    case "$k" in
        exe) "$@" crates apps Cargo.toml Cargo.lock ':(exclude,glob)crates/*/examples/**' ;;
        *) "$@" tools/macos/metal-bridge.sh tools/macos/gnullvm-cc.sh ;;
    esac
}
# "clean", or "dirty:" and the changed and untracked files among the paths given.
tree_state() {
    t=$(g status --porcelain --untracked-files=all -- "$@" 2>/dev/null | cut -c4- | head -12 | tr '\n' ' ')
    if [ -z "$t" ]; then echo clean; else echo "dirty: $t"; fi
}
problems=; notes=
problem() { problems="${problems}forjavi-play:   $1
"; }
# `judge exe|bridge <built file> <stamp> <name>`: sets `line` (for the log) and adds to `problems`.
judge() {
    k=$1; a=$2; s=$3; n=$4
    if [ ! -e "$a" ]; then line="$n MISSING"; problem "$n is missing: build it (ZV_REBUILD=1)"; return 0; fi
    at=$(built "$a")
    if [ -f "$s" ] && [ ! "$a" -nt "$s" ]; then
        sc=$(sed -n 's/^commit=//p' "$s"); st=$(sed -n 's/^tree=//p' "$s")
        short=$(g rev-parse --short "$sc" 2>/dev/null) || short=$sc
        line="$n $at, from $short, sources $st"
        if ! g cat-file -e "$sc^{commit}" 2>/dev/null; then
            problem "$n was built from commit $sc, which this checkout does not have"
        elif ! with_sources "$k" g diff --quiet "$sc" HEAD --; then
            problem "$n was built from $short; its sources changed since: $(with_sources "$k" g diff --name-only "$sc" HEAD -- | head -6 | tr '\n' ' ')"
        fi
        case "$st" in dirty*) problem "$n was built from sources with uncommitted changes ($st)" ;; esac
    else
        line="$n $at, no stamp (not built with ZV_REBUILD=1: the sources it was built from are unknown)"
        # Commits come after builds here (build, check, commit), so a commit's time says nothing; a source file
        # written after the build (an edit, a checkout) does.
        newer=$(with_sources "$k" g ls-files -- | while IFS= read -r f; do [ ! "$R/$f" -nt "$a" ] || echo "$f"; done | head -6 | tr '\n' ' ')
        [ -z "$newer" ] || problem "$n ($at) is older than these of its sources: $newer"
    fi
}
# `stamp exe|bridge <file> <commit> <tree state>`: written after a build that succeeded.
stamp() { printf 'commit=%s\ntree=%s\nbuilt=%s\n' "$3" "$4" "$(date '+%Y-%m-%d %H:%M:%S')" > "$2"; }
rebuild() {
    head=$(g rev-parse HEAD)
    st=$(with_sources exe tree_state)
    echo "forjavi-play: ZV_REBUILD=1: building victory.exe (sources $st)" >&2
    FORJAVI_BUILD_ONLY=1 tools/macos/victory.sh || { echo "forjavi-play: the build of victory.exe failed: not started" >&2; exit 1; }
    stamp exe "$exe_stamp" "$head" "$st"
    st=$(with_sources bridge tree_state)
    echo "forjavi-play: ZV_REBUILD=1: building the Metal bridge in target/$B (sources $st)" >&2
    sh tools/macos/metal-bridge.sh "target/$B" tools/macos/gnullvm-cc.sh || { echo "forjavi-play: the build of the bridge failed: not started" >&2; exit 1; }
    stamp bridge "$so_stamp" "$head" "$st"
}
# The longest step of the title's clamped timers, as victory-loader's time_step.rs takes VICTORY_TIME_STEP_MAX: unset,
# empty, or 1/15 s or less, the title's own 1/15 s (no default sets it since 12 December 2026; it was 0.25 before);
# over 1/15 up to 2, the nearest step the title holds (of two as near, the shorter); anything else is refused.
time_step() {
    [ -n "${VICTORY_TIME_STEP_MAX+x}" ] || { echo "the title's own 1/15 s (VICTORY_TIME_STEP_MAX unset)"; return 0; }
    LC_ALL=C awk -v v="$VICTORY_TIME_STEP_MAX" -v own="the title's own 1/15 s" 'BEGIN {
        s = v; gsub(/^[ \t]+|[ \t]+$/, "", s)
        if (s == "") { print own " (VICTORY_TIME_STEP_MAX empty)"; exit }
        if (s !~ /^[+-]?([0-9]+[.]?[0-9]*|[.][0-9]+)([eE][+-]?[0-9]+)?$/) { print own " (VICTORY_TIME_STEP_MAX=" v " is refused: not a number)"; exit }
        x = s + 0
        if (x <= 0.0666667) { print own " (VICTORY_TIME_STEP_MAX=" v " is not longer than it)"; exit }
        if (x > 2) { print own " (VICTORY_TIME_STEP_MAX=" v " is refused: over 2 s)"; exit }
        n = split("0.1 0.125 0.2 0.25 0.3333333 0.5 0.75 1 2", c, " "); b = c[1]
        for (i = 2; i <= n; i++) if ((c[i] - x) ^ 2 < (b - x) ^ 2) b = c[i]
        print "up to " (b == 0.3333333 ? "1/3" : b) " s (VICTORY_TIME_STEP_MAX=" v ")"
    }'
}
# Sets `warning` and `header` (the log's first lines) or ends: exit 3 if what would run is stale and ZV_ALLOW_STALE is not 1.
verdict() {
    judge exe "$exe_built" "$exe_stamp" victory.exe; exe_line=$line
    judge bridge "$so_built" "$so_stamp" victory_metal.so; so_line=$line
    tree=$(with_sources exe tree_state); btree=$(with_sources bridge tree_state)
    commit=$(g rev-parse --short HEAD 2>/dev/null) || commit=unknown
    [ "$tree$btree" = cleanclean ] || commit="$commit with uncommitted changes"
    if [ -n "$problems" ] && [ "${ZV_ALLOW_STALE:-0}" != 1 ]; then
        printf 'forjavi-play: NOT STARTED: what would run is not what HEAD builds:\n%s' "$problems" >&2
        echo "forjavi-play: build it (ZV_REBUILD=1), or run it anyway (ZV_ALLOW_STALE=1; the log then says so)" >&2
        exit 3
    fi
    warning=
    [ -z "$problems" ] || warning="forjavi-play: ==================== WARNING: STALE BUILD (ZV_ALLOW_STALE=1) ====================
${problems}forjavi-play: ================================================================================
"
    header="forjavi-play: commit $commit
forjavi-play: sources of victory.exe: $tree; of the bridge: $btree
forjavi-play: built $exe_line
forjavi-play: built victory_metal.dll $(built "$dll_built"), $so_line
forjavi-play: Wine $wine; shader converter $VICTORY_MSC_LIB
forjavi-play: time step: $(time_step)
"
}

installed

# FORJAVI_DRY_RUN=1: nothing is built, stopped, waited for, logged or started; the verdict on what would run is printed,
# then tools/macos/victory.sh prints the environment and the command the game would get.
if [ "${FORJAVI_DRY_RUN:-0}" = 1 ]; then
    if [ "${ZV_REBUILD:-0}" = 1 ]; then
        echo "forjavi-play: dry run: ZV_REBUILD=1 would build victory.exe and the bridge first"
    else
        verdict
        printf '%s%s' "$warning" "$header"
    fi
    [ "${VICTORY_CPU_LOAD:-0}" != 1 ] || echo "forjavi-play: dry run: VICTORY_CPU_LOAD=1 would start tools/macos/cpu-load.py beside the game (nice 19)"
    export FORJAVI_NO_BUILD=1
    exec tools/macos/victory.sh run --execute "$exe" --console "$console"
fi

# The run before must be gone, not only told to go: a victory.exe still unloading keeps its GPU memory counted, and a
# game started beside it ran into the accelerator's limit and froze macOS (10 December). Its wineserver is told to
# end, then both are waited for (3 minutes at most; then nothing is started). The prefix and the Wine are the ones
# tools/macos/victory.sh will use (WINEPREFIX; `wine` above).
WINEPREFIX="${WINEPREFIX:-$R/target/wineprefix-play}" "$(dirname "$wine")/wineserver" -k 2>/dev/null || true
# (With VICTORY_APP=1 the server is the one of the bundle's copy of Wine, by the bundle's own path as it was seen with
# the real Wine on 21 December: target/<name>.app/Contents/MacOS/../../bin/wineserver; or target/wine-app-<n>/bin/wineserver.
# Only a bundle in a target folder: the server of another application made of Wine, CrossOver's own among them, is not
# waited for, as it never was.)
alive() { pgrep -f 'victory\.exe run |wine-cx/.*bin/wineserver|wine-app-[0-9]+/bin/wineserver|/target/[^/]*\.app/.*bin/wineserver' 2>/dev/null | tr '\n' ' '; }
waited=0
while old=$(alive); [ -n "$old" ]; do
    [ "$waited" -lt 180 ] || { echo "forjavi-play: an earlier victory.exe or wineserver is still there after ${waited} s (pid $old): not starting beside it. End it (kill $old), or wait, and run this again." >&2; exit 1; }
    [ "$waited" -gt 0 ] || echo "forjavi-play: waiting for the run before to end (pid $old)..." >&2
    sleep 1; waited=$((waited + 1))
done

[ "${ZV_REBUILD:-0}" != 1 ] || rebuild
verdict
export FORJAVI_NO_BUILD=1
dir=${FORJA_LOG_DIR:-$R/runs}
mkdir -p "$dir" "$R/runs"
stamp=$(date '+%Y%m%d_%H%M%S')
log="$dir/${stamp}_$profile${FORJA_TAG:+_$FORJA_TAG}.log"
{
    printf '%s' "$warning"
    echo "forjavi-play: started $(date '+%Y-%m-%d %H:%M:%S %z') profile=$profile tag=${FORJA_TAG:-none} log=$log"
    printf '%s' "$header"
    [ "$waited" -eq 0 ] || echo "forjavi-play: waited $waited s for the run before to end"
    echo "forjavi-play: switches given from outside: ${given:-none}"
} > "$log"
# runs/<profile>.log names the newest log. An older launcher wrote the log itself there: such a file is kept beside it.
latest="$R/runs/$profile.log"
if [ -e "$latest" ] && [ ! -L "$latest" ]; then mv "$latest" "$R/runs/$profile-before-$stamp.log"; fi
ln -sfn "$log" "$latest"
echo "ForjaVI ($profile). Log: $log"
# VICTORY_CPU_LOAD=1: a line a minute on the Mac's cores (the game, Wine, MTLCompilerService, everything else) into
# <log without .log>.cpu.txt and a summary at the end of the log, by tools/macos/cpu-load.py at nice 19 beside the game;
# it ends with the game. Off by default.
if [ "${VICTORY_CPU_LOAD:-0}" = 1 ]; then
    nice -n 19 python3 tools/macos/cpu-load.py "$log" $$ < /dev/null > /dev/null 2>> "$log" &
fi
exec tools/macos/victory.sh run --execute "$exe" --console "$console" >> "$log" 2>&1
