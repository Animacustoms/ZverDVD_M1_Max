//! mac: the calls into `victory_metal.so`, the unix side of the Metal
//! backend (built with the stub DLL by tools/macos/metal-bridge.sh).
//!
//! Wine loads the stub `victory_metal.dll` as a builtin DLL and binds the
//! library to it, when the library's folder is on `WINEDLLPATH`. The stub
//! has to be found first: by its full path in `VICTORY_METAL_DLL`, else
//! beside victory.exe (Wine does not search `WINEDLLPATH` for a builtin it
//! is asked for by name). `NtQueryVirtualMemory` with class 1000 gives the
//! library's handle, and ntdll's `__wine_unix_call(handle, code, args)`
//! runs entry `code` of its `__wine_unix_call_funcs` with `args`.
//!
//! The argument structs below hold only 64-bit words and byte arrays, so
//! Win64 and SysV lay them out alike. They must match the library's; [`ABI`]
//! is checked at [`Call::Init`].

use std::ffi::c_void;

use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};

/// The library's version of the entries, structs and stream commands;
/// raised with any change (tools/macos/metal-bridge.sh has the same).
pub(crate) const ABI: u64 = 53;

/// `GraphicsArgs::kind` flag (mac, `VICTORY_WIRE_OVERLAY`, `super::wire_overlay`): the library's wire
/// coverage fragment program in place of the title's; not kept in the pipeline archive.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WIRE_OVERLAY: u64 = 1 << 34;

/// The library's entries, by their index in `__wine_unix_call_funcs`.
#[derive(Clone, Copy, Debug)]
#[repr(u32)]
pub(crate) enum Call {
    Init = 0,
    Nop = 1,
    Layer = 2,
    Present = 3,
    Wrap = 4,
    Release = 5,
    Pipeline = 6,
    Submit = 7,
    Wait = 8,
    Texture = 9,
    Sampler = 10,
    #[cfg(all(test, victory_dxc_metal))]
    Region = 11,
    Graphics = 12,
    Depth = 13,
    View = 14,
    BufferView = 15,
    NewBuffer = 16,
    Promote = 17,
    MachMatch = 18,
    MachLook = 19,
    MachName = 20,
    MachPoll = 21,
    ThreadCpu = 22,
    // (23 was the tests' count of a measure since removed: the library keeps
    // the place, so that no entry after it changes its number.)
    #[cfg(test)]
    BarrierFreeCount = 24,
    #[cfg(test)]
    PhTest = 25,
    Ledger = 26,
    Resident = 27,
    #[cfg(test)]
    PgTest = 28,
    CoreWait = 29,
    Placed = 30,
    #[cfg(test)]
    FgPaceTest = 31,
    #[cfg(test)]
    SkipTest = 32,
    TlsKey = 33,
    #[cfg(test)]
    PresentTest = 34,
    /// mac (`VICTORY_EXIT_BY_HOST=1`; ABI 39): the process ends in the library, by the system's own call.
    ProcessExit = 35,
    /// `VICTORY_METAL_PULL_REPEATS`'s counts ([`PullRepeats`]; ABI 40).
    #[cfg(test)]
    PullRepeats = 36,
    /// mac (`VICTORY_HDR=1`; ABI 42): what the display can show above SDR white.
    HdrDisplay = 37,
    #[cfg(test)]
    HdrTest = 38,
    /// mac (`VICTORY_THREAD_PRIORITY=record_fixed`; ABI 46): [`ThreadLevel`].
    ThreadLevel = 39,
    #[cfg(test)]
    FgFrameTest = 40,
    #[cfg(test)]
    UpClampTest = 41,
}

/// `up_clamp_test` (tests; `VICTORY_METAL_UPSCALER_CLAMP`, ABI 52): the pass
/// before the upscaler over a picture of `w` x `h` points of four half
/// floats from `input`, to `out`. The counting pass's picture differs from
/// that in `differ` bytes, and it counted `below` points with a channel
/// below zero, `odd` with one infinite or no number, and `lowest`, the bits
/// of the lowest channel without their sign. `turns` passes in a row are
/// timed: `ns`, the least of them on the GPU. `made`: the textures made.
#[cfg(test)]
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct UpClampTestArgs {
    pub(crate) ok: u64,
    pub(crate) w: u64,
    pub(crate) h: u64,
    pub(crate) input: u64,
    pub(crate) out: u64,
    pub(crate) turns: u64,
    pub(crate) differ: u64,
    pub(crate) below: u64,
    pub(crate) odd: u64,
    pub(crate) lowest: u64,
    pub(crate) made: u64,
    pub(crate) ns: u64,
}

/// `fg_frame_test` (tests; `VICTORY_FRAMEGEN=mvfg`, ABI 50): the frame made
/// between `a` and `b`, pictures of `w` x `h` words (RGBA8, or with `pq`
/// RGB10A2 on a layer in PQ), at the same depth everywhere and with the same
/// motion everywhere (`mx`, `my`: from a point of `b` to its place in `a`),
/// goes to `out`; that and `b` as the window would show them, under the
/// interface `ui`, to `shown` and `shown_own` (blue in the low bits).
/// `flags`: the generator's rules turned off. `ok` is 2 when all is there.
#[cfg(test)]
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct FgFrameTestArgs {
    pub(crate) ok: u64,
    pub(crate) w: u64,
    pub(crate) h: u64,
    pub(crate) pq: u64,
    pub(crate) flags: u64,
    pub(crate) a: u64,
    pub(crate) b: u64,
    pub(crate) ui: u64,
    pub(crate) out: u64,
    pub(crate) shown: u64,
    pub(crate) shown_own: u64,
    pub(crate) mx: f32,
    pub(crate) my: f32,
    /// The window's pixels for one of the picture's, each way (0 as 1).
    pub(crate) scale: u64,
    /// The window's size in place of that, shown in as with
    /// `VICTORY_PRESENT_FIT=1`; `hud`: the counter over the picture (ABI 51).
    pub(crate) tw: u64,
    pub(crate) th: u64,
    pub(crate) hud: u64,
}

/// `thread_level` (`VICTORY_THREAD_PRIORITY=record_fixed`): `how` 0 gives
/// the calling thread's Mach port with a right of its own, 1 sets the
/// thread of `port` to 41 not timeshared, 2 to 40 timeshared, 3 nothing, 4
/// gives the port back. Out but for 4: its priority as macOS has it, base
/// and current, each plus 1 (0: not known), and the first refusal.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct ThreadLevel {
    pub(crate) port: u64,
    pub(crate) how: u64,
    pub(crate) base: u64,
    pub(crate) current: u64,
    pub(crate) error: u64,
}

/// `pr_test`: what `VICTORY_METAL_PULL_REPEATS` counted since the start.
/// `on`: the switch; `ring`: one more than the storage mode of the mesh
/// pull's scratch ring (1 shared, 3 private), 0 without one; `draws` by what
/// a draw repeats (as it is, another form, other root views, nothing) and what
/// came between (the same pass, another pass with nothing between, dispatches,
/// copies, clears, uploads alone, several with dispatches, several without);
/// `check`, for `=2`, by what came between: the same vertices, different
/// ones, not compared for the ring's place, for the limit. For `=3`, by what
/// a draw wrote: [0] the same vertices, the same first four dwords by the
/// program, by another, neither; [1] no triangle left, not read, the frames
/// looked at; [2] pairs that wrote the same, the dwords of the arguments that
/// differ in them, and both for pairs that did not.
#[cfg(test)]
#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PullRepeats {
    pub(crate) on: u64,
    pub(crate) ring: u64,
    pub(crate) draws: [[u64; 8]; 4],
    pub(crate) empty: u64,
    pub(crate) passes: u64,
    pub(crate) empty_passes: u64,
    pub(crate) alone_passes: u64,
    pub(crate) idle_passes: u64,
    pub(crate) unplaced: u64,
    pub(crate) check: [[u64; 4]; 8],
}

/// `hdr_display` (`VICTORY_HDR=1`; from Florida Driving Sim ab50149,
/// GPL-3.0-or-later): whether a screen has room above SDR white, the most
/// it can show in nits, and the nits SDR white is to be shown at.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HdrDisplay {
    pub(crate) on: u32,
    pub(crate) max_nits: f32,
    pub(crate) paper_white: f32,
}

/// `hdr_test` (tests; `VICTORY_HDR`). `op` 0: the passes of a PQ layer
/// against the same sums done on the CPU, as the largest difference of a
/// channel of 1,023: `scene`, the title's HDR10 plane; `sdr`, an SDR
/// picture; `ui`, the interface over the HDR10 plane; `one`, one pass
/// against two; `white`, the code of SDR white. `op` 1: which of `n` screens
/// `frames` (x, y, width, height each) the window opens on by `secondary`
/// (`at`, -1: none). `op` 2: the nits said for a screen's `most` room.
#[cfg(test)]
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct HdrTestArgs {
    pub(crate) op: u64,
    pub(crate) ok: u64,
    pub(crate) scene: u64,
    pub(crate) sdr: u64,
    pub(crate) ui: u64,
    pub(crate) one: u64,
    pub(crate) white: u64,
    pub(crate) n: u64,
    pub(crate) at: i64,
    pub(crate) frames: [f64; 16],
    pub(crate) most: f64,
    pub(crate) nits: f64,
    pub(crate) secondary: [u8; 32],
}

/// `present_test` (tests; `VICTORY_METAL_PRESENT_ONE_PASS`,
/// `VICTORY_METAL_UPSCALER_PACK`): a picture of `w` x `h` shown on a target
/// of `tw` x `th`. Out: `one`, the largest difference of a channel (of 255)
/// between the overlay drawn in a second pass and in the picture's own;
/// for a target of the picture's size `exact`, between the picture sampled
/// and read, and `one_exact`, between one pass sampled and one pass read;
/// `pack_n` colours packed both ways, of which `pack_differ` words differ,
/// by at most `pack_ppm` millionths of a colour's largest channel.
#[cfg(test)]
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct PresentTestArgs {
    pub(crate) w: u64,
    pub(crate) h: u64,
    pub(crate) tw: u64,
    pub(crate) th: u64,
    pub(crate) ok: u64,
    pub(crate) one: u64,
    pub(crate) exact: u64,
    pub(crate) one_exact: u64,
    pub(crate) pack_n: u64,
    pub(crate) pack_differ: u64,
    pub(crate) pack_ppm: u64,
    /// The overlay's size; 0: the target's.
    pub(crate) ow: u64,
    pub(crate) oh: u64,
}

/// `tls_key` (`VICTORY_TLS_DIRECT`): `op` 0, the pthread key of the
/// process's own the bridge made, plus one (0: none); tests: 1 sets the
/// calling thread's value of it the system's way, 2 reads it.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct TlsKeyArgs {
    pub(crate) op: u64,
    pub(crate) key: u64,
    pub(crate) value: u64,
}

/// `placed` (`VICTORY_METAL_ALIAS_SHARE`, `super::poolheap`): by `op`, 0 the
/// size and alignment a private texture of the description takes in a heap,
/// 1 a private placement heap of `size` bytes (its `handle`, its `size` as
/// made), 2 a texture of the description in `heap` at `offset`.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct PlacedArgs {
    pub(crate) op: u64,
    pub(crate) heap: u64,
    pub(crate) offset: u64,
    pub(crate) size: u64,
    pub(crate) align: u64,
    pub(crate) kind: u64,
    pub(crate) format: u64,
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) depth: u64,
    pub(crate) layers: u64,
    pub(crate) levels: u64,
    pub(crate) samples: u64,
    pub(crate) usage: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) resource_id: u64,
}

/// `core_wait` (`VICTORY_METAL_CORE_WAIT=1`, `super::frame_thread`): `how` 0,
/// the calling thread's core now (`cpu`, plus 1; 0 not known) and the cores of
/// each performance level (`fast`, `slow`); `how` 1 also the process's times
/// from `proc_pid_rusage` in the kernel's units (`runnable` waiting for a
/// core; `user`, `system`; `user_p`, `system_p` on the fast cores), the
/// timebase's frequency `tb` and getrusage's user and system time in ns.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct CoreWaitArgs {
    pub(crate) how: u64,
    pub(crate) cpu: u64,
    pub(crate) fast: u64,
    pub(crate) slow: u64,
    pub(crate) runnable: u64,
    pub(crate) user: u64,
    pub(crate) system: u64,
    pub(crate) user_p: u64,
    pub(crate) system_p: u64,
    pub(crate) tb: u64,
    pub(crate) ru_user_ns: u64,
    pub(crate) ru_system_ns: u64,
    pub(crate) ok: u64,
}

/// `pg_test` (tests): pictures of kinds `kind` (0 own, 1 generated, 2 a mix)
/// shown at `at` (s) through the present gaps' count; out, for all, own and
/// made (`[k]` 2, 0, 1): gaps, over 50 ms, over 100 ms, p95, p99, longest (µs).
#[cfg(test)]
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct PgTestArgs {
    pub(crate) n: u64,
    pub(crate) kind: [u64; 16],
    pub(crate) at: [f64; 16],
    pub(crate) out: [[u64; 6]; 3],
}

/// `fg_pace_test` (tests; `VICTORY_FRAMEGEN_PACE`): out, the refreshes
/// (`steps`) a generated picture is held for and the least time asked of the
/// display for it (`hold`, s), for a title's frame time `dt`, a display
/// refreshed every `step` seconds and the switch's `share`; and the middle
/// one (`mid`) of the three times `d`. And (`VICTORY_FRAMEGEN_MAX`, ABI 52)
/// the frame time at and under which nothing is generated on that display
/// (`least`, s) with `most` pictures a second at most (0: the display's),
/// and whether `dt` is too short (`brief`) after a frame that was (`was`).
#[cfg(test)]
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct FgPaceTestArgs {
    pub(crate) dt: f64,
    pub(crate) step: f64,
    pub(crate) share: f64,
    pub(crate) hold: f64,
    pub(crate) steps: u64,
    pub(crate) d: [f64; 3],
    pub(crate) mid: f64,
    pub(crate) most: f64,
    pub(crate) least: f64,
    pub(crate) was: u64,
    pub(crate) brief: u64,
}

/// Tests (`VICTORY_METAL_SKIP_DISPATCH`, the bridge's `skip_has`): `op` 0
/// lists `handle` among the pipelines whose dispatches are left out, 1 lets
/// it go, 2 neither; out, whether the table read without the lock (`fast`)
/// and the list walked under it (`listed`) hold it, and the list's count.
#[cfg(test)]
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct SkipTestArgs {
    pub(crate) op: u64,
    pub(crate) handle: u64,
    pub(crate) fast: u64,
    pub(crate) listed: u64,
    pub(crate) n: u64,
}

/// `resident` (`VICTORY_METAL_PHYS_LAZY`): a buffer made without residency
/// (`make_buffer` with `ok` 2) is resident when the call is back; out, what
/// it took (ns), and for tests whether it was in the residency set already
/// and whether it lies in a heap.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct ResidentArgs {
    pub(crate) handle: u64,
    pub(crate) ns: u64,
    pub(crate) was: u64,
    pub(crate) in_heap: u64,
}

/// `ledger` (`VICTORY_MEMORY_LEDGER=1`, `super::ledger`): the bridge's half of
/// the memory ledger, word by word as the library's `LA_*` and `LG_*`, `LS_*`
/// name them; word 0 in: also walk the address space (`lg_census`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct LedgerArgs {
    pub(crate) w: [u64; ledger_words::WORDS],
}

impl Default for LedgerArgs {
    fn default() -> Self {
        Self { w: [0; ledger_words::WORDS] }
    }
}

/// The words of [`LedgerArgs`] (the library's `LA_*`, `LG_*` and `LS_*`).
pub(crate) mod ledger_words {
    pub(crate) const CENSUS: usize = 0;
    /// Word [`CENSUS`]'s values in: the light call (the device's size, the
    /// task's figures and the ring's counters only, no lock of the pools),
    /// the whole one, and the whole one with the walk of the address space.
    pub(crate) const LIGHT: u64 = 0;
    pub(crate) const FULL: u64 = 1;
    pub(crate) const WALK: u64 = 2;
    /// The task's figures alone (`VICTORY_MEMORY_COUNT`): the ring's counters,
    /// which start again with every other call, are left as they are.
    pub(crate) const TASK: u64 = 3;
    pub(crate) const DEVICE: usize = 1;
    pub(crate) const WORKING_SET: usize = 2;
    pub(crate) const RESIDENT_SET: usize = 3;
    pub(crate) const RESIDENT_SET_N: usize = 4;
    pub(crate) const WRAPS: usize = 5;
    pub(crate) const BUFFERS: usize = 6;
    pub(crate) const TEXTURES: usize = 7;
    pub(crate) const TEX_HEAPS: usize = 8;
    pub(crate) const TEX_USED: usize = 9;
    pub(crate) const TEX_N: usize = 10;
    pub(crate) const RT_HEAPS: usize = 11;
    pub(crate) const RT_USED: usize = 12;
    pub(crate) const RT_N: usize = 13;
    pub(crate) const BUF_HEAPS: usize = 14;
    pub(crate) const BUF_USED: usize = 15;
    pub(crate) const BUF_N: usize = 16;
    /// The `LG_*` counts from here.
    pub(crate) const LG: usize = 17;
    pub(crate) const RING: usize = LG;
    pub(crate) const SCRATCH: usize = LG + 1;
    pub(crate) const HELPERS: usize = LG + 2;
    pub(crate) const UPSCALE: usize = LG + 3;
    pub(crate) const UPSCALE_N: usize = LG + 4;
    pub(crate) const UPSCALE_CLEAN: usize = LG + 5;
    pub(crate) const FG: usize = LG + 6;
    pub(crate) const PIPE_BYTES: usize = LG + 7;
    pub(crate) const PIPE_N: usize = LG + 8;
    pub(crate) const PIPE_SAMPLES: usize = LG + 9;
    pub(crate) const RING_FRAME_MOST: usize = LG + 10;
    pub(crate) const RING_FRAMES: usize = LG + 11;
    pub(crate) const RING_TAKEN: usize = LG + 12;
    const LG_N: usize = 13;
    pub(crate) const RING_PASS_MOST: usize = LG + LG_N;
    pub(crate) const ARCHIVES_N: usize = RING_PASS_MOST + 1;
    pub(crate) const ARCHIVES_BYTES: usize = RING_PASS_MOST + 2;
    pub(crate) const IR_CACHE_N: usize = RING_PASS_MOST + 3;
    pub(crate) const ARCHIVE_SEGMENTS: usize = RING_PASS_MOST + 4;
    pub(crate) const ARCHIVE_RUN_BYTES: usize = RING_PASS_MOST + 5;
    // (RING_PASS_MOST + 6: the bridge's allocation sequence, not read.)
    /// Four moments of `LS_N` words each (`lg_snap`): now, the device made,
    /// before and after the pipeline archives were loaded.
    pub(crate) const NOW: usize = RING_PASS_MOST + 7;
    pub(crate) const SNAP: usize = 14;
    pub(crate) const AT_DEVICE: usize = NOW + SNAP;
    pub(crate) const BEFORE_ARCHIVES: usize = AT_DEVICE + SNAP;
    pub(crate) const AFTER_ARCHIVES: usize = BEFORE_ARCHIVES + SNAP;
    /// Within a moment.
    pub(crate) const S_DEVICE: usize = 0;
    pub(crate) const S_FOOTPRINT: usize = 1;
    pub(crate) const S_RESIDENT: usize = 2;
    pub(crate) const S_COMPRESSED: usize = 3;
    pub(crate) const S_INTERNAL: usize = 4;
    pub(crate) const S_EXTERNAL: usize = 5;
    pub(crate) const S_GRAPHICS: usize = 6;
    pub(crate) const S_GRAPHICS_COMPRESSED: usize = 7;
    pub(crate) const S_GRAPHICS_NOFOOTPRINT: usize = 8;
    pub(crate) const S_SWAPINS: usize = 9;
    pub(crate) const S_DECOMPRESSIONS: usize = 10;
    pub(crate) const S_FOOTPRINT_PEAK: usize = 11;
    pub(crate) const S_RESIDENT_PEAK: usize = 12;
    pub(crate) const S_WHEN_NS: usize = 13;
    /// The census: per kind (`lg_census`, [`REGION_KINDS`] of them) resident,
    /// dirtied, swapped-out bytes and size.
    pub(crate) const REGIONS: usize = AFTER_ARCHIVES + SNAP;
    pub(crate) const REGION_KINDS: usize = 7;
    pub(crate) const REGION_N: usize = REGIONS + 4 * REGION_KINDS;
    pub(crate) const REGION_NS: usize = REGION_N + 1;
    /// With [`TASK`] macOS malloc's own counts are in the place of the walk's
    /// kind for malloc: bytes in use, bytes it keeps from the system, blocks
    /// in use, and the nanoseconds asking took.
    pub(crate) const MALLOC_USED: usize = REGIONS + 4 * 3;
    pub(crate) const MALLOC_KEPT: usize = MALLOC_USED + 3;
    pub(crate) const MALLOC_BLOCKS: usize = REGION_N;
    pub(crate) const MALLOC_NS: usize = REGION_NS;
    pub(crate) const WORDS: usize = REGION_NS + 1;
}

/// `ph_test`: the bridge's `ph_group` (`VICTORY_METAL_PASS_HOIST`, not yet
/// used by the encoding) of a stream, from the pass at word `pass`: the
/// group's last pass with prep (`end`, its word; 0 none), the passes after
/// the first it takes and those of them with prep, and what ended it
/// (`why`: 0 the stream, 1 a pass that does not continue, 2 a barrier, 3 the
/// ring's limit, 4 rectangle expansions; all ones: no pass at `pass`).
#[cfg(test)]
#[repr(C)]
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PhTest {
    pub(crate) words: u64,
    pub(crate) len: u64,
    pub(crate) pass: u64,
    pub(crate) level: u64,
    pub(crate) first_prep: u64,
    pub(crate) barriers: u64,
    pub(crate) pass_max: u64,
    pub(crate) ring: u64,
    pub(crate) end: u64,
    pub(crate) passes: u64,
    pub(crate) hoisted: u64,
    pub(crate) why: u64,
}

/// `bf_count`: `VICTORY_METAL_BARRIER_FREE`'s counts since the start: the
/// title's barriers not sent, the group clamp's batches gathered through
/// one, and with `VICTORY_METAL_BARRIER_FREE_CHECK=1` the records clamped
/// again and those that differed.
#[cfg(test)]
#[repr(C)]
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BarrierFreeCount {
    pub(crate) skipped: u64,
    pub(crate) joined: u64,
    pub(crate) checked: u64,
    pub(crate) changed: u64,
}

/// `mach_poll`: for `count` ports at `ports`, each one's Mach run state and
/// CPU time (ns) into `out` as pairs, nothing stopped.
#[repr(C)]
#[derive(Default, Debug)]
pub(crate) struct MachPollArgs {
    pub(crate) ports: u64,
    pub(crate) count: u64,
    pub(crate) out: u64,
    pub(crate) ok: u64,
}

/// mac: a PE thread the profiler wants paired with its Mach thread
/// (`mach_match`): its TEB and stack in; its port, Mach priority and how it
/// was paired out (1: its TSD holds the TEB at 0x30, as gs:0x30; 2: its
/// stack pointer was inside the PE stack).
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct MachWant {
    pub(crate) teb: u64,
    pub(crate) low: u64,
    pub(crate) high: u64,
    pub(crate) port: u64,
    pub(crate) priority: u64,
    pub(crate) how: u64,
}

/// `mach_match`: `wants` points at `count` [`MachWant`]s.
#[repr(C)]
#[derive(Default, Debug)]
pub(crate) struct MachMatchArgs {
    pub(crate) wants: u64,
    pub(crate) count: u64,
    pub(crate) matched: u64,
    pub(crate) threads: u64,
    pub(crate) ok: u64,
}

/// `mach_look`: one look at a thread stopped through Mach. Registers in
/// macOS order (rax rbx rcx rdx rdi rsi rbp rsp r8-r15 rip rflags); `user`
/// is the context to walk (the thread's own, or the PE one `found` on the
/// stack it is on: 1 a signal context, 2 Wine's system call frame), its PE
/// stack copied to `copy + offset` (`got` bytes).
#[repr(C)]
#[derive(Default, Debug)]
pub(crate) struct MachLookArgs {
    pub(crate) port: u64,
    pub(crate) low: u64,
    pub(crate) high: u64,
    pub(crate) copy: u64,
    pub(crate) room: u64,
    pub(crate) ranges: u64,
    pub(crate) nranges: u64,
    pub(crate) ok: u64,
    pub(crate) kr: u64,
    pub(crate) run_state: u64,
    pub(crate) user_ns: u64,
    pub(crate) system_ns: u64,
    pub(crate) priority: u64,
    pub(crate) regs: [u64; 18],
    pub(crate) found: u64,
    pub(crate) user: [u64; 18],
    pub(crate) got: u64,
    pub(crate) offset: u64,
    pub(crate) held_ns: u64,
    /// Off the PE stack: the word at the stack pointer (a leaf's return
    /// address, as a system call's stub), then the return addresses of the
    /// frame pointers' chain; 0 past what was found.
    pub(crate) unix_ret: [u64; 8],
}

/// `mach_name`: the image and symbol `dladdr` gives for an address of the
/// unix side.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct MachNameArgs {
    pub(crate) at: u64,
    pub(crate) ok: u64,
    pub(crate) offset: u64,
    pub(crate) image: [u8; 64],
    pub(crate) symbol: [u8; 128],
}

/// A texture promoted to one of the same shape with more usage
/// (`promote_texture`): `pairs` points at `count` pairs of handles (old,
/// new), the texture's own and each of its views'.
#[repr(C)]
pub(crate) struct PromoteArgs {
    pub(crate) old: u64,
    pub(crate) neu: u64,
    pub(crate) pairs: u64,
    pub(crate) count: u64,
    pub(crate) ok: u64,
    pub(crate) serial: u64,
    pub(crate) err: [u8; 128],
}

/// A shared, untracked Metal buffer (`make_buffer`).
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct NewBufferArgs {
    pub(crate) len: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) gpu: u64,
    pub(crate) cpu: u64,
}

/// A typed buffer view: a texture buffer over a buffer (`make_buffer_view`).
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct BufferViewArgs {
    pub(crate) buffer: u64,
    pub(crate) offset: u64,
    pub(crate) width: u64,
    pub(crate) format: u64,
    pub(crate) bytes_per_texel: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) resource_id: u64,
}

/// A texture view: format, `MTLTextureType`, levels and slices, and a
/// swizzle (`MTLTextureSwizzle` per channel in bytes 0-3; 0: identity).
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct ViewArgs {
    pub(crate) texture: u64,
    pub(crate) format: u64,
    pub(crate) kind: u64,
    pub(crate) level: u64,
    pub(crate) levels: u64,
    pub(crate) slice: u64,
    pub(crate) slices: u64,
    pub(crate) swizzle: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) resource_id: u64,
}

#[repr(C)]
pub(crate) struct InitArgs {
    pub(crate) abi: u64,
    pub(crate) ok: u64,
    /// PE words the library writes: the last serial finished, and the count
    /// of command buffers that ended in an error.
    pub(crate) completion: u64,
    pub(crate) errors: u64,
    /// A PE word the library adds each command buffer's GPU time to (ns).
    pub(crate) gpu_ns: u64,
    pub(crate) max_buffer: u64,
    pub(crate) working_set: u64,
    pub(crate) unified: u64,
    pub(crate) max_samplers: u64,
    pub(crate) name: [u8; 64],
    pub(crate) err: [u8; 128],
}

#[repr(C)]
pub(crate) struct LayerArgs {
    pub(crate) hwnd: u64,
    pub(crate) ok: u64,
    pub(crate) width: u64,
    pub(crate) height: u64,
    /// A layer in PQ, up to this many nits: the peak the title was told
    /// (`crate::hdr`). 0: SDR.
    pub(crate) hdr: u64,
    pub(crate) err: [u8; 128],
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct PresentArgs {
    pub(crate) frame: u64,
    pub(crate) refit: u64,
    /// A texture handle to show, or 0 for the placeholder clear.
    pub(crate) texture: u64,
    /// A texture blended over it by its alpha, or 0.
    pub(crate) overlay: u64,
    pub(crate) ok: u64,
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) cpu_ns: u64,
    pub(crate) waited_ns: u64,
    /// 1: `texture` is the title's HDR10 plane (`crate::hdr`).
    pub(crate) pq: u64,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct WrapArgs {
    pub(crate) va: u64,
    pub(crate) len: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) gpu: u64,
}

#[repr(C)]
pub(crate) struct ReleaseArgs {
    pub(crate) handle: u64,
}

#[repr(C)]
pub(crate) struct PipelineArgs {
    /// 0: compute.
    pub(crate) kind: u64,
    pub(crate) dxil: u64,
    pub(crate) len: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) threads: [u64; 3],
    pub(crate) convert_us: u64,
    pub(crate) build_us: u64,
    pub(crate) err: [u8; 256],
}

/// A render pipeline: `kind` 1, vertex and fragment programs; 2, mesh and
/// fragment. Formats are `MTLPixelFormat` values; each `blend` word packs
/// one target (see [`blend_word`]); `topology` is a vertex pipeline's
/// `MTLPrimitiveTopologyClass`. `threads` returns a mesh program's group size.
/// One vertex input of an input layout (`graphics_args.input`): the
/// converter's name for it (semantic in lower case, then its index),
/// `MTLVertexFormat`, byte offset, the title's slot, per instance, step rate.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct VertexInput {
    pub(crate) name: [u8; 40],
    pub(crate) format: u64,
    pub(crate) offset: u64,
    pub(crate) slot: u64,
    pub(crate) instanced: u64,
    pub(crate) step_rate: u64,
}

impl Default for VertexInput {
    fn default() -> Self {
        VertexInput { name: [0; 40], format: 0, offset: 0, slot: 0, instanced: 0, step_rate: 0 }
    }
}

#[repr(C)]
pub(crate) struct GraphicsArgs {
    pub(crate) kind: u64,
    pub(crate) first: u64,
    pub(crate) first_len: u64,
    pub(crate) geometry: u64,
    pub(crate) geometry_len: u64,
    pub(crate) fragment: u64,
    pub(crate) fragment_len: u64,
    pub(crate) colors: [u64; 8],
    pub(crate) depth: u64,
    pub(crate) stencil: u64,
    pub(crate) samples: u64,
    pub(crate) alpha_to_coverage: u64,
    pub(crate) topology: u64,
    pub(crate) blend: [u64; 8],
    pub(crate) inputs: u64,
    pub(crate) input: [VertexInput; 16],
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) threads: [u64; 3],
    pub(crate) convert_us: u64,
    pub(crate) build_us: u64,
    pub(crate) err: [u8; 256],
}

/// One render target's blend state as the library reads it: enabled,
/// source, destination and operation for colour, then for alpha
/// (`MTLBlendFactor`, `MTLBlendOperation`), and the `MTLColorWriteMask`.
pub(crate) fn blend_word(enabled: bool, color: [u64; 3], alpha: [u64; 3], mask: u64) -> u64 {
    u64::from(enabled)
        | color[0] << 1
        | color[1] << 6
        | color[2] << 11
        | alpha[0] << 14
        | alpha[1] << 19
        | alpha[2] << 24
        | (mask & 15) << 27
}

/// A depth-stencil state: `MTLCompareFunction` values; per face (front,
/// back) the `MTLStencilOperation`s for stencil fail, depth fail and pass,
/// and the stencil compare.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct DepthArgs {
    pub(crate) compare: u64,
    pub(crate) write: u64,
    pub(crate) stencil: u64,
    pub(crate) front: [u64; 4],
    pub(crate) back: [u64; 4],
    pub(crate) read_mask: u64,
    pub(crate) write_mask: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct SubmitArgs {
    pub(crate) stream: u64,
    pub(crate) words: u64,
    pub(crate) ok: u64,
    pub(crate) serial: u64,
    pub(crate) bad: u64,
    /// Nanoseconds before this call the title's submission began and was
    /// queued for the thread that makes it; 0: not known.
    pub(crate) prepared_ago: u64,
    pub(crate) queued_ago: u64,
    /// mac (`VICTORY_HOLE_LISTS=1`; ABI 48, the pair of halves ABI 49):
    /// `hole_lists::Sent::words`, all 0 without it.
    pub(crate) hole: [u64; super::hole_lists::WORDS],
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct WaitArgs {
    pub(crate) serial: u64,
    pub(crate) timeout_ms: u64,
    pub(crate) done: u64,
}

/// `MTLTextureType`, `MTLPixelFormat`, `MTLTextureUsage` and `MTLStorageMode`
/// values as the library passes them on.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct TextureArgs {
    pub(crate) kind: u64,
    pub(crate) format: u64,
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) depth: u64,
    pub(crate) layers: u64,
    pub(crate) levels: u64,
    pub(crate) samples: u64,
    pub(crate) usage: u64,
    pub(crate) storage: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) resource_id: u64,
    /// Out: its `allocatedSize` (`VICTORY_MEMORY_LEDGER`, `super::ledger`).
    pub(crate) size: u64,
}

/// `MTLSamplerMinMagFilter`, `MTLSamplerMipFilter`, `MTLSamplerAddressMode`,
/// `MTLCompareFunction` and `MTLSamplerBorderColor` values; LOD clamps as
/// float bits.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct SamplerArgs {
    pub(crate) min: u64,
    pub(crate) mag: u64,
    pub(crate) mip: u64,
    pub(crate) u: u64,
    pub(crate) v: u64,
    pub(crate) w: u64,
    pub(crate) compare: u64,
    pub(crate) anisotropy: u64,
    pub(crate) lod_min: u64,
    pub(crate) lod_max: u64,
    pub(crate) border: u64,
    pub(crate) normalized: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) resource_id: u64,
}

#[cfg(all(test, victory_dxc_metal))]
#[repr(C)]
#[derive(Default)]
pub(crate) struct RegionArgs {
    pub(crate) texture: u64,
    /// 1 uploads from `memory`, 0 reads into it.
    pub(crate) write: u64,
    pub(crate) level: u64,
    pub(crate) slice: u64,
    pub(crate) x: u64,
    pub(crate) y: u64,
    pub(crate) z: u64,
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) depth: u64,
    pub(crate) memory: u64,
    pub(crate) row_bytes: u64,
    pub(crate) image_bytes: u64,
    pub(crate) ok: u64,
}

/// A NUL-ended byte array as text.
pub(crate) fn text(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

type UnixCall = unsafe extern "system" fn(u64, u32, *mut c_void) -> i32;
type QueryMemory = unsafe extern "system" fn(*mut c_void, *const c_void, i32, *mut c_void, usize, *mut usize) -> i32;

/// The loaded library.
pub(crate) struct Bridge {
    handle: u64,
    unix_call: UnixCall,
}

/// `NtQueryVirtualMemory`'s class for a module's unix library (Wine's
/// `MemoryWineUnixFuncs`).
const WINE_UNIX_FUNCS: i32 = 1000;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

impl Bridge {
    /// Loads the stub and finds its unix library.
    pub(crate) fn load() -> Result<Bridge, String> {
        let path = std::env::var("VICTORY_METAL_DLL").unwrap_or_else(|_| "victory_metal.dll".into());
        // SAFETY: plain loader calls with NUL-ended names; the function
        // pointers have the types of Wine's exports.
        unsafe {
            let module = LoadLibraryW(wide(&path).as_ptr());
            if module.is_null() {
                return Err(format!(
                    "{path} did not load (set VICTORY_METAL_DLL to the stub's path, and put its folder's parent on WINEDLLPATH)"
                ));
            }
            let ntdll = GetModuleHandleW(wide("ntdll.dll").as_ptr());
            let query = GetProcAddress(ntdll, c"NtQueryVirtualMemory".as_ptr().cast());
            let call = GetProcAddress(ntdll, c"__wine_unix_call".as_ptr().cast());
            let (Some(query), Some(call)) = (query, call) else {
                return Err("ntdll has no __wine_unix_call (not under Wine?)".into());
            };
            let query: QueryMemory = std::mem::transmute(query);
            let mut handle = 0u64;
            // The current process: the pseudo-handle -1.
            let status = query(
                -1isize as *mut c_void,
                module.cast_const(),
                WINE_UNIX_FUNCS,
                (&raw mut handle).cast(),
                size_of::<u64>(),
                std::ptr::null_mut(),
            );
            if status != 0 || handle == 0 {
                return Err(format!(
                    "{path} loaded without its unix library (status {status:#x}): is it the stamped stub, and is \
                     victory_metal.so in x86_64-unix beside its folder on WINEDLLPATH?"
                ));
            }
            Ok(Bridge { handle, unix_call: std::mem::transmute(call) })
        }
    }

    /// Runs entry `call` with `args`; its status (0 when the call ran; the
    /// struct says how it went).
    ///
    /// # Safety
    /// `T` is the struct entry `call` reads and writes, and every address
    /// in it is valid for what the entry does with it.
    pub(crate) unsafe fn call<T>(&self, call: Call, args: &mut T) -> i32 {
        // SAFETY: the caller passes the entry's struct.
        unsafe { (self.unix_call)(self.handle, call as u32, (args as *mut T).cast()) }
    }

    /// mac (`VICTORY_TLS_DIRECT`): the bridge's pthread key ([`TlsKeyArgs`]),
    /// asked without making the device; `op` and `value` for tests.
    pub(crate) fn tls_key(&self, op: u64, value: u64) -> Option<(u32, u64)> {
        if self.library_abi() != ABI {
            return None;
        }
        let mut args = TlsKeyArgs { op, key: 0, value };
        // SAFETY: the entry's struct.
        let status = unsafe { self.call(Call::TlsKey, &mut args) };
        (status == 0 && args.key != 0).then(|| ((args.key - 1) as u32, args.value))
    }

    /// mac: the library's ABI, asked without making the device ([`Call::Init`]
    /// with ABI 0 answers with its own and does nothing else).
    pub(crate) fn library_abi(&self) -> u64 {
        let mut init = InitArgs {
            abi: 0,
            ok: 0,
            completion: 0,
            errors: 0,
            gpu_ns: 0,
            max_buffer: 0,
            working_set: 0,
            unified: 0,
            max_samplers: 0,
            name: [0; 64],
            err: [0; 128],
        };
        // SAFETY: the entry's struct; with a wrong ABI it only writes it.
        unsafe { self.call(Call::Init, &mut init) };
        init.abi
    }

    /// The calling thread's processor time so far in nanoseconds, as macOS
    /// counts it. (Under Wine `GetThreadTimes` gives the whole process's for
    /// the calling thread, and 0 for another.)
    pub(crate) fn thread_cpu_ns(&self) -> u64 {
        self.thread_cpu()[0]
    }

    /// [`CoreWaitArgs`] with `how` (0: the core only; 1: the process's times too).
    pub(crate) fn core_wait(&self, how: u64) -> CoreWaitArgs {
        let mut a = CoreWaitArgs { how, ..CoreWaitArgs::default() };
        // SAFETY: the entry's struct, which it fills.
        unsafe { self.call(Call::CoreWait, &mut a) };
        a
    }

    /// [`ThreadLevel`] of `port` with `how`.
    pub(crate) fn thread_level(&self, port: u64, how: u64) -> ThreadLevel {
        let mut a = ThreadLevel { port, how, ..ThreadLevel::default() };
        // SAFETY: the entry's struct, which it fills.
        unsafe { self.call(Call::ThreadLevel, &mut a) };
        a
    }

    /// That, and the calling thread's priority as macOS has it: the base one
    /// and the one it is scheduled at now, each plus 1 (0: not known).
    pub(crate) fn thread_cpu(&self) -> [u64; 3] {
        let mut words = [0u64; 3];
        // SAFETY: the entry's struct, three words it writes.
        unsafe { self.call(Call::ThreadCpu, &mut words) };
        words
    }

    /// [`PhTest`]: `ph_group` of `words` as `a` asks (its `words` and `len`
    /// are filled here).
    #[cfg(test)]
    pub(crate) fn ph_test(&self, words: &[u64], mut a: PhTest) -> PhTest {
        a.words = words.as_ptr() as u64;
        a.len = words.len() as u64;
        // SAFETY: the entry's struct; `words` outlives the call, which only reads them.
        unsafe { self.call(Call::PhTest, &mut a) };
        a
    }

    /// `VICTORY_METAL_PASS_HOIST`'s counts since the start (`ph_test` with
    /// no stream): groups, the passes in them after the first, of those the
    /// ones with prep, the passes the encoding took into a group's encoder.
    #[cfg(test)]
    pub(crate) fn ph_counts(&self) -> [u64; 4] {
        let mut a = PhTest::default();
        // SAFETY: the entry's struct, which it writes; no stream is read.
        unsafe { self.call(Call::PhTest, &mut a) };
        [a.end, a.passes, a.hoisted, a.why]
    }

    /// `VICTORY_METAL_PASS_HOIST`: the passes of a group found with the
    /// encoder closed before them since the start (`ph_test` with no stream
    /// and `len` 1).
    #[cfg(test)]
    pub(crate) fn ph_broken(&self) -> u64 {
        let mut a = PhTest { len: 1, ..PhTest::default() };
        // SAFETY: the entry's struct, which it writes; no stream is read.
        unsafe { self.call(Call::PhTest, &mut a) };
        a.end
    }

    /// [`PullRepeats`] as it stands.
    #[cfg(test)]
    pub(crate) fn pull_repeats(&self) -> PullRepeats {
        let mut count = PullRepeats::default();
        // SAFETY: the entry's struct, which it writes.
        unsafe { self.call(Call::PullRepeats, &mut count) };
        count
    }

    /// mac (`VICTORY_HDR=1`): what the display can show above SDR white
    /// (asked of the screens once, on the main thread; nothing asked and
    /// `on` 0 without the switch).
    pub(crate) fn hdr_display(&self) -> HdrDisplay {
        let mut display = HdrDisplay::default();
        // SAFETY: the entry's struct, which it writes.
        unsafe { self.call(Call::HdrDisplay, &mut display) };
        display
    }

    /// [`BarrierFreeCount`] as it stands.
    #[cfg(test)]
    pub(crate) fn barrier_free_count(&self) -> BarrierFreeCount {
        let mut count = BarrierFreeCount::default();
        // SAFETY: the entry's struct, which it writes.
        unsafe { self.call(Call::BarrierFreeCount, &mut count) };
        count
    }

    /// mac (`VICTORY_EXIT_BY_HOST=1`): ends the process in the library with
    /// `code` as its exit code ([`Call::ProcessExit`]). Does not come back.
    pub(crate) fn process_exit(&self, code: u32) {
        let mut code = code;
        // SAFETY: the entry reads one 32-bit word.
        unsafe { (self.unix_call)(self.handle, Call::ProcessExit as u32, (&raw mut code).cast()) };
    }

    /// Runs [`Call::Nop`]: the cost of a call.
    pub(crate) fn nop(&self) {
        // SAFETY: the entry reads nothing.
        unsafe { (self.unix_call)(self.handle, Call::Nop as u32, std::ptr::null_mut()) };
    }
}
