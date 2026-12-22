#!/bin/sh
# game-app.sh <wine> [<name>]: makes (or brings up to date) target/<name>.app, an application bundle that Wine's
# loader runs from, and prints the loader inside it (mac, VICTORY_APP=1; tools/macos/victory.sh starts the game with
# it). From WinMac 781ee83 and its #508 (GPL-3.0), for Wine under Rosetta.
#
# Why: macOS turns Game Mode on for the application whose window is full screen, and only for one whose Info.plist
# says it is a game (LSApplicationCategoryType public.app-category.games, LSSupportsGameMode). The game's window
# belongs to Wine's process, a bare binary outside any bundle; the launcher's own category does not reach it. Run
# from this bundle, the process is an application of its own, with the bundle's name.
#
# Its bundle identifier is the one Wine's loader carries in its own binary (the __info_plist section; CrossOver's
# Wine: com.codeweavers.CrossOver.wineloader), read from the copy's loader, not written here: macOS keeps its own
# cache of compiled Metal programs in a folder named by the identifier ($(getconf DARWIN_USER_CACHE_DIR)/<identifier>),
# and a process started from a bundle takes the bundle's (seen on 21 December: with an identifier of our own a GPU
# test run from the bundle made a new folder and wrote its programs there, while the game's cache of 7 GiB lies under
# the loader's). With the loader's own the same test used the loader's folder and no new one appeared: the bundle
# goes on with the cache the bare loader filled. A loader that carries none gets local.zverdvd.game, and the script
# says that the first run compiles everything anew.
#
# The Wine installed is never changed, and its loader and libraries are not what the game's process runs then (the
# converter and compiler libraries that VICTORY_MSC_LIB and DXC_LIB name are still read from it: forjavi-play.sh and
# victory.sh set those from the Wine installed). The bundle is made from a copy of it,
# target/wine-app-<n>, where <n> is a checksum of the list of Wine's files with their sizes and times of writing.
# The copy is APFS clones (cp -c): it shares the files' blocks and takes no room, and leaves Wine's files as they
# are, their link counts too (WinMac's hard links are another name for the same file, and count in it). A Wine
# built again, or another toolkit copied into it, has another list: a new copy is made beside the old one, the
# bundle is turned to it, and the old one stays (the script names it; nothing is removed). Wine on another volume
# cannot be cloned: the script says so and fails, and the game starts from Wine as ever.
#
# How Wine finds itself from inside a bundle: the loader opens ntdll.so beside its own path, and ntdll takes every
# other path from the folder ntdll.so is in. So Contents/MacOS holds a clone of everything in the copy's
# lib/wine/x86_64-unix (files, not symbolic links: ntdll resolves its own path, and new processes run the loader
# beside ntdll), Contents/MacOS/x86_64-windows and x86_64-unix point at the copy's folders, and the bundle's
# top level links to its bin/, share/ and the contents of its lib/, where the relative paths from Contents/MacOS
# land (../../bin, ../../share/wine, the libraries' @loader_path/../..). LSUIElement keeps Wine's helper processes
# out of the Dock; Wine makes a process a regular application when it shows its first window.
#
# The loader is the same bytes: our Wine's loader carries no code signature at all, and nothing is signed here.
# MetalFX's temporal upscaler is known to need a valid one where a loader has any: look for its line in the log as
# in any run.
set -e
wine=$1
name=${2:-ZverDVD Game}
[ -n "$wine" ] || { echo "usage: game-app.sh <wine> [<name>]" >&2; exit 1; }
case "$name" in
    */*|.*|'') echo "game-app.sh: not a bundle name: $name" >&2; exit 1 ;;
esac
cd "$(dirname "$0")/../.."
root=$PWD
installed=$(cd "$(dirname "$wine")/.." && pwd -P) || { echo "game-app.sh: no Wine at $wine" >&2; exit 1; }
[ -f "$installed/lib/wine/x86_64-unix/ntdll.so" ] || { echo "game-app.sh: no ntdll.so in $installed/lib/wine/x86_64-unix" >&2; exit 1; }
mkdir -p "$root/target"
# A clone needs both on one volume (cp -c would copy every byte otherwise, without a word).
if [ "$(stat -f %d "$installed")" != "$(stat -f %d "$root/target")" ]; then
    echo "game-app.sh: $installed and $root/target are on two volumes: no clones, no bundle" >&2
    exit 1
fi
# The copy the bundle is made from, named by the list of Wine's files (sizes, times of writing, names).
list=$(cd "$installed" && find . \( -type f -o -type l \) -exec stat -f '%z %m %N' {} + | LC_ALL=C sort | cksum | cut -d' ' -f1)
prefix="$root/target/wine-app-$list"
if [ ! -f "$prefix/lib/wine/x86_64-unix/ntdll.so" ]; then
    cp -cRp "$installed" "$prefix.new.$$" && mv "$prefix.new.$$" "$prefix" || { echo "game-app.sh: cannot clone $installed into $prefix" >&2; exit 1; }
    echo "game-app.sh: a copy of $installed (clones) is at $prefix" >&2
    for old in "$root"/target/wine-app-*; do
        [ "$old" != "$prefix" ] && [ -d "$old" ] || continue
        case "$old" in
            *.new.*) echo "game-app.sh: a copy that was not finished stays at $old (an earlier run was cut short; nothing uses it)" >&2 ;;
            *) echo "game-app.sh: an older copy stays at $old (nothing uses it now)" >&2 ;;
        esac
    done
fi
unix="$prefix/lib/wine/x86_64-unix"
app="$root/target/$name.app"
macos="$app/Contents/MacOS"
mkdir -p "$macos" "$app/Contents/Resources"
# Every file of the copy's Unix side: a clone beside the loader, made anew where the file has another size or time
# (another copy).
for f in "$unix"/*; do
    [ -f "$f" ] || continue
    to="$macos/$(basename "$f")"
    if [ ! -f "$to" ] || [ -L "$to" ] || [ "$(stat -f '%z %m' "$to")" != "$(stat -f '%z %m' "$f")" ]; then
        cp -cp "$f" "$to.new.$$" && mv -f "$to.new.$$" "$to" || { echo "game-app.sh: cannot clone $f into $macos" >&2; exit 1; }
    fi
done
link() { [ "$(readlink "$2" 2>/dev/null)" = "$1" ] || ln -sfn "$1" "$2"; }
link "$prefix/lib/wine/x86_64-windows" "$macos/x86_64-windows"
link "$unix" "$macos/x86_64-unix"
for f in "$prefix"/lib/*; do
    link "$f" "$app/$(basename "$f")"
done
link "$prefix/bin" "$app/bin"
link "$prefix/share" "$app/share"
xml_name=$(printf '%s' "$name" | sed 's/&/\&amp;/g; s/</\&lt;/g; s/>/\&gt;/g')
# The identifier the loader carries (see above): the string after the key in its embedded property list.
identifier=$(LC_ALL=C grep -a -A1 '<key>CFBundleIdentifier</key>' "$macos/wine" 2>/dev/null |
    LC_ALL=C sed -n 's/.*<string>\([A-Za-z0-9._-]*\)<\/string>.*/\1/p' | head -1)
if [ -z "$identifier" ]; then
    identifier=local.zverdvd.game
    echo "game-app.sh: Wine's loader carries no bundle identifier: the bundle's is $identifier, and macOS keeps its Metal cache for it apart (the first run compiles everything anew)" >&2
fi
plist="$app/Contents/Info.plist"
new=$(cat <<EOF2
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>wine</string>
<key>CFBundleIdentifier</key><string>$identifier</string>
<key>CFBundleName</key><string>$xml_name</string>
<key>CFBundleDisplayName</key><string>$xml_name</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSApplicationCategoryType</key><string>public.app-category.games</string>
<key>LSSupportsGameMode</key><true/>
<key>LSUIElement</key><true/>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
EOF2
)
# (A changed Info.plist: the bundle's folder is touched, so that the system reads it again.)
[ -f "$plist" ] && [ "$(cat "$plist")" = "$new" ] || { printf '%s\n' "$new" > "$plist"; touch "$app"; }
printf '%s\n' "$macos/wine"
