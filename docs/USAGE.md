# Using ZverDVD, step by step

Tested on a MacBook Pro with an **M1 Max and 32 GB**, macOS 27.3 (the steps were first written for the project this one comes from, on an M2 Pro with macOS 27.2). Everything happens in Terminal, from the repository's folder.

## 1. What you need

| What | Where to get it |
|---|---|
| An Apple Silicon Mac with **32 GB** | 16 GB runs out of GPU memory once you're in the world |
| About 80 GB free | Wine, the build and the shader cache |
| Xcode Command Line Tools | `xcode-select --install` |
| Homebrew | https://brew.sh |
| rustup | `brew install rustup` (not the `rust` package) |
| Apple's Game Porting Toolkit | Free with an Apple ID at developer.apple.com → Downloads. Leave the `.dmg` in Downloads: D3DMetal and the shader converter come from it |
| Your copy of the title | For example in `~/Games/<title>/`. It is never copied or modified |

## 2. One-time setup (about an hour)

```bash
cd ~/Desktop/ForjaVI
./setup.sh
```

It installs anything missing through Homebrew, builds Wine from CrossOver's source, adds D3DMetal from the Game Porting Toolkit, and builds the program. If it stops halfway, run it again: it skips the steps that are already done.

## 3. Build ForjaVI and the Metal bridge

```bash
export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
nice -n 10 cargo build --release -j4 -p victory --target x86_64-pc-windows-gnullvm
nice -n 10 cargo build --release -j4 -p victory-unpack --bin victory-unpack-host --target aarch64-apple-darwin
cp target/aarch64-apple-darwin/release/victory-unpack-host target/x86_64-pc-windows-gnullvm/release/
sh tools/macos/metal-bridge.sh target/metal-forja tools/macos/gnullvm-cc.sh
```

`-j4` and `nice` keep the Mac usable while it builds. Repeat this step whenever you change the code.

## 4. Play

```bash
tools/macos/forjavi-play.sh zverdvd 'Z:\Users\<your user>\Games\<title>\<executable>.exe'
```

The path is the executable as Wine sees it: `Z:` followed by your Mac path, with backslashes.

The main profile is `zverdvd`: its switches are the lines of `tools/macos/profile-zverdvd.txt`, and a switch you set yourself before the command wins over its line. It is made for a pad; for the keyboard with the mouse set `VICTORY_MOUSE=1`. The output is 1080p; for 720p set `VICTORY_OUTPUT=1280x720 VICTORY_UI_SIZE=1280x720`.

`zverdvd_eco` in its place is for Macs with 16 GB and for chips that are not a Max: the same switches with the few lines of `tools/macos/profile-zverdvd_eco.txt` over them. It draws less (detailed models of the world to 0.7 of the distance, a render of 1024x576 for the 1080p output and 640x360 for 720p) and holds less memory. It has not been run on a Mac with 16 GB: whether the title fits there, and how fast it is, is not known.

**The first launch** sits on a black or very slow screen for several minutes while shaders are translated. Later launches use the cache.

To quit the title from Terminal:

```bash
WINEPREFIX="$PWD/target/wineprefix-play" target/wine-cx/bin/wineserver -k
```

## 5. Checking how it runs

The log goes to `runs/<yyyymmdd_hhmmss>_zverdvd.log`, and `runs/zverdvd.log` links to the newest one. Every 5 seconds it writes a `metal frame summary` line with:

| Field | Meaning |
|---|---|
| `fps` | average fps over those 5 s |
| `frame_ms` / `gpu_ms` | time per frame, total / on the GPU |
| `upload_ms` | time spent uploading textures that frame |
| `worst_ms` | the slowest frame (the stutters) |
| `under5` / `under8` | how many frames fell below 5 / 8 fps |

To see the latest ones:

```bash
grep "metal frame summary" runs/zverdvd.log | tail -5
```

## 6. Troubleshooting

| Symptom | What to do |
|---|---|
| Black world or garbled text | The profile already sets `VICTORY_METAL_MSC_APPLE10_FLAGS=1`; add it if you use another launcher |
| Black silhouettes or coloured blocks after a long session | The GPU hit a memory fault (it shows up after about 45 minutes). Quit and relaunch; your save is safe |
| Textures full of coloured noise | Don't use `VICTORY_METAL_UPLOAD_BUDGET_MB` or `VICTORY_NMT_PAGES` |
| Black screen at the start | Normal on the first launch (shaders). Give it a few minutes |

Measured results of the project this one comes from, on an M2 Pro, are in [BENCHMARKS-M2PRO.md](BENCHMARKS-M2PRO.md) (history).
