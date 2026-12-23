# ZverDVD

> **The launcher is experimental.** It was not tested in the game when 0.4.0 was published. It is made on the side, and the author of the Metal bridge does not use it at the moment. Its one purpose is to make things easier for early testers. Until version 1.0 the terminal is the main way to start the game, and the launcher comes second to it.

ZverDVD is a native macOS app (SwiftUI) for starting the console runtime in this repository on an Apple Silicon Mac. It sets the switches, paths and profile in one window and then runs the repository's own launch script, `tools/macos/forjavi-play.sh`, from the repository root. A run started from ZverDVD is the same as one typed into Terminal: **Copy the command** gives you that exact command.

ZverDVD changes no scripts and no code. It only builds the environment the script is started with.

ZverDVD contains no game files, and none come with the repository. You need your own copy of a console build.

## Requirements

| What | Notes |
|---|---|
| Apple Silicon Mac (M1 or newer) | Measured on an M1 Max with 32 GB. 16 GB runs out of GPU memory in the world. |
| macOS 14 Sonoma or newer for ZverDVD itself | The runtime's one-step setup (`./setup.sh`) asks for macOS 15 Sequoia or newer. |
| Rosetta 2 | `softwareupdate --install-rosetta` |
| A built checkout of this repository | ZverDVD only starts what the checkout has built (see below). |
| Wine | Built by `./setup.sh` from CrossOver's source into `target/wine-cx/`. |
| Apple's Game Porting Toolkit | Free from developer.apple.com → Downloads. `./setup.sh` takes D3DMetal and the Metal shader converter from it. |
| Xcode Command Line Tools, Homebrew, rustup | Needed to build the runtime. `./setup.sh` installs the rest (llvm, lld, mingw-w64…). |
| Xcode (Swift 5.9+) | Only to build ZverDVD from source. |

### The checkout ZverDVD needs

ZverDVD checks for these before it lets you press **Play**, and says which one is missing:

```sh
./setup.sh                                   # once: Homebrew tools, Wine, D3DMetal (about an hour)
export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
nice -n 10 cargo build --release -j4 -p victory --target x86_64-pc-windows-gnullvm
nice -n 10 cargo build --release -j4 -p victory-unpack --bin victory-unpack-host --target aarch64-apple-darwin
cp target/aarch64-apple-darwin/release/victory-unpack-host target/x86_64-pc-windows-gnullvm/release/
sh tools/macos/metal-bridge.sh target/metal-forja tools/macos/gnullvm-cc.sh
```

The full walk-through is in [docs/USAGE.md](../../../docs/USAGE.md).

## Installing a release build

1. Download `ZverDVD.zip` from the release page and check it against the `.sha256` file next to it:
   ```sh
   shasum -a 256 -c ZverDVD.zip.sha256
   ```
2. Unzip it and move `ZverDVD.app` to Applications (or anywhere you like).
3. Open it the first time as described in [Opening an unsigned app](#opening-an-unsigned-app).
4. In the window's first row choose **Repository**: the built checkout from the previous section. ZverDVD remembers it.

## Building from source

```sh
cd <your checkout>
tools/macos/zverdvd/build.sh
open tools/macos/zverdvd/build/ZverDVD.app
```

`build.sh` does these steps:
1. Runs `swift build -c release --arch arm64`.
2. Puts the result together as `build/ZverDVD.app`: the app's `Info.plist`, a copy of `flags.json`, and the interface strings compiled with `xcrun xcstringstool` into `ru.lproj`, `pt-BR.lproj` and `en-GB.lproj`.
3. Signs the app ad hoc (`codesign -s -`). No developer account is needed.

There are no third-party dependencies, and `build/` and `.build/` are not tracked by git.

An app built inside the checkout finds the repository by itself: it walks up from the `.app` to the folder that holds `tools/macos/forjavi-play.sh`.

Tests:

```sh
cd tools/macos/zverdvd && swift test
```

`ZVER_BENCH_LOGS=<log>:<log> swift test --filter testRealLogs` prints what the performance test would show for finished runs' logs.

The package has two parts:
- `ZverCore` is a library without SwiftUI: the flag catalogue, settings, the environment, numbers, languages and the time slider. The tests cover it.
- `ZverDVD` is the app. Its tests take the performance test through on a made-up checkout, without the game.

## Opening an unsigned app

ZverDVD is not signed with an Apple Developer ID and not notarised, so the first time you open it macOS says it cannot check it for malicious software.

1. Double-click `ZverDVD.app`, and close the warning with **Done** (not **Move to Bin**).
2. Open **System Settings → Privacy & Security**.
3. Scroll to the **Security** section. You'll see a line saying ZverDVD was blocked. Click **Open Anyway**.
4. Confirm with your password or Touch ID, then click **Open Anyway** once more.

macOS remembers this choice. You only do it once for each copy of the app.

**Fallback.** If there is no **Open Anyway** button (it disappears after about an hour), remove the quarantine flag that the download put on the app. Then open it as usual:

```sh
xattr -dr com.apple.quarantine /Applications/ZverDVD.app
```

Only do this for a copy whose SHA-256 you have checked.

## The window

Version 0.4.0 (23 December 2026) has a short main screen; everything else is under **Advanced**, closed until you open it. New since 0.3.3: the choice of profile (**Max** or **Pro**), the **HDR** switch and the **Performance test…**. Not tried in the game yet: HDR, and Pro as a whole.

**What you start from.** The interface is in English unless you choose another language in the app's settings (⌘,: Russian, Portuguese, or "as the system"); the menu bar and the file dialog follow the same choice (a language changed in the settings reaches those two at the next start). The console is Xbox Series S, the one the profile is measured on. Settings saved by an older version are brought to the same start when 0.3.1 or later first loads them: a saved Series X goes back to Series S, a language that followed the system becomes English (one chosen by name stays), and a saved repository folder that has no `tools/macos/profile-zverdvd.txt` (an older checkout, or a place that is gone) is dropped and asked for again. Paths to the game and what you set by hand stay.

### The main screen

| Control | What it does |
|---|---|
| **Repository** | The built checkout (the folder with `tools/macos/forjavi-play.sh`). |
| **Game** | Your copy of the game's executable. |
| **Data folder** | Where the game keeps its data and saves (`VICTORY_DATA_DIR`). Under the field ZverDVD names the folder a run would really use and how many save files it holds; with none it says so in orange, because the game then starts from its beginning (as it should for someone who has no saves yet). Empty means the game's own folder inside the launcher's Wine prefix (`target/wineprefix-play` of the repository), which a new prefix has empty: if your saves are elsewhere (another prefix, a folder of your own), choose that folder here. |
| **Profile: Max / Pro** | **Max**: for Max chips, the full picture (the script's `zverdvd`; the default). **Pro**: for Pro chips, plain M chips and Macs with 16 GB, a simpler picture (the script's `zverdvd_eco`; not tried in the game yet). The line under the choice describes the one chosen. On a Mac with 16 GB or less another says that Pro is there; ZverDVD never changes the profile by itself. Not shown for a checkout that has no `tools/macos/profile-zverdvd_eco.txt`. |
| **Picture: 1080p / 720p** | Both sizes are always passed: `VICTORY_OUTPUT` and `VICTORY_UI_SIZE`, 1920x1080 for 1080p (what the profile's list has too) or 1280x720 for 720p. They are the only two switches of the set that name a size; the rest of the profile is the same. The set was measured at 1920x1080; 720p (and any other size, under Advanced) was not measured. |
| **DualSense** | Passes `VICTORY_DUALSENSE=1 VICTORY_DS_TRIGGERS=1 VICTORY_DS_RUMBLE=1 VICTORY_DS_HAPTICS=1`; what else a pad wants (`VICTORY_PAD_REARM=1`, `VICTORY_PROMPTS=auto`, `VICTORY_MOUSE=0`, `VICTORY_AUTO_DRIVE=0`) is in the profile. Leave it off for another pad. An Xbox pad gets no rumble: `VICTORY_PAD_RUMBLE=0` is in the profile (a guard against a hang of the input). |
| **HDR** | Passes `VICTORY_HDR=1`; off unless you turn it on, for both profiles. The display the game opens on decides (the one with the menu bar), not the Mac: ZverDVD asks macOS how far above SDR white that display can go at all, and from 2.5 times on takes it for an HDR one (by Apple an ordinary display has up to 2, an external HDR10 display about 5, a MacBook Pro's 16). On another display the switch is inactive with the reason beside it, and nothing is passed; your choice is kept for when an HDR display is there again. A display connected, taken away or changed is seen at once. The game asks the display itself as well. Not shown for a checkout whose game knows no HDR. Not seen in the game yet. |
| **Play**, **Stop**, **Copy the command** | As before; the command shown is exactly what Play runs. |

**One place for the set.** ZverDVD sets no switch of the set itself. The set is the profile chosen, `zverdvd` or `zverdvd_eco` (the same with the lines of `tools/macos/profile-zverdvd_eco.txt` over it): a flat list, `tools/macos/profile-zverdvd.txt`, which the launch script and ZverDVD both read, and a few rules of the script that depend on the Mac's memory. ZverDVD shows both (**Advanced → What the profile sets**) and passes only what you choose in the window. A run from ZverDVD is `tools/macos/forjavi-play.sh <the profile> '<the game>'` with the two sizes, switch for switch; a test runs the script dry and compares what is shown with what the game gets, both ways. The profile has no instrument in it (a switch that only logs, counts or checks); a test looks for any. Settings saved by versions 0.1.0 and 0.2.0 load: a set of their own (0.1.0) is dropped and a profile chosen among the four of before (0.2.0) becomes `zverdvd`; the paths stay.

**The profile presses Enter by itself** 20, 30 and 40 s after the start (`VICTORY_KEYS`), to get through the first screens; `VICTORY_KEYS=` (empty, under Advanced) turns that off. **It is made for a pad:** the mouse as the right stick and the keyboard's automatic driving are off (`VICTORY_MOUSE=0`, `VICTORY_AUTO_DRIVE=0`); for the keyboard with the mouse set `VICTORY_MOUSE=1`.

**The first run after updating the checkout translates every shader again** (minutes of stutter, once): judge the second run.

### Performance test

**Performance test…** beside **Play** runs the game without hands and gives its frame rates.

**You need a save from the open world.** A new game starts with the prologue and cutscenes, and the benchmark cannot run there. Play until you can walk around freely, save on foot, then come back. The game loads its latest save, so that is the one that must be on foot, not in a vehicle.

- **What happens.** The game starts, plays one scene, always the same (on foot, through the city, a fight, the highway), and closes. About 5 minutes, the first run longer. Leave the keyboard, the mouse and the gamepad alone, and the Mac unlocked.
- **The first run builds the shaders:** a black screen, stutter and drawing errors are possible. Run the test a second time and trust that result. ZverDVD marks a result as a first run's where 200 or more shaders and pipelines were built during it.
- **Your saves do not change.** The test runs on a copy of the data folder (`~/Library/Application Support/ZverDVD/benchmark`), without old crash reports; the folder itself is only read. On APFS the copy takes no room; where the data folder is on another volume the window says how much will be copied. The copy is removed afterwards; if ZverDVD is closed meanwhile, the next test removes it.
- **The result:** the average, the best and the worst of the 5-second reports, the 1% low (marked "≈": it is read from counts of frames in steps of 5 to 200 ms), the four parts, the Mac, the profile, the picture's size and the version. **Copy the result** gives the same as text, with no user name and no path.
- **It never waits for ever.** ZverDVD closes the game it started if the scene has not begun after 5 minutes, stands still for 2, or the whole run takes 20, and says why. If the scene goes off its course there are no numbers, only the reason.
- **What it was tried on:** the scene itself on an M1 Max with one save. The scene is written for one build of the game; with another the test says so and closes the game.

The scene is the scenario run of `VICTORY_RUSH=1` ([docs/macos.md](../../../docs/macos.md)): "Rush Hour" from **vodka-macos** ee7f16f, itself from PengVIn 786830e6, GPL-3.0-or-later.

### This Mac

This panel shows the model, chip, CPU and GPU core counts, memory, the macOS version, and the Metal device with its `recommendedMaxWorkingSetSize`. All of it is read from the system.

### Console profile: Series S / Series X

The runtime can present itself as either console. The two differ in how much memory the title gets and how many GPU compute units it is told about.

| Profile | What is passed | Status |
|---|---|---|
| **Xbox Series S** (default) | Nothing: the script passes `--console series-s` itself. | All measured runs use it. |
| **Xbox Series X** | `VICTORY_CONSOLE=series-x` | More title memory (10 + 3.5 GiB) and 52 compute units. Not tested on the M1 Max, so treat it as experimental. |


### Graphics

| Setting | Variable | Notes |
|---|---|---|
| Output | `VICTORY_OUTPUT` | Only the title's own modes: 1280x720, 1664x936, 1920x1080, 2560x1440, 3840x2160. |
| Interface | `VICTORY_UI_SIZE` | The size the HUD and subtitles are laid out for. Usually the same as the output. |
| Render | `VICTORY_RENDER_SIZE` | The same shape as the output, 0.5–2.0 times its size, at most 3840x2160. Experimental, not measured. |
| Textures | `VICTORY_METAL_TEX_MIP_DROP` | 0–3: large textures lose that many of their most detailed levels. 1 is "High". Left alone it is 0 (every level) on a Mac with more than 24 GB and 2 on 24 GB or less (the script's rule). |

### Game-time slow-down

This slider sets `VICTORY_TIME_STEP_MAX`, the longest step of game time that one frame may count. While frames are shorter than the step, game time runs with the clock. When a frame takes longer than the step, game time slows down for that frame:

speed = min(1, step × fps)

| Position | Slows down below | Passed? |
|---|---|---|
| As on the console (1/15 s, default) | 15 fps | No: the game's own limit. No launch script sets the switch (until 12 December 2026 they set 0.25). |
| 0.1 s | 10 fps | `VICTORY_TIME_STEP_MAX=0.1` |
| 0.2 s | 5 fps | `VICTORY_TIME_STEP_MAX=0.2` |
| 0.25 s | 4 fps | `VICTORY_TIME_STEP_MAX=0.25` |

Settings saved by an older ZverDVD with 0.25 (then the default) load as "as on the console".

- **Smaller steps** give smoother motion in heavy scenes. The catch is that timers, physics and AI fall behind the clock.
- **The ⓘ button** has a calculator: type your average fps to see the game-time speed at each position.

### Paths

| Field | Variable | Empty means |
|---|---|---|
| **Game executable** (required) | the script's second argument | — |
| **Data folder** (saves; on the main screen) | `VICTORY_DATA_DIR` | `%LOCALAPPDATA%\victory\data` in the Wine prefix `target/wineprefix-play` |
| **Caches** (shaders, pipelines) | `VICTORY_CACHE_DIR` | `%LOCALAPPDATA%\victory\cache` in the same prefix |
| **Metal cache** | `VICTORY_METAL_CACHE` (a Mac path, passed as it is) | ZverDVD's own folder, `~/Library/Caches/ZverDVD/metal` (made at the first run); where a **Caches** folder outside the prefix is chosen, nothing is passed and the bridge keeps its Metal cache in that folder (a folder inside the prefix reaches the game as `C:\…`, which the bridge cannot use: ZverDVD's own folder is passed then) |
| **Wine prefix** | `WINEPREFIX` | `target/wineprefix-play` of the repository |

- **Path conversion.** You pick Mac paths. ZverDVD turns them into the paths Wine sees: `C:\…` inside the prefix's `drive_c`, `Z:\…` for anything else.
- **Saves.** The data folder keeps one `<title id>/{saves, storage, temp}` folder per title. ZverDVD counts the save files there (files, at any depth: the game makes `saves/<user id>/` at its first start, before anything is saved) and shows the number under the field on the main screen.
- **Caches.** A new cache folder means the first run is cold: shaders are translated again.
- **Metal cache.** The bridge's shader cache and pipeline archive, kept between runs: without a folder every run would compile its Metal shaders and pipelines again, which is stutter in the first minutes, so ZverDVD passes a folder of its own when you choose none (it is what the repository's README passes as `VICTORY_METAL_CACHE` on the command line). Choose another to keep the cache elsewhere; a Metal cache set by hand among the switches wins over the field.
- **Wine prefix.** The prefix holds the game's data and caches wherever the fields above are empty, so a run in another prefix has neither your saves nor the translated shaders. If you have run the game from a terminal in a prefix of your own, choose that prefix here (and your data folder on the main screen) to get the same run. Under the field ZverDVD names the prefix a run would use and says, in orange, when it is not there yet (Wine then makes a new, empty one). **Stop** ends everything that runs in the chosen prefix, and the launch script does the same before a run: choose only a prefix made by these scripts, never another program's (a CrossOver bottle), which this Wine would also rebuild for itself. Play always runs in the prefix the window names, whatever `WINEPREFIX` the app itself was started with.

### Flag preset and Extra flags

The switches ZverDVD knows are listed in `flags.json`, in Russian, Portuguese (Brazil) and English. For each one it gives:
- category and status;
- group and dependencies;
- what it does, what it gives, what it doesn't give, its risks and its source.

Presets:

| Preset | What it is |
|---|---|
| **Recommended** (default) | Nothing set by ZverDVD: the `zverdvd` profile as it is, with no diagnostics. |
| **Stable** | For now the same as Recommended. |
| **Diagnostics** | Recommended plus the CPU/GPU timing lines the measurements are read from. |
| **Custom** | Whatever you set yourself. |

**Extra flags…** opens the full list:
- **ⓘ** on any switch shows its card;
- switches that are dead on Metal or empty are hidden until you tick **Show «dead on Metal» and «empty»**.

How a switch reaches the run:
- **No value in ZverDVD:** the switch is not passed. The script's value (shown in grey as "script: …": the profile's) or the program's own default applies.
- **Turning off a switch the script sets:** ZverDVD passes `=0`, or an empty value for lists. The scripts treat an empty value as set.
- **Grouped switches:** a group with a main switch (`MESH_PULL`, `STREAM_FAST`, the heap sync) is switched as a whole. Parts of `STREAM_FAST` follow it unless set themselves.
- **Numbers:** they always go into the environment with a decimal point, whatever the interface language. `14,4` typed into a field is passed as `14.4`.

The catalogue is read from `tools/macos/zverdvd/flags.json` in the repository. To change it, edit the JSON and restart ZverDVD; no rebuild is needed. The copy inside the app is used only when the repository's file is not found.

### Launch

- **Checks.** Before a run ZverDVD checks for:
  - the repository and Wine (`target/wine-cx/bin/wine`);
  - the Metal shader converter;
  - the bridge (`victory_metal.dll` / `.so`) and `victory.exe`;
  - the game executable and the folders.

  If anything is missing, **Play** is disabled and the reason is shown.
- **A run still alive.** If an earlier `victory.exe` or `wineserver` is still running, ZverDVD only warns: the script itself waits for it for up to 180 s.
- **Stop** ends the prefix's Wine server (`wineserver -k`), then the script.
- **Copy the command** gives the same run as a Terminal command, to be run from the repository root.

## Logs

Every run writes one log to `runs/` in the repository, named `<yyyymmdd_hhmmss>_zverdvd.log`. **Open the logs folder** opens it.

The log begins with a header:
- the commit;
- when `victory.exe` and the Metal bridge were built;
- the switches given from outside.

After the header come the runtime's lines. With the Diagnostics preset these include the per-frame CPU/GPU timing lines.

## Settings and languages

- **Settings file:** `~/Library/Application Support/ZverDVD/settings.json`. On first start, ZverDVD reads the settings of the older launcher folder if there are any.
- **Environment:** `VICTORY_*` variables from the environment ZverDVD was opened in are not passed to the run. Only what the command shows is passed.
- **Settings window (⌘,):**
  - **Interface language:** Russian, Portuguese (Brazil) or English (UK). The default follows the system: any Portuguese gives pt-BR, any English gives en-GB, anything else gives en-GB.
  - **Repository folder**.

## Screenshots without screen recording

The windows are drawn off screen, and no game is started:

```sh
tools/macos/zverdvd/build/ZverDVD.app/Contents/MacOS/ZverDVD --snapshot <folder> [--snapshot-exe <path>]
```

For each language it writes:
- the main window;
- the time slider's help;
- Extra flags;
- one switch's ⓘ card;
- the performance test's screens (`--snapshot-bench <log>` adds those with numbers, from a finished test's log).

It also writes one Russian main window with a 0.1 s step, Series X and a budget typed as "14,4".

## Licence

GPL-3.0-or-later, like the rest of the repository.
