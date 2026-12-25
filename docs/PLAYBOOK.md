# PLAYBOOK — what we tested on an M1 Max and what we learned (20 Dec)

[est.] = estimate, [hyp.] = hypothesis.

Everything else was measured in a log or read in code. Single-run numbers are marked as such; they are not A/B results.

Field notes from another M1 Max: [docs/M1-MAX-FIELD-NOTES.md](M1-MAX-FIELD-NOTES.md).

---

## 1. How we test

### The machine and the build
- One Apple M1 Max, macOS 27.3. The title's Windows build runs under CrossOver Wine, x86-64 under Rosetta. The D3D12.X work is translated by our own Metal bridge, not by Apple's D3DMetal.
- The title renders 1280x720 and outputs 1080p (the console profile we target). The window on the M1 Max's screen is 1720x938, so the 1080p output is fitted into it, about 3 % too wide (see §5).
- Game time step: the title's own 1/15 s; launchers do not override it. Runs before that change used 0.25 s and cannot be mixed with later ones.

### Two kinds of runs
1. **Autoruns of the prologue cutscenes** (our autorun script). They are repeatable and need nobody at the keyboard.
   - The profile presses Enter on a timer (`VICTORY_KEYS`, at 20, 30 and 40 s).
   - A hang watch stops a run that is stuck (limit 900 s). It does not catch every GPU hang: we also stop a run by hand when gpu_errors pass 1000 or a frame stays above 2 s for over a minute.
   - The cutscenes are GPU-bound: frame − GPU time is about 1 ms in the cutscenes (owner's prologue runs by hand, 13 Dec), against 4–16 ms when driving (owner's drives 12–14 Dec: 13–16 on 12 Dec, 4–7 on 13 Dec, 11–14 on 14 Dec). CPU-side changes are invisible in cutscenes by construction.
2. **The owner's drives.** They are the only real test for CPU-side changes and streaming, but each drive takes a different route.
   - Driving is 10–15 times noisier than the prologue (8 prologue runs played by the owner by hand, a new game each time, 12–13 Dec, before the autorun script existed, against drives; background load was not recorded in them).
   - **Screenshots every 30 s** in the runs that check the picture (the first run of a build and the base). A defect seen in one run is looked for at the same second of the route in the base run before it is blamed on a switch: light and time of day differ from run to run.
   - Until 14 Dec an out-of-memory error came after 26–28 min of driving because of a buffer leak (owner's drives, 13 Dec). The leak is fixed in the current build (see §4), but so far only two prologue autoruns of ≈ 7 min each have run with the fix; no drive yet. The fix is confirmed by a drive of ≥ 30 min, and drives for stability last ≥ 30 min to catch anything new.

### Noise and how many runs
- Owner's prologue runs by hand: σ of the mean frame 0.19 ms (8 runs). Autoruns: σ ≈ 0.39 ms (three pairs of runs) [est.]; σ between blocks ≈ 0.58 ms (warm autoruns, 4+4+4).
- 2+2 runs resolve ≈ 1.2 ms, 3+3 ≈ 0.95 ms [est.]. In a static scene with async-compute changes, 2+2 could not resolve effects below ≈ 4–9 ms (static 2+2 series).
- Order **ABBA** (or blocks: one warm-up run, then counted runs) so that drift and warm-up do not favour one arm.
- **Warm cache, own cache per variant.** Switches that change shaders evict each other's Metal pipelines when they share a cache. Each variant gets its own `VICTORY_METAL_CACHE`, and the warm-up run is not counted.
- **Criterion first.** The pass/fail rule is written down before the first counted run.
- "Noise" is not "no effect": we state the smallest effect the series could have seen.
- **A/B inside one run** (since 16 Dec). `VICTORY_METAL_AB=<name>` switches one change on and off by halves of 64 frames (about 4 s), and the log gives each half its own GPU times. Both halves see the same route and the same time of day, so a GPU change of a few tenths of a millisecond can be read from one 3–5 minute run. One name per run; a change that alters shaders needs its programs built for both halves before counting.
- **Equal-load bins.** Different routes are compared only in bins of equal draws (for example 900 draws or more), never as whole-run means.
- **The scene decides more than the build.** A 26-minute free session ran at 22.6 fps in the world, the four-minute base drives of the same build at 19.3: 817 draws a frame against 1,438. In bins of equal draws the two agree to a few hundredths: 19.7 and 19.5 fps at 1,200–1,500 draws, 19.4 and 19.4 at 1,500–1,800, 18.05 and 18.05 at 1,800–2,400 (20 Dec).
- **Diagnostic switches cost little.** The same long session ran without the timing and queue switches; with the scene mix of the base drives its frames give 19.6 fps against 19.3 with them, about +0.3 fps [est.]. Numbers for the README come from a run without them; everything we want to take apart comes from runs with them.
- **World windows apart from menus.** The menu, the map and the pause run at the title's cap of 30 fps with 10–15 ms of GPU time. A window counts as the world from 130 render passes a frame; "best windows" and "best 10 %" are taken over world windows only, or they are all menu (20 Dec: best 10 % of all windows 30.0 fps, of world windows 27.1).
- **The first windows of the world are dropped.** The frame in which the world appears takes 590–720 ms in every run (the upscaler is made, the first acceleration structures are built). It falls into the last loading window or into the first world window by chance, so the first two world windows are left out of every comparison.
- **Worst and best 10 % of 5 s windows** beside the mean (since 18 Dec): the worst tenth is where the frame rate is felt, and it is where frame generation needs 25 real fps.

### Sharing one Mac between many workers
- A lock file on the Mac names who measures and since when. While it exists, nobody builds, runs tests or heavy scripts. If something must run, it runs with `nice -n 19`, one process.
- **No builds during counted runs.** A build in the background spoils the run (see §3).
- Background load is measured, not guessed. `VICTORY_CPU_LOAD=1` writes a line a minute on the Mac's cores (the game, Wine, the Metal compiler, other processes) and a summary at the end of the log.

### Log lines we read
- `switches given from outside` — what the run really had on. We compare these lines between runs before comparing any numbers.
- `metal frame summary` (frame, GPU, gpu_errors, `pipelines_waiting`) and `frame_hist`. A `frame_hist` bucket is named by its **upper** edge: `100:n` counts frames from 90 to under 100 ms, so "100 ms or more" is the buckets from `110` up. 1% low = 1000 / the 99th percentile of the frame time from the summed buckets.
- Scene windows only: 5 s windows with GPU > 30 ms and > 20 frames; means are weighted by frames.
- Cost lines:
  - `metal heap sync split`, `send report`, `metal upload split`;
  - `mesh pull`, `mesh pull variants`, `gpu gaps`;
  - `framegen` / `framegen: shown`;
  - `dstorage lag`;
  - `timeline SLOW FRAME` (dumps of slow frames);
  - `buffer sources`;
  - `cpu_load summary`.
- Since 20 Dec, for the worst windows: `wraps lock reads by source`, `core wait`, `frame threads closing lists alone`, `gpu holes over 1 ms`, `focus` (where on the map the window is).
- Log lines carry colour codes between words: strip them before any pattern match, or a pattern that spans two fields finds nothing.
- **Read the whole log, not its first screen.** Report first how the run ended (reached the end, the game quit by itself, a hang), then the numbers.

---

## 2. Hypotheses that did not hold

| idea | how we tested | number | why it did not work |
|---|---|---|---|
| **More parallel heap sync** (`HEAP_SYNC_PAR_MIN=512`; the default threshold is 4096 slots) | two owner drives against three base drives; compared at equal load (equal "told" slots) | "compare and write" 14.2 / 11.3 ms vs 6.7 / 7.2 / 5.5; at equal load ×1.8–2.3; heap-sync wait in the frame 15.0 / 12.0 vs 6.4–7.9 ms (owner's drives of 23 and 13 min, 14 Dec, against three base drives of 13 Dec) | Each share was about 20 µs, shorter than waking a worker [hyp.], and the workers are busy recording the title's lists. The submit thread waited for them. `HEAP_SYNC_REPORT=1` was on in the same drives; its share is not separated [est. ≤ 1 ms]. It did not work; the default stays 4096. |
| **Detile at bind time on a separate thread** (`BIND_DETILE`) | same drives | wait +0.86…+1.11 ms per frame; detile on the submit thread did not drop (2.54 / 2.65 vs 1.23–1.82); the extra thread costs 4.0–4.7 ms CPU per frame | Work moved but the submit thread still waits. Effect on route not separated. No gain seen in two drives (not A/B, routes differ); it stays off until a separate measurement. |
| **GS emulation, part B** (rect lists through the vertex pipeline instead of mesh) | code review, then a GPU probe run (`VICTORY_METAL_GS_PROBE`) | rect pixels 2.41 + 0.12 ms, paid by the title's pixel shader; ceiling ≈ 1.1 ms, realistic 0.4–0.8 ms [est.] (one prologue autorun with the probe, 13 Dec) | Code review: our path does not make fragments dearer. About 1 % of the frame for a risky translator change: not done. |
| **Merge draws with mesh pull** (`MERGE_DRAWS`) | owner A/B, 11 Dec | without it GPU −2.1…−3.5 ms (noise), pipelines −29 % | No gain. Removed. |
| **`RR_FRAG_WAIT=3`, `CLAMP_NO_SPLIT=1`** | bench, then owner A/B ×3 | `RR_FRAG_WAIT`: bench −3.6 ms GPU, in play ≈ 0 on average (−4.3, +1.1, +3.2); `CLAMP_NO_SPLIT`: frame +0.4, GPU −2.1 without it — noise | Neutral in play. They stay in the base and may only be removed together. |
| **Unmapping on placeholder `VirtualFree` as the cause of the memory leak** (`XMEM_UNMAP_PLACEHOLDER`) | code review, a fix behind a switch, counters of free paths and buffer sources in a drive | the game's sections were 4 buffers, 4679 MiB, outside the pool; the pool grew from typed shadow buffers: 2737 → 15243 (171 → 953 MiB) in 15 min of one drive (14 Dec); 17 159 (1073 MiB) at 23 min | Placeholder reservations are rare with Metal. The leak is elsewhere and is fixed (see §4). |
| **Write-order barriers from a sibling fork** (`uav_order`, upstream 254ad95) | code reading | 0 ms: our write-order barriers exist only under `VICTORY_HALVES_ORDER=1`, off in the base; among the top-20 shaders there is only one barrier without a UAV fence | Nothing to remove. Closed without code. |
| **Fewer barriers between dispatches** (a "ComputeWave"-style barrier pass) | trial run, 10 Dec | removable barriers 0 of 32 558; the trial cost +2.75 ms and failures | Every dispatch reads and writes "unknown" resources, so no barrier can be proven safe. Not ported. |
| **"MetalFX frame interpolation does not work on M1"** | direct call to `MTLFXFrameInterpolator` outside the game, then in the game | outside: `supportsDevice` = 1, created for 4 colour formats × depth, 0 failures in 18 calls per set, native and under Rosetta (stand outside the game); in the game: 3.74 ms GPU per generated frame, run reached the end (one prologue autorun) | What failed was another port's path through D3DMetal (error `0xbad00000`). MetalFX interpolation itself works on M1 Max. |
| **Prototype: fewer repeated loads in a heavy compute shader** | shader override in the bridge, equal work | +3.4 % (control), +5.5 %, +15.2 % per call | Slower. Spill rose in the same order (304 → 1008 B) [hyp.: longer value lifetimes]. |
| **Writer threads off the submit path** | owner A/B drives, 12 Dec | frame −6.0 ms (76.4 → 70.4), but streaming p95 ×≈ 2 and heap sync +5.8 | Faster frames, worse streaming. Not accepted: the owner ranks streaming above fps. |
| **Spin on `BUILDING`** (`METAL_BUILDING_SPIN=1`) | owner A/B | heap sync +1.03; ≥ 100 ms frames +7.7 pp | Worse everywhere. Reverted. |
| **`HOT_OPEN=2`** | owner A/B | upload +8.7; p99 +26.5 | Worse. |
| **Two async-compute chains in one queue** (`QUEUE_FENCES=ceiling`) | static scene, 2+2 | GPU busy −1.2 ms (noise); idle 2.3 → 11.9 ms | No effect in static scenes; not tried in driving. |
| **Loop constants in registers** (`VICTORY_LOOP_CONSTANTS`, 8 programs) | A/B inside one run, 17 Dec | GPU −0.10 ms (90 %: −0.26…+0.09), the same difference where the change does not apply | Noise. The code stays, off. |
| **Clears that wait past other passes** (`VICTORY_METAL_CLEAR_PAST_PASS`) | A/B inside one run, 17 Dec | passes without draws 28.1 vs 28.4 a frame, 1.12 ms in both halves; 13 704 clears waited, 0 were taken by their own pass | A clear's own pass never comes before the next barrier, so waiting gains nothing. Off. |
| **Clears that wait past dispatches** | code reading | 73 % of dispatches (127 645 of 174 243 in 5 s) read textures by heap index, so their resource list says "any" | Not safe to prove; for the rest the gain would be ≤ 0.05 ms [est.]. Not done. |
| **Culling hidden triangles in mesh pull** | stand in the title's shape (39 passes, 3 315 draws), three runs | 2.25 → 2.14–2.22 ms (1–6 %) at 40 % of the triangles kept; −21…−24 % only where geometry dominates | Under the 30 % threshold: the passes themselves hold the time. Closed. |
| **Fewer command buffers** | stand | gap at a buffer boundary 15.8 µs vs 15.0 µs between two encoders (27.1/27.2, 36.8/35.8) | Nothing to gain. Closed. |
| **"Depth is not compressed on the M1 Max"** | stand | depth targets are already compressed | Wrong premise. Closed. |
| **"Our compute is slower than D3DMetal"** | one trace of each, program by program, 14 Dec | compute 29 vs 35.5 ms: ours is faster; render passes lag about 5.8 ms | Refuted for compute; the render lag is real. |
| **Farther detail** (`VICTORY_LOD_SCALE=1.3`, `VICTORY_VEHICLE_LOD_BIAS=0.5`, 10 texture upgrades a frame) | owner's eye against a base run on the same route, 17 Dec | no visible change; frame +0.3 ms; peak 15.3 GiB | No visible gain for the memory it takes. Off. |
| **Eight recording threads** (`VICTORY_RECORD_THREADS=8`; six are in the base) | two drives against two of the base, 20 Dec; the first run with it apart | 19.46 vs 19.33 fps; worst 10 % of windows 15.49 vs 15.49; the longest recording thread 25.1 vs 30.5 ms by the clock, the frame thread's own time 35.9 vs 36.2 ms; the process waits for a core 415 vs 385 ms a frame, summed over threads | The frame does not wait for the longest recording thread: 5 ms off the thread gave the frame 0.3 ms. In the first run with it, sunlit asphalt showed rectangular tiles of light in two screenshots of eight; the base at the same places shows none (the light differed), cause not found. Stays at 6. |
| **Six recording threads instead of five** (`VICTORY_RECORD_THREADS=6`) | three drives against three, 20 Dec | frame 52.9 vs 53.0 ms; worst 10 % of windows 15.6 vs 14.9 fps, within noise | The same finding one step earlier: recording is 2.5 ms shorter, the frame is the same. It is in the base because it costs nothing. |
| **Culling hidden triangles in mesh pull, in play** (`VICTORY_METAL_PULL_CULL=1`, `=count`) | A/B inside one run, 30 world windows | GPU +0.57 ± 0.46 ms (+0.08 ± 0.51 at 1,300 draws or more), frame +1.74 ± 0.82 | The stand of 17 Dec had said 1–6 %; in play it takes nothing off the GPU. In the counting mode the owner saw black squares on asphalt; by the code that mode culls exactly as `=1`, cause not found. Off. |
| **Holding a generated frame for half a frame** (`VICTORY_FRAMEGEN_PACE=1`, first version) | two drives, 20 Dec | pairs of 62–67 ms at a frame of 55–56 ms; 80 % of the title's frames shown late (241 of 300); 15.8–16.4 of the title's own frames a second on screen | The hold of 27.5 ms was rounded up on the display's 8.3 ms grid to 33.3 ms, so every pair grew. The second version counts whole refreshes itself: the title's frame 6 ms off the middle of its pair instead of 16, the pair as long as the frame, 2–4 % late; 3–7 % of frames go without a generated one shown. |
| **MetalFX frame interpolation in play** (`VICTORY_FRAMEGEN=metalfx`) | two drives against two with `mvfg`, 20 Dec | 18.3 real fps vs 19.0–19.2 (19.3 without generation); 3.64 vs 1.0 ms of GPU time a generated frame; worst 10 % of windows 13.4–13.8 vs 14.5–14.8 fps | About 1 fps dearer than our motion-vector generator, and the owner saw trails behind moving things in both drives. `mvfg` stays the one we recommend. |
| **More encoder boundaries cost nothing** (the premise behind splitting a chain of dispatches into one-dispatch encoders, `VICTORY_METAL_SPLIT_FNV`, an instrument) | one drive against the base, 20 Dec | compute encoders 477 vs 67 a frame; GPU 61.6 vs 47.2 ms; pauses before them 12.1 vs 1.0 ms | A boundary of a compute encoder costs about 27 µs of GPU idle on the M1 Max; in an ordinary frame about 17 µs. |
| **Taking the encoder-boundary tax back** | a GPU trace of the base, 20 Dec; A/B inside one run for the two levers | about 330 idles shorter than 50 µs make 5.5 ms a frame; compute and drawing taking turns 2.3 ms of it. Hoisting passes (`PASS_HOIST`): GPU +1.14 ± 0.57 ms, frame +0.98 ± 0.77. Merging pull launches (`PULL_MERGE`): +0.43 to +0.67 ms | Both levers against the turn-taking lost. Merging compute encoders with their neighbours has a ceiling of 0.41 ms (the compute-to-compute idles). |
| **"Lazy memory lowers the GPU memory peak"** (`PHYS_LAZY=map`, `LAZY_WRAPS`, `ALIAS_LAZY`, `ALIAS_SHARE`) | four drives against four, then three; a 26-minute session | the Mac's wired memory 18.9 vs 20.7 GiB while driving, peak 18.2 with `ALIAS_SHARE`; device memory allocated: peak 16.1 GiB in 26 minutes, 15.3 on 17 Dec | It frees wired pages the title holds but the GPU never reaches; what the device has allocated is not touched. Worth having, but it is not the peak the README shows. Before the runs the first lever had been estimated at 2.5–3.5 GiB; that was the estimate of a mode the build does not have. |
| **"The worst windows come from streaming, new textures or shaders"** | 208 world windows of six drives, the worst tenth against each run's median, 20 Dec | frame 50.9 → 64.9 ms: the title's own time +6.4, heap sync +3.8, the rest of execute +2.6; correlation with the frame: disk reads +0.03, first uploads +0.15; mesh-pull draws 2,904 → 5,294 (+0.81) | They are one place: 11 of 14 worst windows within 150 m of where the drive starts (a yard and the first street under trees), 13 of 15 in the next session. Dense geometry near the camera, not loading. |
| **A store of kept texture levels makes the frame shorter** (`VICTORY_KEPT_MIPS_MB=1024`) | pair of drives, 18 Dec | reading for a delivered texture 70.9 → 34.5 KiB, found in the store 21 → 64 %; frame unchanged; device memory +1.4 GiB | Delivery is twice as cheap and the frame does not notice: it was not waiting for delivery. Kept for the streaming. |
| **`FLOAT_EMU=ftz,minmax`** | warm autoruns, 4+4+4 | −0.54 ms frame, under the −0.83 threshold; a code 9 in warm-up | Not a candidate. (The `plain` variant: −1.33 frame / −1.64 GPU, ≈ 2.3σ; in the base since 16 Dec.) |

---

## 3. Mistakes in our process (and the lesson)

1. **Builds during counted runs.** A run in one arm had 5.16 cores of background load (a Rust build in the background). Cutscenes started at 149 s instead of 59–62 s, and the run was useless (prologue autorun, 13 Dec). Bridge builds were also done twice under someone else's lock, and one database reload overlapped a counted run of a static series.
   **Lesson:** the lock is checked in the same command that does the work. Builds use `CARGO_BUILD_JOBS=1 nice -n 19`, and only when the lock is free. A queue runner may drop the lock between runs, so wait for the runner process to exit, not only for the lock file to disappear.
2. **Black screen from a missing translator library.** A run in a fresh worktree had no `wine-cx` in its `target`, so `libmetalirconverter` was not found. Every pipeline was refused (≈ 2600–2900 skipped) and the picture stayed black. At first it looked like an effect of the change under test.
   **Lesson:** a dry run checks that the converter library is there. Since 23 Dec `forjavi-play.sh` takes it from the Wine that runs and does not start without it (exit 4). A run with `skipped_refused > 0` is void.
3. **Auto-press lost.**
   - With `VICTORY_DUALSENSE=1` the HID pad took slot 0 and the keyboard's stand-in pad went away. The script's Enter presses reached nobody. Fix: 882bec21, in the current build; not yet verified in play.
   - When a background build slowed the start, the presses at 20/30/40 s came before the "press a key" screen. Fix: extra presses at 60/90/120 s.
   **Lesson:** check in the log that the title left the menu before you read any numbers.
4. **First start without data.** A run of another port stopped on the first-start menus (licence, gamma) because it was pointed at a data folder that had never been started.
   **Lesson:** use a copy of a data folder that has already been through first start.
5. **"Code 3 in every D3DMetal log".** We counted `Code=3` lines in another port's logs and called them GPU page faults. A real `MTLCommandBufferErrorDomain Code=3` page fault appeared in 1 log of 6 (2 lines). The other lines (16–31 in each of 5 logs, 2 in the sixth) were a different error with the same number: `AGXMetalG13X Code=3 "Unsupported i64 atomic operation"` while building a compute pipeline.
   **Lesson:** match the error domain and text, not the code number.
6. **Comparing drives on different routes.** A new build looked 3.5 ms worse than the base. Part of it was the route: a heavy stretch with GPU 72–74 ms existed only in the new drive. But the heap-sync slowdown was real and was separated at equal load, and the base also had frame generation on. Only heap sync could be separated reliably, by comparing windows at equal load.
   **Lesson:** A/B on one route, or compare at equal load (bins by draws or by slots), and say which numbers are separated and which are not.
7. **Detached chains not dry-run.** A night chain died on a shell quoting bug (`"$@"`) and the Mac stood idle for 1 h 45 min (13 Dec).
   **Lesson:** dry-run every step and run the first command by hand before detaching.
8. **Instrumentation that was not there.** A CPU-load switch was set in a series, but the tree under test did not contain the observer. The flag was in the log, the data was not (autorun series, 13 Dec).
   **Lesson:** a switch counts only if its own output line is in the log.
9. **A histogram read by the wrong edge.** `frame_hist` buckets were read as lower edges for several days, so our "frames of 100 ms or more" were really 90 ms or more. Comparisons held (the threshold was the same everywhere), absolute shares did not.
   **Lesson:** read the meaning of a log field in the code that writes it, not from its look.
10. **A run name already taken.** A new run group got a name an older group already had, so the run would have gone without its switches. A dry run caught it: its switch list was compared against the base.
   **Lesson:** every run group is dry-run and diffed against the base before the series; only its own switches may differ.
11. **A warm-up that warmed something else.** The warm-up for a shader-changing switch ran it as an in-run A/B, which builds the second variant of compute programs only. The counted run then built about 2 950 pixel pipelines while driving, and its numbers were void.
   **Lesson:** warm up with exactly the counted run's switches, until `pipelines_waiting` is 0.
12. **The pipeline archive failed to save.** A draw pipeline that shares a function with pipelines already saved in a segment made the next save of that segment fail (`cannot pack`; 180 failures in 347 resaves, 15–17 Dec). Fixed: a segment with draw pipelines is saved once, and new ones go to a new segment; a stand checks it.
   **Lesson:** count failures in the log lines of every save, not only the first error.
13. **Keeping every texture level without the GPU mip streaming.** `MIP_DROP=0` alone ran out of memory (21.8 GiB, code 8).
   **Lesson:** the code now raises `MIP_DROP` to 2 by itself when the mip streaming is asked for but cannot be set up, and the run script keeps the two together.
14. **A maximum taken by comparing strings.** The peak of device memory in a long run came out as 9.4 GiB: the script compared the numbers as text, and "9.4" is greater than "16.1". The peak was 16.1 GiB.
   **Lesson:** convert before comparing, and look at the spread of the values, not only at the extreme: here 277 of 288 lines were between 14.4 and 16.1.
15. **GPU test failures counted by the test's name.** A test name was searched for in the whole log, where it also stands in the list of tests and in lines of other tests, so passes and failures could not be told apart.
   **Lesson:** count the result lines (`FAILED`, `ok`), not mentions of the name.
16. **A list of runs declared before its group was defined.** The list named a group of switches that the script defined further down, so the series would have started with an empty set.
   **Lesson:** the same as in 10: dry-run the whole list and diff every run against the base before the first one.
17. **A share taken from the wrong whole.** A pass was said to take 15–17 % of the GPU; that was its share of the fragment stages alone, about 1.2 ms of the frame, and the notes had it already. Look up what is known before passing a figure on.
   **Lesson:** search the notes and reports for the topic first; a task carries only the gap.
18. **An instrument given the wrong name of a program.** A per-program instrument was handed the hash of the translated program where it wanted the title's own hash; its lines stayed empty for a whole series.
   **Lesson:** as in 8: a switch counts only if its own output line is in the log; check after the first run, not after the series.
19. **A storm of pipeline builds blamed on "a new build".** After several first runs with long shader queues we wrote that every new build rebuilds the pipelines. It is only a change of the shader translator or a new set of shaders that does.
   **Lesson:** one warm-up run per set of shaders, and say what changed in the build before predicting a storm.
   **Again on 21 December:** a build that only added a list to the translator's output (no switch on) ran its first run cold: 0 shaders from the cache, 4,474 translated, 6 fps in the storm, and the pad's haptics broke up with it. The cache keys on the translator's sources and on the text of `shader_cache.rs`, not only on the switches. Before a session: `git diff --stat <last build>..HEAD -- crates/victory-shader crates/victory-gpu/src/shader_cache.rs Cargo.lock`; if it is not empty, the first run is a warm-up. In a log, the first `shaders from the cache and translated so far` line says which it was.
20. **A long frame blamed on the switch under test.** The first run with eight recording threads showed a worst frame of 709 ms against 212 in the base. It was the frame in which the world appears, present in every run (673 ms in that base run), which here happened to fall into the first counted window.
   **Lesson:** find the window and the second of an outlier and look for the same event in the base before comparing extremes.
21. **A pattern that silently found nothing.** A check for one kind of log line reported zero lines at first: the line was there, with a colour code inside the matched text.
   **Lesson:** a count of zero from a pattern is checked once by eye against the raw log.

---

## 4. What worked

| change | number | switch | source |
|---|---|---|---|
| **Concurrent compute encoders** | without it frame +14.4, GPU +19.5 ms (owner A/B) | `VICTORY_METAL_SERIAL_COMPUTE=0` | owner A/B drive, 11 Dec |
| **Mesh pull** (M1 has no mesh shading: mesh programs run as compute before the pass) | without it (with AHEAD) frame +7.4, GPU +8.8 ms; bench GPU 71.30 → 66.00 | `VICTORY_METAL_MESH_PULL=1`, `MESH_PULL_AHEAD=1`, needs `MSC_FLAGS=0x487` | owner A/B drive, 11 Dec; static bench, 9 Dec |
| **Mesh pull for linked mesh + pixel pairs, and for `SV_ClipDistance`** | linked: un-pulled 144 → 0, frame 57.2 vs 59.3 (one run); in drives (all new switches together, base with frame generation): GPU −1.4…−6 ms at equal draws, of which 1.1–1.5 is frame generation off; linked's own share not separated; idle after pull −1.4…−3.2 ms [est.]. The 57.2 vs 59.3 arm had clip on too (clip did not work then: 38 → 39); clip: 38 → 0 after a fix | `VICTORY_METAL_MESH_PULL_MORE=linked` or `=clip`; both are in the current build and on GitHub (`arch/ports`) | prologue autoruns, one run per arm; owner's drives, 14 Dec, at equal draws |
| **f16 through host conversion + plain legacy multiply** | without them frame +10.0, GPU +12.1 ms (pair not split) | `VICTORY_F16_HOST=1`, `VICTORY_LEGACY_MUL=plain` | owner A/B drive, 11 Dec |
| **Group skips in the half-wave walk** | bench: compute 32.44 → 26.50, frame 69.1 → 64.6 (static only; not measured in driving) | `HALVES_GROUP_SKIP=1` | static bench |
| **Fast detile + background refresh + streaming fast path** | upload −5.1 ms; without `STREAM_FAST` upload +1.7 | `DETILE_FAST=1`, `BG_REFRESH=1`, `STREAM_FAST=1` | owner A/B drives, 11 Dec |
| **Submit thread does not wait for the background view** | wait 0.80–1.17 → 0.17–0.19 ms per frame (−0.6…−1.0) | `VICTORY_METAL_BG_NO_WAIT=1` | owner's drives, 14 Dec, against 13 Dec |
| **MetalFX upscaler + RCAS instead of the title's TAA** | MetalFX 1.89 + RCAS 0.21 ≈ 2.1 ms vs ≈ 4.8 ms for the title's TAA (GPU costs from one measurement, primary log not named); cutscene frame −1.9…−2.2, GPU −2.2…−3.4 (single runs); a head run gave ≈ 0 on the frame | `VICTORY_METAL_UPSCALER=metalfx` | prologue autoruns, single runs, 13 Dec |
| **Frame generation, our own port of a motion-vector generator** | 0.94 ms GPU per generated frame in the prologue, 0.97–0.98 in driving; runs to the end with shader build on its own thread (1214 ms); about 29–30 fps on screen in driving (title + generated frames per second, three drives 13 Dec) | `VICTORY_FRAMEGEN=mvfg` | prologue autoruns, one run each; owner's drive, 13 Dec |
| **Frame generation with MetalFX interpolation** | 3.74 ms GPU per generated frame (one run) | `VICTORY_FRAMEGEN=metalfx` | prologue autorun, one run, 13 Dec |
| **DualSense** (triggers, rumble, haptics) | Wine exposes a 4-channel output of the pad (float32, 48 kHz); haptics over USB only | `VICTORY_DUALSENSE`, `_DS_TRIGGERS`, `_DS_RUMBLE`, `_DS_HAPTICS` | stand tests; full-build prologue autorun, 13 Dec |
| **Memory leak fixed by evicting typed shadow buffers** (in the current build; both switches are in the recommended command of the README) | before: live = made, 2737 → 15243 typed shadows (171 → 953 MiB) in 15 min of one drive (14 Dec), 17 159 (1073 MiB) at 23 min; code 8 (out of memory) after 26–28 min (owner's drives, 13 Dec); one code 8 at 11 min in a drive of 14 Dec (cause not established). After: two prologue autoruns (≈ 7 min each): 1261 of 1361 and 1321 of 1415 evicted, 94–100 live (6.1–6.5 MiB), sweep ≤ 53 ms on its own thread; 0 and 1 GPU errors (an early code 9 at load, seen in runs without eviction too); confirmed in play: 28 minutes on 17 Dec without out-of-memory, peak 15.3 GiB | `VICTORY_SHADOW_TYPED_EVICT=120`, `VICTORY_SHADOW_TYPED_REFILL=1` | before: owner's drives, 13–14 Dec; after: two prologue autoruns with eviction |
| **Mip streaming on the GPU** (from WinMac) | pair of drives, 17 Dec: frame 66.8 → 64.2 ms, frames of 90 ms or more 11.4 → 6.0 %, inspect + wait in heavy windows 4.2 → 1.1 ms, peak 16.0 → 15.0 GiB, 0 out-of-memory; owner: smoother, the world loads in better. With it every texture level is kept (`MIP_DROP=0`): sharp loading-screen art | `VICTORY_MIPS_ON_CARD=1` with `VICTORY_METAL_TEX_MIP_DROP=0` | owner's drives, 17 Dec |
| **Bounds checks off in four shadow programs** | GPU −1.17 ± 0.21 ms (A/B inside one run, 12 of 12 programs built both ways); the volumetric-light list gave −0.09 ± 0.14 and was not taken | `VICTORY_METAL_NOBOUNDS=<4 hashes>`, `VICTORY_METAL_NULL_GUARD=1` | owner's drive, 17 Dec |
| **Fast reciprocals** | GPU −1.0 ms in a direct pair (90 %: −2.2…0.0), −1.5 ms against four base runs (−2.3…−0.7); both runs with it faster than every base run; no GPU errors, no visible change | `VICTORY_RCP_FAST=1` | owner's drives, 17 Dec |
| **Streaming batches in WinMac's order** | owner: the world fills in sooner, fps higher; large batches' status latency p50/p95 18/114 vs 22/121 ms; the frame gain is within noise | `VICTORY_DSTORAGE_BATCH=1` | owner's drives, 17 Dec |
| **The 17 Dec base in a long session** | 28 minutes of classic title gameplay: 19.5 fps, median frame 50.1 ms, 1% low 10.5 fps, GPU 47.8 ms, 0.7 % of frames at 100 ms or more, peak 15.3 GiB, no crash, no out-of-memory, one GPU error without effect | the README's command | owner's session, 17 Dec |
| **The ray chain's empty dispatches left out** (61 compute programs) | GPU −1.7 to −2.2 ms a frame, frame −1.9 ± 0.8 ms, hitches 10.9 → 5.7 in 1,000 frames (A/B inside one run): the GPU time taken off came back to the frame almost whole | `VICTORY_METAL_SKIP_DISPATCH=<61 hashes>`; the profile has 40 of them since 24 Dec (the phone's screen was dark with the 61: `docs/macos.md`) | owner's drive, 18 Dec |
| **Rectangles completed by their vertex programs** (no mesh emulation) | GPU −1.7 ± 0.3 ms (A/B inside one run); the 17 Dec estimate was −0.8 | `VICTORY_METAL_RECT_VERTEX=1` | owner's drive, night of 17 Dec |
| **Every compute program without bounds checks; 71 pixel programs too** | compute: GPU −0.8 to −1.0 ± 0.2 ms, all of it in compute; pixel: −0.15 ± 0.08 ms (A/B inside one run each) | `VICTORY_METAL_NOBOUNDS_ALL=1`, `VICTORY_METAL_NOBOUNDS_PS=<71 hashes>` | owner's drives, 18–19 Dec |
| **Reads through read-only views before a program writes; copies inside compute encoders; one encoder for a pass's pulled meshes; own slots for lockstep branches in the sun shadows** | −0.75 ± 0.08 ms in its program; gaps −0.46 ± 0.07 ms; gaps −0.29 ± 0.08 ms; −0.16 ± 0.10 ms (A/B inside one run each; never run together against none) | `VICTORY_NOFENCE=1`, `VICTORY_METAL_COPIES_IN_COMPUTE=1`, `VICTORY_METAL_PULL_ONE_ENC=1`, `VICTORY_HALVES_SITE_SLOTS=1` | owner's drive, night of 17 Dec |
| **Compute of the title, all the above together** | 25.8 → 21.6 ± 1.75 ms a frame (map of 17 Dec against seven base drives of 19 Dec) | the three rows above | owner's drives, 19 Dec |
| **A store of kept texture levels** | reading for a delivered texture 70.9 → 34.5 KiB; frame unchanged; device memory +1.4 GiB | `VICTORY_KEPT_MIPS_MB=1024` | pair of owner's drives, 18 Dec |
| **A leaner mesh-pull ring** | the ring 15.2 % smaller, kernels −0.35 ms; frame and GPU within noise | `VICTORY_METAL_PULL_LEAN=reads,f16` | A/B inside one run, 18 Dec |
| **Lazy memory** (after WinMac's levers) | wired memory while driving 18.9 vs 20.7 GiB (four drives against four, frame +0.84 ± 1.65 ms: noise); peak 18.2 GiB with `ALIAS_SHARE` (three drives); no out-of-memory or page-fault error in nine drives | `VICTORY_METAL_PHYS_LAZY=map`, `VICTORY_METAL_LAZY_WRAPS=cpu,large`, `VICTORY_METAL_ALIAS_LAZY=1`, `VICTORY_METAL_ALIAS_SHARE=1` | owner's drives, 20 Dec |
| **Six recording threads** | recording 2.5 ms shorter, frame the same (see §2); no cost | `VICTORY_RECORD_THREADS=6` | owner's drives, 20 Dec |
| **Frame pacing by whole refreshes** | the title's frame 5.8–6.5 ms off the middle of its pair against 15.4–16.0; the pair as long as the frame; 2–4 % of frames late | `VICTORY_FRAMEGEN_PACE=1` (second version) | owner's drives, 20 Dec |
| **The 20 Dec base in a long session** | 26 minutes of ordinary play, no diagnostic switches: 23.6 fps after loading (22.6 in the world), median frame 40.7 ms, 1% low 13.4 fps, best 5 s 28.9 fps, worst 10 % of windows 18.2 fps, GPU 38.5 ms, 0.09 % of frames at 100 ms or more, peak 16.1 GiB, no crash, no GPU error, no swap growth | the README's command | owner's session, 20 Dec |
| **CPU I/O: libdeflate + inflate cache** | libdeflate 2.23× faster than miniz under Rosetta, byte-identical; frame not measured (one run with all switches; no A/B); inflate cache 11 % hits, 2049 MiB reused in one run | libdeflate, `INFLATE_CACHE`, `BCPACK_DIRECT`, `QOS`; in the current build and on GitHub (`arch/ports`), all off by default | decompression stand outside the game; full-build prologue autorun, one run |

---

## 5. Where to go next (20 Dec)

Where the frame goes in the 20 Dec base (a GPU trace of one drive and the logs of the base drives). In the faster half of the frames the GPU holds the frame: 47.0 ms = 40.4 ms of GPU work + 5.2 ms in about 330 idles shorter than 50 µs + 1.4 ms. The work: the title's compute 22.8 ms, drawing 10.7 (fragments 6.8, vertices 3.9), mesh pull 6.05, MetalFX 1.13, blits 0.33. In the worst tenth the GPU's work is the same (42.1 ms) and it waits for the processor (the trace itself slows the processor, so the length of those waits is overstated). The title's busiest thread is on a core for 29 of the 47 ms [hyp.: it is the frame thread; its name and stack are not checked].

The worst tenth of 5 s windows, 15.5 fps, is one place, the start of the drive (see §2): there the frame is 65 ms against 51, the GPU is idle 8–12 ms of it, and of the +14 ms the title's own time is +6.4, heap sync +3.8. For frame generation to be comfortable the worst windows need 25 real fps, that is about 24 ms off those 65.

| idea | why | expected [est.] | status |
|---|---|---|---|
| **The processor side of the worst windows** | the frame thread's own time is 36–42 ms and did not move when recording got 5–7 ms shorter; under Rosetta the title's busiest thread works 29 of 47 ms | not estimated: an instrument that splits the frame thread's own time first | open |
| **Readers of root views waiting behind a writer** | reads of the wraps lock cost 9.4–10.9 ms a frame summed over threads; 55 % is root views while recording, two thirds of that in 18–23 slow reads a frame (of about 4,200); with eight threads half as many slow reads, each almost twice as long | an instrument of the writer's holds by source first; keeping root views between frames (`ROOT_KEEP`) is written and read through, not yet run | in work |
| **Output at the window's size** | the 1920x1080 output is fitted into a 1720x938 window, about 3 % too wide; an output of the window's own size is 1:1 on screen and smaller | −0.4…−0.6 ms of GPU work at the same render size; −3…−6 ms if the render size goes down by a quarter with it | in work |
| **Frame pacing, third version** | the second version rounds the hold down, so three refreshes are held only from a frame of 50 ms, and at 46–50 ms the picture is held two; the third rounds to the nearest (three refreshes from 41.7 to 58.3 ms). 3–7 % of the title's frames still go without a generated frame shown | the title's frame nearer the middle of its pair | built, not yet driven |
| **Trails with MetalFX interpolation** | no colour guard after generation in our path; two other ports added one against trails | picture | open |
| **Tiles of light on sunlit asphalt with eight recording threads** | seen in one run; the logs of that run and of the base do not differ | picture; needs screenshots of a second run with eight threads | open |
| **New launcher** | — | — | done: ZverDVD 0.3.3 (one profile, 1080p or 720p, DualSense) |

From the 17 Dec list, done and in the base: rectangles without mesh emulation (−1.7 ms against −0.8 expected), copies inside the compute encoder and one encoder for pulled meshes (−0.46 and −0.29 ms of gaps). The holes of more than 1 ms between buffers now have their instrument (`gpu holes over 1 ms`, by what the GPU waited for): in the worst windows most of the hole is "nothing sent by the title".
