#!/bin/sh
# Tests what tools/macos/forjavi-play.sh says about what it would run (mac): the stamps ZV_REBUILD=1 leaves,
# stale builds (not started, exit 3), ZV_ALLOW_STALE=1 (a WARNING block), uncommitted sources (said in the header),
# builds without a stamp (judged by file times). Usage: tools/macos/test-launcher.sh
# Everything runs with FORJAVI_DRY_RUN=1 in a temporary clone of this checkout, with this checkout's launchers, a
# stand-in victory.exe, bridge and Wine: nothing is built and no game starts. The clone is removed at the end.
set -u
# (The switches of the shell this is run from are not the ones under test: they win over what the script works out.)
unset $(env | sed -n 's/^\(VICTORY_[A-Z0-9_]*\)=.*/\1/p') WINE WINEPREFIX
R=$(cd "$(dirname "$0")/../.." && pwd)
t=$(mktemp -d "${TMPDIR:-/tmp}/forjavi-launcher-test.XXXXXX")
trap 'rm -rf "$t"' EXIT
git clone -q --no-checkout "$R" "$t/repo" && git -C "$t/repo" checkout -q "$(git -C "$R" rev-parse HEAD)" || exit 1
c="$t/repo"
gc() { git -C "$c" -c user.name=test -c user.email=test@invalid "$@"; }
# (The launchers and the profile's list as they are here, committed or not; a file removed here is removed there.)
for f in forjavi-play.sh victory.sh profile-zverdvd.txt profile-zverdvd_eco.txt; do cp "$R/tools/macos/$f" "$c/tools/macos/$f"; done
[ -e "$R/tools/macos/play-main-mac.sh" ] || rm -f "$c/tools/macos/play-main-mac.sh"
gc add -A tools/macos
gc commit -qam "the launchers under test" --allow-empty || exit 1
mkdir -p "$t/wine/bin" "$t/wine/lib/external/D3DMetal.framework"
printf '#!/bin/sh\n' > "$t/wine/bin/wine"; chmod +x "$t/wine/bin/wine"
msc=lib/external/D3DMetal.framework/Versions/A/Resources/libmetalirconverter.dylib
mkdir -p "$t/wine/$(dirname "$msc")"; : > "$t/wine/$msc"
exe="$c/target/x86_64-pc-windows-gnullvm/release/victory.exe"
so="$c/target/metal-forja/x86_64-unix/victory_metal.so"
mkdir -p "$(dirname "$exe")" "$(dirname "$so")" "$c/target/metal-forja/x86_64-windows"
: > "$c/target/metal-forja/x86_64-windows/victory_metal.dll"
# `built <commit> <tree state>`: both built now (in the future, after every source file), with stamps.
built() {
    : > "$exe"; : > "$so"; touch -t 209901010000 "$exe" "$so"
    printf 'commit=%s\ntree=%s\nbuilt=test\n' "$1" "$2" > "$exe.stamp"
    cp "$exe.stamp" "$c/target/metal-forja/build.stamp"
    touch -t 209901010001 "$exe.stamp" "$c/target/metal-forja/build.stamp"
}
fails=0
# `run <name> <expected exit> <text the output must have> [<text it must not have>] [VAR=value ...]`
run() {
    name=$1; want=$2; has=$3; hasnt=$4; shift 4
    out=$(cd "$c" && env WINE="$t/wine/bin/wine" FORJAVI_DRY_RUN=1 "$@" sh tools/macos/forjavi-play.sh "${PROFILE:-zverdvd}" X 2>&1)
    got=$?
    if [ "$got" -ne "$want" ] || ! printf '%s' "$out" | grep -qF -- "$has" || { [ -n "$hasnt" ] && printf '%s' "$out" | grep -qF -- "$hasnt"; }; then
        echo "FAIL $name: exit $got (wanted $want), wanted \"$has\"${hasnt:+, not \"$hasnt\"}:"
        printf '%s\n' "$out" | grep -v '^VICTORY_\|^WINE\|^ROSETTA\|^DXC\|^/\|^Z:\|^run$\|^--' | sed 's/^/    /'
        fails=$((fails + 1))
    else
        echo "ok   $name"
    fi
}
head=$(gc rev-parse HEAD)
built "$head" clean
run "built from HEAD, clean" 0 "sources of victory.exe: clean; of the bridge: clean" "WARNING"
# The time step: no default sets it (the title's own 1/15 s); a value given from outside is passed and said.
run "time step unset: the title's own, not passed" 0 "time step: the title's own 1/15 s (VICTORY_TIME_STEP_MAX unset)" "VICTORY_TIME_STEP_MAX="
run "time step 0.25 given: passed and said" 0 "time step: up to 0.25 s (VICTORY_TIME_STEP_MAX=0.25)" "the title's own" VICTORY_TIME_STEP_MAX=0.25
run "time step 0.033 given: the title's own, said" 0 "time step: the title's own 1/15 s (VICTORY_TIME_STEP_MAX=0.033 is not longer than it)" "" VICTORY_TIME_STEP_MAX=0.033
run "time step 0.3: the nearest the title holds" 0 "time step: up to 1/3 s (VICTORY_TIME_STEP_MAX=0.3)" "" VICTORY_TIME_STEP_MAX=0.3
mkdir -p "$c/crates/victory-gpu/examples"; : > "$c/crates/victory-gpu/examples/local_tool.rs"
run "an untracked example is not a source of victory.exe" 0 "sources of victory.exe: clean" "uncommitted"
echo "// edit" >> "$c/crates/victory-gpu/src/lib.rs"
run "uncommitted edit: said, still started" 0 "dirty: crates/victory-gpu/src/lib.rs" "NOT STARTED"
: > "$c/crates/victory-gpu/src/new_module.rs"
run "an untracked source file counts" 0 "crates/victory-gpu/src/new_module.rs" "NOT STARTED"
gc add crates/victory-gpu/src/lib.rs crates/victory-gpu/src/new_module.rs && gc commit -qm "a change after the build"
run "sources changed since the build: not started" 3 "its sources changed since: crates/victory-gpu/src/lib.rs" ""
run "ZV_ALLOW_STALE=1: started, with a WARNING block" 0 "WARNING: STALE BUILD" "NOT STARTED" ZV_ALLOW_STALE=1
built "$(gc rev-parse HEAD)" "dirty: crates/victory-gpu/src/lib.rs"
run "built from uncommitted sources: not started" 3 "built from sources with uncommitted changes" ""
built "$(gc rev-parse HEAD)" clean
echo "x" >> "$c/tools/macos/metal-bridge.sh"; gc commit -qam "a bridge change"
run "the bridge's sources changed: not started" 3 "victory_metal.so was built from" "victory.exe was built from"
built "$(gc rev-parse HEAD)" clean
rm -f "$exe.stamp" "$c/target/metal-forja/build.stamp"
run "no stamp, built after every source file: started" 0 "no stamp" "NOT STARTED"
touch -t 200001010000 "$exe"
run "no stamp, a source file newer: not started" 3 "victory.exe (2000-01-01 00:00:00) is older than these of its sources" ""
rm -f "$so"
run "no bridge: not started" 3 "victory_metal.so is missing" ""
run "ZV_REBUILD=1 in a dry run: says it would build" 0 "ZV_REBUILD=1 would build" "NOT STARTED" ZV_REBUILD=1
# The second profile: its own lines win over the main list's and over the script's rule by memory; a switch set from
# outside wins over its lines; the main profile has none of them.
built "$(gc rev-parse HEAD)" clean
PROFILE=zverdvd_eco
run "zverdvd_eco: its line in place of the main list's" 0 "VICTORY_KEPT_MIPS_MB=320" "VICTORY_KEPT_MIPS_MB=1024"
run "zverdvd_eco: the main list under it" 0 "VICTORY_MIPS_ON_CARD=1" "NOT STARTED"
run "zverdvd_eco: a switch from outside wins" 0 "VICTORY_LOD_SCALE=0.9" "VICTORY_LOD_SCALE=0.7" VICTORY_LOD_SCALE=0.9
run "zverdvd_eco: a share of the 1080p output" 0 "VICTORY_FFX_SCALE=0.533334" ""
run "zverdvd_eco: the recording threads as it ran" 0 "VICTORY_THREAD_PRIORITY=record_high" "VICTORY_THREAD_PRIORITY=record_fixed"
run "zverdvd_eco: half of the crowd" 0 "VICTORY_CROWD_DENSITY=0.5" ""
run "zverdvd_eco: half of the traffic" 0 "VICTORY_TRAFFIC_DENSITY=0.5" ""
run "zverdvd_eco: half of the 720p output" 0 "VICTORY_FFX_SCALE=0.5" "VICTORY_FFX_SCALE=0.53" VICTORY_OUTPUT=1280x720
run "zverdvd_eco: a share from outside wins at 720p" 0 "VICTORY_FFX_SCALE=0.6" "VICTORY_FFX_SCALE=0.5" VICTORY_OUTPUT=1280x720 VICTORY_FFX_SCALE=0.6
PROFILE=zverdvd
# The performance test's keys (ZverDVD's Benchmark.switches): the start screens' rule alone, no timed press beside it.
run "the test's keys take the place of the profile's" 0 "VICTORY_KEYS=menu:Enter" "20:Enter" VICTORY_KEYS=menu:Enter VICTORY_RUSH=1
PROFILE=zverdvd_eco run "zverdvd_eco: the test's keys as well" 0 "VICTORY_KEYS=menu:Enter" "20:Enter" VICTORY_KEYS=menu:Enter VICTORY_RUSH=1
PROFILE=zverdvd
run "zverdvd: rayon's threads reach the game" 0 "RAYON_NUM_THREADS=4" ""
run "zverdvd: the arena with the thread it needs" 0 "VICTORY_METAL_RESIDENCY_KEEP=250" "VICTORY_PAGER_ARENA=0"
PROFILE=zverdvd_eco run "zverdvd_eco: no unpacking helper" 0 "VICTORY_DSTORAGE_UNPACK=0" "VICTORY_DSTORAGE_UNPACK=arm"
# The switches of the main list that Pro says 0 for: without its lines it would take them over unsaid.
for key in VICTORY_METAL_PULL_ONCE VICTORY_METAL_STEP_PLACE VICTORY_SLOT_NULLS VICTORY_ARGS_PLAN VICTORY_FAULT_PRIORITY VICTORY_METAL_PULL_IN_TITLE; do
    PROFILE=zverdvd_eco run "zverdvd_eco: $key off" 0 "$key=0" "$key=1"
    PROFILE=zverdvd run "zverdvd: $key on" 0 "$key=1" "$key=0"
done
PROFILE=zverdvd
run "zverdvd: nothing of zverdvd_eco's" 0 "VICTORY_KEPT_MIPS_MB=1024" "VICTORY_LOD_SCALE"
run "zverdvd: the title's own crowd" 0 "VICTORY_KEPT_MIPS_MB=1024" "VICTORY_CROWD_DENSITY"
run "zverdvd: the title's own traffic" 0 "VICTORY_KEPT_MIPS_MB=1024" "VICTORY_TRAFFIC_DENSITY"
# Two profiles: the four of before are refused with words that say so, before anything else is looked at.
for old in recomendado balanceado baja ultra-calidad; do
    PROFILE=$old run "the profile \"$old\" of before is refused" 2 "the profiles are zverdvd and zverdvd_eco" "forjavi-play: built"
done
PROFILE=nonesuch run "an unknown profile is refused" 2 "the profiles are zverdvd and zverdvd_eco" ""
# Apple's shader converter: the one of the Wine that runs, one named from outside before it, and no start without it.
# (sh, unlike bash, keeps a `PROFILE=… run` after the call.)
PROFILE=zverdvd
built "$(gc rev-parse HEAD)" clean
run "the converter of the Wine that runs" 0 "VICTORY_MSC_LIB=$t/wine/$msc" "NOT STARTED"
: > "$t/other.dylib"
run "a converter named from outside wins" 0 "VICTORY_MSC_LIB=$t/other.dylib" "NOT STARTED" "VICTORY_MSC_LIB=$t/other.dylib"
run "one named from outside that is not there" 4 "is not at the place VICTORY_MSC_LIB names: \"$t/none.dylib\"" "command" "VICTORY_MSC_LIB=$t/none.dylib"
rm "$t/wine/$msc"
run "no converter: not started, and what to do" 4 "put its .dmg into Downloads and run ./setup.sh" "command"
run "no Wine: not started, and what to do" 4 "NOT STARTED: no Wine at $t/none/bin/wine: run ./setup.sh" "command" "WINE=$t/none/bin/wine"
# (Without WINE: this checkout's own, else the one behind the link in ~/Library/Caches/victory-macos.)
fresh="$t/home/Library/Caches/victory-macos/target/wine-cx"
mkdir -p "$fresh/bin" "$fresh/$(dirname "$msc")"; cp "$t/wine/bin/wine" "$fresh/bin/wine"; : > "$fresh/$msc"
run "no Wine in the checkout: the linked one, with its converter" 0 "VICTORY_MSC_LIB=$fresh/$msc" "NOT STARTED" WINE= "HOME=$t/home" "RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}" "CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}"
own="$c/target/wine-cx"
mkdir -p "$own/bin" "$own/$(dirname "$msc")"; cp "$t/wine/bin/wine" "$own/bin/wine"; : > "$own/$msc"
run "the checkout's own Wine goes before the linked one" 0 "/repo/target/wine-cx/$msc" "NOT STARTED" WINE= "HOME=$t/home" "RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}" "CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}"
# The app that is given away (zverdvd/build.sh): nothing in it names this Mac's folders. Made-up apps, and the built one
# where there is one.
app_says() {
    name=$1; want=$2; dir=$3
    sh "$R/tools/macos/zverdvd/check-app.sh" "$dir" > "$t/app.log" 2>&1; got=$?
    if [ "$got" -eq "$want" ]; then echo "ok   $name"; else echo "FAIL $name: exit $got (wanted $want)"; sed 's/^/    /' "$t/app.log"; fails=$((fails + 1)); fi
}
mkdir -p "$t/clean.app/Contents/MacOS" "$t/home.app/Contents/MacOS" "$t/name.app/Contents/MacOS"
printf 'a\000/Users/\000b' > "$t/clean.app/Contents/MacOS/X"
printf 'a\000%s/x/main.swift\000b' "${HOME%/}" > "$t/home.app/Contents/MacOS/X"
printf 'a\000/Volumes/%s/x\000b' "$(id -un)" > "$t/name.app/Contents/MacOS/X"
app_says "an app without this Mac's paths" 0 "$t/clean.app"
app_says "an app with the home folder in it is refused" 1 "$t/home.app"
app_says "an app with the user's folder in it is refused" 1 "$t/name.app"
app_says "no app at all is refused" 1 "$t/none.app"
[ ! -d "$R/tools/macos/zverdvd/build/ZverDVD.app" ] || app_says "the app built here" 0 "$R/tools/macos/zverdvd/build/ZverDVD.app"
[ "$fails" -eq 0 ] && echo "all passed" || { echo "$fails failed"; exit 1; }
