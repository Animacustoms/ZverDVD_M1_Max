# ZverDVD

**Console runtime for Apple Silicon, tuned and measured on the MacBook Pro M1 Max.**

Platform: macOS on Apple Silicon · Tested on: M1 Max, 32 GB · GPU: native Metal · Status: experimental, 16 December 2026 · License: GPL-3.0-or-later

ZverDVD runs the Xbox Series build of a console title on Apple Silicon Macs. The title runs as a Windows program under Wine and Rosetta 2, and its GPU work goes through a native Metal bridge. It is tuned on one machine, the **MacBook Pro 16" with M1 Max (32-core GPU, 32 GB)**; every number below was measured there.

> **Source code only.** This repository contains no game files. You need your own copy of the console build.

**Where it is on 16 December** (1920x1080 output, the owner's own driving, real frames, no frame generation):
- **15.1–15.8 fps while driving: 63–66 ms a frame, of it 58–62 ms on the GPU.** Measured in the owner's 4-minute drives, from the windows after the shader queue has emptied.
- That is close to the 15 fps of 13 December. What moved is elsewhere:
  - **No shader storm.** The pipeline archive is kept in segments: the shader queue empties within seconds of the world appearing, where it took 5–11 minutes before.
  - **The world streams in better.** Leaving out two levels of large textures again (`VICTORY_METAL_TEX_MIP_DROP=2`) makes texture delivery 1.5–2 times faster: DirectStorage latency p95 98 → 46–66 ms.
  - **CPU gap 13 → 3–5 ms.** The frame is now almost all GPU time.
- With frame generation (`VICTORY_FRAMEGEN=mvfg`, measured on 13 December): about 29–30 fps on screen.

---

## What it does

- **Native Metal.** The console's GPU programs are translated to Metal, and mesh draws run as compute ahead of their pass, since the M1 has no mesh shading.
- **MetalFX upscaler.** Apple's temporal upscaler in place of the title's own, with a sharpening pass.
- **Frame generation.** One generated frame between two real ones, from the title's motion vectors (`mvfg`) or with Apple's frame interpolator (`metalfx`).
- **DualSense.** PlayStation pads over USB or Bluetooth: adaptive triggers (including the throttle notch in vehicles), rumble with the DualSense motor curve, haptic feedback over USB, and PlayStation button pictures in the game.
- **Screen effects on demand.** Vignette, dark screen edges, depth of field, heat haze and the aiming vignette can each be left out.
- **Smoother fast turns.** The title's cap on camera turn between frames is removed, so the upscaler and the frame generator get true motion vectors.
- **A memory leak found and fixed.** Shadow buffers of typed views that no slot used any more were never freed (about 50 MiB a minute while driving). `VICTORY_SHADOW_TYPED_EVICT` frees them: in a check run 1,321 of 1,415 were freed. It is now being checked in long drives.

The patches of the game executable apply only to the one build they were written for: its hash and the bytes at each place must match, otherwise they log a line and change nothing.

---

## How to run

Build once (see [Build](#build)), then start the game from the repository root:

```sh
VICTORY_OUTPUT=1920x1080 VICTORY_UI_SIZE=1920x1080 \
VICTORY_METAL_TEX_MIP_DROP=2 VICTORY_PIPELINE_WAIT_MS=5 VICTORY_METAL_MSC_FLAGS=0x487 VICTORY_METAL_SERIAL_COMPUTE=0 \
VICTORY_METAL_MESH_PULL=1 VICTORY_METAL_MESH_PULL_AHEAD=1 VICTORY_F16_HOST=1 VICTORY_LEGACY_MUL=plain \
VICTORY_HOST_DAZ=1 VICTORY_HALVES_GROUP_SKIP=1 VICTORY_METAL_CLAMP_NO_SPLIT=1 VICTORY_METAL_RR_FRAG_WAIT=3 \
VICTORY_METAL_HOLD_RELEASE=1 VICTORY_METAL_STREAM_FAST=1 VICTORY_METAL_TAKE_DIRTY_BATCH=1 VICTORY_METAL_DIRECT_READ=1 \
VICTORY_METAL_VIEWED_FAST=1 VICTORY_METAL_DETILE_FAST=1 VICTORY_METAL_BG_REFRESH=1 VICTORY_FAST_MINMAX=1 \
VICTORY_HALVES_FAST_FIRST=1 VICTORY_MSC_STAGE_FLAGS=1 VICTORY_METAL_MERGE_PASSES=1 VICTORY_METAL_RT_LAZY_USAGE=1 \
VICTORY_METAL_UPSCALER=metalfx VICTORY_TURN_LIMIT_PATCH=1 \
VICTORY_SHADOW_TYPED_EVICT=120 VICTORY_SHADOW_TYPED_REFILL=1 \
VICTORY_MIRROR_PUT_OFF=1 VICTORY_BUILDING_SHORT=1 \
VICTORY_METAL_CACHE="$HOME/zverdvd-cache" \
tools/macos/forjavi-play.sh recomendado 'Z:\path\to\the\game.exe'
```

- `VICTORY_METAL_CACHE` names a folder of your choice for the shader cache and the pipeline archive; keep it between runs. The first run with an empty folder translates shaders for several minutes.
- In the title's own settings file, `vehicleHDCount` 2 instead of 0 draws far vehicles better at no cost to the frame (65.1 ms against 66.1 ms, one drive each).
- For frame generation add `VICTORY_FRAMEGEN=mvfg` (about 29–30 fps on screen from about 15 real, 13 December).
- For a DualSense add `VICTORY_DUALSENSE=1 VICTORY_DS_TRIGGERS=1 VICTORY_DS_RUMBLE=1 VICTORY_DS_HAPTICS=1 VICTORY_PROMPTS=auto`, in a Wine prefix without `DisableHidraw`.
- `FORJAVI_DRY_RUN=1` prints what would run and starts nothing.
- Each log begins with the commit, the build times and every `VICTORY_*` switch the game was started with.

> **ZverDVD, the macOS launcher app: out of date, rewrite in progress.** It does not yet know the switches above. Its last release is [ZverDVD v0.1.0](https://github.com/Animacustoms/ZverDVD_M1_Max/releases/tag/zverdvd-v0.1.0) ([`tools/macos/zverdvd/README.md`](tools/macos/zverdvd/README.md)).

---

## Switches

"In the command" means it is in the command above. "Optional" means it is off unless you add it. Measured effects come from the logs of A/B runs (11 Dec: what the frame loses when the switch is taken out of the base) or of check runs.

| Switch | What it does | Recommended | Measured effect |
|---|---|---|---|
| **GPU and shader translation** | | | |
| `VICTORY_METAL_SERIAL_COMPUTE=0` | Compute dispatches run concurrently | in the command | without it: frame +14.4 ms, GPU +19.5 ms, GPU faults |
| `VICTORY_F16_HOST=1` + `VICTORY_LEGACY_MUL=plain` | Native half-precision maths, plain multiply | in the command | without them: frame +10.0 ms, GPU +12.1 ms |
| `VICTORY_METAL_MESH_PULL=1` (+ `_AHEAD=1`) | Mesh draws run as compute before their pass | in the command | without it: frame +7.4 ms, GPU +8.8 ms |
| `VICTORY_METAL_MESH_PULL_MORE=clip,linked` | Also pulls mesh draws with clip distances (`clip`) and those translated as a linked pair (`linked`) | optional | draws left to the mesh stage: `clip` 38 → 0, `linked` 144 → 0; gaps between encoders 8.1–8.7 ms against 11.5–12.6 ms without (four runs, 16 Dec) |
| `VICTORY_HOST_DAZ=1`, `VICTORY_HALVES_GROUP_SKIP=1` | Denormals as zero; group-wide skips in the shadow walkers | in the command | measured on older builds |
| `VICTORY_FAST_MINMAX`, `VICTORY_HALVES_FAST_FIRST`, `VICTORY_MSC_STAGE_FLAGS`, `VICTORY_METAL_MERGE_PASSES`, `VICTORY_METAL_RT_LAZY_USAGE` | Small shader and pass switches | in the command | together within run-to-run noise |
| `VICTORY_METAL_CLAMP_NO_SPLIT=1` | No encoder split at indirect clamps | in the command | within run-to-run noise |
| `VICTORY_METAL_RR_FRAG_WAIT=3` | Half the render passes wait only before their fragment stage | in the command | about 0 on average (GPU −4.3 ms by day, +1.1 and +3.2 ms by night) |
| `VICTORY_SHADOW_TYPED_EVICT=120` | Every 120 frames, frees typed-view shadow buffers no slot uses | in the command | check run: 1,321 of 1,415 freed |
| `VICTORY_SHADOW_TYPED_REFILL=1` | A typed-view shadow found again is copied again from game memory | in the command | on in the same check run |
| **Textures and streaming** | | | |
| `VICTORY_METAL_DETILE_FAST=1` + `VICTORY_METAL_BG_REFRESH=1` | Faster detiling, background texture refresh | in the command | without them: uploads +5.1 ms a frame |
| `VICTORY_METAL_STREAM_FAST=1` | Five parts of texture streaming made faster | in the command | without it: uploads +1.7 ms a frame |
| `VICTORY_METAL_TEX_MIP_DROP=2` | Leaves out the two most detailed levels of large textures | in the command | against `=1`: texture delivery 1.5–2 times faster (DirectStorage p50 11.8 → 5–8 ms), 1.4 GiB less memory, the frame unchanged; part of the loading screen's 2D art is softer |
| `VICTORY_METAL_TEX_MIP_KEEP_SCREEN=1` (+ `_FIRST_MIB=<MiB>`, default 64) | With `MIP_DROP`, keeps whole the textures that look like screen art: sides not powers of two, plain formats, a whole mip chain, and the first MiB made while the loading screen shows | optional | saves part of the art; the rest of the loading screen stays soft |
| `VICTORY_METAL_TEX_MIP_COPY_REMADE=1` | A GPU copy into a level `MIP_DROP` left out goes to the texture made again whole, instead of being dropped | optional | — |
| `VICTORY_METAL_CACHE=<folder>` | Shader cache and the bridge's pipeline archive, kept in segments of 512 pipelines or 128 MB, saved every 128 | in the command | the shader queue empties within seconds of the world appearing (5–11 minutes before) |
| `VICTORY_MIRROR_PUT_OFF=1` + `VICTORY_BUILDING_SHORT=1` | A recording thread that finds the heap lock busy puts its changed heap slots off to the sync before the submission instead of waiting; a heap sync lets the lock go about every 256 slots | in the command | frame −6.5 to −10.3 ms in two pairs of runs, almost all of it CPU gap; texture delivery is slower (p50 13–20 ms against 6–9) |
| `VICTORY_METAL_BG_NO_WAIT=1` | A submission does not wait for a background texture refresh still running | optional | not measured |
| `VICTORY_DSTORAGE_INFLATE=libdeflate`, `VICTORY_DSTORAGE_SKIP_ADLER=1`, `VICTORY_DSTORAGE_BCPACK_DIRECT=1`, `VICTORY_DSTORAGE_INFLATE_CACHE=<MiB>` | Faster decompression of streamed data | optional | works, not measured |
| `VICTORY_QOS=1` | Starts Wine and the game at the highest throughput and latency tiers (`taskpolicy`) | optional | works, not measured |
| **Upscaler and frame generation** | | | |
| `VICTORY_METAL_UPSCALER=metalfx` | MetalFX temporal upscaler, then sharpening (`VICTORY_METAL_UPSCALER_SHARPEN=<0..1>`) | in the command | GPU 52.9 and 53.3 ms a frame against 55.5 ms with the title's own (single runs) |
| `VICTORY_FRAMEGEN=mvfg` | A generated frame from the title's motion vectors | optional | driving: about 29–30 fps on screen from about 15 real; 1.3–1.5 ms a frame on a test stand |
| `VICTORY_FRAMEGEN=metalfx` | A generated frame with Apple's frame interpolator | optional | not measured in play |
| `VICTORY_TURN_LIMIT_PATCH=1` | Removes the title's cap on camera turn between frames | in the command | — |
| **Pad** | | | |
| `VICTORY_DUALSENSE=1` | PlayStation pads (DualSense, DualSense Edge, DualShock 4) read over HID, USB or Bluetooth | optional | about 2 % of one core over USB |
| `VICTORY_DS_TRIGGERS=1` | Adaptive triggers, including the throttle notch in vehicles | optional | — |
| `VICTORY_DS_RUMBLE=1` | Rumble with the DualSense motor curve | optional | — |
| `VICTORY_DS_HAPTICS=1` | Haptic feedback through the pad's USB audio endpoint, USB only (`VICTORY_DS_HAPTICS_GAIN_DB`) | optional | — |
| `VICTORY_PROMPTS=playstation` or `=auto` | PlayStation button pictures (`auto`: when a PlayStation pad is open) | optional | — |
| **Screen effects** (all on unless you leave them out) | | | |
| `VICTORY_POSTFX_VIGNETTE=0`, `_DARK_EDGES=0`, `_DOF=0`, `_HEAT_HAZE=0` | Leave out the vignette, the dark screen edges, depth of field or heat haze | optional | not measured |
| `VICTORY_POSTFX_AIM_VIGNETTE=0` | Leaves out the darker vignette when aiming or moving fast | optional | not measured |
| **Diagnostics** | | | |
| `VICTORY_METAL_CPU_TIMES=1`, `VICTORY_METAL_GPU_TIMES=1`, `VICTORY_METAL_QUEUE_STATS=1`, `VICTORY_METAL_SEND_REPORT=1` | Timing and queue lines in the log | optional | — |
| `VICTORY_METAL_DELIVERY_LOG=1` | Texture delivery by step and the guard lock's waits by thread, a line beside the streaming split | optional | — |
| `VICTORY_DSTORAGE_STATS=1` | DirectStorage latency and throughput in the log | optional | — |
| `VICTORY_ALIAS_PHYSICAL=count` | Counts of sections and reservations in the log | optional | — |

Taken out after the A/B series: `VICTORY_MERGE_DRAWS` (no loss without it). Removed from the code after they failed or gained nothing on the M1 Max: Metal IR without bounds checks (`VICTORY_METAL_FAST_IR`: command buffers fail), enhanced barrier groups (`VICTORY_METAL_ENHANCED_BARRIERS`: 2.75 ms slower, a GPU fault), `VICTORY_MEMORY_FAST` (GPU errors), `VICTORY_METAL_BIND_DETILE`, `VICTORY_DSTORAGE_WORKERS` and `VICTORY_MIRROR_SYNC_WORKERS`.

---

## Milestones

Different scenes and outputs from row to row: the table shows the direction of travel.

| Date | Output | Scene | fps | GPU ms a frame |
|---|---|---|---|---|
| 6–8 Dec | 1280x720 | Standing scene | 7.1 → 16.0 | 139.7 → 60.1 |
| 10 Dec | 1920x1080 | Standing / driving | 16.3 / 15.1 | 60.7 / 61.9 |
| 13 Dec | 1920x1080 | Owner's driving, first 20 min, real frames | 15.1 | 61.4 |
| 13 Dec | 1920x1080 | Prologue cutscenes, real frames | about 17 | 55.3 |
| 13 Dec | 1920x1080 | Owner's driving with `mvfg` frame generation, on screen | about 29–30 | — |
| 16 Dec | 1920x1080 | Owner's driving, 4-minute runs, real frames | 15.1–15.8 | 57.9–62.5 |

Sources: 16 Dec — four of the owner's runs of the new base, 63.1–66.1 ms a frame, from the windows after the shader queue emptied, CPU gap 3.6–5.2 ms; driving 13 Dec — three of the owner's runs, 66.3 ms a frame over their first 20 minutes, GPU 59.3–63.9 ms by run; cutscenes — two runs, 58.0 and 58.4 ms a frame; on screen — frame-generation counters of the three drives (real plus generated frames a second): 28.6, 29.2 and 30.0.

---

## Stability

- The owner's two longest drives on 13 Dec ran **33 and 30 minutes with no crash**.
- **Long sessions:** an out-of-memory condition that used to appear after about 25 minutes of driving was traced to a buffer leak and is fixed in this build (`VICTORY_SHADOW_TYPED_EVICT`, in the recommended command).

---

## Testing wanted

The port is tuned on an M1 Max, but owners of any Mac with Apple Silicon are welcome to test it. On the M1 Max its results are comparable with those of other ports, which are mostly tested on considerably faster machines. A faster Mac may well reach a higher frame rate, but we have not measured that: please send your logs and numbers.

> **Work in progress.** A new launcher and the next step on frame rate are expected in the next update. Eight agents work on the port in parallel, each on its own task.

---

## How we measure

- **Ordinary play.** Runs are the owner's own driving and free play, and automatic runs of the prologue cutscenes; there is no fixed bench scene.
- **Warm cache.** The first run after a rebuild of the shaders or the bridge only warms the cache and is not counted.
- **Everything logged.** Each log starts with the commit, the build times and every `VICTORY_*` switch; a run is checked against the intended set before its numbers are used.
- **Quiet Mac.** No builds or tests run during a measured run; the background load is logged once a minute.
- **A/B in pairs.** A switch's effect is taken from two runs with it against two without, since one run against one can only show effects of about 5 ms or more.

What we tried, what failed and why — see [docs/PLAYBOOK.md](docs/PLAYBOOK.md).

---

## Known limitations

- **The frame is bound by the GPU.** Where the world is not fully loaded and the draws fall three- to fourfold, the frame rate rises to 20 and more: such driving windows in the base runs take 40–46 ms of GPU time at 365–614 draws, against 58–62 ms at about 1,300–2,300 draws in ordinary driving. But even a nearly empty scene costs about 40 ms of GPU time: most of the GPU time does not depend on how full the world is.
- **The world is not fully loaded while driving:** models of the surroundings and vehicles stay at a lower level of detail. The cause is not found yet; it is not memory, not the map's streaming budget and not the console profile.
- `VICTORY_METAL_TEX_MIP_DROP=2` makes part of the loading screen's 2D art softer; `VICTORY_METAL_TEX_MIP_KEEP_SCREEN=1` saves only part of it. Without `MIP_DROP` memory runs out (21.8 GiB on the device).
- Purple textures on asphalt now and then: open.
- The first start with an empty shader cache translates shaders for several minutes.
- The Series X console profile is slower on the M1 Max (frame +2.7 ms, twice the hitches, 3.3 GiB more memory).
- Measured on one M1 Max with 32 GB; other chips and smaller memory have not been tried.

---

## Build

Requirements:
- an Apple Silicon Mac with 32 GB and macOS 15 or newer;
- Rosetta 2, Xcode Command Line Tools, Homebrew, rustup;
- Apple's Game Porting Toolkit `.dmg` in Downloads.

```sh
./setup.sh                                   # once: tools, Wine, D3DMetal (about an hour)
export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
nice -n 10 cargo build --release -j4 -p victory --target x86_64-pc-windows-gnullvm
sh tools/macos/metal-bridge.sh target/metal-forja tools/macos/gnullvm-cc.sh
```

Step-by-step guide: [docs/USAGE.md](docs/USAGE.md). Every switch is documented under [docs/](docs/).

---

## Credits and origins

ZverDVD is a fork of [devkingsos/ForjaVI](https://github.com/devkingsos/ForjaVI), which builds on *VIctory* and *ApplePickerVI* by halfwave50, Marvis, Pragyaan Gaur, maxdp66 and their contributors.

Parts of the December additions are ported from [mathiash98/vodka-macos](https://github.com/mathiash98/vodka-macos) at e64c6ae (GPL-3.0, like this project), which builds on Darner and VIda: the MetalFX upscaler's FidelityFX answers, the `mvfg` frame generator, the DualSense support (pads, triggers, rumble, haptics), the PlayStation button pictures, the BCPack and inflate-cache paths of streaming, the turn-limit patch and the screen-effect patches (the vignette and dark-edge ones go back to ZiZc3's VI-Patch). Each ported file and commit names its source.

This project is not affiliated with or endorsed by the publisher of any game, Microsoft or Apple.

## License

[GPL-3.0-or-later](LICENSE).
