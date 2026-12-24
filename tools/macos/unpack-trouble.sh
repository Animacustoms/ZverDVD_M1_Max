#!/bin/bash
# Reads through the unpacking helper (VICTORY_DSTORAGE_UNPACK=arm) under Wine, without the game, while the helper is given
# trouble: every byte read is compared (the test `reads_through_the_helper_are_right_whatever_becomes_of_it`).
#
# tools/macos/unpack-trouble.sh [none|rests|stops|kills|hangs|all] [seconds, 30 unless said] [threads that only spin, 0 unless said]
#   rests: nothing is read for 6 s after every 2 s of reading (the helper has nothing to do: it is to stay);
#   stops: the helper stands still for 0.4 s every 3 s (late: it is to be paused, not ended);
#   kills: it is killed every 5 s (a new one is to be started);
#   hangs: it stands still for good, once, after 5 s, and is let run again 9 s later (silent: a new one is to be started;
#          the old one wakes with the new one at work);
#   all:   the three, one after the other.
# HELPER: the helper to use (built here unless set). The environment test-wine.sh takes holds here too.
set -u
cd "$(dirname "$0")/../.."
export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
trouble="${1:-none}" seconds="${2:-30}" spin="${3:-0}"
case "$trouble" in none|rests|stops|kills|hangs|all) ;; *) sed -n '2,15p' "$0"; exit 2 ;; esac
if [ -z "${HELPER:-}" ]; then
    cargo build --quiet --release -p victory-unpack --bin victory-unpack-host --target aarch64-apple-darwin || exit 1
    HELPER="$PWD/target/aarch64-apple-darwin/release/victory-unpack-host"
fi
# A copy with a name of its own: only this run's helpers are ever stopped or killed below.
own=$(mktemp -d /tmp/victory-trouble.XXXXXX)
host="$own/unpack-host-$$"
cp "$HELPER" "$host" || exit 1
mark="unpack-host-$$ batch "
spinning=()
end() {
    [ ${#spinning[@]} -eq 0 ] || kill "${spinning[@]}" 2>/dev/null
    pkill -CONT -f "$mark" 2>/dev/null
    rm -rf "$own"
}
trap end EXIT
# The helper started last; without one there is no trouble to give, and the run says nothing.
of_ours() {
    for ((of = 0; of < 100; of++)); do
        p=$(pgrep -n -f "$mark") && return
        sleep 0.1
    done
    echo "-- NO HELPER FOUND"
    missed=1
}
missed=0
[ "$trouble" != rests ] || export VICTORY_UNPACK_REST=6
export VICTORY_DSTORAGE_UNPACK=arm VICTORY_UNPACK_READS="$seconds"
export VICTORY_DSTORAGE_UNPACK_WAKE="${VICTORY_DSTORAGE_UNPACK_WAKE:-each}" VICTORY_DSTORAGE_UNPACK_PRIORITY="${VICTORY_DSTORAGE_UNPACK_PRIORITY:-high}"
export VICTORY_DSTORAGE_INFLATE="${VICTORY_DSTORAGE_INFLATE:-libdeflate}"
VICTORY_DSTORAGE_UNPACK_HOST="Z:$(printf '%s' "$host" | tr / '\\')"
export VICTORY_DSTORAGE_UNPACK_HOST
# (A pipe, so that the output comes line by line and says when the reading has begun.)
tools/macos/test-wine.sh -p victory-hle --lib -- --ignored --nocapture --exact \
    modules::dstorage::tests::reads_through_the_helper_are_right_whatever_becomes_of_it >"$own/out" 2>&1 &
test=$!
while kill -0 $test 2>/dev/null && ! grep -q "reading from" "$own/out"; do sleep 0.2; done
for ((n = 0; n < spin; n++)); do
    perl -e '1 while 1' &
    spinning+=($!)
done
stops() { for ((n = 0; n < $1; n++)); do sleep 3; of_ours; echo "-- helper $p stands still for 0.4 s"; kill -STOP "$p"; sleep 0.4; kill -CONT "$p"; done; }
kills() { for ((n = 0; n < $1; n++)); do sleep 5; of_ours; echo "-- helper $p is killed"; kill -KILL "$p"; done; }
hangs() { sleep 5; of_ours; echo "-- helper $p stands still"; kill -STOP "$p"; sleep 9; echo "-- helper $p is let run"; kill -CONT "$p"; sleep 1; if kill -0 "$p" 2>/dev/null; then echo "-- HELPER $p LIVES ON"; missed=1; fi; }
case "$trouble" in
    stops) stops $(((seconds - 3) / 4)) ;;
    kills) kills $(((seconds - 3) / 5)) ;;
    hangs) hangs ;;
    all) stops 3; kills 2; hangs ;;
esac
wait $test
status=$?
cat "$own/out"
sleep 0.5
left=$(pgrep -f "$mark" | wc -l)
# Where nothing is done to the helper, the first one is there to the end.
case "$trouble" in none|rests) ! grep -q "dstorage unpack: helper [0-9]* is gone" "$own/out" || { echo "THE HELPER WAS REPLACED FOR NOTHING"; missed=1; } ;; esac
echo "helpers left after the test: $((left))"
[ $status -eq 0 ] && [ "$left" -eq 0 ] && [ $missed -eq 0 ]
