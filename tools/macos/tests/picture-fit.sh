#!/bin/sh
# VICTORY_PRESENT_FIT (tools/macos/metal-bridge.sh): the picture's place in the window, by the bridge's own
# picture_fit. No Wine, GPU or game. After WinMac 6d9fb03 and 4f233e2 (tools/macos/tests/picture-viewport.sh, GPL-3.0).
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/picture-fit.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
sed -n '/^\/\/ picture fit: begin/,/^\/\/ picture fit: end/p' "$here/metal-bridge.sh" > "$tmp/bridge-part.h"
grep -q 'static struct picture_fit picture_fit' "$tmp/bridge-part.h" || { echo "FAIL: the bridge's part was not found"; exit 1; }
cat > "$tmp/test.c" <<'C'
#include <math.h>
#include <stdio.h>
#include "bridge-part.h"

static int failed;
static void check(unsigned long tw, unsigned long th, unsigned long pw, unsigned long ph, double slack, int bars, double x, double y, double w, double h)
{
    const struct picture_fit f = picture_fit(tw, th, pw, ph, slack);
    if (f.bars == bars && f.x == x && f.y == y && f.w == w && f.h == h) return;
    printf("FAIL: %lux%lu in %lux%lu: bars %d, %.0fx%.0f at %.0f,%.0f; expected %d, %.0fx%.0f at %.0f,%.0f\n", pw, ph, tw, th, f.bars, f.w, f.h, f.x, f.y, bars, w, h, x, y);
    failed = 1;
}

int main(void)
{
    // Full screen on a 16" panel, all of it and below the camera, in pixels and in points.
    check(3456, 2234, 1664, 936, 4, 1, 0, 145, 3456, 1944);
    check(3456, 2168, 1664, 936, 4, 1, 0, 112, 3456, 1944);
    check(3456, 2160, 1920, 1080, 4, 1, 0, 108, 3456, 1944);
    check(1728, 1117, 1920, 1080, 2, 1, 0, 72, 1728, 972);
    check(1512, 983, 1920, 1080, 2, 1, 0, 66, 1512, 851);
    // A wide window; a picture of 16:10 in 16:9 and in its own shape.
    check(3440, 1440, 1920, 1080, 2, 1, 440, 0, 2560, 1440);
    check(1920, 1080, 1920, 1200, 2, 1, 96, 0, 1728, 1080);
    check(2560, 1600, 1920, 1200, 2, 0, 0, 0, 2560, 1600);
    // No bars: the picture's own size, twice that, and a window cut to whole points, in points and in pixels.
    check(1664, 936, 1664, 936, 2, 0, 0, 0, 1664, 936);
    check(3328, 1872, 1664, 936, 4, 0, 0, 0, 3328, 1872);
    check(1720, 967, 1664, 936, 2, 0, 0, 0, 1720, 967);
    check(3440, 1934, 1664, 936, 4, 0, 0, 0, 3440, 1934);
    // Past the slack there are bars.
    check(1920, 1082, 1920, 1080, 2, 0, 0, 0, 1920, 1082);
    check(1920, 1083, 1920, 1080, 2, 1, 0, 1, 1920, 1080);
    // No size, and the smallest.
    check(0, 0, 1920, 1080, 2, 0, 0, 0, 0, 0);
    check(100, 50, 0, 0, 2, 0, 0, 0, 100, 50);
    check(1, 1, 1920, 1080, 2, 0, 0, 0, 1, 1);
    check(1, 1000, 1920, 1080, 2, 1, 0, 499, 1, 1);
    // Never past the window, whatever the sizes, and as near the picture's shape as whole pixels allow.
    for (unsigned long tw = 1; tw < 4000; tw += 37)
        for (unsigned long th = 1; th < 2600; th += 29) {
            const struct picture_fit f = picture_fit(tw, th, 1664, 936, 2);
            const int in = f.x >= 0 && f.y >= 0 && f.w >= 1 && f.h >= 1 && f.x + f.w <= tw && f.y + f.h <= th;
            const int shape = !f.bars || fabs(f.w * 936 - f.h * 1664) <= 1664;
            if (!in || !shape) { printf("FAIL: %lux%lu: %.0fx%.0f at %.0f,%.0f\n", tw, th, f.w, f.h, f.x, f.y); failed = 1; }
        }
    if (!failed) puts("picture fit: passed");
    return failed;
}
C
/usr/bin/clang -Wall -Wextra -Werror -Wno-sign-compare -o "$tmp/test" "$tmp/test.c" -lm
"$tmp/test"
