# ZverDVD

**Console runtime for Apple Silicon, tuned and measured on the MacBook Pro M1 Max.**

Platform: macOS on Apple Silicon · Tested on: M1 Max, 32 GB · GPU: native Metal · Status: experimental, 20 December 2026 · License: GPL-3.0-or-later

ZverDVD runs the Xbox Series build of a console title on Apple Silicon Macs. The title runs as a Windows program under Wine and Rosetta 2, and its GPU work goes through a native Metal bridge. It is tuned on one machine, the **MacBook Pro 16" with M1 Max (32-core GPU, 32 GB)**; every number below was measured there.

> **Source code only.** This repository contains no game files. You need your own copy of the console build.

**Where it is on 20 December** (1920x1080 output in a 1720x938 window, 26 minutes of the owner's ordinary play, real frames, no frame generation, no diagnostic switches):

| | Average fps | Median frame | 1% low | Best 5 s | Best 10 % of 5 s windows | Worst 10 % of 5 s windows | GPU a frame | Frames of 100 ms or more | Peak GPU memory | Crashes |
|---|---|---|---|---|---|---|---|---|---|---|
| **20 December**, 24.8 minutes after loading | **23.6** | 40.7 ms | 13.4 fps | 28.9 fps | 27.1 fps | 18.2 fps | 38.5 ms | 0.09 % | 16.1 GiB | none |
| 17 December, 26.8 minutes after loading | 19.3 | 50.6 ms | 10.5 fps | 25.8 fps | 23.3 fps | 16.0 fps | 49.7 ms | 0.65 % | 15.3 GiB | none |

- Average, median, 1% low, GPU time and long frames are over the whole play after loading; the three 5 s window columns are over the game world alone (menus and the map run at the title's cap of 30 fps). The 17 December row is counted the same way.
- The game world alone, without menus, the map and pauses (20.2 minutes): 22.6 fps on average, 1% low 13.0 fps, GPU 43.1 ms a frame. 47 of its 241 five-second windows ran at 25 fps or more, 12 at 27 or more; the best minute in a row ran at 25.8 fps.
- **By five-minute stretch:** 24.2 / 24.8 / 22.6 / 25.1 / 21.3 fps.
- **No crash, no GPU error, no out-of-memory error.** The swap file did not grow (2,064 → 1,943 MB in use).
- What moved since 17 December:
  - **The ray chain's empty dispatches are left out** (`VICTORY_METAL_SKIP_DISPATCH`, 61 compute programs): GPU −1.7 to −2.2 ms a frame, frame −1.9 ± 0.8 ms, half the hitches (A/B within one run, 18 Dec).
  - **Rectangle lists completed by their vertex programs** (`VICTORY_METAL_RECT_VERTEX=1`): GPU −1.7 ± 0.3 ms a frame.
  - **Every compute program without bounds checks** (`VICTORY_METAL_NOBOUNDS_ALL=1`): GPU −0.8 to −1.0 ± 0.2 ms a frame; 71 pixel programs as well (`VICTORY_METAL_NOBOUNDS_PS`): −0.15 ± 0.08 ms.
  - **Smaller GPU steps, each measured within one run:** reads through read-only views before a program writes (`VICTORY_NOFENCE=1`, −0.75 ± 0.08 ms in its program), copies inside compute encoders (`VICTORY_METAL_COPIES_IN_COMPUTE=1`, gaps −0.46 ± 0.07 ms), one encoder for a pass's pulled meshes (`VICTORY_METAL_PULL_ONE_ENC=1`, gaps −0.29 ± 0.08 ms).
  - **A store of kept texture levels** (`VICTORY_KEPT_MIPS_MB=1024`): half the reading for a delivered texture (70.9 → 34.5 KiB); the frame did not change, and GPU memory rose by 1.4 GiB.
  - **Lazy memory** (`VICTORY_METAL_PHYS_LAZY=map`, `VICTORY_METAL_LAZY_WRAPS=cpu,large`, `VICTORY_METAL_ALIAS_LAZY=1`): the Mac's wired memory while driving 18.9 GiB against 20.7 GiB (four runs against four); with the render targets sharing one heap as well (`VICTORY_METAL_ALIAS_SHARE=1`, from WinMac) its peak was 18.2 GiB (three runs). The frame stayed within run-to-run noise. This is wired memory of the whole Mac, not the GPU memory of the table above, whose peak did not fall.
  - **Six recording threads instead of the title's five** (`VICTORY_RECORD_THREADS=6`): each thread's recording is shorter, the frame is the same (52.9 ms against 53.0 ms, three runs against three).
- Frame generation, measured on 20 December in four-minute drives: with `VICTORY_FRAMEGEN=mvfg` the real frame rate was 19.0–19.2 fps and a generated frame cost 1.0 ms of GPU time; with `VICTORY_FRAMEGEN=metalfx` 18.3 fps and 3.64 ms, and the owner saw trails behind moving things. The same drives without generation ran at 19.3 fps. The frame rate on screen was last measured on 13 December (`mvfg`: about 29–30 fps).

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
VICTORY_OUTPUT=1920x1080 VICTORY_UI_SIZE=1920x1080 VICTORY_MIPS_ON_CARD=1 VICTORY_METAL_TEX_MIP_DROP=0 \
VICTORY_METAL_TEX_MIP_COPY_REMADE=1 VICTORY_PIPELINE_WAIT_MS=5 VICTORY_METAL_MSC_FLAGS=0x487 VICTORY_METAL_SERIAL_COMPUTE=0 \
VICTORY_METAL_MESH_PULL=1 VICTORY_METAL_MESH_PULL_AHEAD=1 VICTORY_F16_HOST=1 VICTORY_LEGACY_MUL=plain \
VICTORY_HOST_DAZ=1 VICTORY_HALVES_GROUP_SKIP=1 VICTORY_METAL_CLAMP_NO_SPLIT=1 VICTORY_METAL_RR_FRAG_WAIT=3 \
VICTORY_METAL_HOLD_RELEASE=1 VICTORY_METAL_STREAM_FAST=1 VICTORY_METAL_TAKE_DIRTY_BATCH=1 VICTORY_METAL_DIRECT_READ=1 \
VICTORY_METAL_VIEWED_FAST=1 VICTORY_METAL_DETILE_FAST=1 VICTORY_METAL_BG_REFRESH=1 VICTORY_FAST_MINMAX=1 \
VICTORY_HALVES_FAST_FIRST=1 VICTORY_MSC_STAGE_FLAGS=1 VICTORY_METAL_MERGE_PASSES=1 VICTORY_METAL_RT_LAZY_USAGE=1 \
VICTORY_METAL_UPSCALER=metalfx VICTORY_TURN_LIMIT_PATCH=1 VICTORY_SHADOW_TYPED_EVICT=120 VICTORY_SHADOW_TYPED_REFILL=1 \
VICTORY_MIRROR_PUT_OFF=1 VICTORY_BUILDING_SHORT=1 VICTORY_METAL_MESH_PULL_MORE=clip,linked VICTORY_FLOAT_EMU=plain \
VICTORY_METAL_CLEAR_PAST_BARRIER=1 VICTORY_METAL_TILE16=1 VICTORY_DSTORAGE_INFLATE=libdeflate VICTORY_DSTORAGE_INFLATE_CACHE=256 \
VICTORY_DSTORAGE_BATCH=1 VICTORY_METAL_NULL_GUARD=1 VICTORY_METAL_NOBOUNDS=922e1d0ee1e19a85,be6ce5d849d51127,ab5455fc6abb804f,191ecaed66eea3b1 \
VICTORY_RCP_FAST=1 VICTORY_METAL_BLEND_ONES=1 VICTORY_VIEW_SHAPE_PADDING=2 VICTORY_METAL_INIT_PROBE_RAYS=1 \
VICTORY_CONSERVATIVE_HIZ=1 VICTORY_AMBIENT_FLOOR=0.3 VICTORY_AMBIENT_SKY=0.36,0.05,0.4 \
VICTORY_METAL_NOBOUNDS_ALL=1 VICTORY_MSC_COMPUTE_UNORM=1 VICTORY_NOFENCE=1 VICTORY_HALVES_SITE_SLOTS=1 VICTORY_GATHER_CLAMP=1 VICTORY_MED3_NAN=1 \
VICTORY_METAL_RECT_VERTEX=1 VICTORY_METAL_COPIES_IN_COMPUTE=1 VICTORY_METAL_PULL_ONE_ENC=1 VICTORY_METAL_PULL_LEAN=reads,f16 VICTORY_METAL_BARRIER_AFTER_PIPES=d511f57ab09c0a90 VICTORY_METAL_UNORM_CLEARS=1 \
VICTORY_KEPT_MIPS_MB=1024 VICTORY_BCPACK_FAST=1 VICTORY_PUT_OFF_CLOSE_LEAVES=1 VICTORY_RECORDING_CHEAP=used,counts,shapes \
VICTORY_METAL_PHYS_LAZY=map VICTORY_METAL_LAZY_WRAPS=cpu,large VICTORY_METAL_ALIAS_LAZY=1 VICTORY_METAL_ALIAS_SHARE=1 \
VICTORY_RECORD_THREADS=6 VICTORY_TITLE_ASYNC_COMPUTE=0 VICTORY_RANGE_ALLOCATOR_FIX=1 VICTORY_AUDIO_STEADY=1 \
VICTORY_INPUT_WATCH=0 VICTORY_METAL_MEMLOG=1 \
VICTORY_METAL_NOBOUNDS_PS=017e20bf5d2a2258,01999631eaafe981,0e44bcc54eaebe5f,144249440a4b420e,15c34c906ac8b908,1702071f810bed34,1b14318ca02eeada,1cd9bc634417a981,21da915f3071c7a5,21e71a8255a23fba,2b12548ea9a26733,2c8d50980febb198,2df9f97cd6586068,31d25b75128c30a0,4208aa08680e120d,47072c7c53d05ebc,48e74d16cbfa45e3,4f09104daf5ba5ca,5034b73086ccafec,509c6f5687ee4a8a,54d209e7e321ba05,5681f3efec027bb3,5970ee6dbc47ec61,5a53c4e2b9144bea,5ad3a82b1c3cc63a,60aa3af524b8e3d4,611b6752059e35b4,612df2975f0911b8,6318f669e4f17d65,64952657564ac80b,6779f6d8f122374e,677ea27c05f1a634,68f05ab862676b0d,785ec243988600c6,78a7a69c077ecfdc,7b53bfb908e600dc,7c649c422f6208e4,7e39ed4b99383eeb,801757b6b310456b,81e89c94c362212c,823fb4575dcee101,8dc057ff021fc7f1,8e7bd6d0b2ecdc6f,92ef2381790a1276,95088e9dd85295fd,9727fc3c51b2f11c,98c5128c42d140fe,9ae1a9dbf3fb93b7,a36c8b6617d1f517,a4d6fe2c1450281b,a944b2f732760372,a9a0b814cd938ec0,b2b24814c181f319,b83c0eb36755cd84,b9bc79bfd0277e66,bd8c9aae0855b150,be640574342f9145,be9c4e3519c1360a,c18de7d104e56b65,c486b5b0998694d8,c78c88091754e7c2,cfa481f13ee33032,d45b2b89640bf050,e3bcc5316b65b7b0,e5a6ec7657990b89,e719b4c6e4da60b5,e9dc7a3acfe9caae,eb85ee57dc64978f,ebe3cfbb7f589b5a,f51f10b884794568,f7856b17a664eb79 \
VICTORY_METAL_SKIP_DISPATCH=00e6aef268b1ef81,0a5d4f9047b3dce4,0b66319d2ec8ee68,14264103296aa43a,1b6fe0fd2e81c2dc,24da8a76ee9d2bda,2781ba7ca7d68e34,27eda70a9b51b1b7,29cb081b31c4db70,2fe078146e7045ff,321cc098721d9ca3,3506a565e0d3a428,3592426e3e9142d8,36f04a4ed0ad1d9b,3a3c2b3f2364d207,3ead96ab96fd6411,4a1a6cda9de2974b,4fcf26015f70eecf,52e4d3db5aca7758,5964b734c70b91eb,5a51983c7d66607b,5b659025dbf3781d,5ed77e9e8f084dea,5ff1c28eb25904c0,6200a2bc2cf0e9e8,655606bde02cfb00,68c2568ad0d4f2eb,715da27a0501263f,75b2d419d73bf6e6,76c35de1c2444e67,7ec32976ba4a1227,7f29f243f0128590,81560230fcde2b0a,8463df89f38deca1,93fb87bdc7295d2b,a119712dc08b0171,a53a7977fe762268,aab1b3c7248ee5de,ad20c49d82b0501b,b0dacb40e18deaeb,b2efa9e53e9aa087,b58eb3ca6ee46427,b80cd30e37e3fa05,ba4e20a2fd348338,ba8d7e9186d13c60,be14e72d86362031,bf59ac28a62312e6,c519f7a7946e3702,ca7946cd9fb13845,cf7a9d328289d2a8,cfd83392ec9ae408,d1644714f77a1cc1,d2b169b82f67ec5b,da2fdff4709c3189,dd300c5b7ad5fad2,e07a678d3f79d4cd,e127e3469993ae80,e947e7be26d05c57,efc24eb5fd16cf7a,f607780aa8e502d0,fb351395fc26d2d8 \
VICTORY_METAL_CACHE="$HOME/zverdvd-cache" \
tools/macos/forjavi-play.sh recomendado 'Z:\path\to\the\game.exe'
```

- **Since 21 December the `recomendado` profile sets its switches by itself:** `VICTORY_METAL_CACHE="$HOME/zverdvd-cache" tools/macos/forjavi-play.sh recomendado 'Z:\path\to\the\game.exe'` runs the measured set of 21 December (90 switches: the set above with the changes of sessions 7 to 9, see WHATS-NEW.md; a DualSense's switches are not among them: add them as below). One switch of it, `VICTORY_TLS_DIRECT=1`, was measured by itself and not yet in a run together with `VICTORY_THREAD_PRIORITY=record_all`: the long play is the first. A switch you set yourself still wins. Its numbers from a long play are to come here; the table above is the 20 December set's.
- The set is sized for an M1 Max (8 performance cores, 32 GB or more): `VICTORY_RECORD_THREADS=6` and `VICTORY_KEPT_MIPS_MB=1024` among it. On a Mac with fewer performance cores or less memory set them lower yourself (`VICTORY_RECORD_THREADS` to the performance cores less two; `VICTORY_KEPT_MIPS_MB=512`); neither was measured on another Mac.
- **The first run after updating translates every shader again** (the translator changed): several minutes of stutter and a low frame rate, once. Judge the second run.
- This is the exact set of the 20 December numbers above, 79 switches. None of them is a diagnostic switch except `VICTORY_METAL_MEMLOG=1`, which writes the memory line the peak is read from, every 5 s; `VICTORY_INPUT_WATCH=0` turns the pad's log line off. The timing and queue switches of the 17 December command are optional now (see Diagnostics below).
- **`VICTORY_METAL_TEX_MIP_DROP=0` only together with `VICTORY_MIPS_ON_CARD=1`.** Without it, keeping every level runs out of memory (21.8 GiB on the device); leave `MIPS_ON_CARD` out only with `VICTORY_METAL_TEX_MIP_DROP=2`. If `MIPS_ON_CARD=1` is set but its patches do not apply to the build, `MIP_DROP` is raised to 2 by itself and the log says so.
- `VICTORY_METAL_CACHE` names a folder of your choice for the shader cache and the pipeline archive; keep it between runs. The first run with an empty folder translates shaders for several minutes.
- In the title's own settings file, `vehicleHDCount` 2 instead of 0 draws far vehicles better at no cost to the frame (65.1 ms against 66.1 ms, one drive each).
- For frame generation add `VICTORY_FRAMEGEN=mvfg` (on 20 December: 19.0–19.2 real fps against 19.3 without; on screen about 29–30 fps from about 15 real on 13 December, not measured since).
- For a DualSense add `VICTORY_DUALSENSE=1 VICTORY_DS_TRIGGERS=1 VICTORY_DS_RUMBLE=1 VICTORY_DS_HAPTICS=1 VICTORY_AUTO_DRIVE=0 VICTORY_PROMPTS=auto VICTORY_PAD_REARM=1 VICTORY_MOUSE=0` (the 20 December session was played with a DualSense so), in a Wine prefix without `DisableHidraw`.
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
| `VICTORY_RCP_FAST=1` | Fast approximate reciprocals in compute and pixel programs; exact ones stay where precision matters (positions, programs that would spill more) | in the command | GPU −1.0 ms in a direct pair, −1.5 ms against four base runs; no GPU errors, no visible change |
| `VICTORY_METAL_NOBOUNDS=<hashes>` + `VICTORY_METAL_NULL_GUARD=1` | The listed compute programs run without the shader converter's bounds checks; entries that name no memory point at memory of ours, so a read without a check finds zeros | in the command (the four shadow programs) | GPU −1.17 ± 0.21 ms (A/B within one run, 17 Dec) |
| `VICTORY_METAL_NOBOUNDS_ALL=1` | Compute programs are built without bounds checks, their writes kept inside their views | in the command | GPU −0.8 to −1.0 ± 0.2 ms, all of it in compute (A/B within one run) |
| `VICTORY_METAL_NOBOUNDS_PS=<hashes>` | The listed pixel programs are also built without bounds checks | in the command (71 programs) | pixel passes −0.15 ± 0.08 ms (A/B within one run, 19 Dec) |
| `VICTORY_METAL_SKIP_DISPATCH=<hashes>` | The dispatches of the listed compute programs are left out | in the command (61 programs of the ray chain) | GPU −1.7 to −2.2 ms, frame −1.9 ± 0.8 ms, hitches 10.9 → 5.7 in 1,000 frames (A/B within one run, 18 Dec) |
| `VICTORY_METAL_RECT_VERTEX=1` | Rectangle lists are completed by their vertex programs and drawn as triangles | in the command | GPU −1.7 ± 0.3 ms (A/B within one run) |
| `VICTORY_NOFENCE=1` | The listed compute programs read the textures they write through read-only views, before they write any | in the command | −0.75 ± 0.08 ms in its program (A/B within one run) |
| `VICTORY_METAL_COPIES_IN_COMPUTE=1`, `VICTORY_METAL_PULL_ONE_ENC=1` | Copies go into compute encoders; the pulled meshes of a pass share one encoder | in the command | gaps between encoders −0.46 ± 0.07 and −0.29 ± 0.08 ms (A/B within one run) |
| `VICTORY_HALVES_SITE_SLOTS=1` | In the two sun-shadow programs a lockstep branch outside a loop has slots of its own and no barrier after its loads (from the macbox-gdk fork) | in the command | −0.16 ± 0.10 ms in its program, at the edge of noise |
| `VICTORY_METAL_PULL_LEAN=reads,f16` | A pulled mesh program writes only the channels of a vertex its pixel program reads (`reads`), half-precision ones as 16 bits (`f16`) | in the command | `reads`: the pull ring 15.2 % smaller; frame and GPU within noise |
| `VICTORY_METAL_BARRIER_AFTER_PIPES=<hashes>` | A barrier after each dispatch of the listed programs | in the command (one program) | correctness |
| `VICTORY_GATHER_CLAMP=1` | Gathers at a texture level read no texel outside it | in the command | correctness |
| `VICTORY_MED3_NAN=1` | A median of a NaN is the least of the others, and a zero keeps its sign before a reciprocal (with `VICTORY_FAST_MINMAX=1`) | in the command | correctness |
| `VICTORY_MSC_COMPUTE_UNORM=1` | Compute programs keep the shader converter's float-to-unorm patch | in the command | correctness |
| `VICTORY_METAL_UNORM_CLEARS=1` | Whole numbers cleared into a normalized texture are its channels' bits, as in D3D12 (255 into R8 is 1.0) | in the command | correctness |
| `VICTORY_RECORD_THREADS=6` (also `7`, `8`, `check`) | The title records its render phases on six threads instead of the five compiled into it; the title's own async compute is switched off with it | in the command | frame 52.9 ms against 53.0 ms (three runs against three, 20 Dec); with `8`: 19.5 fps against 19.3 (two against two), within noise |
| `VICTORY_TITLE_ASYNC_COMPUTE=0` | The title's own async compute switched off | in the command | part of the 20 Dec base |
| `VICTORY_RECORDING_CHEAP=used,counts,shapes` | The recording threads write less to what they share | in the command | not measured alone |
| `VICTORY_PUT_OFF_CLOSE_LEAVES=1` | A command list's Close makes none of the heap slots put off; the heap sync before the submission makes them | in the command | not measured alone |
| `VICTORY_RANGE_ALLOCATOR_FIX=1` | Two fixes of the title's range allocator: its slot check runs under the allocator's lock, and a free node with a −1 link is rejected | in the command | correctness |
| `VICTORY_METAL_MESH_PULL_MORE=clip,linked` | Also pulls mesh draws with clip distances (`clip`) and those translated as a linked pair (`linked`) | in the command | draws left to the mesh stage: `clip` 38 → 0, `linked` 144 → 0; gaps between encoders 8.1–8.7 ms against 11.5–12.6 ms without (four runs, 16 Dec) |
| `VICTORY_HOST_DAZ=1`, `VICTORY_HALVES_GROUP_SKIP=1` | Denormals as zero; group-wide skips in the shadow walkers | in the command | measured on older builds |
| `VICTORY_FAST_MINMAX`, `VICTORY_HALVES_FAST_FIRST`, `VICTORY_MSC_STAGE_FLAGS`, `VICTORY_METAL_MERGE_PASSES`, `VICTORY_METAL_RT_LAZY_USAGE` | Small shader and pass switches | in the command | together within run-to-run noise |
| `VICTORY_METAL_CLAMP_NO_SPLIT=1` | No encoder split at indirect clamps | in the command | within run-to-run noise |
| `VICTORY_FLOAT_EMU=plain` | Leaves out the console's float fix-ups (denormal flushes, signed-zero min/max, turn reduction of sine and cosine) in translated programs | in the command | part of the 16 Dec base series; no visible change |
| `VICTORY_METAL_CLEAR_PAST_BARRIER=1` | A barrier with no resource keeps deferred clears for their own pass | in the command | part of the 16 Dec base series |
| `VICTORY_METAL_TILE16=1` | 16x16 tiles for small render passes | in the command | part of the 16 Dec base series |
| `VICTORY_METAL_BLEND_ONES=1` | A new or reset command list starts with a blend factor of ones, as on the console | in the command | correctness |
| `VICTORY_VIEW_SHAPE_PADDING=2` | Zeroes the padding words of placed view shapes | in the command | correctness |
| `VICTORY_METAL_INIT_PROBE_RAYS=1` | Zeroes the probe ray directions when ray activation is left out | in the command | correctness |
| `VICTORY_CONSERVATIVE_HIZ=1` | The depth pyramid's first level from minimum gathers, so no texel misses an occluder (from WinMac) | in the command | correctness |
| `VICTORY_AMBIENT_FLOOR=0.3`, `VICTORY_AMBIENT_SKY=0.36,0.05,0.4` | Ambient light estimate: no texel gets less than 0.3 of the stand-in light; the ambient follows the sky dome | in the command | picture |
| `VICTORY_METAL_RR_FRAG_WAIT=3` | Half the render passes wait only before their fragment stage | in the command | about 0 on average (GPU −4.3 ms by day, +1.1 and +3.2 ms by night) |
| `VICTORY_SHADOW_TYPED_EVICT=120` | Every 120 frames, frees typed-view shadow buffers no slot uses | in the command | check run: 1,321 of 1,415 freed |
| `VICTORY_SHADOW_TYPED_REFILL=1` | A typed-view shadow found again is copied again from game memory | in the command | on in the same check run |
| **Textures and streaming** | | | |
| `VICTORY_METAL_DETILE_FAST=1` + `VICTORY_METAL_BG_REFRESH=1` | Faster detiling, background texture refresh | in the command | without them: uploads +5.1 ms a frame |
| `VICTORY_METAL_STREAM_FAST=1` | Five parts of texture streaming made faster | in the command | without it: uploads +1.7 ms a frame |
| `VICTORY_MIPS_ON_CARD=1` | The title's mip streaming is replaced: streamed texture levels are handled on the GPU, all ten of the title's functions or none (from WinMac) | in the command | pair of runs: frame 66.8 → 64.2 ms, frames of 90 ms or more 11.4 → 6.0 %, peak memory 16.0 → 15.0 GiB; smoother, the world loads in better |
| `VICTORY_KEPT_MIPS_MB=1024` | A store of texture levels already read, up to this many MB | in the command | changes found in the store 21 → 64 %, reading for a delivered texture 70.9 → 34.5 KiB; frame unchanged; GPU memory +1.4 GiB (pair of runs, 18 Dec) |
| `VICTORY_BCPACK_FAST=1` | The fast BCPack decoder for streamed textures | in the command | 155,276 reads in nine runs, none refused |
| `VICTORY_METAL_TEX_MIP_DROP=0` / `=2` | `=2` leaves out the two most detailed levels of large textures; `=0` keeps them all | `=0` in the command, **only with `MIPS_ON_CARD`**; `=2` without it | `=0` with `MIPS_ON_CARD`: sharp loading-screen art, peak 15.3 GiB in 28 minutes. `=2` against `=1`: texture delivery 1.5–2 times faster, 1.4 GiB less memory, part of the 2D art softer. `=0` without `MIPS_ON_CARD`: out of memory |
| `VICTORY_METAL_TEX_MIP_KEEP_SCREEN=1` (+ `_FIRST_MIB=<MiB>`, default 64) | With `MIP_DROP`, keeps whole the textures that look like screen art: sides not powers of two, plain formats, a whole mip chain, and the first MiB made while the loading screen shows | optional | saves part of the art; the rest of the loading screen stays soft |
| `VICTORY_METAL_TEX_MIP_COPY_REMADE=1` | A GPU copy into a level `MIP_DROP` left out goes to the texture made again whole, instead of being dropped | in the command (matters with `MIP_DROP=2`) | — |
| `VICTORY_METAL_CACHE=<folder>` | Shader cache and the bridge's pipeline archive, kept in segments of 512 pipelines or 128 MB, saved every 128 | in the command | the shader queue empties within seconds of the world appearing (5–11 minutes before) |
| `VICTORY_MIRROR_PUT_OFF=1` + `VICTORY_BUILDING_SHORT=1` | A recording thread that finds the heap lock busy puts its changed heap slots off to the sync before the submission instead of waiting; a heap sync lets the lock go about every 256 slots | in the command | frame −6.5 to −10.3 ms in two pairs of runs, almost all of it CPU gap; texture delivery is slower (p50 13–20 ms against 6–9) |
| **Memory** | | | |
| `VICTORY_METAL_PHYS_LAZY=map` | Large physical-page allocations in sections made resident when first mapped | in the command | with the next two: wired memory while driving 18.9 GiB against 20.7 GiB (four runs against four, 20 Dec); frame within noise |
| `VICTORY_METAL_LAZY_WRAPS=cpu,large` | The title's commits are wrapped without residency until the GPU can reach them | in the command | measured with `PHYS_LAZY` |
| `VICTORY_METAL_ALIAS_LAZY=1` | The physical pages of the render targets' pool in sections of 1 MiB, resident when the GPU reaches them (from WinMac) | in the command | measured with `PHYS_LAZY` |
| `VICTORY_METAL_ALIAS_SHARE=1` | The render targets of the title's pool are placed in one Metal heap and share memory where the title has them share pages (from WinMac) | in the command | with the three above: peak wired memory 18.2 GiB against 20.7 GiB (three runs, 20 Dec) |
| `VICTORY_AUDIO_STEADY=1` | When Wine's spatial audio buffer is full, the title's update is tried again for up to 40 ms instead of failing, so the title does not stop asking for sound (from WinMac) | in the command | correctness |
| `VICTORY_METAL_BG_NO_WAIT=1` | A submission does not wait for a background texture refresh still running | optional | not measured |
| `VICTORY_DSTORAGE_BATCH=1` | Streaming batches with the fewest bytes left go first, as in WinMac; reads not yet answered are passed by eight batches at most | in the command | the world fills in sooner (the owner's eye); status latency of large batches p50/p95 18/114 ms against 22/121 |
| `VICTORY_DSTORAGE_INFLATE=libdeflate`, `VICTORY_DSTORAGE_INFLATE_CACHE=256` | Faster decompression of streamed data, with a cache of inflated data | in the command | works, not measured alone |
| `VICTORY_DSTORAGE_SKIP_ADLER=1`, `VICTORY_DSTORAGE_BCPACK_DIRECT=1` | More decompression shortcuts | optional | works, not measured |
| `VICTORY_QOS=1` | Starts Wine and the game at the highest throughput and latency tiers (`taskpolicy`) | optional | works, not measured |
| **Upscaler and frame generation** | | | |
| `VICTORY_METAL_UPSCALER=metalfx` | MetalFX temporal upscaler, then sharpening (`VICTORY_METAL_UPSCALER_SHARPEN=<0..1>`) | in the command | GPU 52.9 and 53.3 ms a frame against 55.5 ms with the title's own (single runs) |
| `VICTORY_FRAMEGEN=mvfg` | A generated frame from the title's motion vectors | optional | 20 Dec, four-minute drives: 19.0–19.2 real fps (19.3 without), 1.0 ms of GPU time a generated frame. 13 Dec: about 29–30 fps on screen from about 15 real |
| `VICTORY_FRAMEGEN=metalfx` | A generated frame with Apple's frame interpolator | optional | 20 Dec, four-minute drives: 18.3 real fps, 3.64 ms of GPU time a generated frame; trails behind moving things (the owner's eye) |
| `VICTORY_FRAMEGEN_PACE=1` | With frame generation, holds a generated picture for whole refreshes so that the title's frame sits nearer the middle of its pair | optional | the title's frame off the middle of its pair by 6 ms against 16 ms, the pair no longer than the frame; 3–7 % of the title's frames go without a generated one shown (20 Dec) |
| `VICTORY_TURN_LIMIT_PATCH=1` | Removes the title's cap on camera turn between frames | in the command | — |
| **Pad** | | | |
| `VICTORY_DUALSENSE=1` | PlayStation pads (DualSense, DualSense Edge, DualShock 4) read over HID, USB or Bluetooth | optional | about 2 % of one core over USB |
| `VICTORY_DS_TRIGGERS=1` | Adaptive triggers, including the throttle notch in vehicles | optional | — |
| `VICTORY_DS_RUMBLE=1` | Rumble with the DualSense motor curve | optional | — |
| `VICTORY_DS_HAPTICS=1` | Haptic feedback through the pad's USB audio endpoint, USB only (`VICTORY_DS_HAPTICS_GAIN_DB`) | optional | — |
| `VICTORY_PROMPTS=playstation` or `=auto` | PlayStation button pictures (`auto`: when a PlayStation pad is open) | optional | — |
| `VICTORY_AUTO_DRIVE=0` | Turns off the keyboard's driving mode that switches itself on from the trigger rumble; with a pad it is not needed | optional, with a pad | — |
| `VICTORY_PAD_REARM=1` | A pad whose packets stop arriving has its read armed again | optional, with a pad | — |
| `VICTORY_MOUSE=0` | Leaves out the mouse as the right stick and triggers | optional, with a pad | — |
| **Screen effects** (all on unless you leave them out) | | | |
| `VICTORY_POSTFX_VIGNETTE=0`, `_DARK_EDGES=0`, `_DOF=0`, `_HEAT_HAZE=0` | Leave out the vignette, the dark screen edges, depth of field or heat haze | optional | not measured |
| `VICTORY_POSTFX_AIM_VIGNETTE=0` | Leaves out the darker vignette when aiming or moving fast | optional | not measured |
| **Diagnostics** | | | |
| `VICTORY_METAL_MEMLOG=1` | Every 5 s: device memory allocated and memory by kind | in the command (the peak above is read from it) | — |
| `VICTORY_INPUT_WATCH=1` | A log line a second about a pad that is off rest (off by default since 21 December; the scripts set it before) | — | — |
| `VICTORY_METAL_CPU_TIMES=1`, `VICTORY_METAL_GPU_TIMES=1`, `VICTORY_METAL_QUEUE_STATS=1`, `VICTORY_METAL_SEND_REPORT=1` | Timing and queue lines in the log | optional (the 17 December numbers were measured with them) | — |
| `VICTORY_CPU_LOAD=1` | The Mac's load by process, a line a minute into `<log>.cpu.txt` | optional | — |
| `VICTORY_METAL_DELIVERY_LOG=1` | Texture delivery by step and the guard lock's waits by thread, a line beside the streaming split | optional | — |
| `VICTORY_DSTORAGE_STATS=1` | DirectStorage latency and throughput in the log | optional | — |
| `VICTORY_ALIAS_PHYSICAL=count` | Counts of sections and reservations in the log | optional | — |

Tried on 17 Dec and left off (the code stays, off by default): `VICTORY_LOOP_CONSTANTS` (loop constants in registers, −0.1 ms, noise), `VICTORY_METAL_CLEAR_PAST_PASS` (clears waiting past other passes, no change), `VICTORY_LOD_SCALE` with `VICTORY_VEHICLE_LOD_BIAS` (no visible gain, more memory). Taken out after the A/B series: `VICTORY_MERGE_DRAWS` (no loss without it). Removed from the code after they failed or gained nothing on the M1 Max: Metal IR without bounds checks (`VICTORY_METAL_FAST_IR`: command buffers fail), enhanced barrier groups (`VICTORY_METAL_ENHANCED_BARRIERS`: 2.75 ms slower, a GPU fault), `VICTORY_MEMORY_FAST` (GPU errors), `VICTORY_METAL_BIND_DETILE`, `VICTORY_DSTORAGE_WORKERS` and `VICTORY_MIRROR_SYNC_WORKERS`.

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
| 17 Dec | 1920x1080 | Classic title gameplay, 28 minutes, real frames | 19.5 | 47.8 |
| 20 Dec | 1920x1080 | Ordinary play, 26 minutes, real frames, no diagnostic switches | 23.6 | 38.5 |

---

## Stability

- **20 Dec: 26 minutes of ordinary play with no crash**, no GPU error and no out-of-memory error; peak GPU memory 16.1 GiB, no swap growth.
- **17 Dec: 28 minutes of classic title gameplay with no crash** and no out-of-memory error; peak GPU memory 15.3 GiB, no swap growth. One GPU command buffer error (Invalid Resource) in the third minute did not interrupt play.
- The owner's two longest drives on 13 Dec ran **33 and 30 minutes with no crash**.
- **Long sessions:** an out-of-memory condition that used to appear after about 25 minutes of driving was traced to a buffer leak and is fixed in this build (`VICTORY_SHADOW_TYPED_EVICT`, in the recommended command).

---

## Testing wanted

**Testers with M1 and M2 Macs are wanted: every model of both, the M2 Max above all.** Chips before the M3 have no hardware ray tracing and no hardware mesh shading (Metal runs a mesh program there in a hidden compute pass before the rasteriser), so what we build for our M1 Max, mesh draws pulled into compute and the ray chain's empty dispatches left out among them, is made for those Macs too.

The port is tuned on an M1 Max, but owners of any Mac with Apple Silicon are welcome to test it. On the M1 Max its results are comparable with those of other ports, which are mostly tested on considerably faster machines. A faster Mac may well reach a higher frame rate, but we have not measured that: please send your logs and numbers.

> **Work in progress.** A new launcher and the next step on frame rate are expected in the next update. Several agents work on the port in parallel, each on its own task.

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

- **Most frames are bound by the GPU, the slowest by the CPU.** In ordinary frames the GPU works about 41 ms of the frame; in the slowest tenth it waits for the next frame's work, which the title's own code under Rosetta prepares too slowly.
- `VICTORY_METAL_TEX_MIP_DROP=0` needs `VICTORY_MIPS_ON_CARD=1`: without it memory runs out (21.8 GiB on the device), and `MIP_DROP=2` is the fallback, with part of the loading screen's 2D art softer.
- **The picture is about 3 % too wide.** The 1920x1080 output is fitted into the 1720x938 window without keeping its proportions (16:9 into 1.83:1); a fix is in progress.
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

From the [WinMac](https://github.com/sahib453/WinMac) port (GPL-3.0), at 525a124 and earlier: the mip streaming on the GPU (`VICTORY_MIPS_ON_CARD`), the streaming batch order (`VICTORY_DSTORAGE_BATCH`), the conservative depth pyramid (`VICTORY_CONSERVATIVE_HIZ`), the view-shape padding (`VICTORY_VIEW_SHAPE_PADDING`), the probe-ray fix (`VICTORY_METAL_INIT_PROBE_RAYS`) and the blend factor of a new command list (`VICTORY_METAL_BLEND_ONES`). The ambient light that follows the sky dome (`VICTORY_AMBIENT_SKY`) is from belobug's 705a2d0.

From the WinMac port as well, 18–20 December: render targets sharing one heap and their pages made resident lazily (`VICTORY_METAL_ALIAS_SHARE`, `VICTORY_METAL_ALIAS_LAZY`), the full spatial audio buffer retried (`VICTORY_AUDIO_STEADY`, after sahib453's c7590ae, adapted there from Farhan Akhtar's 4481306), gathers kept inside their level (`VICTORY_GATHER_CLAMP`, bf755d0) and whole-number clears into normalized textures (`VICTORY_METAL_UNORM_CLEARS`, #234). From [srt54558/macbox-gdk](https://github.com/srt54558/macbox-gdk) (GPL-3.0): the lockstep slots of the sun-shadow programs (`VICTORY_HALVES_SITE_SLOTS`, a7b3583), the float-to-unorm patch kept in compute (`VICTORY_MSC_COMPUTE_UNORM`, #171) and the median of a NaN (`VICTORY_MED3_NAN`, after #171). The six recording threads (`VICTORY_RECORD_THREADS`) use the table and relocation code of baghdady92usa's larp-macos fork at 317dda4c (GPL-3.0-or-later).

**Thanks** to [h2o-cbr](https://github.com/h2o-cbr) for the M1 Max field notes ([#8](https://github.com/Animacustoms/ZverDVD_M1_Max/pull/8), [#9](https://github.com/Animacustoms/ZverDVD_M1_Max/pull/9), in [docs/M1-MAX-FIELD-NOTES.md](docs/M1-MAX-FIELD-NOTES.md)) and for proposing the audio fix ([#10](https://github.com/Animacustoms/ZverDVD_M1_Max/pull/10)), and to [kettoke](https://github.com/kettoke) for testing on an M1 Pro and the measurements posted in the comments of [#9](https://github.com/Animacustoms/ZverDVD_M1_Max/pull/9).

This project is not affiliated with or endorsed by the publisher of any game, Microsoft or Apple.

## License

[GPL-3.0-or-later](LICENSE).
