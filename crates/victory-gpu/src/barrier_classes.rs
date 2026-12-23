//! mac, log only (`VICTORY_METAL_BARRIER_RUNS=1`): what the title's enhanced
//! barrier calls say (the plan for concurrent passes, 7; the owner opened the
//! question of reading them again on 18 December, for a count alone).
//!
//! Nothing recorded changes: a call still makes the one barrier for
//! everything it always made (`list::metal::barrier_groups`). Its class goes
//! with that barrier in bits of the stream's word the bridge only counts
//! (`metal::stream::Stream::barrier_class`).
//!
//! A call's class is the strictest of its records', and a record's is by
//! its accesses alone. The three rules that lost needed barriers on 10
//! December, when the groups were read to leave barriers out (the comment of
//! fbb7e8c7), hold here: a sync, or none, on a side says nothing of whether
//! a barrier matters; a buffer barrier is not one of Metal buffers alone (a
//! typed buffer view is a texture buffer); and what the title does under a
//! render sync may be a compute encoder's work here. So only [`EMPTY`] says
//! a barrier could go unsent, and the other classes are counted as what the
//! title declares, not as leave to drop anything.

#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::object::This;

/// Reads, or no access, on both sides of every record: nothing was written
/// before and nothing is after.
pub(crate) const EMPTY: u8 = 1;
/// Reads before, unordered or common access after.
pub(crate) const READER_WRITER: u8 = 2;
/// Unordered or common access before, reads after.
pub(crate) const WRITER_READER: u8 = 3;
/// Unordered access on both sides: the title says what ran before wrote
/// what runs after reads or writes.
pub(crate) const BOTH_UNORDERED: u8 = 4;
/// Anything else: a global barrier, a group of a kind not known, a record
/// that names no resource, a depth texture going to or from unordered
/// access (its twin is synced), accesses not among the above.
pub(crate) const GENERAL: u8 = 5;

const NAMES: [&str; 6] = ["", "empty", "reader to writer", "writer to reader", "both unordered", "general"];

/// Whether the calls are read (`VICTORY_METAL_BARRIER_RUNS=1`, the bridge's
/// switch for its barrier lines; read once).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_METAL_BARRIER_RUNS").is_ok_and(|v| v.trim() == "1"))
}

/// `D3D12_BARRIER_GROUP`: kind (0 global, 1 texture, 2 buffer), count, barriers.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct BarrierGroup {
    pub(crate) kind: u32,
    pub(crate) count: u32,
    pub(crate) barriers: *const u8,
}

/// `D3D12_GLOBAL_BARRIER`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct GlobalBarrier {
    pub(crate) sync_before: u32,
    pub(crate) sync_after: u32,
    pub(crate) access_before: u32,
    pub(crate) access_after: u32,
}

/// `D3D12_TEXTURE_BARRIER`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct TextureBarrier {
    pub(crate) sync_before: u32,
    pub(crate) sync_after: u32,
    pub(crate) access_before: u32,
    pub(crate) access_after: u32,
    pub(crate) layout_before: u32,
    pub(crate) layout_after: u32,
    pub(crate) resource: This,
    pub(crate) subresources: [u32; 6],
    pub(crate) flags: u32,
}

/// `D3D12_BUFFER_BARRIER`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct BufferBarrier {
    pub(crate) sync_before: u32,
    pub(crate) sync_after: u32,
    pub(crate) access_before: u32,
    pub(crate) access_after: u32,
    pub(crate) resource: This,
    pub(crate) offset: u64,
    pub(crate) size: u64,
}

const _: () = assert!(std::mem::size_of::<BarrierGroup>() == 16);
const _: () = assert!(std::mem::size_of::<GlobalBarrier>() == 16);
const _: () = assert!(std::mem::size_of::<TextureBarrier>() == 64);
const _: () = assert!(std::mem::size_of::<BufferBarrier>() == 40);

/// `D3D12_BARRIER_ACCESS`: unordered access.
const UNORDERED: u32 = 0x10;

/// A record's class by its accesses (`D3D12_BARRIER_ACCESS`; 0 is common
/// access, which may be anything's).
pub(crate) fn class_of(access_before: u32, access_after: u32) -> u8 {
    // No access; the reads (vertex buffer, constant buffer, index buffer,
    // depth read, shader resource, indirect argument, copy source, resolve
    // source), with no access.
    const NO_ACCESS: u32 = 0x8000_0000;
    const READS: u32 = 0x1 | 0x2 | 0x4 | 0x40 | 0x80 | 0x200 | 0x800 | 0x2000 | NO_ACCESS;
    let reads = |a: u32| a != 0 && a & !READS == 0;
    // Unordered access alone (with reads beside it or not), or common.
    let writes = |a: u32| a == 0 || (a & UNORDERED != 0 && a & !(READS | UNORDERED) == 0);
    let unordered = |a: u32| a & UNORDERED != 0 && a & !(READS | UNORDERED) == 0;
    match (access_before, access_after) {
        (b, a) if reads(b) && reads(a) => EMPTY,
        (b, a) if unordered(b) && unordered(a) => BOTH_UNORDERED,
        (b, a) if writes(b) && reads(a) => WRITER_READER,
        (b, a) if reads(b) && writes(a) => READER_WRITER,
        _ => GENERAL,
    }
}

/// `D3D12_BARRIER_SYNC`: a side's work is a render pass's alone if its sync
/// is some of draw, index input, vertex shading, pixel shading, depth
/// stencil, render target, resolve (no sync proves nothing).
fn render_only(sync: u32) -> bool {
    const RENDER_ONLY: u32 = 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x400;
    sync != 0 && sync & !RENDER_ONLY == 0
}

/// What a call's groups say.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Call {
    /// The strictest of its records' classes; [`EMPTY`] for a call with none.
    pub(crate) class: u8,
    /// Whether it has texture records, buffer records.
    pub(crate) textures: bool,
    pub(crate) buffers: bool,
    /// Whether a record of the three classes between has a render-only sync
    /// on a side (for the count alone: it proves nothing).
    pub(crate) render_sync: bool,
    /// The resources its records name.
    pub(crate) named: Vec<This>,
    /// mac (`VICTORY_METAL_FENCE_DEPS`, `crate::metal::fence_deps`; the
    /// classes above and their counts do not use these): its records that
    /// name no resource (a global group's, a record with a null resource, a
    /// group of a kind not known, each as one); of those, the global ones
    /// whose sync before has no part of a pass's work; and whether a record
    /// that names a resource goes into an access that may write (common,
    /// render target, unordered, depth write, stream output, copy or
    /// resolve destination).
    pub(crate) unnamed: u32,
    pub(crate) global_not_render: u32,
    pub(crate) into_write: bool,
    /// Its records by their sync before (a group of a kind not known is one
    /// not told; `crate::metal::fence_causes`).
    pub(crate) before: Records,
    /// The records themselves, for `crate::metal::barrier_journal`.
    pub(crate) raw: Vec<Raw>,
}

/// A record as the title gives it: the resource (0: none), the syncs and the
/// accesses before and after. Not `told`: a call of the older kind, or a
/// group of a kind not known: nothing but the resource is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Raw {
    pub(crate) resource: usize,
    pub(crate) syncs: (u32, u32),
    pub(crate) accesses: (u32, u32),
    pub(crate) told: bool,
}

/// Whether a sync before has no part of a pass's work in it ([`Before::Quiet`]).
pub(crate) fn quiet_before(sync: u32) -> bool {
    before(sync) == Before::Quiet
}

/// `D3D12_BARRIER_ACCESS` after a barrier that may write: common (0) or
/// any of render target, unordered access, depth stencil write, stream
/// output, copy destination, resolve destination.
fn may_write(access_after: u32) -> bool {
    access_after == 0 || access_after & (0x8 | 0x10 | 0x20 | 0x100 | 0x400 | 0x1000) != 0
}

/// What a record's sync before (`D3D12_BARRIER_SYNC`) says of the work it
/// waits for: only [`Before::Quiet`] says that no pass's work is in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Before {
    /// Compute, copies, ray tracing, unordered clears, video: no part of a
    /// pass's work.
    Quiet,
    /// A part of a pass's work is named.
    Draw,
    /// Everything, and no such part by name.
    All,
    /// Not told: no sync at all, a split barrier, a bit not known.
    Unknown,
    /// Indirect arguments (a draw may read them), and no such part by name.
    Indirect,
}

/// Records counted by their sync before ([`Before`]'s kinds in their order):
/// those that name a resource, and those that do not.
pub(crate) type Records = [[u32; 5]; 2];

/// The kind of a sync before.
fn before(sync: u32) -> Before {
    // Draw, index input, vertex shading, pixel shading, depth stencil, render target, resolve, all
    // shading, non-pixel shading (vertex shading is in it).
    const DRAW: u32 = 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x400 | 0x1000 | 0x2000;
    // Compute shading, ray tracing, copy, the acceleration structures' three, unordered clear, video.
    const QUIET: u32 = 0x80 | 0x100 | 0x200 | 0x4000 | 0x8000 | 0x10_0000 | 0x20_0000 | 0x40_0000 | 0x80_0000 | 0x100_0000;
    const INDIRECT: u32 = 0x800;
    match sync {
        s if s & DRAW != 0 => Before::Draw,
        s if s & 0x1 != 0 => Before::All,
        s if s == 0 || s & !(QUIET | INDIRECT) != 0 => Before::Unknown,
        s if s & INDIRECT != 0 => Before::Indirect,
        _ => Before::Quiet,
    }
}

/// Reads `count` groups at `groups`. `depth_twin`: whether the resource is a
/// depth texture with a twin for unordered access.
///
/// # Safety
/// `groups` is `count` groups as the title passes them, each with its
/// `count` records at `barriers`.
pub(crate) unsafe fn read(count: u32, groups: *const u8, depth_twin: impl Fn(This) -> bool) -> Call {
    let mut call = Call { class: EMPTY, ..Call::default() };
    // SAFETY: the caller's.
    let groups = unsafe { std::slice::from_raw_parts(groups.cast::<BarrierGroup>(), count as usize) };
    for g in groups {
        if g.count == 0 || g.barriers.is_null() {
            continue;
        }
        let n = g.count as usize;
        let record = |call: &mut Call, class: u8, syncs: (u32, u32)| {
            call.class = call.class.max(class);
            call.render_sync |= (READER_WRITER..=BOTH_UNORDERED).contains(&class) && (render_only(syncs.0) || render_only(syncs.1));
        };
        match g.kind {
            // (Whatever its accesses: it names no resource.)
            0 => {
                call.class = GENERAL;
                // SAFETY: `n` global barriers.
                for b in unsafe { std::slice::from_raw_parts(g.barriers.cast::<GlobalBarrier>(), n) } {
                    call.unnamed += 1;
                    call.raw.push(Raw { resource: 0, syncs: (b.sync_before, b.sync_after), accesses: (b.access_before, b.access_after), told: true });
                    let kind = before(b.sync_before);
                    call.global_not_render += u32::from(kind == Before::Quiet);
                    call.before[1][kind as usize] += 1;
                }
            }
            1 => {
                call.textures = true;
                // SAFETY: `n` texture barriers.
                for b in unsafe { std::slice::from_raw_parts(g.barriers.cast::<TextureBarrier>(), n) } {
                    call.raw.push(Raw {
                        resource: b.resource as usize,
                        syncs: (b.sync_before, b.sync_after),
                        accesses: (b.access_before, b.access_after),
                        told: true,
                    });
                    call.before[usize::from(b.resource.is_null())][before(b.sync_before) as usize] += 1;
                    let mut class = class_of(b.access_before, b.access_after);
                    if b.resource.is_null() {
                        class = GENERAL;
                        call.unnamed += 1;
                    } else {
                        call.named.push(b.resource);
                        call.into_write |= may_write(b.access_after);
                        let (before, after) = (b.access_before & UNORDERED != 0, b.access_after & UNORDERED != 0);
                        if before != after && depth_twin(b.resource) {
                            class = GENERAL;
                        }
                    }
                    record(&mut call, class, (b.sync_before, b.sync_after));
                }
            }
            2 => {
                call.buffers = true;
                // SAFETY: `n` buffer barriers.
                for b in unsafe { std::slice::from_raw_parts(g.barriers.cast::<BufferBarrier>(), n) } {
                    call.raw.push(Raw {
                        resource: b.resource as usize,
                        syncs: (b.sync_before, b.sync_after),
                        accesses: (b.access_before, b.access_after),
                        told: true,
                    });
                    call.before[usize::from(b.resource.is_null())][before(b.sync_before) as usize] += 1;
                    let class = if b.resource.is_null() { GENERAL } else { class_of(b.access_before, b.access_after) };
                    if !b.resource.is_null() {
                        call.named.push(b.resource);
                        call.into_write |= may_write(b.access_after);
                    } else {
                        call.unnamed += 1;
                    }
                    record(&mut call, class, (b.sync_before, b.sync_after));
                }
            }
            _ => {
                call.class = GENERAL;
                call.unnamed += 1;
                call.raw.push(Raw::default());
                call.before[1][Before::Unknown as usize] += 1;
            }
        }
    }
    call
}

/// Since the last line: calls by class (index 0 unused); those of the three
/// classes between with a render-only sync; those that name textures alone,
/// buffers alone, both; calls with a pass open by class, those of them
/// whose records name none of the pass's targets; clears waiting for their
/// pass when a call came, and those of them of resources no record names.
static CALLS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static RENDER_SYNC: AtomicU64 = AtomicU64::new(0);
static NAMED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static IN_PASS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static NOT_ITS_TARGET: AtomicU64 = AtomicU64::new(0);
static CLEARS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A call was recorded: `pass_open`, and then `own_target` whether a record
/// names a target of the pass; `clears` waiting, `unnamed` of them of
/// resources no record names.
pub(crate) fn note(call: &Call, pass_open: bool, own_target: bool, clears: u64, unnamed: u64) {
    let class = usize::from(call.class.min(GENERAL));
    CALLS[class].fetch_add(1, Relaxed);
    RENDER_SYNC.fetch_add(u64::from(call.render_sync), Relaxed);
    match (call.textures, call.buffers) {
        (true, false) => NAMED[0].fetch_add(1, Relaxed),
        (false, true) => NAMED[1].fetch_add(1, Relaxed),
        (true, true) => NAMED[2].fetch_add(1, Relaxed),
        (false, false) => 0,
    };
    if pass_open {
        IN_PASS[class].fetch_add(1, Relaxed);
        NOT_ITS_TARGET.fetch_add(u64::from(!own_target), Relaxed);
    }
    CLEARS[0].fetch_add(clears, Relaxed);
    CLEARS[1].fetch_add(unnamed, Relaxed);
}

fn by_class(counts: &[AtomicU64; 6]) -> String {
    (1..6).map(|c| format!("{} {}", NAMES[c], counts[c].swap(0, Relaxed))).collect::<Vec<_>>().join(", ")
}

/// A frame was presented: the line, every 5 s in which the title made such a
/// call.
pub(crate) fn presented() {
    if !on() {
        return;
    }
    use std::time::{Duration, Instant};
    static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if now.duration_since(*last.get_or_insert(now)) < Duration::from_secs(5) {
            return;
        }
        *last = Some(now);
    }
    if CALLS.iter().all(|c| c.load(Relaxed) == 0) {
        return;
    }
    let take = |n: &AtomicU64| n.swap(0, Relaxed);
    tracing::info!(
        "barrier groups (5 s; VICTORY_METAL_BARRIER_RUNS=1; each call is recorded as one barrier for everything, as always): calls by what \
         their records' accesses say: {}; of the three between, with a render-only sync on a side {}; naming textures alone {}, buffers \
         alone {}, both {}; with a pass open (which the call ends): {}, {} of them naming none of the pass's targets; clears waiting for \
         their pass at a call {}, {} of them of resources the call does not name",
        by_class(&CALLS),
        take(&RENDER_SYNC),
        take(&NAMED[0]),
        take(&NAMED[1]),
        take(&NAMED[2]),
        by_class(&IN_PASS),
        take(&NOT_ITS_TARGET),
        take(&CLEARS[0]),
        take(&CLEARS[1])
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_ACCESS: u32 = 0x8000_0000;
    const SHADER_RESOURCE: u32 = 0x80;
    const RENDER_TARGET: u32 = 0x8;

    #[test]
    fn a_sync_before_is_without_a_passs_work_only_where_all_of_it_is_known() {
        use windows::Win32::Graphics::Direct3D12::*;
        let is = |sync: D3D12_BARRIER_SYNC| before(sync.0 as u32);
        for draw in [
            D3D12_BARRIER_SYNC_DRAW,
            D3D12_BARRIER_SYNC_INDEX_INPUT,
            D3D12_BARRIER_SYNC_VERTEX_SHADING,
            D3D12_BARRIER_SYNC_PIXEL_SHADING,
            D3D12_BARRIER_SYNC_DEPTH_STENCIL,
            D3D12_BARRIER_SYNC_RENDER_TARGET,
            D3D12_BARRIER_SYNC_RESOLVE,
            D3D12_BARRIER_SYNC_ALL_SHADING,
            D3D12_BARRIER_SYNC_NON_PIXEL_SHADING,
        ] {
            assert_eq!(is(draw), Before::Draw, "{draw:?}");
            assert_eq!(is(draw | D3D12_BARRIER_SYNC_ALL | D3D12_BARRIER_SYNC_COMPUTE_SHADING), Before::Draw, "{draw:?} beside others");
        }
        for quiet in [
            D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            D3D12_BARRIER_SYNC_RAYTRACING,
            D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW,
            D3D12_BARRIER_SYNC_EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO,
            D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
            D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE,
            D3D12_BARRIER_SYNC_VIDEO_DECODE,
            D3D12_BARRIER_SYNC_VIDEO_PROCESS,
            D3D12_BARRIER_SYNC_VIDEO_ENCODE,
        ] {
            assert_eq!(is(quiet), Before::Quiet, "{quiet:?}");
            assert_eq!(is(quiet | D3D12_BARRIER_SYNC_SPLIT), Before::Unknown, "{quiet:?}, split");
        }
        assert_eq!(is(D3D12_BARRIER_SYNC_ALL), Before::All);
        assert_eq!(is(D3D12_BARRIER_SYNC_NONE), Before::Unknown);
        assert_eq!(before(0x1_0000), Before::Unknown, "a bit not known");
        assert_eq!(is(D3D12_BARRIER_SYNC_EXECUTE_INDIRECT | D3D12_BARRIER_SYNC_COMPUTE_SHADING), Before::Indirect);
    }

    #[test]
    fn a_records_class_is_by_its_accesses_alone() {
        assert_eq!(class_of(SHADER_RESOURCE, 0x800), EMPTY, "a read to a read");
        assert_eq!(class_of(NO_ACCESS, SHADER_RESOURCE), EMPTY, "no access to a read");
        assert_eq!(class_of(UNORDERED, UNORDERED), BOTH_UNORDERED);
        assert_eq!(class_of(UNORDERED, SHADER_RESOURCE), WRITER_READER);
        // A resource goes from a writer to a reader in two barriers, through
        // no access: each of them says so (the first rule of 10 December).
        assert_eq!(class_of(UNORDERED, NO_ACCESS), WRITER_READER);
        assert_eq!(class_of(0, SHADER_RESOURCE), WRITER_READER, "common access may have written");
        assert_eq!(class_of(SHADER_RESOURCE, UNORDERED), READER_WRITER);
        assert_eq!(class_of(NO_ACCESS, 0), READER_WRITER);
        assert_eq!(class_of(RENDER_TARGET, SHADER_RESOURCE), GENERAL, "another write");
        assert_eq!(class_of(UNORDERED, RENDER_TARGET), GENERAL);
        assert_eq!(class_of(0, 0), GENERAL, "common to common");
    }

    #[test]
    fn a_calls_class_is_its_strictest_records() {
        let res = |n: usize| n as This;
        let buffer = |before: u32, after: u32, resource: This, sync: u32| BufferBarrier {
            sync_before: sync,
            sync_after: 0,
            access_before: before,
            access_after: after,
            resource,
            offset: 0,
            size: 64,
        };
        let texture = |before: u32, after: u32, resource: This| TextureBarrier {
            sync_before: 0,
            sync_after: 0,
            access_before: before,
            access_after: after,
            layout_before: 0,
            layout_after: 0,
            resource,
            subresources: [0; 6],
            flags: 0,
        };
        let group = |kind: u32, count: usize, at: *const u8| BarrierGroup { kind, count: count as u32, barriers: at };
        let read_of = |groups: &[BarrierGroup], twin: bool| {
            // SAFETY: the groups and their records are the test's.
            unsafe { read(groups.len() as u32, groups.as_ptr().cast(), |_| twin) }
        };
        // Reads alone, of buffers: empty.
        let reads = [buffer(SHADER_RESOURCE, 0x200, res(0x1000), 0), buffer(NO_ACCESS, SHADER_RESOURCE, res(0x2000), 0)];
        let call = read_of(&[group(2, 2, reads.as_ptr().cast())], false);
        assert_eq!((call.class, call.textures, call.buffers, call.render_sync), (EMPTY, false, true, false));
        assert_eq!(call.named, [res(0x1000), res(0x2000)]);
        // With a texture that a writer hands to a reader, under a render
        // sync: writer to reader, the sync only counted.
        let mut handed = texture(UNORDERED, SHADER_RESOURCE, res(0x3000));
        handed.sync_before = 0x10;
        let call = read_of(&[group(2, 2, reads.as_ptr().cast()), group(1, 1, std::ptr::from_ref(&handed).cast())], false);
        assert_eq!((call.class, call.textures, call.buffers, call.render_sync), (WRITER_READER, true, true, true));
        // The same texture a depth texture with a twin: general. And so a
        // record that names no resource, a global group, a kind not known.
        assert_eq!(read_of(&[group(1, 1, std::ptr::from_ref(&handed).cast())], true).class, GENERAL);
        let unnamed = buffer(SHADER_RESOURCE, SHADER_RESOURCE, std::ptr::null(), 0);
        assert_eq!(read_of(&[group(2, 1, std::ptr::from_ref(&unnamed).cast())], false).class, GENERAL);
        let global = GlobalBarrier { sync_before: 0, sync_after: 0, access_before: SHADER_RESOURCE, access_after: SHADER_RESOURCE };
        assert_eq!(read_of(&[group(0, 1, std::ptr::from_ref(&global).cast())], false).class, GENERAL);
        assert_eq!(read_of(&[group(7, 1, std::ptr::from_ref(&global).cast())], false).class, GENERAL);
        // (Its sync before is none, which is not told; compute shading has no pass's work, all shading has.)
        let quiet = |sync_before: u32| {
            let global = GlobalBarrier { sync_before, ..global };
            read_of(&[group(0, 1, std::ptr::from_ref(&global).cast())], false).global_not_render
        };
        assert_eq!([0, 0x80, 0x1000].map(quiet), [0, 1, 0]);
        // No group, or groups of no record: empty.
        assert_eq!(read_of(&[], false), Call { class: EMPTY, ..Call::default() });
        assert_eq!(read_of(&[group(1, 0, std::ptr::null())], false).class, EMPTY);
    }
}
