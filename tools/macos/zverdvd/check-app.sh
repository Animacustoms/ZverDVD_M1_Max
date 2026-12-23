#!/bin/sh
# Looks through every file of a built app, byte by byte, for this Mac's own names: the home folder, the user's name as
# a folder, the checkout's folder. Exit 1 and the files if one is there. (`strings -a` is no such check: on a Mach-O
# file it leaves out the debugging records, which is where 39 paths were.) Look at an unpacked app, not at a zip.
# Usage: tools/macos/zverdvd/check-app.sh <ZverDVD.app>
set -u
app=${1:?the app to look through}
[ -d "$app" ] || { echo "check-app: no such app: $app" >&2; exit 1; }
root=$(cd "$(dirname "$0")/../../.." && pwd)
found=$(LC_ALL=C grep -rlaF -e "${HOME%/}/" -e "/$(id -un)/" -e "$root/" "$app")
case $? in
    1) echo "check-app: no path of this Mac in $(basename "$app")" ;;
    0) echo "check-app: paths of this Mac are left in, do not give this app away:" >&2; echo "$found" >&2; exit 1 ;;
    *) echo "check-app: $app could not be read through" >&2; exit 1 ;;
esac
