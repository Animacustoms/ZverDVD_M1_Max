#!/bin/sh
# Plays with a ForjaVI profile (native Metal, Series S, 720p).
# Usage: tools/macos/forjavi-play.sh <profile> '<Windows path of the game executable>' [series-s|series-x]
#   profiles: recomendado (default), balanceado, baja, ultra-calidad
#   the console: the third argument, else VICTORY_CONSOLE, else series-s
# Run from the repository root after the build and bridge steps of docs/USAGE.md. It builds nothing itself unless
# ZV_REBUILD=1, and does not start a stale build unless ZV_ALLOW_STALE=1 (see "What runs is what was built" below).
# Any switch you set yourself before running this wins over the profile's (set to nothing counts as set).
# The log is runs/<date>_<time>_<profile>[_<tag>].log, and runs/<profile>.log links to the newest one.
#   FORJA_LOG_DIR=<folder> writes the logs there instead of runs/; FORJA_TAG=<word> names the run in the file name.
# It begins with what was run: the commit, when victory.exe and the Metal bridge were built, the switches given
# from outside; the game then prints every VICTORY_ variable it was started with ("switch         NAME=value").
# FORJAVI_DRY_RUN=1 prints the game's environment and command and starts nothing. WINE, WINEPREFIX and
# FORJAVI_BRIDGE (the bridge's folder in target/, metal-forja) are taken from outside too.
set -e
R=$(cd "$(dirname "$0")/../.." && pwd)
profile=${1:-recomendado}; exe=$2
[ -n "$exe" ] || { sed -n 3,13p "$0"; exit 2; }
case "$profile" in recomendado|balanceado|baja|ultra-calidad) ;; *) echo "unknown profile: $profile"; exit 2 ;; esac
console=${3:-${VICTORY_CONSOLE:-series-s}}
case "$console" in series-s|series-x) ;; *) echo "unknown console: $console (series-s or series-x)"; exit 2 ;; esac
# VICTORY_SET=<name>: the switches of tools/macos/sets/<name>.txt, read here before the profile's defaults (which
# would win over them in victory.sh, where the set is read after: it reads it again and finds every one set). A
# variable set from outside wins over its line, as there. They are in the log as given from outside: a run with the
# set and a run with the same switches typed say the same.
if [ -n "${VICTORY_SET:-}" ]; then
    case "$VICTORY_SET" in *[!A-Za-z0-9_-]*) echo "VICTORY_SET names a file in tools/macos/sets: $VICTORY_SET" >&2; exit 2 ;; esac
    set_file="$R/tools/macos/sets/$VICTORY_SET.txt"
    [ -f "$set_file" ] || { echo "no switch set $VICTORY_SET: the sets are $(ls "$R/tools/macos/sets" | sed 's/\.txt$//' | tr '\n' ' ')" >&2; exit 2; }
    while IFS= read -r line || [ -n "$line" ]; do
        case "$line" in ''|'#'*) continue ;; esac
        name=${line%%=*}
        case "$name" in VICTORY_*|WINE*) ;; *) echo "$set_file: not a VICTORY_ or WINE variable: $line" >&2; exit 2 ;; esac
        printenv "$name" > /dev/null || export "$name=${line#*=}"
    done < "$set_file"
    echo "forjavi-play: VICTORY_SET=$VICTORY_SET: the switches of tools/macos/sets/$VICTORY_SET.txt win over the profile's" >&2
fi
# The switches given from outside, for the log, before any default below is added.
given=$(env | grep '^VICTORY_' | sort | tr '\n' ' ')
# Sets a variable unless it is set already (as play-main-mac.sh does).
d() { eval "[ -n \"\${$1+x}\" ]" || export "$1=$2"; }
# The measured set of 21 December 2026 on an M1 Max (sessions 7 to 9: what the best run of session 9 ran with,
# its counters and instruments left out). First here, so that a value of the set wins over the common defaults below
# (the output size, the mip drop, the pipeline wait); any switch set from outside still wins over these. The first run
# after a change of build translates every shader again (minutes of stutter): see README.md.
# A pad's and the controls' switches are not in the set (README.md: "For a DualSense add").
if [ "$profile" = recomendado ]; then
    d VICTORY_AMBIENT_FLOOR '0.3'
    d VICTORY_AMBIENT_SKY '0.36,0.05,0.4'
    d VICTORY_AUDIO_STEADY '1'
    d VICTORY_BCPACK_FAST '1'
    d VICTORY_BUILDING_SHORT '1'
    d VICTORY_CONSERVATIVE_HIZ '1'
    d VICTORY_DSTORAGE_BATCH '1'
    d VICTORY_DSTORAGE_BCPACK_DIRECT '1'
    d VICTORY_DSTORAGE_INFLATE_CACHE '0'
    d VICTORY_DSTORAGE_INFLATE 'libdeflate'
    d VICTORY_F16_HOST '1'
    d VICTORY_FAST_KEYS '1'
    d VICTORY_FAST_MINMAX '1'
    d VICTORY_FLOAT_EMU 'plain'
    d VICTORY_GATHER_CLAMP '1'
    d VICTORY_GUARD_WRITING_LEAN '1'
    d VICTORY_HALVES_FAST_FIRST '1'
    d VICTORY_HALVES_GROUP_SKIP '1'
    d VICTORY_HALVES_SITE_SLOTS '1'
    d VICTORY_HEAP_SYNC_CACHE 'thread2'
    d VICTORY_HOST_DAZ '1'
    d VICTORY_KEPT_MIPS_MB '1024'
    d VICTORY_LEGACY_MUL 'plain'
    d VICTORY_MED3_NAN '1'
    d VICTORY_METAL_ALIAS_LAZY '1'
    d VICTORY_METAL_ALIAS_SHARE '1'
    d VICTORY_METAL_BARRIER_AFTER_PIPES 'd511f57ab09c0a90'
    d VICTORY_METAL_BG_REFRESH '1'
    d VICTORY_METAL_BLEND_ONES '1'
    d VICTORY_METAL_CLAMP_NO_SPLIT '1'
    d VICTORY_METAL_CLEAR_PAST_BARRIER '1'
    d VICTORY_METAL_COPIES_IN_COMPUTE '1'
    d VICTORY_METAL_DETILE_FAST '1'
    d VICTORY_METAL_DIRECT_READ '1'
    d VICTORY_METAL_HOLD_RELEASE '1'
    d VICTORY_METAL_INIT_PROBE_RAYS '1'
    d VICTORY_METAL_LAZY_WRAPS 'cpu,large'
    d VICTORY_METAL_MERGE_PASSES '1'
    d VICTORY_METAL_MESH_PULL_AHEAD '1'
    d VICTORY_METAL_MESH_PULL_MORE 'clip,linked'
    d VICTORY_METAL_MESH_PULL '1'
    d VICTORY_METAL_MSC_FLAGS '0x487'
    d VICTORY_METAL_NOBOUNDS_ALL '1'
    d VICTORY_METAL_NOBOUNDS_PS '017e20bf5d2a2258,01999631eaafe981,0e44bcc54eaebe5f,144249440a4b420e,15c34c906ac8b908,1702071f810bed34,1b14318ca02eeada,1cd9bc634417a981,21da915f3071c7a5,21e71a8255a23fba,2b12548ea9a26733,2c8d50980febb198,2df9f97cd6586068,31d25b75128c30a0,4208aa08680e120d,47072c7c53d05ebc,48e74d16cbfa45e3,4f09104daf5ba5ca,5034b73086ccafec,509c6f5687ee4a8a,54d209e7e321ba05,5681f3efec027bb3,5970ee6dbc47ec61,5a53c4e2b9144bea,5ad3a82b1c3cc63a,60aa3af524b8e3d4,611b6752059e35b4,612df2975f0911b8,6318f669e4f17d65,64952657564ac80b,6779f6d8f122374e,677ea27c05f1a634,68f05ab862676b0d,785ec243988600c6,78a7a69c077ecfdc,7b53bfb908e600dc,7c649c422f6208e4,7e39ed4b99383eeb,801757b6b310456b,81e89c94c362212c,823fb4575dcee101,8dc057ff021fc7f1,8e7bd6d0b2ecdc6f,92ef2381790a1276,95088e9dd85295fd,9727fc3c51b2f11c,98c5128c42d140fe,9ae1a9dbf3fb93b7,a36c8b6617d1f517,a4d6fe2c1450281b,a944b2f732760372,a9a0b814cd938ec0,b2b24814c181f319,b83c0eb36755cd84,b9bc79bfd0277e66,bd8c9aae0855b150,be640574342f9145,be9c4e3519c1360a,c18de7d104e56b65,c486b5b0998694d8,c78c88091754e7c2,cfa481f13ee33032,d45b2b89640bf050,e3bcc5316b65b7b0,e5a6ec7657990b89,e719b4c6e4da60b5,e9dc7a3acfe9caae,eb85ee57dc64978f,ebe3cfbb7f589b5a,f51f10b884794568,f7856b17a664eb79'
    d VICTORY_METAL_NOBOUNDS '922e1d0ee1e19a85,be6ce5d849d51127,ab5455fc6abb804f,191ecaed66eea3b1'
    d VICTORY_METAL_NULL_GUARD '1'
    d VICTORY_METAL_PHYS_LAZY 'map'
    d VICTORY_METAL_PRESENT_ONE_PASS '1'
    d VICTORY_METAL_PULL_LEAN 'reads,f16'
    d VICTORY_METAL_PULL_ONE_ENC '1'
    d VICTORY_METAL_RECT_VERTEX '1'
    d VICTORY_METAL_ROOT_KEEP '2'
    d VICTORY_METAL_RR_FRAG_WAIT '3'
    d VICTORY_METAL_RT_LAZY_USAGE '1'
    d VICTORY_METAL_SERIAL_COMPUTE '0'
    d VICTORY_METAL_SKIP_DISPATCH '00e6aef268b1ef81,0a5d4f9047b3dce4,0b66319d2ec8ee68,14264103296aa43a,1b6fe0fd2e81c2dc,24da8a76ee9d2bda,2781ba7ca7d68e34,27eda70a9b51b1b7,29cb081b31c4db70,2fe078146e7045ff,321cc098721d9ca3,3506a565e0d3a428,3592426e3e9142d8,36f04a4ed0ad1d9b,3a3c2b3f2364d207,3ead96ab96fd6411,4a1a6cda9de2974b,4fcf26015f70eecf,52e4d3db5aca7758,5964b734c70b91eb,5a51983c7d66607b,5b659025dbf3781d,5ed77e9e8f084dea,5ff1c28eb25904c0,6200a2bc2cf0e9e8,655606bde02cfb00,68c2568ad0d4f2eb,715da27a0501263f,75b2d419d73bf6e6,76c35de1c2444e67,7ec32976ba4a1227,7f29f243f0128590,81560230fcde2b0a,8463df89f38deca1,93fb87bdc7295d2b,a119712dc08b0171,a53a7977fe762268,aab1b3c7248ee5de,ad20c49d82b0501b,b0dacb40e18deaeb,b2efa9e53e9aa087,b58eb3ca6ee46427,b80cd30e37e3fa05,ba4e20a2fd348338,ba8d7e9186d13c60,be14e72d86362031,bf59ac28a62312e6,c519f7a7946e3702,ca7946cd9fb13845,cf7a9d328289d2a8,cfd83392ec9ae408,d1644714f77a1cc1,d2b169b82f67ec5b,da2fdff4709c3189,dd300c5b7ad5fad2,e07a678d3f79d4cd,e127e3469993ae80,e947e7be26d05c57,efc24eb5fd16cf7a,f607780aa8e502d0,fb351395fc26d2d8'
    d VICTORY_METAL_STREAM_FAST '1'
    d VICTORY_METAL_TAKE_DIRTY_BATCH '1'
    d VICTORY_METAL_TEX_MIP_COPY_REMADE '1'
    d VICTORY_METAL_TEX_MIP_DROP '0'
    d VICTORY_METAL_TILE16 '1'
    d VICTORY_METAL_UNORM_CLEARS '1'
    d VICTORY_METAL_UPSCALER_PACK 'bits'
    d VICTORY_METAL_UPSCALER 'metalfx'
    d VICTORY_METAL_VIEWED_FAST '1'
    d VICTORY_MIPS_ON_CARD '1'
    d VICTORY_MIRROR_PUT_OFF '1'
    d VICTORY_MSC_COMPUTE_UNORM '1'
    d VICTORY_MSC_STAGE_FLAGS '1'
    d VICTORY_NOFENCE '1'
    d VICTORY_OUTPUT '1920x1080'
    d VICTORY_PIPELINE_WAIT_MS '5'
    d VICTORY_PUT_OFF_CLOSE_LEAVES '1'
    d VICTORY_RANGE_ALLOCATOR_FIX '1'
    d VICTORY_RCP_FAST '1'
    d VICTORY_RECORD_THREADS '6'
    d VICTORY_RECORDING_CHEAP 'used,counts,shapes'
    d VICTORY_SHADOW_TYPED_EVICT '120'
    d VICTORY_SHADOW_TYPED_REFILL '1'
    d VICTORY_SLEEP_PLAIN '1'
    d VICTORY_SLOT_DIRECT '1'
    d VICTORY_SLOT_MOVES_LEAN '1'
    d VICTORY_THREAD_PRIORITY 'record_all'
    d VICTORY_TITLE_ASYNC_COMPUTE '0'
    d VICTORY_TLS_DIRECT '1'
    d VICTORY_TURN_LIMIT_PATCH '1'
    d VICTORY_UI_SIZE '1920x1080'
    d VICTORY_VIEW_SHAPE_PADDING '2'
    d VICTORY_WINDOW_CLIENT '1'
    d VICTORY_XMA_FAST '1'
fi
d WINEMSYNC 1
d VICTORY_PIPELINE_WAIT_MS 50;            d VICTORY_METAL_MSC_APPLE10_FLAGS 1
d VICTORY_EXPOSURE_REALTIME 0;            d VICTORY_METAL_RESIDENCY_BATCH 1
d VICTORY_METAL_WRITABLE_ALIAS 1;         d VICTORY_METAL_SERIAL_NO_BARRIER 1
d VICTORY_PATCH_AMD wait
# The console the game is told (its --console below), in the environment for the log and play-main-mac.sh.
export VICTORY_CONSOLE="$console"
B=${FORJAVI_BRIDGE:-metal-forja}
case "$profile" in
  recomendado)   d VICTORY_METAL_CONCURRENT_PIPES c52d2de583aa484a,e09a85fc9ec0122c
                 d VICTORY_MWAITX_WAKE 1;             d VICTORY_MWAITX_US 250
                 d VICTORY_METAL_HIGH_PRIORITY 1;     d VICTORY_PIPELINE_WAITED_FAST 1
                 d VICTORY_METAL_ASYNC_RESIDENCY 1 ;;
  baja)          d VICTORY_RENDER_SCALE 0.5;          d VICTORY_LOD_SCALE 0.5 ;;
  ultra-calidad) d VICTORY_OUTPUT 1920x1080;          d VICTORY_METAL_TEX_MIP_DROP 1
                 d VICTORY_METAL_CONCURRENT_PIPES c52d2de583aa484a ;;
esac
cd "$R"
d VICTORY_GPU metal
d VICTORY_OUTPUT 1280x720
d VICTORY_METAL_TEX_MIP_DROP 2
d VICTORY_METAL_DLL "Z:$(echo "$R" | tr '/' '\\')\\target\\$B\\x86_64-windows\\victory_metal.dll"
export WINEDLLPATH="$R/target/$B:${WINEDLLPATH:-}"
d VICTORY_MSC_LIB "$R/target/wine-cx/lib/external/D3DMetal.framework/Versions/A/Resources/libmetalirconverter.dylib"
d VICTORY_NATIVE_CLEAR_LOOPS 1;           d VICTORY_NATIVE_SSE4A 1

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
forjavi-play: time step: $(time_step)
"
}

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
    exec tools/macos/play-main-mac.sh "$exe" --console "$console"
fi

# The run before must be gone, not only told to go: a victory.exe still unloading keeps its GPU memory counted, and a
# game started beside it ran into the accelerator's limit and froze macOS (10 December). Its wineserver is told to
# end, then both are waited for (3 minutes at most; then nothing is started). The prefix and the Wine are the ones
# tools/macos/victory.sh will use (WINEPREFIX, WINE; a relative WINE is from the repository root, as there).
wine=${WINE:-$R/target/wine-cx/bin/wine}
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
exec tools/macos/play-main-mac.sh "$exe" --console "$console" >> "$log" 2>&1
