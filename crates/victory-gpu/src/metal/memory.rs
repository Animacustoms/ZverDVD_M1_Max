//! mac: title memory as Metal buffers, with no copy (`VICTORY_GPU=metal`).
//!
//! Each committed range of GPU-visible title memory is wrapped once as a
//! shared, untracked Metal buffer over the same pages
//! (`newBufferWithBytesNoCopy`), and stays resident. Metal refuses a wrap
//! over pages that are not committed (Wine maps them with no access), so a
//! wrap covers one commit: the title's `XMemVirtualAlloc` commits, our own
//! allocations the GPU reads, and mapped physical-page views. A wrap goes
//! before its memory is released or unmapped.
//!
//! The GPU address of title address `va` is its wrap's GPU address plus its
//! offset there ([`translate`]); a range that runs past its wrap's end has
//! no single GPU address, and is counted ([`crossings`]). Shaders that read
//! memory at addresses they compute find its wrap through the page table
//! (`super::pages`), which wraps enter as they come and go.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use super::Handle;
use super::lazy_sections::{self, Lazy};

/// One wrapped range.
#[derive(Debug)]
pub(crate) struct Wrap {
    pub(crate) len: usize,
    pub(crate) handle: Handle,
    /// Byte offset of this wrap's start within `handle` (0 for standalone
    /// wraps, non-zero for mapped views backed by a physical-section buffer).
    pub(crate) base_offset: usize,
    pub(crate) gpu: u64,
    /// Its id in the page tables (none: they had no room).
    pub(crate) id: Option<u32>,
    /// Unique wrap instance id (used by `descriptor::metal::USES` and `TYPED`
    /// so unmapping one mapped view of a shared section invalidates only that
    /// view's heap slots and typed views).
    pub(crate) wrap_id: u64,
    /// True if this wrap owns `handle` and must bury it on unwrap; false for
    /// views/virtual spans sharing a `PhysicalHeap` backing buffer.
    pub(crate) owned: bool,
    /// True once `translate` or `span` handed out this wrap to GPU work.
    pub(crate) touched: AtomicBool,
    /// mac (`VICTORY_METAL_LAZY_WRAPS`, `super::lazy_sections`): its buffer,
    /// while made without residency (a CPU-only commit, a step of a large
    /// one): resident once something hands it to GPU work ([`Wrap::used`]).
    pub(crate) lazy: Option<Arc<Lazy>>,
}

impl Wrap {
    /// This wrap is handed to GPU work (under the wraps' lock): it counts
    /// as touched, and a buffer left out of the residency set is queued to
    /// be resident when the lookup is over (`lazy_sections::settle`, which
    /// every lookup ends with, the locks let go). Whether it was queued.
    fn used(&self) -> bool {
        if !self.touched.load(Ordering::Relaxed) {
            self.touched.store(true, Ordering::Release);
        }
        match &self.lazy {
            Some(lazy) => lazy_sections::queue(lazy),
            None => false,
        }
    }
}

/// Monotonic unique id for every wrap and span instance.
static NEXT_WRAP_ID: AtomicU64 = AtomicU64::new(1);

fn next_wrap_id() -> u64 {
    NEXT_WRAP_ID.fetch_add(1, Ordering::Relaxed)
}

/// mac (from macbox-gdk f69e6ff; `VICTORY_METAL_WRAP_DIR=1`, off by default,
/// `super::streaming`): the directory's pages are 64 KiB, as the title's
/// physical pages and Wine's allocations are, in chunks of 1,024 (64 MiB of
/// addresses) made when a wrap first reaches into them.
const DIR_PAGE_SHIFT: usize = 16;
const DIR_CHUNK_SHIFT: usize = 10;
const DIR_CHUNK_PAGES: usize = 1 << DIR_CHUNK_SHIFT;
/// Chunks the directory may hold (64 KiB each: 64 MiB in all, for wraps in
/// 64 GiB of addresses). Wraps scattered over more than that would cost more
/// memory than the lookups are worth: the directory is given up for the run,
/// and the tree is walked as without the switch.
const DIR_CHUNKS_MOST: usize = if cfg!(test) { 16 } else { 1024 };

/// What [`WrapsTable::holding`] gives of a wrap: its start and what a
/// [`Place`] in it is made of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Held {
    start: usize,
    len: usize,
    handle: Handle,
    base_offset: usize,
    gpu: u64,
    id: Option<u32>,
    wrap_id: u64,
}

impl Held {
    fn of(start: usize, w: &Wrap) -> Self {
        Self { start, len: w.len, handle: w.handle, base_offset: w.base_offset, gpu: w.gpu, id: w.id, wrap_id: w.wrap_id }
    }

    const NONE: Self = Self { start: 0, len: 0, handle: 0, base_offset: 0, gpu: 0, id: None, wrap_id: 0 };
}

/// One page of the directory: no wrap reaches into it, one does (`held`,
/// a copy of what a lookup needs of it: nothing of a wrap in the table
/// changes but `touched`), or more than one (wraps smaller than a page: the
/// tree says which).
struct DirSlot {
    wraps: DirWraps,
    /// Whether a lookup through this page marked the wrap as handed out
    /// (`Wrap::touched`): the tree is walked for that once a page.
    touched: AtomicBool,
    held: Held,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirWraps {
    None,
    One,
    Many,
}

struct DirChunk {
    /// Pages a wrap reaches into: the chunk goes with its last.
    live: u32,
    slots: Box<[DirSlot]>,
}

impl DirChunk {
    fn new() -> Self {
        let slots = (0..DIR_CHUNK_PAGES)
            .map(|_| DirSlot { wraps: DirWraps::None, touched: AtomicBool::new(false), held: Held::NONE })
            .collect();
        Self { live: 0, slots }
    }
}

/// A chunk number's hash: the numbers are few and near each other, so one
/// multiplication spreads them (the default hasher costs more than the tree
/// walk the directory saves).
#[derive(Clone, Copy, Default)]
struct ChunkHash(u64);

impl std::hash::Hasher for ChunkHash {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_usize(&mut self, n: usize) {
        self.0 = (n as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

type Dir = std::collections::HashMap<usize, DirChunk, std::hash::BuildHasherDefault<ChunkHash>>;

/// The wraps by their start, and with `VICTORY_METAL_WRAP_DIR=1` the
/// directory of the pages they reach into, kept with them under one lock
/// ([`WRAPS`]). Read as the tree it holds; changed only through
/// [`WrapsTable::insert`] and [`WrapsTable::remove`], which keep the
/// directory.
struct WrapsTable {
    map: BTreeMap<usize, Wrap>,
    /// None without the switch (and before the first wrap).
    dir: Option<Dir>,
    /// The directory was given up ([`DIR_CHUNKS_MOST`]).
    given_up: bool,
}

impl std::ops::Deref for WrapsTable {
    type Target = BTreeMap<usize, Wrap>;

    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl WrapsTable {
    const fn new() -> Self {
        Self { map: BTreeMap::new(), dir: None, given_up: false }
    }

    /// Adds wrap `w` at `at`. Wraps do not overlap: the callers remove what
    /// overlaps it first.
    fn insert(&mut self, at: usize, w: Wrap) {
        if self.dir.is_none() && !self.given_up && super::streaming::on(super::streaming::Switch::WrapDir) {
            // With the wraps there are already (none in a run: the switch is read once).
            self.dir = Some(Dir::default());
            let wraps: Vec<Held> = self.map.iter().map(|(&start, w)| Held::of(start, w)).collect();
            for held in wraps {
                self.entered(held);
            }
        }
        if let Some(old) = self.map.remove(&at) {
            self.left(at, old.len);
            step_place::went(at, old.len);
            // mac (`VICTORY_METAL_WRAP_CACHE=ring`): a wrap replaced with no release (not known to happen):
            // counted for the ring's line, and its number put in the ring of released wraps.
            WRAP_RING_SAID[ring_said::REPLACED].fetch_add(1, Ordering::Relaxed);
            crate::descriptor::metal::wrap_replaced(old.wrap_id);
        }
        let held = Held::of(at, &w);
        self.map.insert(at, w);
        self.entered(held);
    }

    /// Removes the wrap that starts at `start`.
    fn remove(&mut self, start: &usize) -> Option<Wrap> {
        let w = self.map.remove(start)?;
        self.left(*start, w.len);
        // mac (`VICTORY_METAL_STEP_PLACE`): a wrap of the arena's went: the places kept by its step count no more.
        step_place::went(*start, w.len);
        Some(w)
    }

    /// The directory's pages `[start, start + len)` reaches into, by chunk:
    /// the chunk's number and its first and last page there.
    fn chunks(start: usize, len: usize) -> impl Iterator<Item = (usize, usize, usize)> {
        let (first, last) = (start >> DIR_PAGE_SHIFT, start.saturating_add(len.max(1) - 1) >> DIR_PAGE_SHIFT);
        (first >> DIR_CHUNK_SHIFT..=last >> DIR_CHUNK_SHIFT).map(move |chunk| {
            let (lo, hi) = (chunk << DIR_CHUNK_SHIFT, (chunk << DIR_CHUNK_SHIFT) + DIR_CHUNK_PAGES - 1);
            (chunk, first.max(lo), last.min(hi))
        })
    }

    /// The wrap `held`, now in the tree, enters the directory.
    fn entered(&mut self, held: Held) {
        let Some(dir) = self.dir.as_mut() else { return };
        if held.len == 0 {
            return;
        }
        for (number, first, last) in Self::chunks(held.start, held.len) {
            if dir.len() >= DIR_CHUNKS_MOST && !dir.contains_key(&number) {
                tracing::warn!(
                    chunks = dir.len(),
                    wraps = self.map.len(),
                    "metal: the wraps' page directory is given up for this run (VICTORY_METAL_WRAP_DIR): the wraps are \
                     scattered over more 64 MiB chunks of addresses than it may hold; they are found through the tree"
                );
                self.dir = None;
                self.given_up = true;
                return;
            }
            let chunk = dir.entry(number).or_insert_with(DirChunk::new);
            for page in first..=last {
                let slot = &mut chunk.slots[page & (DIR_CHUNK_PAGES - 1)];
                match slot.wraps {
                    DirWraps::None => {
                        *slot = DirSlot { wraps: DirWraps::One, touched: AtomicBool::new(false), held };
                        chunk.live += 1;
                    }
                    _ => slot.wraps = DirWraps::Many,
                }
            }
        }
    }

    /// The wrap of `len` bytes at `start`, no longer in the tree, leaves the
    /// directory: a page it shared is looked up in the tree again.
    fn left(&mut self, start: usize, len: usize) {
        let Some(dir) = self.dir.as_mut() else { return };
        if len == 0 {
            return;
        }
        for (number, first, last) in Self::chunks(start, len) {
            let Some(chunk) = dir.get_mut(&number) else { continue };
            for page in first..=last {
                let slot = &mut chunk.slots[page & (DIR_CHUNK_PAGES - 1)];
                let empty = match slot.wraps {
                    DirWraps::None => false,
                    DirWraps::One => slot.held.start == start,
                    DirWraps::Many => {
                        // Wraps do not overlap: back from the page's end, the first that
                        // ends before the page ends the ones reaching into it.
                        let (lo, hi) = (page << DIR_PAGE_SHIFT, (page + 1) << DIR_PAGE_SHIFT);
                        let mut rest = self.map.range(..hi).rev().take_while(|&(&s, w)| s + w.len > lo);
                        match (rest.next(), rest.next()) {
                            (None, _) => true,
                            (Some((&s, w)), None) => {
                                // (Not for a wrap still to be made resident: its mark is set at
                                // once and its buffer is resident only when the lookup that set
                                // it is over, so the next lookup through this page must ask it
                                // too, as in `holding`. the review of 20 December.)
                                let waits = w.lazy.as_ref().is_some_and(|l| !l.resident());
                                let touched = AtomicBool::new(w.touched.load(Ordering::Acquire) && !waits);
                                *slot = DirSlot { wraps: DirWraps::One, touched, held: Held::of(s, w) };
                                false
                            }
                            _ => false,
                        }
                    }
                };
                if empty {
                    *slot = DirSlot { wraps: DirWraps::None, touched: AtomicBool::new(false), held: Held::NONE };
                    chunk.live = chunk.live.saturating_sub(1);
                }
            }
            if chunk.live == 0 {
                dir.remove(&number);
            }
        }
    }

    /// The wrap holding `va`; marked as handed out to GPU work with `touch`.
    fn holding(&self, va: usize, touch: bool) -> Option<Held> {
        use super::streaming::{self, C};
        if let Some(dir) = &self.dir {
            let page = va >> DIR_PAGE_SHIFT;
            let slot = dir.get(&(page >> DIR_CHUNK_SHIFT)).map(|chunk| &chunk.slots[page & (DIR_CHUNK_PAGES - 1)]);
            match slot.map_or(DirWraps::None, |s| s.wraps) {
                DirWraps::None => return None,
                DirWraps::One => {
                    let slot = slot?;
                    let held = slot.held;
                    if va < held.start || va - held.start >= held.len {
                        return None;
                    }
                    if touch && !slot.touched.load(Ordering::Relaxed) {
                        // (A wrap still to be made resident is asked again by
                        // the next lookup through this page: that one waits
                        // for the first's call, and must not go on before it.)
                        let waiting = self.map.get(&held.start).is_some_and(Wrap::used);
                        if !waiting {
                            slot.touched.store(true, Ordering::Release);
                        }
                    }
                    streaming::tick(C::WrapDir);
                    return Some(held);
                }
                DirWraps::Many => {}
            }
        }
        let (&start, w) = self.map.range(..=va).next_back()?;
        if va - start >= w.len {
            return None;
        }
        if touch {
            w.used();
        }
        streaming::tick(C::WrapTree);
        Some(Held::of(start, w))
    }

    /// The length of the wrap that starts at `at`, if one does.
    fn starts(&self, at: usize) -> Option<usize> {
        if let Some(dir) = &self.dir {
            let page = at >> DIR_PAGE_SHIFT;
            let slot = dir.get(&(page >> DIR_CHUNK_SHIFT)).map(|chunk| &chunk.slots[page & (DIR_CHUNK_PAGES - 1)]);
            match slot.map_or(DirWraps::None, |s| s.wraps) {
                DirWraps::None => return None,
                DirWraps::One => return slot.filter(|s| s.held.start == at).map(|s| s.held.len),
                DirWraps::Many => {}
            }
        }
        self.map.get(&at).map(|w| w.len)
    }
}

/// Wraps by their start.
static WRAPS: RwLock<WrapsTable> = RwLock::new(WrapsTable::new());

/// mac (`VICTORY_METAL_CORE_WAIT=1`, log only; asked for before deciding on
/// WinMac's #394, which lets go of [`WRAPS`] while a span is wrapped): what
/// is timed about [`WRAPS`].
#[derive(Clone, Copy)]
enum WrapsWait {
    /// A writer's wait for the lock.
    Write,
    /// The wait for the read lock of the two lookups that may wrap a span
    /// under it ([`translate_root_view`] and [`checked_place`]).
    Read,
    /// The time such a lookup looked for or wrapped a span with the read
    /// lock held: what a writer, and a reader behind it, may wait for.
    SpanUnderRead,
}

/// By [`WrapsWait`]: ns in all, how many, the longest (ns); since the line
/// before.
static WRAPS_WAITS: [[AtomicU64; 3]; 3] = [const { [const { AtomicU64::new(0) }; 3] }; 3];

/// The clock now if the waits are counted.
fn wraps_counting() -> Option<std::time::Instant> {
    super::frame_thread::core_wait().then(std::time::Instant::now)
}

fn wraps_waited(what: WrapsWait, since: Option<std::time::Instant>) -> u64 {
    let Some(since) = since else { return 0 };
    let ns = since.elapsed().as_nanos() as u64;
    let of = &WRAPS_WAITS[what as usize];
    of[0].fetch_add(ns, Ordering::Relaxed);
    of[1].fetch_add(1, Ordering::Relaxed);
    of[2].fetch_max(ns, Ordering::Relaxed);
    ns
}

/// mac (`VICTORY_METAL_CORE_WAIT=1`, log only): a wait for [`WRAPS`] from
/// this many ns on is counted as a long one, apart: the mean of the waits
/// does not tell many short ones from a few behind a writer.
const WRAPS_LONG_NS: u64 = 50_000;

/// Who takes [`WRAPS`] to read, for the second line: a list being recorded
/// (and whatever else names no other), a submission resolving a segment's
/// addresses again ([`ReadsFrom::submission`]), the descriptor heaps' sync
/// (inside a [`WrapCacheGuard`]).
pub(crate) mod reads_from {
    pub(crate) const RECORDING: u8 = 0;
    pub(crate) const SUBMISSION: u8 = 1;
    pub(crate) const HEAPS: u8 = 2;
    pub(super) const COUNT: usize = 3;
    pub(super) const NAMES: [&str; COUNT] = ["recording", "submission", "heap sync"];
}

thread_local! {
    /// One of [`reads_from`]: what this thread is doing now.
    static READS_FROM: std::cell::Cell<u8> = const { std::cell::Cell::new(reads_from::RECORDING) };
}

/// While it lives, this thread's reads of [`WRAPS`] are counted as its
/// source's; what they were counted as before comes back with its end.
pub(crate) struct ReadsFrom(u8);

impl ReadsFrom {
    fn of(source: u8) -> Self {
        Self(READS_FROM.with(|c| c.replace(source)))
    }

    /// A submission's second resolution of a segment's addresses.
    pub(crate) fn submission() -> Self {
        Self::of(reads_from::SUBMISSION)
    }
}

impl Drop for ReadsFrom {
    fn drop(&mut self) {
        READS_FROM.with(|c| c.set(self.0));
    }
}

/// The reads of [`WRAPS`] by source and by lookup (a range, a root view):
/// how many, ns waited, the long ones ([`WRAPS_LONG_NS`]) and their ns;
/// since the line before.
static WRAPS_READS: [[[AtomicU64; 4]; 2]; reads_from::COUNT] =
    [const { [const { [const { AtomicU64::new(0) }; 4] }; 2] }; reads_from::COUNT];
/// The writers' long waits: how many, ns.
static WRAPS_WRITES_LONG: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The writers' holds of [`WRAPS`]: how many, ns, the long ones
/// ([`WRAPS_LONG_NS`]) and their ns; since the line before.
static WRAPS_HELD: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// [`MOVE_EPOCH`] and [`UNMAP_EPOCH`] at the line before.
static EPOCHS_SAID: [AtomicU64; 2] = [const { AtomicU64::new(1) }; 2];

/// [`WRAPS`] held to write; with `VICTORY_METAL_CORE_WAIT=1` the time it
/// is held is counted when it is let go (log only).
struct WrapsWriting {
    map: std::sync::RwLockWriteGuard<'static, WrapsTable>,
    /// When it was taken, if the holds are counted.
    since: Option<std::time::Instant>,
}

impl std::ops::Deref for WrapsWriting {
    type Target = WrapsTable;
    fn deref(&self) -> &WrapsTable {
        &self.map
    }
}

impl std::ops::DerefMut for WrapsWriting {
    fn deref_mut(&mut self) -> &mut WrapsTable {
        &mut self.map
    }
}

impl Drop for WrapsWriting {
    fn drop(&mut self) {
        // (Counted with the lock still held: the fields go after this.)
        if let Some(since) = self.since {
            wraps_held(since.elapsed().as_nanos() as u64);
        }
    }
}

/// A writer held [`WRAPS`] for `ns`.
fn wraps_held(ns: u64) {
    WRAPS_HELD[0].fetch_add(1, Ordering::Relaxed);
    WRAPS_HELD[1].fetch_add(ns, Ordering::Relaxed);
    if ns >= WRAPS_LONG_NS {
        WRAPS_HELD[2].fetch_add(1, Ordering::Relaxed);
        WRAPS_HELD[3].fetch_add(ns, Ordering::Relaxed);
    }
}

/// [`WRAPS`] to write, the wait counted, and then the hold.
fn wraps_write() -> WrapsWriting {
    let since = wraps_counting();
    // mac (`VICTORY_XMEM_STATS=1`; a thread-local load without it): the wait, for a page mapping's line.
    let span = crate::map_time::start();
    let map = WRAPS.write().unwrap_or_else(|e| e.into_inner());
    crate::map_time::stop(span, crate::map_time::Part::Wraps);
    let ns = wraps_waited(WrapsWait::Write, since);
    if ns >= WRAPS_LONG_NS {
        WRAPS_WRITES_LONG[0].fetch_add(1, Ordering::Relaxed);
        WRAPS_WRITES_LONG[1].fetch_add(ns, Ordering::Relaxed);
    }
    WrapsWriting { map, since: wraps_counting() }
}

/// [`WRAPS`] to read, the wait counted: for a root view's lookup (`root`)
/// or a range's.
fn wraps_read_counted(root: bool) -> std::sync::RwLockReadGuard<'static, WrapsTable> {
    let since = wraps_counting();
    let map = WRAPS.read().unwrap_or_else(|e| e.into_inner());
    if since.is_some() {
        let ns = wraps_waited(WrapsWait::Read, since);
        let source = usize::from(READS_FROM.with(std::cell::Cell::get)).min(reads_from::COUNT - 1);
        let of = &WRAPS_READS[source][usize::from(root)];
        of[0].fetch_add(1, Ordering::Relaxed);
        of[1].fetch_add(ns, Ordering::Relaxed);
        if ns >= WRAPS_LONG_NS {
            of[2].fetch_add(1, Ordering::Relaxed);
            of[3].fetch_add(ns, Ordering::Relaxed);
        }
    }
    map
}

/// With `VICTORY_METAL_CORE_WAIT=1`: the second line about [`WRAPS`], the
/// reads since the line before by who made them, over `frames` frames.
pub(crate) fn wraps_reads_line(frames: u64) -> String {
    let reads = std::array::from_fn(|s| std::array::from_fn(|r| std::array::from_fn(|i| WRAPS_READS[s][r][i].swap(0, Ordering::Relaxed))));
    let writes = std::array::from_fn(|i| WRAPS_WRITES_LONG[i].swap(0, Ordering::Relaxed));
    let held = std::array::from_fn(|i| WRAPS_HELD[i].swap(0, Ordering::Relaxed));
    let now = [MOVE_EPOCH.load(Ordering::Acquire), UNMAP_EPOCH.load(Ordering::Acquire)];
    let epochs = std::array::from_fn(|i| now[i].saturating_sub(EPOCHS_SAID[i].swap(now[i], Ordering::Relaxed)));
    let keep = root_keep();
    let kept = (keep != RootKeep::Off).then(|| {
        let buffers = [crate::shadow::lookup_epoch(), crate::shadow::bounds_epoch()];
        std::array::from_fn(|i| match i.checked_sub(4) {
            Some(b) => buffers[b].saturating_sub(BUFFERS_SAID[b].swap(buffers[b], Ordering::Relaxed)),
            None => ROOTS_KEPT_SAID[i].swap(0, Ordering::Relaxed),
        })
    });
    // mac (`VICTORY_ARGS_LEAN=3`, `=check`): the places worked out from a wrap's range.
    let ranged: [u64; 6] = std::array::from_fn(|i| ROOTS_KEPT_SAID[kept_said::RANGE_FOUND + i].swap(0, Ordering::Relaxed));
    let kept = kept.map(|counts| (if keep == RootKeep::Bounds { 2 } else { 1 }, counts, ranged));
    wraps_reads_text(frames, reads, writes, held, epochs, kept)
}

/// The second line from the counts: by source and by lookup (a range, a
/// root view) how many, ns waited, the long ones and their ns; the
/// writers' long waits and their ns; the writers' holds (`held`: how many,
/// ns, the long ones, their ns); how many times the places of what lists
/// name may have changed and a wrap or span went (`epochs`: the steps of
/// [`MOVE_EPOCH`] and of [`UNMAP_EPOCH`]), which is how often a cache of
/// places kept between lists would have been emptied; with
/// `VICTORY_METAL_ROOT_KEEP=1` what became of the root views a list being
/// recorded asked for (`kept`: the switch's value, the counts by
/// [`kept_said`], and then the steps of the
/// title's buffers' two epochs).
fn wraps_reads_text(
    frames: u64,
    reads: [[[u64; 4]; 2]; reads_from::COUNT],
    writes: [u64; 2],
    held: [u64; 4],
    epochs: [u64; 2],
    kept: Option<(u8, [u64; 6], [u64; 6])>,
) -> String {
    let frames = frames.max(1) as f64;
    let ms = |ns: u64| ns as f64 / 1e6 / frames;
    let part = |[n, ns, long, long_ns]: [u64; 4]| {
        format!("{:.0} a frame, {:.3} ms, of them from {} us on {long} in all, {:.3} ms", n as f64 / frames, ms(ns), WRAPS_LONG_NS / 1000, ms(long_ns))
    };
    let sources: Vec<String> = reads_from::NAMES
        .iter()
        .zip(&reads)
        .map(|(name, &[range, root])| format!("{name}: ranges {}; root views {}", part(range), part(root)))
        .collect();
    let kept = kept.map_or_else(String::new, |(value, k, ranged)| {
        let ranged = if ranged == [0; 6] {
            String::new()
        } else {
            format!(
                "; root views' places worked out from a wrap's range (VICTORY_ARGS_LEAN=3, check): given {:.0} a frame; checked against the \
                 lookup: the same place {:.0} a frame, the same but for a pair's id given since {} in all, another object over the same memory {} in all, \
                 the object went while it was compared (the stamp another after the lookup) {} in all, another place in the same object \
                 or an object that went, the stamp the same {} in all (given is counted with VICTORY_METAL_CORE_WAIT=1)",
                ranged[0] as f64 / frames,
                ranged[1] as f64 / frames,
                ranged[4],
                ranged[2],
                ranged[5],
                ranged[3]
            )
        };
        format!(
            "; root views kept between lists (VICTORY_METAL_ROOT_KEEP={value}): found {:.0} a frame, looked up {:.0} a frame, \
             found and looked up after all (the places moved meanwhile) {} in all, the kept ones let go {:.1} times a frame \
             (the title's buffers changed {:.1} times a frame, of them one came or went {:.1} times a frame){ranged}",
            k[kept_said::FOUND] as f64 / frames,
            k[kept_said::ASKED] as f64 / frames,
            k[kept_said::LATE],
            k[kept_said::EMPTIED] as f64 / frames,
            k[4] as f64 / frames,
            k[5] as f64 / frames,
        )
    });
    format!(
        "wraps lock reads by source ({frames:.0} frames; ms a frame, summed over the threads): {}; writers' waits from {} us on {} in all, {:.3} ms; \
         writers held it {:.1} times a frame, {:.3} ms, of them from {} us on {} in all, {:.3} ms; \
         places may have moved {:.1} times a frame, wraps or spans went {:.1} times a frame{kept}",
        sources.join("; "),
        WRAPS_LONG_NS / 1000,
        writes[0],
        ms(writes[1]),
        held[0] as f64 / frames,
        ms(held[1]),
        WRAPS_LONG_NS / 1000,
        held[2],
        ms(held[3]),
        epochs[0] as f64 / frames,
        epochs[1] as f64 / frames,
    )
}

/// With `VICTORY_METAL_CORE_WAIT=1`: the line of the waits for [`WRAPS`]
/// since the line before, over `frames` frames (`super::frame_thread`, every
/// 5 s).
pub(crate) fn wraps_wait_line(frames: u64) -> String {
    wraps_wait_text(frames, std::array::from_fn(|what| std::array::from_fn(|i| WRAPS_WAITS[what][i].swap(0, Ordering::Relaxed))))
}

/// The line from the counts, by [`WrapsWait`]: ns in all, how many, the
/// longest (ns).
fn wraps_wait_text(frames: u64, counts: [[u64; 3]; 3]) -> String {
    let frames = frames.max(1) as f64;
    let part = |what: WrapsWait| {
        let [ns, n, longest] = counts[what as usize];
        format!("{:.3} ms a frame in {n} (longest {:.2} ms)", ns as f64 / 1e6 / frames, longest as f64 / 1e6)
    };
    format!(
        "wraps lock ({frames:.0} frames): writers waited {}; the span lookups waited to read {}, and looked for or wrapped a span with the read lock held {}",
        part(WrapsWait::Write),
        part(WrapsWait::Read),
        part(WrapsWait::SpanUnderRead),
    )
}
/// mac (`VICTORY_METAL_WRAP_CACHE=1`): counts the calls that released a wrap
/// or a span ([`remove_in`], under `BUILDING`'s write lock), so that a
/// thread's kept cache of wraps knows that none went since it was filled.
static UNMAP_EPOCH: AtomicU64 = AtomicU64::new(1);
/// Ranges asked for that ran past their wrap, and lookups that found none.
static CROSSINGS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
/// Bytes wrapped now, wraps Metal refused, and wrap-addition epoch (for
/// descriptor heaps to retry forgotten slots only after new memory arrives).
static WRAPPED: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
static WRAP_EPOCH: AtomicU64 = AtomicU64::new(0);
/// Incremented whenever any touched wrap or span is removed/replaced, or a new
/// wrap lands immediately adjacent to a touched wrap (so an existing segment's
/// resolved addresses or root-view spans could change).
static MOVE_EPOCH: AtomicU64 = AtomicU64::new(1);

/// mac (log only): [`MOVE_EPOCH`] and [`UNMAP_EPOCH`] now, for who counts
/// their steps a frame (`crate::descriptor::metal`'s line of the heap sync
/// cache: how often a cache stamped with them would be emptied).
pub(crate) fn epochs() -> [u64; 2] {
    [MOVE_EPOCH.load(Ordering::Acquire), UNMAP_EPOCH.load(Ordering::Acquire)]
}

/// Incremented each time a new wrap is added.
pub(crate) fn wrap_epoch() -> u64 {
    WRAP_EPOCH.load(Ordering::Acquire)
}

/// Epoch bumped only when an active mapping/span could change out from under a
/// recorded segment (letting `queue::pump` skip `stream.resolved` otherwise).
pub(crate) fn move_epoch() -> u64 {
    // (`SeqCst`: a submission counts itself and then reads this; a view that goes steps it and then reads
    // the count, `VICTORY_UNWRAP_BATCH=1`. One of the two sees the other.)
    MOVE_EPOCH.load(Ordering::SeqCst)
}

/// Where `va` is: its wrap's handle, its offset in that buffer (`offset`), its
/// offset from the wrap's start (`wrap_offset`, matching `pages::Table` pairs),
/// its GPU address, and the bytes left in the wrap from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Place {
    pub(crate) handle: Handle,
    pub(crate) offset: u64,
    pub(crate) wrap_offset: u64,
    pub(crate) gpu: u64,
    pub(crate) left: usize,
    /// The wrap's page-table id (`super::pages`).
    pub(crate) id: Option<u32>,
    /// Unique instance id of the wrap or span that produced this place.
    pub(crate) wrap_id: u64,
}

fn find(table: &WrapsTable, va: usize) -> Option<Place> {
    let w = table.holding(va, true)?;
    let offset = va - w.start;
    Some(Place {
        handle: w.handle,
        offset: (w.base_offset + offset) as u64,
        wrap_offset: offset as u64,
        gpu: w.gpu + offset as u64,
        left: w.len - offset,
        id: w.id,
        wrap_id: w.wrap_id,
    })
}

/// Where title address `va` (`len` bytes from it) is now, for a recorded
/// command submitted again (`stream::Stream::resolved`): its buffer, the
/// offset in it, the GPU address, and its page-table id; memory no wrap
/// holds, our scratch. Pins the wrap if called inside [`collecting`].
pub(crate) fn resolve(va: u64, len: u64) -> (super::Handle, u64, u64, u64, Option<u32>) {
    match translate(va, len) {
        Some(p) => {
            if (p.left as u64) < len {
                note_short(va, len, p.left as u64);
            }
            (p.handle, p.offset, p.wrap_offset, p.gpu, p.id)
        }
        None => super::pages::scratch().map_or((0, 0, 0, 0, None), |(handle, gpu)| (handle, 0, 0, gpu, None)),
    }
}

/// mac, with `VICTORY_METAL_ERROR_DETAIL=1` (log only): a recorded command
/// names `len` bytes of title memory at `va` (a draw's vertex or index
/// buffer, a copy's range, an indirect command's arguments) and the buffer
/// that holds `va` ends `left` bytes on: the GPU reads or writes the rest
/// past that buffer's end, where nothing checks (a vertex fetch, an index
/// fetch and the indirect clamp take no length), which is one way to a GPU
/// address fault. The first 16 are logged, then every 4096th, with a count.
fn note_short(va: u64, len: u64, left: u64) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var("VICTORY_METAL_ERROR_DETAIL").is_ok_and(|v| v.trim() == "1")) {
        return;
    }
    static SEEN: AtomicU64 = AtomicU64::new(0);
    let n = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 16 || n.is_multiple_of(4096) {
        tracing::warn!(
            va = format_args!("{va:#x}"),
            len,
            left,
            n,
            frame = crate::frame::current(),
            "metal: a command's title memory range runs past the end of the buffer holding its start"
        );
    }
}

/// Resolves a root SRV/UAV read through a heap pair slot (`ROOT_SRV_VIEW` /
/// `ROOT_UAV_VIEW` / `ROOT_VIEW_OFFSET`), spanning contiguous mapped wraps so
/// shaders reading past a single 64 KiB physical-page view stay in bounds.
pub(crate) fn resolve_root_view(va: u64) -> (super::Handle, u64, u64, u64, Option<u32>) {
    match translate_root_view(va) {
        Some(p) => (p.handle, p.offset, p.wrap_offset, p.gpu, p.id),
        None => super::pages::scratch().map_or((0, 0, 0, 0, None), |(handle, gpu)| (handle, 0, 0, gpu, None)),
    }
}

/// Translates `va` for a root SRV/UAV bound through a descriptor-heap pair:
/// if adjacent mapped wraps continue past `va`'s wrap (e.g. 64 KiB XMem
/// physical-page views of a larger vertex/compute buffer), spans the
/// contiguous mapped run (up to the enclosing title buffer or a 16–32 MiB
/// aligned window, stopping at any unmapped gap) and ensures the span has a
/// heap pair slot (`Place::id`).
pub(crate) fn translate_root_view(va: u64) -> Option<Place> {
    // mac (`VICTORY_METAL_STEP_PLACE`, one load without it): by the arena's step, before the thread's kept
    // places (`=check`: the whole lookup answers, not they, and the step's place is compared with it).
    match step_place::ask(va, 1, true) {
        step_place::Said::Nothing => {}
        step_place::Said::Place(p) => {
            lazy_sections::settle();
            return Some(p);
        }
        step_place::Said::Compare(would) => {
            let found = root_view_place(va).map(|(p, _)| p);
            lazy_sections::settle();
            would.against(found);
            return found;
        }
    }
    // mac (`VICTORY_METAL_ROOT_KEEP=1`, [`root_keep`]): a list being
    // recorded asks the thread's kept places first, the wraps' lock not
    // taken.
    let keep = root_keep();
    let stamp = (keep != RootKeep::Off && READS_FROM.with(std::cell::Cell::get) == reads_from::RECORDING).then(|| root_stamp(keep));
    if let Some(stamp) = stamp {
        let (kept, emptied) = ROOTS_KEPT.with_borrow_mut(|k| k.find(va, stamp));
        let counting = super::frame_thread::core_wait();
        if emptied && counting {
            ROOTS_KEPT_SAID[kept_said::EMPTIED].fetch_add(1, Ordering::Relaxed);
        }
        if let Some(p) = kept {
            // Pinned as the lookup pins it, and then the epochs looked at
            // again: a release steps them under the wraps' lock before it
            // buries anything, so with them as they were the pin was there
            // first. Else the lookup, as without the switch (the pin of
            // what went is let go with the list's others).
            collect(p.handle);
            if root_stamp(keep) == stamp {
                if counting {
                    ROOTS_KEPT_SAID[kept_said::FOUND].fetch_add(1, Ordering::Relaxed);
                }
                lazy_sections::settle();
                return Some(p);
            }
            if counting {
                ROOTS_KEPT_SAID[kept_said::LATE].fetch_add(1, Ordering::Relaxed);
            }
        } else if counting {
            ROOTS_KEPT_SAID[kept_said::ASKED].fetch_add(1, Ordering::Relaxed);
        }
        // mac (`VICTORY_ARGS_LEAN=3`, `=check`; `crate::args_lean`): a place worked out from one found before in
        // the same wrap, for the same title buffer. Pinned and the epochs looked at again, as the kept one above.
        let (ranges, check) = (crate::args_lean::level() >= 3, crate::args_lean::check());
        if kept.is_none()
            && (ranges || check)
            && let Some(p) = ROOTS_KEPT.with_borrow(|k| k.place_in_range(va))
        {
            collect(p.handle);
            if root_stamp(keep) == stamp {
                if check {
                    // The whole lookup is the answer; the place worked out is compared with it.
                    let whole = root_view_place(va).map(|(p, _)| p);
                    lazy_sections::settle();
                    // The stamp once more, after the lookup: another by now, the object went between the look at
                    // the stamp above and the lookup (which waited for that release's hold of the wraps' lock).
                    // The place worked out was pinned and given under the first look, as a kept place is, and a
                    // submission resolves anew when the places' epoch has stepped: counted apart, no error.
                    let moved = root_stamp(keep) != stamp;
                    // (Another object, a span over the same memory, has a GPU address of its own: it is
                    // counted, not an error. The same object must give the same place.)
                    // A span gets its pair's id later with no step of an epoch: a place that differs in
                    // that alone is counted apart. And "another object" only while the object worked out
                    // from is still there over the address (a place out of an object that went is an error).
                    let said = match whole {
                        Some(w) if w == p => kept_said::RANGE_SAME,
                        _ if moved => kept_said::RANGE_MOVED,
                        Some(w) if (Place { id: p.id, ..w }) == p => kept_said::RANGE_ID,
                        Some(w) if w.handle != p.handle && object_holds(&p, va) => kept_said::RANGE_OTHER,
                        _ => {
                            static SAID: AtomicU64 = AtomicU64::new(0);
                            if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
                                tracing::warn!(va = format_args!("{va:#x}"), worked_out = ?p, looked_up = ?whole, "VICTORY_ARGS_LEAN=check: a root view's place worked out from its wrap's range is not the lookup's place in the same object");
                            }
                            // (Tests run with `VICTORY_ARGS_LEAN=check` stop here.)
                            #[cfg(test)]
                            panic!("VICTORY_ARGS_LEAN=check: worked out {p:?}, looked up {whole:?} for {va:#x}");
                            #[cfg_attr(test, allow(unreachable_code))]
                            kept_said::RANGE_WRONG
                        }
                    };
                    ROOTS_KEPT_SAID[said].fetch_add(1, Ordering::Relaxed);
                    return whole;
                }
                // (Counted with the instrument alone, as the counts beside it.)
                if counting {
                    ROOTS_KEPT_SAID[kept_said::RANGE_FOUND].fetch_add(1, Ordering::Relaxed);
                }
                lazy_sections::settle();
                // (Kept by its own address too: asked again, it is found at once.)
                ROOTS_KEPT.with_borrow_mut(|k| k.keep(va, stamp, p));
                return Some(p);
            }
        }
    }
    let found = root_view_place(va);
    let (found, range) = (found.map(|(p, _)| p), found.and_then(|(_, range)| range));
    // mac (`VICTORY_METAL_LAZY_WRAPS`): what the lookup found still out of
    // the residency set is resident before the place goes to GPU work, the
    // wraps' lock let go (one load without the switch).
    lazy_sections::settle();
    if let (Some(stamp), Some(p)) = (stamp, found) {
        // (Kept once resident; under another stamp by now, it counts for nothing.)
        ROOTS_KEPT.with_borrow_mut(|k| {
            k.keep(va, stamp, p);
            // mac (`VICTORY_ARGS_LEAN=3`, `=check`): and with its wrap's range, for other addresses in it.
            if let Some((first, first_end, buffer)) = range.filter(|_| crate::args_lean::level() >= 3 || crate::args_lean::check()) {
                k.keep_range(stamp, KeptRange { first, first_end, va, place: p, buffer });
            }
        });
    }
    found
}

/// `VICTORY_ARGS_LEAN=check`: whether the wrap or span `place` is of is
/// still in the wraps' map or among the spans, over `va`.
fn object_holds(place: &Place, va: u64) -> bool {
    let va = va as usize;
    let map = WRAPS.read().unwrap_or_else(|e| e.into_inner());
    if map.holding(va, false).is_some_and(|held| held.wrap_id == place.wrap_id) {
        return true;
    }
    let spans = SPANS.read().unwrap_or_else(|e| e.into_inner());
    spans.iter().any(|(&(start, len), w)| w.wrap_id == place.wrap_id && start <= va && va < start + len)
}

/// mac (`VICTORY_ARGS_LEAN=3`): a root view's place found by the lookup,
/// kept with what it was found for: the wrap holding the address
/// (`[first, first_end)`), the address, and the title buffer the lookup took
/// its limits from (`crate::shadow::buffer_holding`'s answer).
#[derive(Clone, Copy, Debug)]
struct KeptRange {
    first: u64,
    first_end: u64,
    va: u64,
    place: Place,
    buffer: Option<(u64, u64)>,
}

impl KeptRange {
    /// The place of `va`, another address in the same wrap: the kept
    /// place's object, the distance on. Only where the lookup would have
    /// taken the same limits: the same title buffer holds `va` (asked of
    /// `buffer_holding`, as the lookup asks it), and, where the limits are
    /// a window of the address' own (a buffer over 32 MiB, or none), the
    /// same 16 MiB chunk. And only inside the kept place's object.
    fn place_for(&self, va: u64) -> Option<Place> {
        const CHUNK: u64 = 16 << 20;
        const MAX_BUF: u64 = 32 << 20;
        if va < self.first || va >= self.first_end {
            return None;
        }
        let by_chunk = self.buffer.is_none_or(|(_, len)| len > MAX_BUF);
        if by_chunk && va & !(CHUNK - 1) != self.va & !(CHUNK - 1) {
            return None;
        }
        if crate::shadow::buffer_holding(va, 1) != self.buffer {
            return None;
        }
        let p = self.place;
        let (start, end) = (self.va - p.wrap_offset, self.va + p.left as u64);
        if va < start || va >= end {
            return None;
        }
        let at = va - start;
        Some(Place {
            handle: p.handle,
            offset: p.offset - p.wrap_offset + at,
            wrap_offset: at,
            gpu: p.gpu - p.wrap_offset + at,
            left: (end - va) as usize,
            id: p.id,
            wrap_id: p.wrap_id,
        })
    }
}

/// mac: `VICTORY_METAL_ROOT_KEEP=1` (off by default): a thread keeps the
/// places of the root views its lists asked for, between lists, and a list
/// being recorded that asks for one of them again takes no lock of the
/// wraps ([`translate_root_view`]). A list's own sixteen go with its
/// segment, so each new one asked again: 3,327 reads of [`WRAPS`] a frame,
/// of which 15 met a writer and slept, 189 us each (session 6, run w, 20
/// Dec 2026). What is kept counts while [`MOVE_EPOCH`], [`UNMAP_EPOCH`] and
/// the frame are what they were ([`root_stamp`]): the rule a list's own
/// cache and a submission's second resolution stand on. A submission and
/// the heaps' sync look up as before.
///
/// `=2`: the same, and of the title's buffers only those that came or went
/// let the kept places go (`crate::shadow::bounds_epoch`), not every copy
/// and window made (`=1`: `crate::shadow::lookup_epoch`).
fn root_keep() -> RootKeep {
    static ON: std::sync::OnceLock<RootKeep> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let set = root_keep_rule(std::env::var("VICTORY_METAL_ROOT_KEEP").ok().as_deref());
        if set != RootKeep::Off {
            tracing::info!(
                "VICTORY_METAL_ROOT_KEEP={}: a thread keeps the places of root views between its lists, until {} \
                 (with VICTORY_METAL_CORE_WAIT=1 the \"wraps lock reads by source\" line counts them)",
                if set == RootKeep::Bounds { 2 } else { 1 },
                if set == RootKeep::Bounds { "a title buffer comes or goes" } else { "anything of the title's buffers changes" },
            );
        }
        set
    })
}

/// What `VICTORY_METAL_ROOT_KEEP` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootKeep {
    Off,
    /// `=1`: kept until anything of the title's buffers changes.
    Lookups,
    /// `=2`: kept until a title buffer comes or goes.
    Bounds,
}

/// The setting for the switch's value: `2`, or on as any switch is (set,
/// and not `0`: `crate::switch`).
fn root_keep_rule(value: Option<&str>) -> RootKeep {
    match value.map(str::trim) {
        Some("2") => RootKeep::Bounds,
        None | Some("0") => RootKeep::Off,
        Some(_) => RootKeep::Lookups,
    }
}

/// What a kept place of a root view counts under: the epochs and the frame.
///
/// And the epoch of the title's buffers (`crate::shadow::lookup_epoch`): a
/// root view's span runs to the end of the title buffer holding its address
/// ([`root_view_place`]), and a buffer that comes or goes there steps
/// neither of ours. Kept past that, a place found under a shorter buffer
/// would leave a shader that reads the longer one with too few bytes.
fn root_stamp(keep: RootKeep) -> [u64; 4] {
    let buffers = if keep == RootKeep::Bounds { crate::shadow::bounds_epoch() } else { crate::shadow::lookup_epoch() };
    [MOVE_EPOCH.load(Ordering::Acquire), UNMAP_EPOCH.load(Ordering::Acquire), crate::frame::current(), buffers]
}

/// The title's buffers' two epochs at the line before (`lookup_epoch`,
/// `bounds_epoch`).
static BUFFERS_SAID: [AtomicU64; 2] = [const { AtomicU64::new(1) }; 2];

/// Sets of two in a thread's [`RootsKept`].
const ROOTS_KEPT_SETS: usize = 256;

/// A thread's kept places of root views, by address: [`ROOTS_KEPT_SETS`]
/// sets of two, the one found or kept later first. An entry counts while
/// its turn is the cache's, which moves on when the stamp asked with is
/// another ([`root_stamp`]).
struct RootsKept {
    stamp: [u64; 4],
    turn: u64,
    sets: Box<[[(u64, u64, Option<Place>); 2]]>,
    /// mac (`VICTORY_ARGS_LEAN=3`): the wraps places were found in, of this
    /// turn (`.0`), the one kept last at `ranges_next - 1`.
    ranges: [(u64, Option<KeptRange>); 16],
    ranges_next: usize,
}

impl RootsKept {
    fn new() -> Self {
        Self { stamp: [0; 4], turn: 0, sets: Vec::new().into_boxed_slice(), ranges: [(0, None); 16], ranges_next: 0 }
    }

    fn set(va: u64) -> usize {
        ((va >> 4) ^ (va >> 16)) as usize & (ROOTS_KEPT_SETS - 1)
    }

    /// The place kept for `va` under `stamp`, and whether what was kept
    /// under another stamp went just now.
    fn find(&mut self, va: u64, stamp: [u64; 4]) -> (Option<Place>, bool) {
        if self.sets.is_empty() {
            self.sets = vec![[(0, 0, None); 2]; ROOTS_KEPT_SETS].into_boxed_slice();
        }
        if self.turn == 0 || self.stamp != stamp {
            let emptied = self.turn != 0;
            self.stamp = stamp;
            self.turn += 1;
            return (None, emptied);
        }
        let turn = self.turn;
        let set = &mut self.sets[Self::set(va)];
        if set[0].0 == turn && set[0].1 == va {
            return (set[0].2, false);
        }
        if set[1].0 == turn && set[1].1 == va {
            set.swap(0, 1);
            return (set[0].2, false);
        }
        (None, false)
    }

    /// The kept range of this turn whose wrap holds `va` (after [`RootsKept::find`], which moves the turn on).
    #[cfg(test)]
    fn in_range(&self, va: u64) -> Option<KeptRange> {
        let turn = self.turn;
        self.ranges.iter().find_map(|&(t, r)| r.filter(|r| t == turn && turn != 0 && r.first <= va && va < r.first_end))
    }

    /// The place of `va` from a kept range of this turn: each range whose wrap holds `va` is tried (a wrap
    /// may be kept under two title buffers).
    fn place_in_range(&self, va: u64) -> Option<Place> {
        let turn = self.turn;
        self.ranges.iter().filter(|&&(t, _)| t == turn && turn != 0).find_map(|&(_, r)| r?.place_for(va))
    }

    /// Keeps a place's range, found by a lookup begun under `stamp` (nothing
    /// if the cache has gone on to another since, or the wrap is kept).
    fn keep_range(&mut self, stamp: [u64; 4], range: KeptRange) {
        if self.turn == 0 || self.stamp != stamp {
            return;
        }
        let turn = self.turn;
        if self.ranges.iter().any(|&(t, r)| t == turn && r.is_some_and(|r| r.first == range.first && r.buffer == range.buffer)) {
            return;
        }
        let at = self.ranges_next % self.ranges.len();
        self.ranges[at] = (turn, Some(range));
        self.ranges_next = at + 1;
    }

    /// Keeps `place`, found for `va` by a lookup begun under `stamp`
    /// (nothing if the cache has gone on to another since).
    fn keep(&mut self, va: u64, stamp: [u64; 4], place: Place) {
        if self.turn == 0 || self.stamp != stamp || self.sets.is_empty() {
            return;
        }
        let turn = self.turn;
        let set = &mut self.sets[Self::set(va)];
        if !(set[0].0 == turn && set[0].1 == va) {
            set[1] = set[0];
        }
        set[0] = (turn, va, Some(place));
    }
}

thread_local! {
    /// `VICTORY_METAL_ROOT_KEEP=1`: this thread's kept places of root views.
    static ROOTS_KEPT: std::cell::RefCell<RootsKept> = std::cell::RefCell::new(RootsKept::new());
}

/// The counts of [`ROOTS_KEPT_SAID`].
mod kept_said {
    /// Found kept, the lock not taken.
    pub(super) const FOUND: usize = 0;
    /// Not kept: looked up.
    pub(super) const ASKED: usize = 1;
    /// Found kept, and the epochs moved before it was pinned: looked up.
    pub(super) const LATE: usize = 2;
    /// Times a thread's kept places went, the stamp another.
    pub(super) const EMPTIED: usize = 3;
    /// `VICTORY_ARGS_LEAN=3`: worked out from a place kept for the same wrap, the lock not taken.
    pub(super) const RANGE_FOUND: usize = 4;
    /// `VICTORY_ARGS_LEAN=check`: worked out so and the whole lookup gave the same place; another object
    /// over the same memory (a span made since: its own handle and GPU address, the same bytes); the
    /// same object and another place, or no place (an error).
    pub(super) const RANGE_SAME: usize = 5;
    pub(super) const RANGE_OTHER: usize = 6;
    pub(super) const RANGE_WRONG: usize = 7;
    /// `=check`: the same place but for the pair's id (a span's, given since).
    pub(super) const RANGE_ID: usize = 8;
    /// `=check`: another place, and the stamp another after the lookup: the object went while it was compared.
    pub(super) const RANGE_MOVED: usize = 9;
    pub(super) const COUNT: usize = 10;
}

/// With `VICTORY_METAL_ROOT_KEEP=1` and `VICTORY_METAL_CORE_WAIT=1`: the
/// kept places' counts ([`kept_said`]), all threads, since the line before.
static ROOTS_KEPT_SAID: [AtomicU64; kept_said::COUNT] = [const { AtomicU64::new(0) }; kept_said::COUNT];

/// The place of root view `va` by the whole lookup, and with it what it was
/// found for (the wrap holding `va` and the title buffer whose limits were
/// taken), for `VICTORY_ARGS_LEAN=3`'s ranges.
#[allow(clippy::type_complexity)]
fn root_view_place(va: u64) -> Option<(Place, Option<(u64, u64, Option<(u64, u64)>)>)> {
    const CHUNK: u64 = 16 << 20;
    const MAX_BUF: u64 = 32 << 20;
    let buf = crate::shadow::buffer_holding(va, 1);
    let (lo_limit, hi_limit) = match buf {
        Some((start, len)) if len <= MAX_BUF => (start as usize, start.saturating_add(len) as usize),
        Some((start, len)) => {
            let end = start.saturating_add(len);
            let lo = (va & !(CHUNK - 1)).max(start);
            let hi = lo.saturating_add(2 * CHUNK).min(end);
            (lo as usize, hi as usize)
        }
        None => {
            let lo = va & !(CHUNK - 1);
            (lo as usize, lo.saturating_add(2 * CHUNK) as usize)
        }
    };
    let va_u = va as usize;
    // mac (`VICTORY_PAGER_ARENA`; from WinMac ab1d7f8, its `translate_root_view`): in the pager's arena the
    // window ends with the step `va` lies in, where no hand-out runs from one step into the next: each step
    // is a buffer of its own, and a window over two is a third buffer of 64 MiB over both. (Two loads and
    // the window as it came where there is no arena.)
    let (lo_limit, hi_limit) = crate::pager::within_step(va_u, lo_limit, hi_limit);
    let map = wraps_read_counted(true);
    step_place::looked_up(va, true);
    let Some(Held { start: first, len: first_len, .. }) = map.holding(va_u, false) else {
        MISSES.fetch_add(1, Ordering::Relaxed);
        super::streaming::tick(super::streaming::C::WrapMiss);
        note_miss();
        return None;
    };
    let first_end = first + first_len;
    // Fast path: this single wrap already reaches `hi_limit`, or no adjacent
    // wrap follows it. Use its existing wrap + page-table pair directly.
    let found = if first_end >= hi_limit || map.starts(first_end).is_none() {
        find(&map, va_u)
    } else {
        // Fast path for multi-wrap root views: if an existing span with a pair
        // id already covers `va` and reaches `hi_limit` (or ends at a gap),
        // use it directly without walking hundreds of 64 KiB wraps.
        let fast_span = {
            let spans = SPANS.read().unwrap_or_else(|e| e.into_inner());
            let max_len = SPAN_MAX.load(Ordering::Relaxed) as usize;
            let lowest = va_u.saturating_sub(max_len);
            spans
                .range((lowest, 0)..=(va_u, usize::MAX))
                .rev()
                .find(|&(&(s, l), w)| {
                    s + l > va_u && w.id.is_some() && (s + l >= hi_limit || map.starts(s + l).is_none())
                })
                .map(|(&(s, _), w)| {
                    w.used();
                    let offset = va_u - s;
                    Place {
                        handle: w.handle,
                        offset: (w.base_offset + offset) as u64,
                        wrap_offset: offset as u64,
                        gpu: w.gpu + offset as u64,
                        left: w.len - offset,
                        id: w.id,
                        wrap_id: w.wrap_id,
                    }
                })
        };
        if let Some(p) = fast_span {
            Some(p)
        } else {
            // Walk forward over contiguous mapped wraps up to `hi_limit`, stopping
            // cleanly at the first unmapped gap rather than failing.
            let mut run_end = first_end;
            while run_end < hi_limit {
                let Some(next_len) = map.starts(run_end) else { break };
                run_end += next_len;
            }
            let building = wraps_counting();
            let made = span_for_root_view(&map, va_u, first, run_end, lo_limit);
            wraps_waited(WrapsWait::SpanUnderRead, building);
            made.or_else(|| find(&map, va_u))
        }
    };
    if let Some(p) = found {
        collect(p.handle);
        step_place::learn(&map, va, true);
    }
    found.map(|p| (p, Some((first as u64, first_end as u64, buf))))
}

/// Finds or builds a span covering `[va, run_end)` with an allocated heap pair
/// id, extending backward to contiguous wraps down to `lo_limit` so all root
/// views in the same chunk share one span. Under `WRAPS`' read lock (`map`).
fn span_for_root_view(map: &BTreeMap<usize, Wrap>, va: usize, first: usize, run_end: usize, lo_limit: usize) -> Option<Place> {
    let place_of = |start: usize, w: &Wrap| {
        w.used();
        let offset = va - start;
        Place {
            handle: w.handle,
            offset: (w.base_offset + offset) as u64,
            wrap_offset: offset as u64,
            gpu: w.gpu + offset as u64,
            left: w.len - offset,
            id: w.id,
            wrap_id: w.wrap_id,
        }
    };
    let find_key = |spans: &BTreeMap<(usize, usize), Wrap>, end: usize| -> Option<(usize, usize)> {
        let max_len = SPAN_MAX.load(Ordering::Relaxed) as usize;
        if end.saturating_sub(va) > max_len {
            return None;
        }
        let lowest = end.saturating_sub(max_len);
        spans.range((lowest, 0)..=(va, usize::MAX)).rev().find(|&(&(s, l), _)| s + l >= end).map(|(&k, _)| k)
    };
    // Read fast path: existing span already covers `[va, run_end)`.
    let need_pair_upgrade = {
        let spans = SPANS.read().unwrap_or_else(|e| e.into_inner());
        if let Some(key) = find_key(&spans, run_end) {
            let w = &spans[&key];
            if w.id.is_some() {
                return Some(place_of(key.0, w));
            }
            true
        } else {
            false
        }
    };
    if need_pair_upgrade {
        let mut spans = SPANS.write().unwrap_or_else(|e| e.into_inner());
        if let Some(key) = find_key(&spans, run_end) {
            let w = spans.get_mut(&key).unwrap();
            if w.id.is_none() {
                w.id = super::pages::add_pair(w.gpu, w.len as u64);
            }
            return Some(place_of(key.0, w));
        }
    }
    // Extend backward to contiguous wraps down to `lo_limit` so nearby meshes
    // share one span.
    let mut run_start = first;
    while run_start > lo_limit {
        let Some((&prev_start, prev)) = map.range(..run_start).next_back() else { break };
        if prev_start + prev.len != run_start || prev_start < lo_limit {
            break;
        }
        run_start = prev_start;
    }
    let first_wrap = map.get(&run_start)?;
    first_wrap.used();
    let (first_handle, first_base, first_gpu) = (first_wrap.handle, first_wrap.base_offset, first_wrap.gpu);
    let first_lazy = first_wrap.lazy.clone();
    let mut same_section = true;
    let mut next_base = first_base + first_wrap.len;
    let mut cur = run_start + first_wrap.len;
    while cur < run_end {
        let Some(next) = map.get(&cur) else { break };
        next.used();
        if next.handle != first_handle || next.base_offset != next_base {
            same_section = false;
        }
        next_base = next.base_offset + next.len;
        cur += next.len;
    }
    let run_len = cur - run_start;
    if cur <= va {
        return None;
    }
    let (mut wrap, new_handle) = if same_section {
        (
            Wrap {
                len: run_len,
                handle: first_handle,
                base_offset: first_base,
                gpu: first_gpu,
                id: None,
                wrap_id: next_wrap_id(),
                owned: false,
                touched: AtomicBool::new(true),
                // (Slices of one buffer: the section's, if it still waits.)
                lazy: first_lazy,
            },
            None,
        )
    } else {
        let m = super::metal()?;
        // mac (`VICTORY_PAGER_ARENA`; from WinMac ab1d7f8): a buffer over steps of the pager's arena, said (the
        // first of them; two loads where there is no arena).
        crate::pager::span_made(va, cur - va, run_start, run_len);
        let made = wrap_writable(m, run_start, run_len)?;
        (
            Wrap {
                len: run_len,
                handle: made.handle,
                base_offset: 0,
                gpu: made.gpu,
                id: None,
                wrap_id: next_wrap_id(),
                owned: true,
                touched: AtomicBool::new(true),
                lazy: None,
            },
            Some((m, made.handle)),
        )
    };
    let existing = {
        let mut spans = SPANS.write().unwrap_or_else(|e| e.into_inner());
        if let Some(key) = find_key(&spans, cur) {
            let w = spans.get_mut(&key).unwrap();
            if w.id.is_none() {
                w.id = super::pages::add_pair(w.gpu, w.len as u64);
            }
            Some(place_of(key.0, w))
        } else if let Some(w) = spans.get_mut(&(run_start, run_len)) {
            if w.id.is_none() {
                w.id = super::pages::add_pair(w.gpu, w.len as u64);
            }
            Some(place_of(run_start, w))
        } else {
            wrap.id = super::pages::add_pair(wrap.gpu, run_len as u64);
            SPAN_MAX.fetch_max(run_len as u64, Ordering::Relaxed);
            let p = place_of(run_start, &wrap);
            spans.insert((run_start, run_len), wrap);
            return Some(p);
        }
    };
    if let Some((m, handle)) = new_handle {
        m.release(handle);
    }
    existing
}

/// Spans: one wrap over a run of adjacent wraps, made for ranges that cross
/// wraps (the title's GPU heaps are physical pages the runtime maps one
/// 64 KiB view at a time, each its own wrap, so a buffer there spans many;
/// Metal takes one wrap over adjacent mapped views). Keyed by `(start, len)`
/// so a longer span from the same start never orphans a shorter one;
/// released with the first of their wraps that goes. Changed under `WRAPS`'
/// lock.
static SPANS: RwLock<BTreeMap<(usize, usize), Wrap>> = RwLock::new(BTreeMap::new());
/// The longest span made: one starting further below an address cannot hold it.
static SPAN_MAX: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Default)]
struct CachedWrap {
    start: u64,
    end: u64,
    base_offset: u64,
    base_gpu: u64,
    handle: Handle,
    id: Option<u32>,
    wrap_id: u64,
}

impl CachedWrap {
    /// The place of `[va, end_need)` if this wrap holds all of it.
    #[inline]
    fn place(&self, va: u64, end_need: u64) -> Option<Place> {
        (self.end != 0 && va >= self.start && end_need <= self.end).then(|| {
            let d = va - self.start;
            Place {
                handle: self.handle,
                offset: self.base_offset + d,
                wrap_offset: d,
                gpu: self.base_gpu + d,
                left: (self.end - va) as usize,
                id: self.id,
                wrap_id: self.wrap_id,
            }
        })
    }
}

/// mac (from macbox-gdk f69e6ff; `VICTORY_METAL_WRAP_CACHE=1`, off by
/// default, `super::streaming`): sets of a thread's kept cache, by the 64 KiB
/// page of the address looked up, two wraps each.
const WRAP_CACHE_SETS: usize = 256;

/// A wrap of the kept cache and the generation it was found in.
#[derive(Clone, Copy, Default)]
struct KeptWrap {
    stamp: u64,
    wrap: CachedWrap,
}

/// A thread's kept cache: the wrap found last and [`WRAP_CACHE_SETS`] sets
/// of two, the one found later first. An entry counts while its stamp is the
/// cache's, which changes when a wrap or span went since the cache was last
/// entered ([`UNMAP_EPOCH`]) or the frame is another: wraps only come
/// meanwhile, and one that comes changes no place in another.
struct KeptWraps {
    stamp: u64,
    epoch: u64,
    frame: u64,
    last: KeptWrap,
    sets: Box<[[KeptWrap; 2]]>,
    /// `VICTORY_METAL_WRAP_CACHE=ring`: the count of released wraps at the last entering.
    seen: u64,
    /// `ring_check`'s counting cache "not emptied at a new frame": a new frame lets nothing go.
    keep_frames: bool,
}

/// mac: `VICTORY_METAL_WRAP_CACHE=ring` and `=ring_check` (off by default;
/// an audit of the hot path of 21 December and its specification): a
/// thread's kept cache of wraps lets go only the wraps that went, not all it
/// holds whenever any wrap or span goes (52 to 58 a frame: 76 % of 69,600
/// lookups a frame were answered from the cache, the rest under the wraps'
/// lock). The wraps released are remembered by number in a ring of 256
/// (`crate::descriptor::metal`'s, written at every release under the
/// exclusive `BUILDING`, before `UNMAP_EPOCH` steps); entering the cache
/// (under `BUILDING` held shared) reads the ring's count: the same, nothing;
/// else the entries of the wraps released since are put out, or all of
/// them if the ring no longer holds every one. The epoch is not asked: a
/// release may then step it and write the ring at different times. A new
/// frame empties the cache as before. (Not run yet beside
/// `VICTORY_MIRROR_VIEW_NOLOCK=1`, where a view enters while a guard of the
/// cache is live: check that pair apart before using it.) `ring_check`: the cache works as
/// without the switch, and a second one beside it by the ring; where the
/// second holds what the first does not, its place is compared with the
/// lookup's, which is given. A "wrap cache by the ring" line after the
/// frame summary counts both.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WrapRing {
    Off,
    Check,
    On,
}

fn wrap_ring_of(value: Option<&str>) -> WrapRing {
    match value.map(str::trim) {
        Some("ring") => WrapRing::On,
        Some("ring_check") => WrapRing::Check,
        _ => WrapRing::Off,
    }
}

fn wrap_ring() -> WrapRing {
    static MODE: std::sync::OnceLock<WrapRing> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = wrap_ring_of(std::env::var("VICTORY_METAL_WRAP_CACHE").ok().as_deref());
        if mode != WrapRing::Off {
            tracing::info!(
                ?mode,
                "VICTORY_METAL_WRAP_CACHE=ring: a thread's kept cache of wraps lets go the wraps that went, by the ring of released wraps \
                 (ring_check: beside the cache as it is, compared with the lookup); the \"wrap cache by the ring\" line counts it"
            );
        }
        mode
    })
}

/// The counts of the ring's line ([`WRAP_RING_SAID`]).
mod ring_said {
    /// Enterings that emptied the cache: the frame was another; the ring did not hold all released since.
    pub(super) const NEW_FRAME: usize = 0;
    pub(super) const NOT_HELD: usize = 1;
    /// Entries put out by their wrap's number.
    pub(super) const PUT_OUT: usize = 2;
    /// `ring_check`: lookups the second cache would have answered and the first did not; of them, another place than the lookup's.
    pub(super) const WOULD: usize = 3;
    pub(super) const WRONG: usize = 4;
    /// Wraps replaced with no release (`WrapsTable::insert`).
    pub(super) const REPLACED: usize = 5;
    /// `ring_check`, counts only: of the cache's misses, those a ring's cache not emptied at a new frame would
    /// have answered, and those one of 4096 sets (emptied at a new frame) would have.
    pub(super) const WOULD_KEEP_FRAMES: usize = 6;
    pub(super) const WOULD_WIDE: usize = 7;
    /// And those one of 4096 sets not emptied at a new frame would have.
    pub(super) const WOULD_BOTH: usize = 8;
    /// The counting caches' counts, in the order `WrapCache::counting` holds them.
    pub(super) const WOULD_COUNTING: [usize; 3] = [WOULD_KEEP_FRAMES, WOULD_WIDE, WOULD_BOTH];
    /// `ring_check`, counts only: the answers of the counting cache not emptied at a new frame (256 sets)
    /// against the lookup's (`kept_frames_against`): the same place; the same but for the pair's id; the
    /// same but for the bytes to the object's end (the pair's id the same or not); another place, or the
    /// lookup found none.
    pub(super) const KEPT_SAME: usize = 9;
    pub(super) const KEPT_ID: usize = 10;
    pub(super) const KEPT_LEFT: usize = 11;
    pub(super) const KEPT_OTHER: usize = 12;
    pub(super) const COUNT: usize = 13;
}

/// `VICTORY_METAL_WRAP_CACHE=ring_check`, counts only: how the place `would`, which the counting cache not
/// emptied at a new frame would have given, stands against the lookup's `found` (one of [`ring_said`]'s
/// `KEPT_*`). What the new frame's emptying may cover with no step of an epoch and no word in the ring: a
/// span given its pair's id later (the id differs), a neighbour come since that lengthens the run (the
/// bytes to the end differ).
fn kept_frames_against(would: Place, found: Option<Place>) -> usize {
    match found {
        Some(f) if f == would => ring_said::KEPT_SAME,
        Some(f) if (Place { id: would.id, ..f }) == would => ring_said::KEPT_ID,
        Some(f) if (Place { id: would.id, left: would.left, ..f }) == would => ring_said::KEPT_LEFT,
        _ => ring_said::KEPT_OTHER,
    }
}

static WRAP_RING_SAID: [AtomicU64; ring_said::COUNT] = [const { AtomicU64::new(0) }; ring_said::COUNT];

thread_local! {
    /// The thread's counts for the ring's line, poured out when its guard ends.
    static WRAP_RING_OWN: std::cell::Cell<[u64; ring_said::COUNT]> = const { std::cell::Cell::new([0; ring_said::COUNT]) };
}

fn ring_count(what: usize, n: u64) {
    WRAP_RING_OWN.with(|c| {
        let mut own = c.get();
        own[what] += n;
        c.set(own);
    });
}

fn ring_pour() {
    let own = WRAP_RING_OWN.with(|c| c.replace([0; ring_said::COUNT]));
    for (shared, n) in WRAP_RING_SAID.iter().zip(own) {
        if n != 0 {
            shared.fetch_add(n, Ordering::Relaxed);
        }
    }
}

/// The line after the frame summary, `None` without the switch.
pub(crate) fn wrap_ring_line(frames: f64) -> Option<String> {
    let mode = wrap_ring();
    (mode != WrapRing::Off).then(|| {
        let c: [u64; ring_said::COUNT] = std::array::from_fn(|i| WRAP_RING_SAID[i].swap(0, Ordering::Relaxed));
        wrap_ring_words(mode, frames.max(1.0), c)
    })
}

fn wrap_ring_words(mode: WrapRing, frames: f64, c: [u64; ring_said::COUNT]) -> String {
    let a = |n: u64| n as f64 / frames;
    let check = if mode == WrapRing::Check {
        format!(
            "; lookups the ring's cache would have answered and the cache did not {:.0} a frame, of them another place than the lookup's {} in all; \
             of the cache's misses a ring's cache not emptied at a new frame would have answered {:.0} a frame, one of 4096 sets {:.0} a frame, \
             one of 4096 sets not emptied at a new frame {:.0} a frame (counts only: none gives a place); the first of them against the lookup: \
             the same place {:.0} a frame, the same but for a pair's id {} in all, the same but for the bytes to the object's end {} in all, \
             another place or none {} in all",
            a(c[ring_said::WOULD]),
            c[ring_said::WRONG],
            a(c[ring_said::WOULD_KEEP_FRAMES]),
            a(c[ring_said::WOULD_WIDE]),
            a(c[ring_said::WOULD_BOTH]),
            a(c[ring_said::KEPT_SAME]),
            c[ring_said::KEPT_ID],
            c[ring_said::KEPT_LEFT],
            c[ring_said::KEPT_OTHER],
        )
    } else {
        String::new()
    };
    format!(
        "wrap cache by the ring (VICTORY_METAL_WRAP_CACHE={}): emptied {:.1} times a frame for a new frame and {:.2} for more released than the ring holds, \
         entries put out by their wrap's number {:.1} a frame{check}; wraps replaced with no release {} in all",
        if mode == WrapRing::Check { "ring_check" } else { "ring" },
        a(c[ring_said::NEW_FRAME]),
        a(c[ring_said::NOT_HELD]),
        a(c[ring_said::PUT_OUT]),
        c[ring_said::REPLACED],
    )
}

impl KeptWraps {
    fn new() -> Self {
        Self {
            stamp: 0,
            epoch: 0,
            frame: u64::MAX,
            last: KeptWrap::default(),
            sets: vec![[KeptWrap::default(); 2]; WRAP_CACHE_SETS].into_boxed_slice(),
            seen: 0,
            keep_frames: false,
        }
    }

    /// `ring_check`'s counting caches: of `sets` sets (a power of two), emptied at a new frame or not.
    fn counting(sets: usize, keep_frames: bool) -> Self {
        Self { sets: vec![[KeptWrap::default(); 2]; sets].into_boxed_slice(), keep_frames, ..Self::new() }
    }

    /// `VICTORY_METAL_WRAP_CACHE=ring`: before a thread's lookups, under `BUILDING` held shared. `now` is
    /// the count of released wraps, `gone_since` the wraps released since a count (none if the ring no
    /// longer holds them all). What it did: emptied for a new frame, emptied for the ring, how many
    /// entries it put out.
    fn enter_ring(&mut self, frame: u64, now: u64, gone_since: impl FnOnce(u64, u64) -> Option<Vec<u64>>) -> (bool, bool, u64) {
        if self.stamp == 0 || (self.frame != frame && !self.keep_frames) {
            self.frame = frame;
            self.stamp += 1;
            self.seen = now;
            return (true, false, 0);
        }
        if now == self.seen {
            return (false, false, 0);
        }
        let Some(gone) = gone_since(self.seen, now) else {
            self.stamp += 1;
            self.seen = now;
            return (false, true, 0);
        };
        // (`now` was read before the ring: a wrap released since is met at the next entering.)
        self.seen = now;
        let stamp = self.stamp;
        let mut put_out = 0;
        let mut out = |e: &mut KeptWrap| {
            if e.stamp == stamp && e.wrap.end != 0 && gone.contains(&e.wrap.wrap_id) {
                e.wrap.end = 0;
                put_out += 1;
            }
        };
        out(&mut self.last);
        for set in self.sets.iter_mut() {
            out(&mut set[0]);
            out(&mut set[1]);
        }
        (false, false, put_out)
    }

    /// [`KeptWraps::enter_ring`] by the ring of released wraps, counted for the line.
    fn enter_by_ring(&mut self, frame: u64) {
        let now = crate::descriptor::metal::wraps_released();
        let (new_frame, not_held, put_out) = self.enter_ring(frame, now, crate::descriptor::metal::wraps_gone_since);
        if new_frame {
            ring_count(ring_said::NEW_FRAME, 1);
        }
        if not_held {
            ring_count(ring_said::NOT_HELD, 1);
        }
        if put_out != 0 {
            ring_count(ring_said::PUT_OUT, put_out);
        }
    }

    /// Before a thread's lookups: what it holds counts on if no wrap went
    /// and the frame is the same.
    fn enter(&mut self, epoch: u64, frame: u64) {
        if self.stamp == 0 || self.epoch != epoch || self.frame != frame {
            (self.epoch, self.frame) = (epoch, frame);
            self.stamp += 1;
        }
    }

    fn find(&mut self, va: u64, end_need: u64) -> Option<Place> {
        let stamp = self.stamp;
        let of = |e: &KeptWrap| if e.stamp == stamp { e.wrap.place(va, end_need) } else { None };
        if let Some(p) = of(&self.last) {
            return Some(p);
        }
        let mask = self.sets.len() - 1;
        let set = &mut self.sets[(va >> 16) as usize & mask];
        if let Some(p) = of(&set[0]) {
            self.last = set[0];
            return Some(p);
        }
        if let Some(p) = of(&set[1]) {
            set.swap(0, 1);
            self.last = set[0];
            return Some(p);
        }
        None
    }

    /// Keeps `wrap`, found for address `va`.
    fn keep(&mut self, va: u64, wrap: CachedWrap) {
        let entry = KeptWrap { stamp: self.stamp, wrap };
        let mask = self.sets.len() - 1;
        let set = &mut self.sets[(va >> 16) as usize & mask];
        if !(set[0].stamp == entry.stamp && set[0].wrap.start == wrap.start) {
            set[1] = set[0];
        }
        set[0] = entry;
        self.last = entry;
    }
}

struct WrapCache {
    active: u32,
    next: usize,
    entries: [CachedWrap; 8],
    /// `VICTORY_METAL_WRAP_CACHE=1`: the kept cache, in place of `entries`.
    kept: Option<Box<KeptWraps>>,
    /// `VICTORY_METAL_WRAP_CACHE=ring_check`: a second kept cache, by the ring, asked only to compare.
    ring: Option<Box<KeptWraps>>,
    /// `ring_check`, counts only: a ring's cache not emptied at a new frame, one of 4096 sets, and one of 4096
    /// sets not emptied at a new frame; how many of the cache's misses each would have answered says what the
    /// misses are of. The first's answers are also compared with the lookup's (`kept_frames_against`).
    counting: Option<Box<[KeptWraps; 3]>>,
}

impl WrapCache {
    const fn new() -> Self {
        Self {
            active: 0,
            next: 0,
            entries: [CachedWrap {
                start: 0,
                end: 0,
                base_offset: 0,
                base_gpu: 0,
                handle: 0,
                id: None,
                wrap_id: 0,
            }; 8],
            kept: None,
            ring: None,
            counting: None,
        }
    }
}

thread_local! {
    static WRAP_CACHE: std::cell::RefCell<WrapCache> = const { std::cell::RefCell::new(WrapCache::new()) };
}

/// Scoped guard activating the thread-local 8-entry wrap translation cache.
/// Caller MUST hold `BUILDING.read()` for the entire lifetime of this guard
/// (drop this guard before dropping `BUILDING.read()`).
pub(crate) struct WrapCacheGuard {
    /// mac (log only): the reads of `WRAPS` under it are the heaps' sync's.
    _from: ReadsFrom,
}

impl WrapCacheGuard {
    pub(crate) fn enter() -> Self {
        // mac (`VICTORY_METAL_WRAP_CACHE=1`): the kept cache in place of the
        // eight entries. The caller holds `BUILDING`'s read lock, so no wrap
        // goes between this look at `UNMAP_EPOCH` and the guard's end.
        let kept = super::streaming::on(super::streaming::Switch::WrapCache);
        WRAP_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            if c.active == 0 {
                if kept {
                    let (epoch, frame) = (UNMAP_EPOCH.load(Ordering::Acquire), crate::frame::current());
                    // mac (`VICTORY_METAL_WRAP_CACHE=ring`): by the ring of released wraps, not the epoch;
                    // `ring_check`: as ever, and a second cache by the ring beside it.
                    let ring = wrap_ring();
                    let cache = c.kept.get_or_insert_with(|| Box::new(KeptWraps::new()));
                    if ring == WrapRing::On {
                        cache.enter_by_ring(frame);
                    } else {
                        cache.enter(epoch, frame);
                    }
                    if ring == WrapRing::Check {
                        c.ring.get_or_insert_with(|| Box::new(KeptWraps::new())).enter_by_ring(frame);
                        let now = crate::descriptor::metal::wraps_released();
                        let counting = c.counting.get_or_insert_with(|| {
                            Box::new([KeptWraps::counting(WRAP_CACHE_SETS, true), KeptWraps::counting(4096, false), KeptWraps::counting(4096, true)])
                        });
                        for cache in counting.iter_mut() {
                            let _ = cache.enter_ring(frame, now, crate::descriptor::metal::wraps_gone_since);
                        }
                    }
                } else {
                    c.kept = None;
                    c.next = 0;
                    for e in &mut c.entries {
                        e.end = 0;
                    }
                }
            }
            c.active += 1;
        });
        Self { _from: ReadsFrom::of(reads_from::HEAPS) }
    }
}

impl Drop for WrapCacheGuard {
    fn drop(&mut self) {
        let ended = WRAP_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            c.active = c.active.saturating_sub(1);
            if c.active == 0 {
                for e in &mut c.entries {
                    e.end = 0;
                }
            }
            c.active == 0
        });
        if ended {
            // mac: this thread's lookups, for the frame line (`super::streaming`).
            super::streaming::flush();
            // mac (`VICTORY_METAL_WRAP_CACHE=ring`): and its counts for the ring's line.
            if wrap_ring() != WrapRing::Off {
                ring_pour();
            }
        }
    }
}

/// The place of `va`, if it is in a wrap; `len` bytes from it lie in one
/// wrap, or in a span made over the run of adjacent wraps holding them
/// (else counted in [`crossings`], and the place in the first wrap given).
/// When called inside [`collecting`], pins the returned wrap while holding
/// `WRAPS`' read lock so a concurrent `unwrap` cannot bury it first.
pub(crate) fn translate(va: u64, len: u64) -> Option<Place> {
    translate_checked(va, len).map(|(p, _)| p)
}

/// Like [`translate`], also reporting whether the returned `Place` is a single
/// contiguous wrap (safe to range-cache for smaller sub-ranges while
/// `move_epoch` is unchanged) rather than a multi-wrap span.
pub(crate) fn translate_checked(va: u64, len: u64) -> Option<(Place, bool)> {
    let found = checked_place(va, len);
    // mac (`VICTORY_METAL_LAZY_WRAPS`): as in [`translate_root_view`].
    lazy_sections::settle();
    found
}

/// mac (`VICTORY_LIGHT_SETS`, log only): the GPU address of `va` and the
/// bytes of its wrap from there, if a wrap holds it; nothing pinned, cached,
/// counted or made resident (a review's note).
pub(crate) fn peek(va: u64) -> Option<(u64, u64)> {
    let map = wraps_read_counted(false);
    find(&map, va as usize).map(|p| (p.gpu, p.left as u64))
}

/// [`translate_checked`]'s place: by the arena's step where the thread keeps
/// it (`VICTORY_METAL_STEP_PLACE`, one load without it), else looked up.
fn checked_place(va: u64, len: u64) -> Option<(Place, bool)> {
    match step_place::ask(va, len, false) {
        step_place::Said::Nothing => looked_place(va, len),
        step_place::Said::Place(p) => Some((p, true)),
        step_place::Said::Compare(would) => {
            let found = looked_place(va, len);
            would.against(found.map(|(p, _)| p));
            found
        }
    }
}

/// [`checked_place`] by the thread's cache of wraps, else under the wraps' lock.
fn looked_place(va: u64, len: u64) -> Option<(Place, bool)> {
    if va == 0 {
        MISSES.fetch_add(1, Ordering::Relaxed);
        note_miss();
        return None;
    }
    if let Some(hit) = WRAP_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.active == 0 {
            return None;
        }
        let end_need = va.checked_add(len.max(1))?;
        if let Some(kept) = c.kept.as_mut() {
            return kept.find(va, end_need);
        }
        c.entries.iter().find_map(|e| e.place(va, end_need))
    }) {
        super::streaming::tick(super::streaming::C::WrapCached);
        collect(hit.handle);
        return Some((hit, true));
    }
    // mac (`VICTORY_METAL_WRAP_CACHE=ring_check`): what the ring's cache would have answered, to compare below.
    // (And what the counting cache not emptied at a new frame would have: compared below too, counts only.)
    let (would, would_kept) = WRAP_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.active == 0 {
            return (None, None);
        }
        let Some(end_need) = va.checked_add(len.max(1)) else {
            return (None, None);
        };
        // (The three counting caches: counts only.)
        let mut would_kept = None;
        if let Some(counting) = c.counting.as_mut() {
            for (i, (cache, what)) in counting.iter_mut().zip(ring_said::WOULD_COUNTING).enumerate() {
                let answer = cache.find(va, end_need);
                if answer.is_some() {
                    ring_count(what, 1);
                }
                if i == 0 {
                    would_kept = answer;
                }
            }
        }
        (c.ring.as_mut().and_then(|ring| ring.find(va, end_need)), would_kept)
    });
    let map = wraps_read_counted(false);
    step_place::looked_up(va, false);
    let place = find(&map, va as usize);
    if place.is_some() {
        step_place::learn(&map, va, false);
    }
    let mut is_single = true;
    let found = match place {
        Some(p) if (p.left as u64) < len => match {
            let building = wraps_counting();
            let made = span(&map, va as usize, len as usize);
            wraps_waited(WrapsWait::SpanUnderRead, building);
            made
        } {
            Some(span) => {
                is_single = false;
                Some(span)
            }
            None => {
                CROSSINGS.fetch_add(1, Ordering::Relaxed);
                note_miss();
                place
            }
        },
        None => {
            MISSES.fetch_add(1, Ordering::Relaxed);
            super::streaming::tick(super::streaming::C::WrapMiss);
            note_miss();
            None
        }
        other => other,
    };
    if let Some(would) = would {
        ring_count(ring_said::WOULD, 1);
        // The lookup's place is the answer; the ring's must be it (no place found: the wrap went, and
        // the ring's cache still held it).
        if found != Some(would) {
            ring_count(ring_said::WRONG, 1);
            static SAID: AtomicU64 = AtomicU64::new(0);
            if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::warn!(va = format_args!("{va:#x}"), len, by_the_ring = ?would, looked_up = ?found, "VICTORY_METAL_WRAP_CACHE=ring_check: the ring's cache holds another place than the lookup's");
            }
            #[cfg(test)]
            panic!("VICTORY_METAL_WRAP_CACHE=ring_check: by the ring {would:?}, looked up {found:?} for {va:#x}");
        }
    }
    // (`ring_check`, counts only: the cache not emptied at a new frame against the lookup, by what differs.)
    if let Some(would_kept) = would_kept {
        ring_count(kept_frames_against(would_kept, found), 1);
    }
    if let Some(p) = found {
        collect(p.handle);
        if is_single && (p.left as u64) >= len && p.wrap_offset <= va && p.wrap_offset <= p.offset && p.wrap_offset <= p.gpu {
            WRAP_CACHE.with(|c| {
                let mut c = c.borrow_mut();
                if c.active > 0 {
                    let start = va - p.wrap_offset;
                    let end = va.saturating_add(p.left as u64);
                    let wrap = CachedWrap {
                        start,
                        end,
                        base_offset: p.offset - p.wrap_offset,
                        base_gpu: p.gpu - p.wrap_offset,
                        handle: p.handle,
                        id: p.id,
                        wrap_id: p.wrap_id,
                    };
                    if let Some(ring) = c.ring.as_mut() {
                        ring.keep(va, wrap);
                    }
                    if let Some(counting) = c.counting.as_mut() {
                        for cache in counting.iter_mut() {
                            cache.keep(va, wrap);
                        }
                    }
                    if let Some(kept) = c.kept.as_mut() {
                        kept.keep(va, wrap);
                    } else {
                        let idx = c.next;
                        c.entries[idx] = wrap;
                        c.next = (idx + 1) & 7;
                    }
                }
            });
        }
    }
    found.map(|p| (p, is_single))
}

/// A span holding `[va, va + len)`: one made already, else one made now
/// over the run of adjacent wraps from the one holding `va` (`None` where a
/// gap breaks the run, or Metal refuses it). Under `WRAPS`' lock (`map`).
fn span(map: &BTreeMap<usize, Wrap>, va: usize, len: usize) -> Option<Place> {
    let end = va.checked_add(len)?;
    let find_span = |spans: &BTreeMap<(usize, usize), Wrap>| -> Option<Place> {
        let max_len = SPAN_MAX.load(Ordering::Relaxed) as usize;
        if len > max_len {
            return None;
        }
        let lowest = end.saturating_sub(max_len);
        let (&(start, _), w) = spans.range((lowest, 0)..=(va, usize::MAX)).rev().find(|&(&(s, l), _)| s + l >= end)?;
        w.used();
        let offset = va - start;
        Some(Place {
            handle: w.handle,
            offset: (w.base_offset + offset) as u64,
            wrap_offset: offset as u64,
            gpu: w.gpu + offset as u64,
            left: w.len - offset,
            id: w.id,
            wrap_id: w.wrap_id,
        })
    };
    {
        let spans = SPANS.read().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = find_span(&spans) {
            return Some(p);
        }
    }
    // The run: wraps each starting where the last ended, up to `end`.
    let (&first, w) = map.range(..=va).next_back()?;
    w.used();
    let first_lazy = w.lazy.clone();
    let first_handle = w.handle;
    let first_base = w.base_offset;
    let first_gpu = w.gpu;
    let mut same_section = true;
    let mut next_base = w.base_offset + w.len;
    let mut run_end = first + w.len;
    while run_end < end {
        match map.get(&run_end) {
            Some(next) => {
                next.used();
                if next.handle != first_handle || next.base_offset != next_base {
                    same_section = false;
                }
                next_base = next.base_offset + next.len;
                run_end += next.len;
            }
            None => return None,
        }
    }
    let run_len = run_end - first;
    // Fast path: all views in the run are consecutive slices of the same
    // physical-section MTLBuffer. Record a virtual span (zero Metal wrap, zero
    // residency churn) so unmapping any constituent view still invalidates
    // slots/typed views made from it.
    let (wrap, new_handle) = if same_section {
        (
            Wrap {
                len: run_len,
                handle: first_handle,
                base_offset: first_base,
                gpu: first_gpu,
                id: None,
                wrap_id: next_wrap_id(),
                owned: false,
                touched: AtomicBool::new(true),
                // (Slices of one buffer: the section's, if it still waits.)
                lazy: first_lazy,
            },
            None,
        )
    } else {
        let m = super::metal()?;
        // mac (`VICTORY_PAGER_ARENA`; from WinMac ab1d7f8): as above.
        crate::pager::span_made(va, len, first, run_len);
        let made = wrap_writable(m, first, run_len)?;
        (
            Wrap {
                len: run_len,
                handle: made.handle,
                base_offset: 0,
                gpu: made.gpu,
                id: None,
                wrap_id: next_wrap_id(),
                owned: true,
                touched: AtomicBool::new(true),
                lazy: None,
            },
            Some((m, made.handle)),
        )
    };
    let (w_handle, w_base, w_gpu, w_len, w_wrap_id) = (wrap.handle, wrap.base_offset, wrap.gpu, wrap.len, wrap.wrap_id);
    let existing = {
        let mut spans = SPANS.write().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = find_span(&spans) {
            Some(p)
        } else if let Some(w) = spans.get(&(first, run_len)) {
            w.used();
            let offset = va - first;
            Some(Place {
                handle: w.handle,
                offset: (w.base_offset + offset) as u64,
                wrap_offset: offset as u64,
                gpu: w.gpu + offset as u64,
                left: w.len - offset,
                id: None,
                wrap_id: w.wrap_id,
            })
        } else {
            SPAN_MAX.fetch_max(run_len as u64, Ordering::Relaxed);
            spans.insert((first, run_len), wrap);
            None
        }
    };
    if let Some(p) = existing {
        // Another thread raced and inserted a covering span first; nobody
        // has seen `made.handle` yet, so release it immediately.
        if let Some((m, handle)) = new_handle {
            m.release(handle);
        }
        return Some(p);
    }
    let offset = va - first;
    Some(Place {
        handle: w_handle,
        offset: (w_base + offset) as u64,
        wrap_offset: offset as u64,
        gpu: w_gpu + offset as u64,
        left: w_len - offset,
        id: None,
        wrap_id: w_wrap_id,
    })
}

/// Registers a mapped physical-page view `[at, at + len)` backed by slice
/// `base_offset..base_offset + len` of an already-resident shared Metal buffer
/// `handle` (`gpu` is the slice's GPU address). No `newBufferWithBytesNoCopy`
/// call and no residency-set mutation occur.
pub(crate) fn wrap_slice(at: usize, len: usize, handle: Handle, base_offset: usize, gpu: u64) {
    if super::metal().is_none() || len == 0 || handle == 0 {
        return;
    }
    // mac (`VICTORY_METAL_PHYS_LAZY=map`): a section made without residency
    // is resident before either way in below names it in the page tables
    // (XMem has made it so already, before its own lock; this counts a way
    // it did not see, and then commits under XMem's lock, which the caller
    // holds: milliseconds, said in the "lazy sections" line as late).
    // Not a section of the render targets' pool (`VICTORY_METAL_ALIAS_LAZY`):
    // that one waits for the GPU (`insert_slice`).
    super::lazy_sections::resident_by_handle(handle);
    // mac (`VICTORY_UNWRAP_BATCH=1`, one load without it): a view that left these addresses and is not
    // let go whole yet is, before another enters there (a slot of the old one would else not be made anew).
    if leaving_over(at, len) {
        leave_now(leave::ENTERING);
    }
    // mac (`VICTORY_MIRROR_VIEW_NOLOCK=1`, [`view_nolock`]): a view that
    // takes no wrap's place enters under the wraps' lock alone.
    if view_nolock() {
        let mut map = wraps_write();
        if map
            .get(&at)
            .is_some_and(|w| w.len == len && w.handle == handle && w.base_offset == base_offset && w.gpu == gpu)
        {
            return;
        }
        if !overlapped(&map, at, len) {
            insert_slice(&mut map, at, len, handle, base_offset, gpu);
            drop(map);
            #[cfg(test)]
            crate::descriptor::metal::stall_point();
            crate::mirror_cover::entered_shared();
            crate::descriptor::metal::wraps_arrived(at as u64, len as u64);
            return;
        }
        // A wrap or span lies there: it is taken out first, the exclusive way.
    }
    loop {
        // (Declared before the lock: buried after it is let go.)
        let _left;
        // mac: its wait and its hold counted by reason (`crate::mirror_cover`, log only), here and below.
        let _building = crate::mirror_cover::write(&BUILDING, crate::mirror_cover::Why::WrapSlice);
        // mac (`VICTORY_UNWRAP_BATCH=1`, one load without it): the views still leaving go whole under this hold.
        _left = leave_locked(leave::ENTERING);
        let mut map = wraps_write();
        if map
            .get(&at)
            .is_some_and(|w| w.len == len && w.handle == handle && w.base_offset == base_offset && w.gpu == gpu)
        {
            return;
        }
        let removed = remove_in(&mut map, at, len);
        if !removed.is_empty() {
            drop(map);
            drop(_building);
            finish_removed(removed);
            continue;
        }
        insert_slice(&mut map, at, len, handle, base_offset, gpu);
        drop(map);
        drop(_building);
        crate::descriptor::metal::wraps_arrived(at as u64, len as u64);
        return;
    }
}

/// The view `[at, at + len)` of [`wrap_slice`] enters `map` (its lock held
/// for writing, nothing of it overlapped): named in the page tables, and
/// the epochs moved on.
fn insert_slice(map: &mut WrapsTable, at: usize, len: usize, handle: Handle, base_offset: usize, gpu: u64) {
    let adj_touched = map.range(..at).next_back().is_some_and(|(&s, w)| s + w.len == at && w.touched.load(Ordering::Acquire))
        || map.get(&at.saturating_add(len)).is_some_and(|w| w.touched.load(Ordering::Acquire));
    // mac (`VICTORY_METAL_ALIAS_LAZY`): a view of a section of the render
    // targets' pool that still waits for the GPU carries it, as a lazy wrap
    // does its buffer (one load while there are none).
    let lazy = lazy_sections::waiting_pool(handle);
    // mac (`VICTORY_XMEM_STATS=1`; a thread-local load without it): its time, for a page mapping's line.
    let span = crate::map_time::start();
    let id = super::pages::added(at as u64, len as u64, gpu, lazy.clone());
    crate::map_time::stop(span, crate::map_time::Part::Pages);
    map.insert(
        at,
        Wrap {
            len,
            handle,
            base_offset,
            gpu,
            id,
            wrap_id: next_wrap_id(),
            owned: false,
            touched: AtomicBool::new(false),
            lazy,
        },
    );
    WRAPPED.fetch_add(len as u64, Ordering::Relaxed);
    WRAP_EPOCH.fetch_add(1, Ordering::Release);
    if adj_touched {
        MOVE_EPOCH.fetch_add(1, Ordering::AcqRel);
    }
}

/// Whether a wrap or a span lies over any of `[at, at + len)`: what
/// [`remove_in`] would take out (`map`'s lock held).
fn overlapped(map: &WrapsTable, at: usize, len: usize) -> bool {
    let end = at.saturating_add(len);
    if map.range(..end).next_back().is_some_and(|(&start, w)| start + w.len > at) {
        return true;
    }
    let end = at.saturating_add(len.max(1));
    let spans = SPANS.read().unwrap_or_else(|e| e.into_inner());
    spans.range(..(end, 0)).any(|(&(s, l), _)| s + l > at)
}

/// mac: `VICTORY_MIRROR_VIEW_NOLOCK=1` (off by default): a mapped view of
/// physical pages that takes no wrap's place enters the wraps without
/// `BUILDING` taken alone ([`wrap_slice`]).
///
/// Why: `BUILDING` is taken alone so that a wrap's release cannot fall
/// between the steps of a slot built from it. A view that enters releases
/// nothing. Yet half of the exclusive takes were these (103 of 197 a frame),
/// each waited for the heap sync's batch to let go, and every shared take
/// that came meanwhile queued behind it: three quarters of the recording
/// threads' 9 ms a frame of waiting (runs p3_1 and p3_c, 14 Dec 2026).
///
/// What a slot's builder may see now, while it holds `BUILDING` shared: a
/// wrap that was not there a moment ago. It is ready for that, since
/// `descriptor::metal::wraps_arrived` has always run after the locks were
/// let go: a slot that found no wrap notes itself as waiting and then looks
/// at the wraps' count again; a view that entered before that look is
/// found by it, one that enters after it finds the note. The wraps
/// themselves are under their own lock, as for the lists' recording, which
/// reads them without `BUILDING` at all.
///
/// What stays: a view that overlaps a wrap or a span (the memory was mapped
/// anew) takes them out first, under `BUILDING` alone as before; every
/// release still takes it alone.
///
/// `VICTORY_METAL_AB=view_nolock`: only in every other 64 frames (half B);
/// in the others a view takes `BUILDING` alone as without the switch. Each
/// entry is whole either way, so the halves may follow each other in a run.
fn view_nolock() -> bool {
    static ON: std::sync::OnceLock<ViewNolock> = std::sync::OnceLock::new();
    if cfg!(test) && VIEW_NOLOCK_TEST.load(Ordering::Relaxed) {
        return true;
    }
    let set = *ON.get_or_init(|| {
        let ab = std::env::var("VICTORY_METAL_AB").ok();
        let set = view_nolock_rule(crate::switch::on("VICTORY_MIRROR_VIEW_NOLOCK"), ab.as_deref());
        match set {
            ViewNolock::On => tracing::info!(
                "VICTORY_MIRROR_VIEW_NOLOCK=1: a mapped view that takes no wrap's place enters without BUILDING taken alone \
                 (the \"building holds\" line counts them)"
            ),
            ViewNolock::Halves => tracing::info!(
                "VICTORY_MIRROR_VIEW_NOLOCK=1 with VICTORY_METAL_AB=view_nolock: a mapped view that takes no wrap's place enters \
                 without BUILDING taken alone in every other 64 frames (half B; the \"ab frames view_nolock\" line has both halves' frames)"
            ),
            ViewNolock::Off if ab.as_deref().map(str::trim) == Some("view_nolock") => {
                tracing::warn!("VICTORY_METAL_AB=view_nolock does nothing: its switch (VICTORY_MIRROR_VIEW_NOLOCK=1) is off")
            }
            ViewNolock::Off => {}
        }
        set
    });
    match set {
        ViewNolock::Off => false,
        ViewNolock::On => true,
        ViewNolock::Halves => crate::list::metal::half_b(crate::frame::current()),
    }
}

/// How `VICTORY_MIRROR_VIEW_NOLOCK` is set ([`view_nolock`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ViewNolock {
    Off,
    On,
    /// On in every other 64 frames (`VICTORY_METAL_AB=view_nolock`).
    Halves,
}

/// The setting for the switch and `VICTORY_METAL_AB`.
fn view_nolock_rule(on: bool, ab: Option<&str>) -> ViewNolock {
    match (on, ab.map(str::trim)) {
        (false, _) => ViewNolock::Off,
        (true, Some("view_nolock")) => ViewNolock::Halves,
        (true, _) => ViewNolock::On,
    }
}

/// Tests turn the switch on and off for the process.
pub(crate) static VIEW_NOLOCK_TEST: AtomicBool = AtomicBool::new(false);

/// Wraps `len` bytes of committed memory at `at` (page-aligned), unless a
/// wrap already starts there with that length. Ranges overlapping older
/// wraps replace them (the memory was released and committed again).
pub(crate) fn wrap(at: usize, len: usize) {
    let Some(m) = super::metal() else { return };
    if len == 0 {
        return;
    }
    wrap_range(m, at, len, None);
}

/// mac (`VICTORY_METAL_LAZY_WRAPS`, `super::lazy_sections`): the large
/// commits wrapped as steps, start to length: `unwrap` with no length lets
/// go of all of one's steps by it.
static SPLIT: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());

/// The length to release for `at` where none was given: a commit wrapped as
/// steps whole, else `one` (the wrap that starts there).
fn split_len(at: usize, one: Option<usize>) -> Option<usize> {
    SPLIT.lock().unwrap_or_else(|e| e.into_inner()).get(&at).copied().or(one)
}

/// `[at, at + len)` is released: the commits wrapped as steps that start
/// in it are no longer.
fn split_gone(at: usize, len: usize) {
    let mut split = SPLIT.lock().unwrap_or_else(|e| e.into_inner());
    if split.is_empty() {
        return;
    }
    let gone: Vec<usize> = split.range(at..at.saturating_add(len.max(1))).map(|(&s, _)| s).collect();
    for s in gone {
        split.remove(&s);
    }
}

/// [`wrap`] for a commit of the title's (`crate::title_memory_committed_with`);
/// `cpu_only`: asked for as memory the GPU does not use. With
/// `VICTORY_METAL_LAZY_WRAPS` such a commit (`cpu`), and each 32 MiB step
/// of one of 64 MiB or more (`large`), is wrapped without residency until
/// the GPU can reach it. Without the switch, [`wrap`].
pub(crate) fn wrap_committed(at: usize, len: usize, cpu_only: bool) {
    wrap_committed_as(at, len, cpu_only, lazy_sections::wraps());
}

/// [`wrap_committed`] with the switch's (cpu, large) given (tests).
pub(crate) fn wrap_committed_as(at: usize, len: usize, cpu_only: bool, (cpu, large): (bool, bool)) {
    use lazy_sections::{Kind, LARGE_MIN, LARGE_STEP};
    let Some(m) = super::metal() else { return };
    if len == 0 {
        return;
    }
    let cpu = cpu && cpu_only;
    if large && len >= LARGE_MIN {
        // (Asked again with the same length, each step finds itself there.)
        SPLIT.lock().unwrap_or_else(|e| e.into_inner()).insert(at, len);
        let kind = if cpu { Kind::CpuWrap } else { Kind::LargeStep };
        for from in (at..at + len).step_by(LARGE_STEP) {
            wrap_range(m, from, (at + len - from).min(LARGE_STEP), Some(kind));
        }
        return;
    }
    // (Not as steps: a commit wrapped as steps that started here before, and
    // was not released, is no longer what `unwrap` with no length lets go of.)
    split_gone(at, len);
    wrap_range(m, at, len, cpu.then_some(Kind::CpuWrap));
}

/// mac (`VICTORY_PAGER_ARENA`, `crate::pager`; from WinMac ab1d7f8, its
/// `wrap_step`): a step of the pager's arena, made memory just now,
/// wrapped. `lazy` (a step of the CPU's half): as a commit the title asks
/// for as memory the GPU does not use, left out of the residency set until
/// the GPU can reach it, where `VICTORY_METAL_LAZY_WRAPS` has `cpu`
/// (the source's `WINMAC_METAL_LAZY_RESIDENCY`); else resident as any wrap.
pub(crate) fn wrap_step(at: usize, len: usize, lazy: bool) {
    let Some(m) = super::metal() else { return };
    wrap_range(m, at, len, (lazy && lazy_sections::wraps().0).then_some(lazy_sections::Kind::CpuWrap));
}

/// mac (`crate::pager`; from WinMac ab1d7f8, its `step_waits`): whether the
/// wrap that starts at `at` is one whose buffer still waits to be resident
/// (nothing has handed it to GPU work).
pub(crate) fn step_waits(at: usize) -> bool {
    WRAPS.read().unwrap_or_else(|e| e.into_inner()).get(&at).is_some_and(|w| w.lazy.as_ref().is_some_and(|lazy| !lazy.resident()))
}

/// [`wrap`]'s one range; `lazy`: its buffer is left out of the residency
/// set until the GPU can reach it, as that kind.
fn wrap_range(m: &super::Metal, at: usize, len: usize, lazy: Option<lazy_sections::Kind>) {
    loop {
        // (Declared before the lock: buried after it is let go.)
        let _left;
        let _building = crate::mirror_cover::write(&BUILDING, crate::mirror_cover::Why::Wrap);
        // mac (`VICTORY_UNWRAP_BATCH=1`, one load without it): the views still leaving go whole under this hold.
        _left = leave_locked(leave::ENTERING);
        let mut map = wraps_write();
        if map.get(&at).is_some_and(|w| w.len == len) {
            return;
        }
        // Remove any overlapping wraps before waiting for the GPU so no new
        // submission or heap mirror can pick them up while we drain.
        let removed = remove_in(&mut map, at, len);
        if !removed.is_empty() {
            drop(map);
            drop(_building);
            finish_removed(removed);
            continue;
        }
        let wrapped = match wrap_writable_as(m, at, len, lazy.is_some()) {
            Some(w) => {
                let adj_touched = map.range(..at).next_back().is_some_and(|(&s, prev)| s + prev.len == at && prev.touched.load(Ordering::Acquire))
                    || map.get(&at.saturating_add(len)).is_some_and(|next| next.touched.load(Ordering::Acquire));
                let lazy = lazy.map(|kind| lazy_sections::wrap_made(w.handle, len, kind));
                // (A page of it that a buffer or a window covers already is
                // named at once, and the buffer resident with it.)
                let id = super::pages::added(at as u64, len as u64, w.gpu, lazy.clone());
                map.insert(
                    at,
                    Wrap {
                        len,
                        handle: w.handle,
                        base_offset: 0,
                        gpu: w.gpu,
                        id,
                        wrap_id: next_wrap_id(),
                        owned: true,
                        touched: AtomicBool::new(false),
                        lazy,
                    },
                );
                WRAPPED.fetch_add(len as u64, Ordering::Relaxed);
                WRAP_EPOCH.fetch_add(1, Ordering::Release);
                if adj_touched {
                    MOVE_EPOCH.fetch_add(1, Ordering::AcqRel);
                }
                true
            }
            None => {
                if REFUSED.fetch_add(1, Ordering::Relaxed) == 0 {
                    tracing::warn!(at = format_args!("{at:#x}"), len, "metal: title memory could not be wrapped");
                }
                false
            }
        };
        drop(map);
        drop(_building);
        if wrapped {
            crate::descriptor::metal::wraps_arrived(at as u64, len as u64);
        }
        return;
    }
}

/// Releases every wrap that overlaps `[at, at + len)` (`len` 0: the wrap
/// starting at `at`). Before the memory is released or unmapped.
///
/// The GPU runs behind the title: work submitted before the title unmaps
/// memory may not have run yet, and it reaches the memory's physical pages
/// through the wrap, which the title may map elsewhere next for its own
/// data. So everything submitted runs first. On the D3D12 path such writes
/// land in copies of title memory instead.
/// Wraps `[at, at + len)` of title memory for the GPU with every page
/// temporarily writable so Metal maps the pages read-write in the GPU MMU
/// even when the write watch currently guards them read-only.
fn wrap_writable(m: &super::Metal, at: usize, len: usize) -> Option<super::Wrapped> {
    wrap_writable_as(m, at, len, false)
}

/// [`wrap_writable`]; `deferred`: the buffer is left out of the residency
/// set (`VICTORY_METAL_LAZY_WRAPS`).
fn wrap_writable_as(m: &super::Metal, at: usize, len: usize, deferred: bool) -> Option<super::Wrapped> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_READWRITE, VirtualProtect, VirtualQuery,
    };
    let end = at.saturating_add(len);
    let mut changed = Vec::new();
    let mut here = at;
    while here < end {
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a query of our own address space.
        if unsafe { VirtualQuery(here as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
            break;
        }
        let region_end = (info.BaseAddress as usize + info.RegionSize).min(end);
        if info.State == MEM_COMMIT && info.Protect != PAGE_READWRITE && info.Protect != PAGE_EXECUTE_READWRITE {
            let mut old = 0;
            // SAFETY: committed title memory, given its protection back below.
            if unsafe { VirtualProtect(here as *const _, region_end - here, PAGE_READWRITE, &mut old) } != 0 {
                changed.push((here, region_end - here, old));
            }
        }
        here = region_end.max(here + 1);
    }
    let made = m.wrap_made(at as *const u8, len, deferred);
    for (from, bytes, old) in changed {
        let mut was = 0;
        // SAFETY: as above.
        unsafe { VirtualProtect(from as *const _, bytes, old, &mut was) };
        // Any CPU write that landed while the page was temporarily read-write
        // did not fault into `watch`; mark trackers over the range dirty.
        crate::watch::notify_written(from, bytes);
    }
    made
}

/// Taken shared while a heap slot is built from title memory (the wrap
/// found, its texture buffer made or reused, the slot noted as made from
/// it: `descriptor::metal`), and exclusively before wraps are released, so
/// that a release cannot fall between those steps. One did: it left a slot
/// with a texture buffer whose buffer had left the residency set, and the
/// GPU faulted on it (deterministic per run, never alone in a test).
pub(crate) static BUILDING: RwLock<()> = RwLock::new(());

/// Metal objects over title memory that went (wraps, spans, their texture
/// buffers), with the frame they went in: lists the title recorded before
/// and submits after may still name them (copies, root views, vertex and
/// index buffers, indirect arguments take their GPU addresses when
/// recorded), so they are released only a few frames on, once the GPU has
/// run everything submitted by then.
static GRAVE: Mutex<VecDeque<(u64, Gone)>> = Mutex::new(VecDeque::new());

/// What [`GRAVE`] keeps: a Metal object, or memory of ours to free.
enum Gone {
    Object(super::Handle),
    Memory(usize),
}

/// Tests: releases those of `handles` that are buried and not released yet: how many.
#[cfg(test)]
pub(crate) fn tests_release_buried(handles: &std::collections::HashSet<super::Handle>) -> usize {
    let mut found = Vec::new();
    GRAVE.lock().unwrap_or_else(|e| e.into_inner()).retain(|(_, item)| match item {
        Gone::Object(h) if handles.contains(h) => {
            found.push(*h);
            false
        }
        _ => true,
    });
    let m = super::metal().expect("they were made by it");
    found.iter().for_each(|h| m.release(*h));
    found.len()
}

/// Frames a gone object waits before its release.
const GRAVE_FRAMES: u64 = 4;

/// Releases `handle` once no list may still name it ([`GRAVE`]).
pub(crate) fn bury(handle: super::Handle) {
    // Named by a recorded segment or in-flight submission: released once none does.
    {
        let mut state = PIN_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let state = state.get_or_insert_with(PinState::default);
        if state.counts.contains_key(&handle) {
            state.buried.insert(handle);
            return;
        }
    }
    GRAVE.lock().unwrap_or_else(|e| e.into_inner()).push_back((crate::frame::current(), Gone::Object(handle)));
}

/// Releases a texture buffer view over title memory once no list may still name it.
pub(crate) fn bury_view(handle: super::Handle) {
    bury(handle);
}

/// Releases a wrap or span once no list may still name it.
fn bury_wrap(w: &Wrap) {
    bury(w.handle);
}

/// Frees memory of ours at `at` (a `VirtualAlloc`) once no list may still
/// read it, as [`bury`] releases objects.
pub(crate) fn bury_memory(at: *mut u8) {
    GRAVE.lock().unwrap_or_else(|e| e.into_inner()).push_back((crate::frame::current(), Gone::Memory(at as usize)));
}

/// Objects lists or in-flight submissions still name, under one lock so
/// `bury`, `Pins::drop` and `reap` cannot race between pin counts and the
/// buried set.
#[derive(Default)]
struct PinState {
    counts: std::collections::HashMap<super::Handle, u32, crate::fast_keys::Keys>,
    buried: std::collections::HashSet<super::Handle, crate::fast_keys::Keys>,
}

static PIN_STATE: Mutex<Option<PinState>> = Mutex::new(None);

/// The objects one recorded segment or in-flight submission names (wraps
/// and spans), each pinned once until dropped.
#[derive(Default)]
pub(crate) struct Pins {
    handles: std::collections::HashSet<super::Handle, crate::fast_keys::Keys>,
    /// True if any `translate` / `translate_root_view` missed or crossed a gap
    /// during this `collecting` scope.
    pub(crate) had_miss: bool,
    /// mac (`VICTORY_PIN_LAST=1`): the object pinned or found pinned last. It
    /// is in `handles`, which only gains objects until it is dropped whole.
    last: Option<super::Handle>,
}

impl Pins {
    /// Tests: whether the wrap or span `handle` is pinned here.
    #[cfg(test)]
    pub(crate) fn holds(&self, handle: super::Handle) -> bool {
        self.handles.contains(&handle)
    }

    /// Merges pins already acquired in `other` into `self`, releasing
    /// duplicate pin counts.
    pub(crate) fn extend_from(&mut self, mut other: Pins) {
        self.had_miss |= other.had_miss;
        if other.handles.is_empty() {
            return;
        }
        let mut duplicates = Vec::new();
        for h in other.handles.drain() {
            if !self.handles.insert(h) {
                duplicates.push(h);
            }
        }
        if !duplicates.is_empty() {
            unpin_handles(duplicates);
        }
    }
}

fn unpin_handles(handles: impl IntoIterator<Item = super::Handle>) {
    let mut to_grave = Vec::new();
    {
        let mut state = PIN_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let state = state.get_or_insert_with(PinState::default);
        for h in handles {
            if let Some(n) = state.counts.get_mut(&h) {
                *n -= 1;
                if *n == 0 {
                    state.counts.remove(&h);
                    if state.buried.remove(&h) {
                        to_grave.push(h);
                    }
                }
            }
        }
    }
    if to_grave.is_empty() {
        return;
    }
    let frame = crate::frame::current();
    let mut grave = GRAVE.lock().unwrap_or_else(|e| e.into_inner());
    for h in to_grave {
        grave.push_back((frame, Gone::Object(h)));
    }
}

impl Drop for Pins {
    fn drop(&mut self) {
        if !self.handles.is_empty() {
            unpin_handles(self.handles.drain());
        }
    }
}

thread_local! {
    /// Wraps `translate` pinned while a list records or resolves (`collecting`).
    static SINK: std::cell::RefCell<Option<Pins>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f`, returning with its result the wraps and spans `translate`
/// found and pinned meanwhile on this thread.
pub(crate) fn collecting<R>(f: impl FnOnce() -> R) -> (R, Pins) {
    let mut pins = Pins::default();
    let r = collecting_into(&mut pins, f);
    (r, pins)
}

/// Runs `f`, pinning wraps and spans `translate` finds directly into `pins`
/// so handles already pinned by the current segment skip `PIN_STATE` entirely.
pub(crate) fn collecting_into<R>(pins: &mut Pins, f: impl FnOnce() -> R) -> R {
    struct Guard<'a> {
        dst: &'a mut Pins,
        outer: Option<Pins>,
    }
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            if let Some(p) = SINK.with(|s| std::mem::replace(&mut *s.borrow_mut(), self.outer.take())) {
                *self.dst = p;
            }
        }
    }
    let taken = std::mem::take(pins);
    let outer = SINK.with(|s| s.borrow_mut().replace(taken));
    let _guard = Guard { dst: pins, outer };
    f()
}

fn note_miss() {
    SINK.with(|s| {
        if let Some(pins) = s.borrow_mut().as_mut() {
            pins.had_miss = true;
        }
    });
}

/// mac: `VICTORY_PIN_LAST=1` (off by default; an audit of the hot path of
/// 21 December): a segment's pins remember the object pinned last, and a
/// lookup that finds the same one again (about 53,000 hits of a thread's
/// wrap cache a frame, slots in a row being of one wrap) is done at one
/// comparison, the set of pins not asked. The pins are the same: the set
/// took no object twice before either. The idea is WinMac's (#500, its third
/// part: the pins' most recent one).
fn pin_last() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_PIN_LAST").is_ok_and(|v| v == "1");
        if on {
            tracing::info!("VICTORY_PIN_LAST=1: a segment's pins remember the object pinned last; a lookup that finds it again does not ask the set");
        }
        on
    })
}

fn collect(handle: super::Handle) -> bool {
    collect_with(handle, pin_last())
}

/// [`collect`], remembering the last object (`VICTORY_PIN_LAST=1`) or not.
fn collect_with(handle: super::Handle, last: bool) -> bool {
    SINK.with(|s| {
        if let Some(pins) = s.borrow_mut().as_mut() {
            if last {
                // In the set already (it holds what was pinned last): nothing to do, as the insert would find.
                if pins.last == Some(handle) {
                    return false;
                }
                pins.last = Some(handle);
            }
            if pins.handles.insert(handle) {
                let mut state = PIN_STATE.lock().unwrap_or_else(|e| e.into_inner());
                let state = state.get_or_insert_with(PinState::default);
                *state.counts.entry(handle).or_default() += 1;
                return true;
            }
        }
        false
    })
}

/// mac (`VICTORY_HEAP_SYNC_CACHE`, `crate::descriptor::metal`'s `made`):
/// pins the wrap or span `handle` for what this thread records or resolves
/// now, as a lookup that finds it does ([`translate`]); for a slot written
/// from what was kept of an earlier lookup, which asks no lookup. The
/// caller holds `BUILDING`'s read lock and knows the wrap is there. Whether
/// it was not pinned already (nothing where nothing is being collected).
pub(crate) fn pin(handle: super::Handle) -> bool {
    collect(handle)
}

/// Each present's frame and the serial submitted by then, oldest first.
static PRESENTS: Mutex<VecDeque<(u64, u64)>> = Mutex::new(VecDeque::new());

/// Page-table ids removed from unmapped wraps whose GPU work has not yet
/// completed: freed once their submission token has finished on the GPU so no
/// in-flight shader can read a reused pair slot.
static DEFERRED_IDS: Mutex<VecDeque<(u64, Vec<u32>)>> = Mutex::new(VecDeque::new());

fn drain_deferred_ids() {
    super::queue::advance_finished_tokens();
    let mut ready = Vec::new();
    {
        let mut q = DEFERRED_IDS.lock().unwrap_or_else(|e| e.into_inner());
        while q.front().is_some_and(|(token, _)| super::queue::token_finished(*token)) {
            if let Some((_, ids)) = q.pop_front() {
                ready.extend(ids);
            }
        }
    }
    if !ready.is_empty() {
        super::pages::free_ids(&ready);
    }
}

/// Once a frame: releases what went [`GRAVE_FRAMES`] frames or more before
/// a frame whose submitted work the GPU has run (it runs frames behind:
/// waiting for all of it to be done, the grave never emptied).
pub(crate) fn reap(frame: u64, last_serial: u64) {
    super::buffer_sources::maybe_log();
    super::ledger::tick();
    super::memory_count::tick();
    super::lazy_sections::maybe_log();
    crate::descriptor::metal::maybe_sweep_shadows(frame);
    crate::descriptor::metal::typed_sweep::tick(frame);
    if frame.is_multiple_of(15) && frame > 0 {
        super::texture::evict_unused(frame);
    }
    let Some(m) = super::metal() else { return };
    let done = m.completed();
    drain_deferred_ids();
    // The newest present whose work has all run.
    let mut finished = None;
    {
        let mut presents = PRESENTS.lock().unwrap_or_else(|e| e.into_inner());
        presents.push_back((frame, last_serial));
        while presents.front().is_some_and(|&(_, serial)| serial <= done) {
            finished = presents.pop_front().map(|(f, _)| f);
        }
    }
    let Some(finished) = finished else { return };
    let mut popped = Vec::new();
    {
        let mut grave = GRAVE.lock().unwrap_or_else(|e| e.into_inner());
        while grave.front().is_some_and(|&(at, _)| at + GRAVE_FRAMES <= finished) {
            if let Some((_, item)) = grave.pop_front() {
                popped.push(item);
            }
        }
    }
    if popped.is_empty() {
        return;
    }
    let mut objects = Vec::new();
    let mut memories = Vec::new();
    for item in popped {
        match item {
            Gone::Object(h) => objects.push(h),
            Gone::Memory(at) => memories.push(at),
        }
    }
    // Never release a handle that is still pinned; move it to `buried` so
    // it returns to the grave once its last pin drops.
    if !objects.is_empty() {
        let mut state = PIN_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let state = state.get_or_insert_with(PinState::default);
        objects.retain(|&h| {
            if state.counts.contains_key(&h) {
                state.buried.insert(h);
                false
            } else {
                true
            }
        });
    }
    for handle in objects {
        m.release(handle);
    }
    for at in memories {
        // SAFETY: memory of ours, no longer read.
        unsafe { windows_sys::Win32::System::Memory::VirtualFree(at as *mut _, 0, windows_sys::Win32::System::Memory::MEM_RELEASE) };
    }
}

/// Waits for the GPU to finish the work submitted so far, however long it
/// takes: the title reuses unmapped pages for its own data, so work still
/// to run there would write over it. Stops early only once the GPU has failed
/// a command buffer since it began (a queue in an error state may not move).
fn wait_for_gpu() {
    let started = std::time::Instant::now();
    wait_for_serial(super::queue::pending_token());
    super::waits::add(super::waits::Wait::Drain, started.elapsed());
}

/// Waits until the GPU has finished submission token `token` (with the same
/// error-state bailout as [`wait_for_gpu`]).
pub(crate) fn wait_for_serial(token: u64) {
    let Some(serial) = super::queue::serial_for_token(token) else { return };
    let Some(m) = super::metal() else { return };
    if m.completed() >= serial {
        super::queue::advance_finished_tokens();
        return;
    }
    let started = std::time::Instant::now();
    let ended = wait_until(serial, || m.completed(), || m.errors(), |timeout| m.wait(serial, timeout), GIVE_UP);
    super::queue::advance_finished_tokens();
    let waited = started.elapsed();
    if ended == Ended::GaveUp {
        static GAVE_UP: AtomicU64 = AtomicU64::new(0);
        if GAVE_UP.fetch_add(1, Ordering::Relaxed) < 10 {
            tracing::warn!(
                ms = waited.as_secs_f64() * 1e3,
                serial,
                completed = m.completed(),
                "metal: an unmapping gave up waiting for the GPU, which has failed a command buffer before and does not finish this one"
            );
        }
    } else if waited > std::time::Duration::from_secs(2) {
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 10 {
            tracing::warn!(ms = waited.as_secs_f64() * 1e3, "metal: an unmapping waited over 2 s for the GPU");
        }
    }
}

/// The longest [`wait_until`] polls a queue that failed a command buffer before
/// the wait began.
const GIVE_UP: std::time::Duration = std::time::Duration::from_secs(2);

/// How [`wait_until`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    Finished,
    /// A command buffer failed while it waited: the queue may not move.
    Failed,
    /// After an earlier failure, `serial` was not finished `give_up` after
    /// the wait began.
    GaveUp,
}

/// Waits until `completed` reaches `serial`. A queue that failed a command
/// buffer at some time before (`errors`, a count for the whole run) is polled
/// every millisecond: after a failure the event `wait` sleeps on may not come,
/// though the count of what is finished still moves. The wait is left only
/// for a failure since it began, or once `give_up` has passed since it began
/// (whatever finished meanwhile, short of `serial`). (It used
/// to be left after 200 ms once any command buffer of the run had failed:
/// work the GPU was still to do in the memory unmapped. From the review of 17
/// December.)
fn wait_until(
    serial: u64,
    completed: impl Fn() -> u64,
    errors: impl Fn() -> u64,
    wait: impl Fn(std::time::Duration) -> u64,
    give_up: std::time::Duration,
) -> Ended {
    let (started, before) = (std::time::Instant::now(), errors());
    while completed() < serial {
        if errors() != before {
            return Ended::Failed;
        }
        if before > 0 {
            crate::pause::sleep(std::time::Duration::from_millis(1));
            if started.elapsed() > give_up {
                return Ended::GaveUp;
            }
        } else if wait(std::time::Duration::from_secs(2)) >= serial {
            break;
        }
    }
    Ended::Finished
}

#[derive(Default)]
struct Removed {
    any_unmapped: bool,
    /// True if any removed wrap or span was ever handed out via `translate`
    /// or exposed in a page table, so in-flight GPU work may still access its
    /// physical pages or page-table id.
    needs_wait: bool,
    wraps: Vec<Wrap>,
    ids: Vec<u32>,
    views: Vec<Handle>,
}

impl Removed {
    fn is_empty(&self) -> bool {
        !self.any_unmapped && self.wraps.is_empty() && self.ids.is_empty() && self.views.is_empty()
    }
}

fn finish_removed(removed: Removed) {
    // Wait for every command buffer submitted before removal only when a
    // removed wrap/span was ever exposed to GPU work (`translate` or page table).
    // Wraps that were never referenced by the GPU (e.g. CPU-detiled textures
    // and unused streaming pages) cannot be touched by in-flight commands.
    if removed.needs_wait {
        wait_for_gpu();
    }
    super::pages::free_ids(&removed.ids);
    for v in removed.views {
        bury_view(v);
    }
    for w in &removed.wraps {
        bury_wrap(w);
    }
}

/// The bytes of one kind from `at` on, for an unmapping that names no length of
/// memory no wrap begins at.
fn region_len(at: usize) -> usize {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data, and a query of our own address space into it.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    let known = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } != 0;
    if known { (info.BaseAddress as usize + info.RegionSize).saturating_sub(at).max(1) } else { 1 }
}

pub(crate) fn unwrap(at: usize, len: usize) {
    if super::metal().is_none() {
        return;
    }
    // (Declared before the lock: buried after it is let go.)
    let _left;
    let (removed, unpaid) = {
        let _building = crate::mirror_cover::write(&BUILDING, crate::mirror_cover::Why::Unwrap);
        // mac (`VICTORY_UNWRAP_BATCH=1`, one load without it): the views still leaving go whole under this hold.
        _left = leave_locked(leave::ENTERING);
        let mut map = wraps_write();
        // mac (`VICTORY_METAL_LAZY_WRAPS`): a commit wrapped as steps goes whole.
        let wrapped = if len == 0 { split_len(at, map.get(&at).map(|w| w.len)) } else { Some(len) };
        let len = wrapped.unwrap_or(1);
        split_gone(at, len);
        // mac (`VICTORY_PAID_BEFORE_UNMAP`): looked at while no submission is
        // between its addresses and its list of writes.
        let looked = if wrapped.is_none() && super::queue::any_unpaid() { region_len(at) } else { len };
        let unpaid = super::queue::unpaid_to(at, at.saturating_add(looked));
        (remove_in(&mut map, at, len), unpaid)
    };
    if !removed.is_empty() {
        // The title gives the pages to other data once its unmapping returns:
        // remove first so no newly submitted work can resolve them, then drain
        // everything already submitted before returning.
        finish_removed(removed);
    }
    // And what is still to be stored there once the GPU has run it.
    if let Some(unpaid) = unpaid {
        unpaid.wait();
    }
}

/// Unmaps a physical-section-backed view without draining the GPU pipeline:
/// its backing `MetalPhysicalHeap` buffer stays live and resident until freed,
/// page-table ids are deferred until in-flight work finishes, and the caller
/// records the returned serial so any later reuse of the same physical page
/// waits only if that serial is still running.
pub(crate) fn unwrap_deferred(at: usize, len: usize) -> Option<u64> {
    super::metal()?;
    // mac (`VICTORY_UNWRAP_BATCH=1`, [`unwrap_batch`]): in two steps, `BUILDING` not taken here.
    if unwrap_batch() {
        return unwrap_deferred_in_two(at, len);
    }
    // (Declared before the lock: buried after it is let go.)
    let _left;
    let (removed, unpaid) = {
        let _building = crate::mirror_cover::write(&BUILDING, crate::mirror_cover::Why::UnwrapDeferred);
        // mac (`VICTORY_UNWRAP_BATCH`): views still leaving (the switch went off by its self-check) go whole first.
        _left = leave_locked(leave::ENTERING);
        let mut map = wraps_write();
        let len = if len == 0 { split_len(at, map.get(&at).map(|w| w.len)).unwrap_or(1) } else { len };
        split_gone(at, len);
        // mac (`VICTORY_PAID_BEFORE_UNMAP`): as in `unwrap`.
        let unpaid = super::queue::unpaid_to(at, at.saturating_add(len));
        (remove_in(&mut map, at, len), unpaid)
    };
    // Our writes by this address, still to come, before another page is there;
    // the GPU itself is not waited for, as ever.
    if let Some(unpaid) = unpaid {
        unpaid.wait();
    }
    if removed.is_empty() {
        return None;
    }
    let wait_token = if removed.needs_wait {
        // Lock-free FIFO token: never stalls the streaming thread on `flush_submits()`.
        let token = super::queue::pending_token();
        if super::queue::token_finished(token) {
            super::pages::free_ids(&removed.ids);
            None
        } else {
            if !removed.ids.is_empty() {
                DEFERRED_IDS.lock().unwrap_or_else(|e| e.into_inner()).push_back((token, removed.ids));
            }
            Some(token)
        }
    } else {
        super::pages::free_ids(&removed.ids);
        None
    };
    for v in removed.views {
        bury_view(v);
    }
    for w in &removed.wraps {
        bury_wrap(w);
    }
    wait_token
}

/// mac (`VICTORY_XMEM_LEAN=1`, off by default): work a page mapping does
/// for every view that it need not, taken out piece by piece, each piece
/// independent of `VICTORY_XMEM_BATCH` (a review's list of 22 December).
///
/// Here: [`remove_in`] took the spans' lock for writing at every removal,
/// whether a span lay there or not: every view that goes, and every view
/// that comes over a mapped address. With the switch it looks under the
/// lock for reading first.
///
/// Looked at and left: the lazy sections' lookups at a view that comes
/// (`lazy_sections::resident_by_handle`, `waiting_pool`) end at one load
/// while no section waits, and the tree in `pages::Owners::expose` is
/// touched only while pool sections wait; whether that is worth a change
/// the mappings' line says ("graphics page tables"). The clock read at
/// every take of the slots' lock (`mirror_cover::write`) feeds the line
/// "building holds", which every run is read by: left.
///
/// Put off, with its reason: a view taken out and put in under one hold of
/// the slots' lock with its page number kept. It needs that lock held
/// across the system's remap, and a page number reused while GPU work may
/// still use the old wrap: the main risk of a stale page for little more
/// than the portions of `VICTORY_XMEM_BATCH` give.
pub(crate) fn xmem_lean() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_XMEM_LEAN").is_some_and(|v| v == "1");
        if on {
            tracing::info!("VICTORY_XMEM_LEAN=1: a view's removal takes the spans' lock for writing only where a span lies over it");
        }
        on
    })
}

fn remove_in(map: &mut WrapsTable, at: usize, len: usize) -> Removed {
    let removed = remove_in_unstepped(map, at, len);
    step_for_removed(removed.needs_wait, removed.any_unmapped);
    removed
}

/// The epochs' step after wraps or spans left the map (its lock still held
/// for writing): the first where the GPU may have seen one of them, the
/// second where any left.
fn step_for_removed(needs_wait: bool, any_unmapped: bool) {
    if needs_wait {
        // (`SeqCst`: see [`move_epoch`].)
        MOVE_EPOCH.fetch_add(1, Ordering::SeqCst);
    }
    if any_unmapped {
        // mac (`VICTORY_METAL_WRAP_CACHE=1`): the threads' kept caches may hold what went.
        UNMAP_EPOCH.fetch_add(1, Ordering::AcqRel);
    }
}

/// [`remove_in`] without the epochs' step, which the caller makes
/// ([`step_for_removed`]) under the same hold of the map's lock: at once
/// (`remove_in`), or once for many ranges ([`unwrap_many`]).
fn remove_in_unstepped(map: &mut WrapsTable, at: usize, len: usize) -> Removed {
    let mut removed = Removed::default();
    // mac (`VICTORY_XMEM_LEAN=1`, [`xmem_lean`]; one load without it): the
    // spans are looked at for reading first, and their lock is taken for
    // writing only where one lies over the range. A span is made under the
    // wraps' lock held for reading, and `map` here is that lock held for
    // writing: none can come between the look and the skip.
    let none = xmem_lean() && {
        let end = at.saturating_add(len.max(1));
        let spans = SPANS.read().unwrap_or_else(|e| e.into_inner());
        !spans.range(..(end, 0)).any(|(&(s, l), _)| s + l > at)
    };
    // Spans over any of it go first (with their typed views).
    if !none {
        let end = at.saturating_add(len.max(1));
        let mut spans = SPANS.write().unwrap_or_else(|e| e.into_inner());
        let gone: Vec<(usize, usize)> = spans.range(..(end, 0)).filter(|&(&(s, l), _)| s + l > at).map(|(&k, _)| k).collect();
        for key in gone {
            if let Some(w) = spans.remove(&key) {
                removed.any_unmapped = true;
                removed.needs_wait = true;
                if let Some(id) = w.id
                    && super::pages::unmap_pair(id)
                {
                    removed.ids.push(id);
                }
                removed.views.extend(gone_or_put_off(w.wrap_id).0);
                if w.owned {
                    removed.wraps.push(w);
                }
            }
        }
    }
    // Wraps never overlap: walking back from the end, the ones that reach
    // past `at` come first, and the first that ends before it ends the run.
    let end = at.saturating_add(len);
    let overlapping: Vec<usize> =
        map.range(..end).rev().take_while(|&(&start, w)| start + w.len > at).map(|(&start, _)| start).collect();
    for start in overlapping {
        if let Some(w) = map.remove(&start) {
            removed.any_unmapped = true;
            let mut exposed = false;
            if let Some(id) = w.id {
                let left = &map.map;
                let (live, was_exposed) =
                    super::pages::unmap(id, start as u64, w.len as u64, |lo, hi| most_of(left, lo as usize, hi as usize));
                if live {
                    removed.ids.push(id);
                }
                exposed = was_exposed;
            }
            let (views, has_views) = gone_or_put_off(w.wrap_id);
            let touched = w.touched.load(Ordering::Acquire);
            if touched || exposed || has_views {
                removed.needs_wait = true;
            }
            removed.views.extend(views);
            let w_len = w.len;
            if w.owned {
                removed.wraps.push(w);
            }
            WRAPPED.fetch_sub(w_len as u64, Ordering::Relaxed);
        }
    }
    removed
}

/// A wrap or span leaves the map in [`remove_in`]: what a slot or a typed
/// view holds of it goes now (`descriptor::metal::wrap_gone`: the views to
/// bury, and whether there were any), or, while a thread puts that off
/// (`VICTORY_UNWRAP_BATCH=1`, [`PUT_OFF`]), its number is kept for
/// [`leave_locked`] and only whether it has typed views is asked.
fn gone_or_put_off(wrap_id: u64) -> (Vec<Handle>, bool) {
    let put_off = PUT_OFF.with(|p| match p.borrow_mut().as_mut() {
        Some(ids) => {
            ids.push(wrap_id);
            true
        }
        None => false,
    });
    if put_off {
        return (Vec::new(), crate::descriptor::metal::wrap_has_views(wrap_id));
    }
    let views = crate::descriptor::metal::wrap_gone(wrap_id);
    let any = !views.is_empty();
    (views, any)
}

thread_local! {
    /// `VICTORY_UNWRAP_BATCH=1`: while set, [`remove_in`] on this thread keeps the numbers of what it
    /// takes out here and calls no `wrap_gone` for them.
    static PUT_OFF: std::cell::RefCell<Option<Vec<u64>>> = const { std::cell::RefCell::new(None) };
}

/// mac: `VICTORY_UNWRAP_BATCH=1` (off by default; the specification of 21
/// December for `BUILDING` taken alone, its last section): a mapped view of
/// physical pages goes in two steps, and `BUILDING` is taken alone once for
/// many of them, not once each (54 to 78 a frame, each waiting for the heap
/// sync's batches to let go and queueing every shared take behind it).
///
/// Step 1 ([`unwrap_deferred`], under the wraps' lock, no `BUILDING`): the
/// view leaves the wraps' map, its pages lose their names in the page
/// tables and the epochs step, as ever; no lookup of the wraps' map finds
/// it from then on. (A thread's kept cache of wraps by the ring,
/// `VICTORY_METAL_WRAP_CACHE=ring`, may still give it until step 2 writes
/// the ring: a slot made so notes itself at the view and step 2 empties
/// it, as one made just before step 1. `=ring_check` beside this switch
/// would call that a wrong place: not to be run together.)
/// Then the count of submissions under way is read
/// (`super::queue::submitting`). None: the unpaid writes and the number to
/// wait for are taken there, under the wraps' lock. One: the lock is let
/// go, the submission waited for (it may have looked at the epoch before
/// the step, and is queued by then), and they are taken after it. What a
/// slot holds of the view is not touched yet: its number goes into a list.
///
/// Step 2 ([`leave_now`], `BUILDING` taken alone, once for the whole list):
/// `descriptor::metal::wrap_gone` for each (its slots emptied, the ring of
/// released wraps written, its typed views taken out), then the wraps and
/// views buried. A slot made from a view between its two steps noted
/// itself at the view before it let `BUILDING` go, so step 2 empties it.
/// Step 2 runs before a submission (in `queue::pump`'s `submit_chunk`,
/// after the submission is counted and before it looks at the epoch; and
/// before a submission's heap sync), under the exclusive hold of any wrap that
/// enters or goes the old way (a view over a leaving one's addresses among
/// them), before a view that enters without `BUILDING`
/// (`VICTORY_MIRROR_VIEW_NOLOCK=1`) over a leaving one's addresses, when
/// the list holds 256, and at a frame's end.
///
/// What it stands on: `MOVE_EPOCH` steps when a wrap that was used goes
/// (`needs_wait`), which is enough (no recorded segment names one never
/// used); should that rule be loosened, this is no longer right.
///
/// A check on itself: at the first step 2 of every 512th frame the live
/// heaps are gone through for a slot that still names a wrap just let go
/// (none should); if one does, it is said and the switch is off from then
/// on. An "unwrap batch" line after the frame summary counts it all.
fn unwrap_batch() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let on = *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_UNWRAP_BATCH").is_ok_and(|v| v == "1");
        if on {
            tracing::info!(
                "VICTORY_UNWRAP_BATCH=1: a mapped view that goes leaves the wraps at once and its slots are emptied later, \
                 BUILDING taken alone once for many (the \"unwrap batch\" line counts them)"
            );
            if wrap_ring() == WrapRing::Check {
                tracing::warn!(
                    "VICTORY_UNWRAP_BATCH=1 with VICTORY_METAL_WRAP_CACHE=ring_check: the check will count as wrong the places of views \
                     between their two steps, which the ring's cache may still hold; run them apart"
                );
            }
        }
        on
    });
    (on || (cfg!(test) && UNWRAP_BATCH_TEST.load(Ordering::Relaxed))) && !BATCH_BROKEN.load(Ordering::Relaxed)
}

/// Tests turn the switch on and off for the process.
pub(crate) static UNWRAP_BATCH_TEST: AtomicBool = AtomicBool::new(false);

/// Tests: the views between their two steps now, and the times step 2 ran for a full list so far.
#[cfg(test)]
pub(crate) fn leaving_now() -> (usize, u64) {
    (LEAVING_N.load(Ordering::Acquire), FULL_STEPS.load(Ordering::Relaxed))
}

/// Step 2 runs for a full list, so far (tests; the line's own count is taken away by each line).
static FULL_STEPS: AtomicU64 = AtomicU64::new(0);

/// The self-check found a slot naming a wrap let go: the switch is off from then on.
static BATCH_BROKEN: AtomicBool = AtomicBool::new(false);

/// Why [`leave_now`] runs, for its line.
pub(crate) mod leave {
    /// Before a submission looks at the epoch (`queue::pump`'s `submit_chunk`, under the queue's lock).
    pub(crate) const SUBMISSION: usize = 0;
    /// A wrap or view enters or goes under `BUILDING` taken alone, or a view enters without it over a leaving one's addresses.
    pub(crate) const ENTERING: usize = 1;
    /// The list is full.
    pub(crate) const FULL: usize = 2;
    /// A frame ends.
    pub(crate) const FRAME: usize = 3;
    /// Before a submission's heap sync (`queue::execute`, not under the queue's lock).
    pub(crate) const HEAP_SYNC: usize = 4;
    pub(crate) const COUNT: usize = 5;
}

/// A view between its two steps: the numbers of what [`remove_in`] took out for it (its wrap, spans
/// over it), its addresses, and the wraps of our own to bury.
struct Leaving {
    ids: Vec<u64>,
    at: usize,
    end: usize,
    wraps: Vec<Wrap>,
}

static LEAVING: Mutex<Vec<Leaving>> = Mutex::new(Vec::new());
/// How many views are in [`LEAVING`] (one load where nothing leaves).
static LEAVING_N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const LEAVING_MOST: usize = 256;

/// The line's counts: views gone in two steps; of them, those that waited for a submission under way;
/// step 2 by why ([`leave`]); the wraps and spans it let go; self-checks made, and slots they found.
static BATCH_SAID: [AtomicU64; 4 + leave::COUNT] = [const { AtomicU64::new(0) }; 4 + leave::COUNT];
mod batch_said {
    pub(super) const VIEWS: usize = 0;
    pub(super) const WAITED: usize = 1;
    pub(super) const LET_GO: usize = 2;
    pub(super) const CHECKS: usize = 3;
    pub(super) const STEPS: usize = 4;
}
static BATCH_BAD_SLOTS: AtomicU64 = AtomicU64::new(0);
/// The waits for `BUILDING` of [`leave_now`], by why ([`leave`]), ns, since the last line.
static BATCH_WAIT_NS: [AtomicU64; leave::COUNT] = [const { AtomicU64::new(0) }; leave::COUNT];
/// The waits of step 1 for a submission under way, and the self-checks' time, ns, since the last line.
static BATCH_SUBMIT_WAIT_NS: AtomicU64 = AtomicU64::new(0);
static BATCH_CHECK_NS: AtomicU64 = AtomicU64::new(0);

/// What step 2 took out of the slots' side, buried when this is dropped: after `BUILDING` is let go
/// (declare it before the lock's guard).
#[derive(Default)]
pub(crate) struct Left {
    views: Vec<Handle>,
    wraps: Vec<Wrap>,
}

impl Drop for Left {
    fn drop(&mut self) {
        for v in self.views.drain(..) {
            bury_view(v);
        }
        for w in &self.wraps {
            bury_wrap(w);
        }
    }
}

/// Step 2, for a caller that holds `BUILDING` alone: every leaving view is let go whole. Nothing where
/// none leaves (one load).
fn leave_locked(why: usize) -> Left {
    let mut left = Left::default();
    if LEAVING_N.load(Ordering::Acquire) == 0 {
        return left;
    }
    let leaving = {
        let mut list = LEAVING.lock().unwrap_or_else(|e| e.into_inner());
        LEAVING_N.store(0, Ordering::Release);
        std::mem::take(&mut *list)
    };
    if leaving.is_empty() {
        return left;
    }
    let mut ids = Vec::new();
    for l in leaving {
        for &id in &l.ids {
            left.views.extend(crate::descriptor::metal::wrap_gone(id));
        }
        ids.extend(l.ids);
        left.wraps.extend(l.wraps);
    }
    BATCH_SAID[batch_said::STEPS + why].fetch_add(1, Ordering::Relaxed);
    BATCH_SAID[batch_said::LET_GO].fetch_add(ids.len() as u64, Ordering::Relaxed);
    // The check on itself: the first step 2 of every 512th frame.
    static CHECKED: AtomicU64 = AtomicU64::new(u64::MAX);
    let frame = crate::frame::current();
    if frame % 512 == 0 && CHECKED.swap(frame, Ordering::Relaxed) != frame {
        BATCH_SAID[batch_said::CHECKS].fetch_add(1, Ordering::Relaxed);
        let checking = std::time::Instant::now();
        // (A slot found is emptied here, as its wrap's going should have: it does not stay naming what went.)
        let bad = crate::descriptor::metal::slots_naming(&ids, true);
        BATCH_CHECK_NS.fetch_add(checking.elapsed().as_nanos() as u64, Ordering::Relaxed);
        if bad != 0 {
            BATCH_BAD_SLOTS.fetch_add(bad, Ordering::Relaxed);
            BATCH_BROKEN.store(true, Ordering::Relaxed);
            tracing::warn!(slots = bad, wraps = ids.len(), "VICTORY_UNWRAP_BATCH=1: slots still named a wrap that was let go (emptied now); the switch is off from here on");
        }
    }
    left
}

/// Step 2: `BUILDING` taken alone, every leaving view let go whole, what was taken out buried once the
/// lock is let go. Nothing where none leaves (one load; so without the switch).
pub(crate) fn leave_now(why: usize) {
    if LEAVING_N.load(Ordering::Acquire) == 0 {
        return;
    }
    let left;
    {
        let waiting = std::time::Instant::now();
        let _building = crate::mirror_cover::write(&BUILDING, crate::mirror_cover::Why::UnwrapDeferred);
        // (The wait for the lock, by why: before a submission it is the submitting thread's, under the queue's lock.)
        BATCH_WAIT_NS[why].fetch_add(waiting.elapsed().as_nanos() as u64, Ordering::Relaxed);
        left = leave_locked(why);
    }
    drop(left);
}

/// Whether a leaving view lies over any of `[at, at + len)`.
fn leaving_over(at: usize, len: usize) -> bool {
    if LEAVING_N.load(Ordering::Acquire) == 0 {
        return false;
    }
    let end = at.saturating_add(len.max(1));
    LEAVING.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|l| l.at < end && at < l.end)
}

/// [`unwrap_deferred`] in two steps (`VICTORY_UNWRAP_BATCH=1`, [`unwrap_batch`]): step 1.
fn unwrap_deferred_in_two(at: usize, len: usize) -> Option<u64> {
    let (removed, full, range, taken) = {
        let mut map = wraps_write();
        let len = if len == 0 { split_len(at, map.get(&at).map(|w| w.len)).unwrap_or(1) } else { len };
        split_gone(at, len);
        PUT_OFF.with(|p| *p.borrow_mut() = Some(Vec::new()));
        // The view leaves the map and the epochs step; and only then the submission's count is read.
        let mut removed = remove_in(&mut map, at, len);
        let ids = PUT_OFF.with(|p| p.borrow_mut().take()).unwrap_or_default();
        let range = (at, at.saturating_add(len));
        // Step 2 is owed from here on: into the list under this lock, before the submissions' count is read
        // (a review's finding: put in later, a submission that began meanwhile found the list empty and went
        // with slots of a view already out, past the number taken for its pages). The list's lock is a leaf.
        let mut full = false;
        if !ids.is_empty() {
            BATCH_SAID[batch_said::VIEWS].fetch_add(1, Ordering::Relaxed);
            let mut list = LEAVING.lock().unwrap_or_else(|e| e.into_inner());
            list.push(Leaving { ids, at: range.0, end: range.1, wraps: std::mem::take(&mut removed.wraps) });
            LEAVING_N.store(list.len(), Ordering::Release);
            full = list.len() >= LEAVING_MOST;
        }
        // No submission under way: none stands between its addresses and its list of writes, and one that
        // begins now sees the epoch stepped. The unpaid writes and the number are taken under this lock.
        let taken = (super::queue::submitting() == 0).then(|| (super::queue::unpaid_to(range.0, range.1), super::queue::pending_token()));
        (removed, full, range, taken)
    };
    let (unpaid, token) = match taken {
        Some(taken) => taken,
        None => {
            // One is under way and may have looked at the epoch before the step: it is waited for with the
            // wraps' lock let go (it may ask for that lock), and is queued by then, its number not above
            // the one taken now.
            BATCH_SAID[batch_said::WAITED].fetch_add(1, Ordering::Relaxed);
            let waiting = std::time::Instant::now();
            while super::queue::submitting() != 0 {
                crate::pause::sleep(std::time::Duration::from_micros(50));
            }
            BATCH_SUBMIT_WAIT_NS.fetch_add(waiting.elapsed().as_nanos() as u64, Ordering::Relaxed);
            (super::queue::unpaid_to(range.0, range.1), super::queue::pending_token())
        }
    };
    // Our writes by this address, still to come, before another page is there (as ever).
    if let Some(unpaid) = unpaid {
        unpaid.wait();
    }
    // The list was full: step 2 by itself (after the unpaid writes, the wraps' lock long let go).
    if full {
        FULL_STEPS.fetch_add(1, Ordering::Relaxed);
        leave_now(leave::FULL);
    }
    if removed.is_empty() {
        return None;
    }
    let Removed { needs_wait, ids: pairs, views, .. } = removed;
    debug_assert!(views.is_empty(), "the views are taken in step 2");
    let wait_token = if needs_wait {
        if super::queue::token_finished(token) {
            super::pages::free_ids(&pairs);
            None
        } else {
            if !pairs.is_empty() {
                DEFERRED_IDS.lock().unwrap_or_else(|e| e.into_inner()).push_back((token, pairs));
            }
            Some(token)
        }
    } else {
        super::pages::free_ids(&pairs);
        None
    };
    wait_token
}

/// The line after the frame summary, `None` without the switch.
pub(crate) fn unwrap_batch_line(frames: f64) -> Option<String> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var("VICTORY_UNWRAP_BATCH").is_ok_and(|v| v == "1")) {
        return None;
    }
    let c: [u64; 4 + leave::COUNT] = std::array::from_fn(|i| BATCH_SAID[i].swap(0, Ordering::Relaxed));
    let waits: [u64; leave::COUNT] = std::array::from_fn(|i| BATCH_WAIT_NS[i].swap(0, Ordering::Relaxed));
    let other = [BATCH_SUBMIT_WAIT_NS.swap(0, Ordering::Relaxed), BATCH_CHECK_NS.swap(0, Ordering::Relaxed)];
    Some(unwrap_batch_words(frames.max(1.0), c, waits, other, BATCH_BAD_SLOTS.load(Ordering::Relaxed), BATCH_BROKEN.load(Ordering::Relaxed)))
}

fn unwrap_batch_words(frames: f64, c: [u64; 4 + leave::COUNT], waits: [u64; leave::COUNT], other: [u64; 2], bad: u64, broken: bool) -> String {
    let a = |n: u64| n as f64 / frames;
    let ms = |ns: u64| ns as f64 / 1e6 / frames;
    let steps: u64 = c[batch_said::STEPS..].iter().sum();
    format!(
        "unwrap batch (VICTORY_UNWRAP_BATCH=1{}): mapped views gone in two steps {:.1} a frame, of them after a submission under way {:.2} \
         (waiting for it {:.3} ms a frame); BUILDING taken alone for them {:.1} times a frame (before a submission's look at the epoch, under \
         the queue's lock {:.1}, before its heap sync {:.1}, with a wrap entering or going {:.1}, the list full {:.2}, a frame's end {:.2}), \
         waiting for it {:.3} ms a frame (under the queue's lock {:.3}, before a heap sync {:.3}, with a wrap entering {:.3}, the list full \
         {:.3}, a frame's end {:.3}), wraps and spans let go {:.1} a frame; self-checks {} in all, {:.3} ms a frame, slots found still naming a \
         wrap let go {}",
        if broken { ", OFF since its self-check failed" } else { "" },
        a(c[batch_said::VIEWS]),
        a(c[batch_said::WAITED]),
        ms(other[0]),
        a(steps),
        a(c[batch_said::STEPS + leave::SUBMISSION]),
        a(c[batch_said::STEPS + leave::HEAP_SYNC]),
        a(c[batch_said::STEPS + leave::ENTERING]),
        a(c[batch_said::STEPS + leave::FULL]),
        a(c[batch_said::STEPS + leave::FRAME]),
        ms(waits.iter().sum()),
        ms(waits[leave::SUBMISSION]),
        ms(waits[leave::HEAP_SYNC]),
        ms(waits[leave::ENTERING]),
        ms(waits[leave::FULL]),
        ms(waits[leave::FRAME]),
        a(c[batch_said::LET_GO]),
        c[batch_said::CHECKS],
        ms(other[1]),
        bad,
    )
}

/// The wrap holding most of `[lo, hi)`: its page-table id and the bytes it
/// holds there.
fn most_of(map: &BTreeMap<usize, Wrap>, lo: usize, hi: usize) -> Option<(u32, u32)> {
    map.range(..hi)
        .rev()
        .take_while(|&(&start, w)| start + w.len > lo)
        .filter_map(|(&start, w)| Some((w.id?, ((start + w.len).min(hi) - start.max(lo)) as u32)))
        .max_by_key(|&(_, bytes)| bytes)
}

/// The bytes of `[lo, hi)` a wrap holds, as runs in order, cut to it, wraps
/// that touch joined into one run.
fn wrapped_spans_in(map: &BTreeMap<usize, Wrap>, lo: usize, hi: usize) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    if lo >= hi {
        return out;
    }
    // Wraps never overlap: the one that starts at or before `lo` may reach into it.
    let first = map.range(..=lo).next_back().map_or(lo, |(&start, _)| start);
    for (&start, w) in map.range(first..hi) {
        let (a, b) = (start.max(lo), start.saturating_add(w.len).min(hi));
        if a >= b {
            continue;
        }
        match out.last_mut() {
            Some((_, end)) if *end == a => *end = b,
            _ => out.push((a, b)),
        }
    }
    out
}

/// mac (`VICTORY_METAL_DIRECT_READ=1`, from macbox-gdk 68188b2, 960466e): for
/// each of `ranges` (`[lo, hi)`; an empty one gives none) the bytes a wrap
/// holds now ([`wrapped_spans_in`]), all under one hold of the wraps' lock:
/// one for the textures a thread of a look's second phase goes through,
/// where a hold per texture had its threads take the lock in turn.
pub(crate) fn wrapped_spans_batch(ranges: &[(usize, usize)]) -> Vec<Vec<(usize, usize)>> {
    if ranges.iter().all(|&(lo, hi)| lo >= hi) {
        return ranges.iter().map(|_| Vec::new()).collect();
    }
    let map = WRAPS.read().unwrap_or_else(|e| e.into_inner());
    ranges.iter().map(|&(lo, hi)| wrapped_spans_in(&map, lo, hi)).collect()
}

/// mac (`VICTORY_MEMORY_LEDGER`, `super::ledger`): the line of the wraps this
/// module owns (made by the bridge, not views of a section's buffer): how
/// many and their bytes; those the GPU was never handed (`Wrap::touched`)
/// and no page table named (`super::pages`), "never used"; both by the
/// title's XMem kind of their memory (`kind`: protection and flags, none
/// for memory no `XMemVirtualAlloc` gave, ours) and with the protection's
/// 0x800 bit.
pub(crate) fn ledger_wraps_line(kind: impl Fn(usize) -> Option<(u32, u64)>) -> String {
    // (n, bytes, unused n, unused bytes) for: all; XMem CPU (flags & 3 == 1);
    // graphics (& 3 == 3); another XMem kind; none (ours); protection 0x800.
    const NAMES: [&str; 6] =
        ["all", "XMem CPU (flags & 3 = 1)", "XMem graphics (& 3 = 3)", "another XMem kind", "no XMem kind (ours, or past the kinds kept)", "protection with 0x800"];
    let mut c = [[0u64; 4]; 6];
    let mut add = |k: usize, len: u64, unused: bool| {
        c[k][0] += 1;
        c[k][1] += len;
        if unused {
            c[k][2] += 1;
            c[k][3] += len;
        }
    };
    {
        let map = WRAPS.read().unwrap_or_else(|e| e.into_inner());
        super::pages::with_exposed(|exposed| {
            for (&start, w) in map.iter().filter(|(_, w)| w.owned) {
                let unused = !w.touched.load(Ordering::Relaxed) && !w.id.is_some_and(exposed);
                let len = w.len as u64;
                add(0, len, unused);
                match kind(start) {
                    Some((protect, flags)) => {
                        add(match flags & 3 { 1 => 1, 3 => 2, _ => 3 }, len, unused);
                        if protect & 0x800 != 0 {
                            add(5, len, unused);
                        }
                    }
                    None => add(4, len, unused),
                }
            }
        });
    }
    let gib = |b: u64| b as f64 / (1u64 << 30) as f64;
    let mut l = String::from("memory ledger, wraps (owned; never used: the GPU never handed it and no page table named it):");
    for (name, [n, b, un, ub]) in NAMES.iter().zip(c) {
        l.push_str(&format!(" {name} {n} {:.3} GiB, never used {un} {:.3};", gib(b), gib(ub)));
    }
    // mac (`VICTORY_METAL_LAZY_WRAPS`): what was wrapped without residency
    // and what of it the GPU reached since the start (the "lazy wraps" line
    // has the kinds and the calls).
    let [made, made_b, resident, resident_b] = lazy_sections::wraps_figures();
    if made != 0 {
        l.push_str(&format!(
            " wrapped without residency (VICTORY_METAL_LAZY_WRAPS) {made} {:.3} GiB, of them made resident {resident} {:.3};",
            gib(made_b),
            gib(resident_b)
        ));
    }
    l
}

/// Tests: of the wrap that starts at `at`, its instance id, its buffer,
/// and, made without residency, whether it still waits and the calls made
/// for it; nothing is touched.
#[cfg(test)]
pub(crate) fn tests_wrap(at: usize) -> Option<(u64, Handle, Option<(bool, u64)>)> {
    let map = WRAPS.read().unwrap_or_else(|e| e.into_inner());
    map.get(&at).map(|w| (w.wrap_id, w.handle, w.lazy.as_ref().map(|l| (!l.resident(), l.calls()))))
}

/// (bytes wrapped now, wraps, wraps refused, ranges past their wrap,
/// lookups outside every wrap) so far.
pub(crate) fn counts() -> (u64, usize, u64, u64, u64) {
    let wraps = WRAPS.read().unwrap_or_else(|e| e.into_inner()).len();
    (
        WRAPPED.load(Ordering::Relaxed),
        wraps,
        REFUSED.load(Ordering::Relaxed),
        CROSSINGS.load(Ordering::Relaxed),
        MISSES.load(Ordering::Relaxed),
    )
}

/// mac (`VICTORY_XMEM_WRAPS`): a portion's views under one hold of the wraps' lock.
pub(crate) mod many;

/// mac (`VICTORY_METAL_STEP_PLACE`): the places in the pager's arena by the step's number.
pub(crate) mod step_place;

#[cfg(test)]
mod tests {
    use super::*;

    /// mac (`VICTORY_METAL_CORE_WAIT=1`): the wraps lock's line gives each
    /// wait per frame, its count and its longest, in the order writers, the
    /// span lookups' reads, the span under the read lock.
    /// `VICTORY_ARGS_LEAN=3`: a place worked out from a kept one is the kept one's object the distance on,
    /// only inside the wrap the kept one was found in, inside the object, and for the same title buffer
    /// (here none: then also in the same 16 MiB chunk); a range is kept once a wrap and found by its turn.
    /// `VICTORY_PIN_LAST=1`: an object found again is pinned once, as without it; the counts of the pins
    /// are the same, and they go when the pins are dropped. A set given to another keeps what it remembers
    /// true: what it remembers is still in it.
    /// `VICTORY_METAL_WRAP_CACHE=ring`: entering lets go the wraps released since the last entering and no
    /// other; all of them when the ring does not hold every one released, or the frame is another; a wrap
    /// that went and came again at the same addresses is found anew, as another object.
    #[test]
    fn a_kept_cache_lets_go_the_wraps_that_went() {
        let wrap = |start: u64, wrap_id: u64| CachedWrap { start, end: start + 0x1_0000, base_offset: 0, base_gpu: 0x9_0000_0000 + start, handle: 100 + wrap_id, id: Some(wrap_id as u32), wrap_id };
        let (a, b) = (0x7e10_0000_0000u64, 0x7e10_0001_0000u64);
        let none = |_: u64, _: u64| -> Option<Vec<u64>> { panic!("the ring is not read") };
        let mut k = KeptWraps::new();
        assert_eq!(k.enter_ring(5, 40, none), (true, false, 0));
        k.keep(a, wrap(a, 1));
        k.keep(b, wrap(b, 2));
        // (Both in their sets, the second also the one found last.)
        assert_eq!(k.find(a + 8, a + 16).map(|p| (p.wrap_id, p.wrap_offset)), Some((1, 8)));
        assert_eq!(k.find(b, b + 1).map(|p| p.wrap_id), Some(2));
        // Nothing released: nothing asked of the ring, nothing let go.
        assert_eq!(k.enter_ring(5, 40, none), (false, false, 0));
        // Another wrap went: both stay, with the places they had.
        assert_eq!(k.enter_ring(5, 41, |since, now| ((since, now) == (40, 41)).then(|| vec![9])), (false, false, 0));
        assert_eq!(k.find(a + 8, a + 16).map(|p| (p.wrap_id, p.gpu)), Some((1, 0x9_0000_0000 + a + 8)));
        assert!(k.find(b, b + 1).is_some());
        // The second went (it is the one found last and in its set: both entries go); the first stays.
        assert_eq!(k.enter_ring(5, 43, |since, now| ((since, now) == (41, 43)).then(|| vec![2, 7])), (false, false, 2));
        assert_eq!(k.find(b, b + 1), None);
        assert!(k.find(a, a + 1).is_some());
        // It came again at the same addresses, another object: found anew.
        k.keep(b, wrap(b, 3));
        assert_eq!(k.find(b, b + 1).map(|p| (p.wrap_id, p.handle)), Some((3, 103)));
        // More released than the ring holds: everything goes.
        assert_eq!(k.enter_ring(5, 43 + 257, |_, _| None), (false, true, 0));
        assert_eq!((k.find(a, a + 1), k.find(b, b + 1)), (None, None));
        k.keep(a, wrap(a, 1));
        // Another frame: everything goes, the ring not asked.
        assert_eq!(k.enter_ring(6, 300, none), (true, false, 0));
        assert_eq!(k.find(a, a + 1), None);
        assert_eq!(wrap_ring_of(Some("ring")), WrapRing::On);
        assert_eq!(wrap_ring_of(Some(" ring_check ")), WrapRing::Check);
        assert_eq!([wrap_ring_of(Some("1")), wrap_ring_of(None)], [WrapRing::Off; 2]);
        let line = wrap_ring_words(WrapRing::Check, 10.0, [10, 1, 250, 30_000, 0, 0, 90_000, 40_000, 120_000, 89_990, 7, 2, 1]);
        assert_eq!(
            line,
            "wrap cache by the ring (VICTORY_METAL_WRAP_CACHE=ring_check): emptied 1.0 times a frame for a new frame and 0.10 for more released than the ring holds, \
             entries put out by their wrap's number 25.0 a frame; lookups the ring's cache would have answered and the cache did not 3000 a frame, of them another place \
             than the lookup's 0 in all; of the cache's misses a ring's cache not emptied at a new frame would have answered 9000 a frame, one of 4096 sets \
             4000 a frame, one of 4096 sets not emptied at a new frame 12000 a frame (counts only: none gives a place); the first of them against the lookup: \
             the same place 8999 a frame, the same but for a pair's id 7 in all, the same but for the bytes to the object's end 2 in all, another place or none 1 in all; \
             wraps replaced with no release 0 in all"
        );
        // The answer of the cache not emptied at a new frame against the lookup's, by what differs.
        let kept = wrap(a, 1).place(a + 8, a + 16).unwrap();
        assert_eq!(kept_frames_against(kept, Some(kept)), ring_said::KEPT_SAME);
        assert_eq!(kept_frames_against(kept, Some(Place { id: Some(9), ..kept })), ring_said::KEPT_ID);
        assert_eq!(kept_frames_against(kept, Some(Place { left: kept.left + 0x1_0000, ..kept })), ring_said::KEPT_LEFT);
        assert_eq!(kept_frames_against(kept, Some(Place { id: None, left: kept.left + 0x1_0000, ..kept })), ring_said::KEPT_LEFT);
        assert_eq!(kept_frames_against(kept, Some(Place { handle: kept.handle + 1, ..kept })), ring_said::KEPT_OTHER);
        assert_eq!(kept_frames_against(kept, Some(Place { wrap_id: kept.wrap_id + 1, ..kept })), ring_said::KEPT_OTHER);
        assert_eq!(kept_frames_against(kept, None), ring_said::KEPT_OTHER);
        // The third counting cache: more sets, and a new frame lets nothing go.
        let mut both = KeptWraps::counting(4096, true);
        assert_eq!(both.enter_ring(5, 40, none), (true, false, 0));
        for i in 0..3u64 {
            both.keep(a + (i << 24), wrap(a + (i << 24), 10 + i));
        }
        assert_eq!(both.enter_ring(6, 40, none), (false, false, 0));
        assert!(both.find(a, a + 1).is_some());
        // The counting caches: one keeps what it holds over a new frame, one has more sets (two wraps 256 pages apart do not share a set).
        let mut over = KeptWraps::counting(WRAP_CACHE_SETS, true);
        assert_eq!(over.enter_ring(5, 40, none), (true, false, 0));
        over.keep(a, wrap(a, 1));
        assert_eq!(over.enter_ring(6, 40, none), (false, false, 0));
        assert!(over.find(a, a + 1).is_some(), "a new frame emptied the cache that keeps frames");
        let (mut narrow, mut wide) = (KeptWraps::new(), KeptWraps::counting(4096, false));
        for k in &mut [&mut narrow, &mut wide] {
            assert_eq!(k.enter_ring(5, 40, none), (true, false, 0));
            for i in 0..3u64 {
                k.keep(a + (i << 24), wrap(a + (i << 24), 10 + i));
            }
        }
        // (Three wraps 256 pages apart: one set of two in the cache of 256 sets, three sets in the wide one. The
        // one kept last is also the one found last, which answers by itself.)
        assert!(narrow.find(a, a + 1).is_none() && wide.find(a, a + 1).is_some());
    }

    #[test]
    fn the_last_pinned_object_is_not_pinned_again() {
        let count = |h: Handle| PIN_STATE.lock().unwrap().as_ref().and_then(|s| s.counts.get(&h).copied()).unwrap_or(0);
        // (Handles no test's wrap has: nothing is buried under them.)
        let (a, b) = (0x7e57_0000_0000_a001u64 as Handle, 0x7e57_0000_0000_a002u64 as Handle);
        for last in [false, true] {
            let (answers, pins) = collecting(|| [a, a, a, b, a, a, b].map(|h| collect_with(h, last)));
            assert_eq!(answers, [true, false, false, true, false, false, false], "remembering the last: {last}");
            assert!(pins.holds(a) && pins.holds(b));
            assert_eq!((count(a), count(b)), (1, 1));
            // Taken up again (a list's next method): the same object is still not pinned twice.
            let mut pins = pins;
            let again = collecting_into(&mut pins, || collect_with(b, last));
            assert!(!again);
            // Merged into another segment's pins that hold one of them: that one's second pin is let go.
            let (_, mut other) = collecting(|| collect_with(a, last));
            assert_eq!(count(a), 2);
            other.extend_from(pins);
            assert_eq!((count(a), count(b)), (1, 1));
            let again = collecting_into(&mut other, || [collect_with(a, last), collect_with(b, last)]);
            assert_eq!(again, [false, false]);
            drop(other);
            assert_eq!((count(a), count(b)), (0, 0));
        }
    }

    #[test]
    fn a_root_views_place_is_worked_out_inside_its_wrap() {
        let base = 0x7e00_4000_0000u64;
        let place = Place { handle: 77, offset: 0x1100, wrap_offset: 0x100, gpu: 0x9000_0100, left: 0x2f00, id: Some(5), wrap_id: 9 };
        // Found for base + 0x1100 in the wrap [base + 0x1000, base + 0x2000) of a span from base + 0x1000 on 0x3000 bytes.
        let r = KeptRange { first: base + 0x1000, first_end: base + 0x2000, va: base + 0x1100, place, buffer: None };
        assert_eq!(r.place_for(base + 0x1100), Some(place));
        assert_eq!(
            r.place_for(base + 0x1ff0),
            Some(Place { handle: 77, offset: 0x1ff0, wrap_offset: 0xff0, gpu: 0x9000_0ff0, left: 0x2010, id: Some(5), wrap_id: 9 })
        );
        assert_eq!(r.place_for(base + 0x1000).map(|p| (p.wrap_offset, p.gpu, p.left)), Some((0, 0x9000_0000, 0x3000)));
        // Outside the wrap (though inside the span), and before it.
        assert_eq!(r.place_for(base + 0x2000), None);
        assert_eq!(r.place_for(base + 0xfff), None);
        // A wrap across a 16 MiB line, with no title buffer: only the kept address' chunk.
        let line = (base + (16 << 20)) & !((16 << 20) - 1);
        let across = KeptRange { first: line - 0x1000, first_end: line + 0x1000, va: line - 0x10, place: Place { wrap_offset: 0xff0, left: 0x1010, ..place }, buffer: None };
        assert!(across.place_for(line - 0x20).is_some());
        assert_eq!(across.place_for(line + 0x20), None);
        // Under a title buffer the lookup's answer must be the kept one's.
        let under = KeptRange { buffer: Some((base, 0x10_0000)), ..r };
        assert_eq!(under.place_for(base + 0x1200), None, "no such buffer is registered");
        // Kept once a wrap, found while the turn is the same.
        let mut kept = RootsKept::new();
        let stamp = [1, 1, 1, 1];
        assert_eq!(kept.find(r.va, stamp), (None, false));
        kept.keep_range(stamp, r);
        kept.keep_range(stamp, KeptRange { va: base + 0x1200, ..r });
        assert_eq!(kept.ranges.iter().filter(|(_, r)| r.is_some()).count(), 1);
        assert_eq!(kept.in_range(base + 0x1800).map(|k| k.va), Some(base + 0x1100));
        assert!(kept.in_range(base + 0x2800).is_none());
        let _ = kept.find(r.va, [2, 1, 1, 1]);
        assert!(kept.in_range(base + 0x1800).is_none(), "another stamp: another turn");
    }

    #[test]
    fn the_wraps_lock_line_gives_each_wait_a_frame_with_its_count_and_longest() {
        let line = wraps_wait_text(10, [[30_000_000, 4, 20_000_000], [1_000_000, 200, 500_000], [0, 0, 0]]);
        assert_eq!(
            line,
            "wraps lock (10 frames): writers waited 3.000 ms a frame in 4 (longest 20.00 ms); the span lookups waited to read \
             0.100 ms a frame in 200 (longest 0.50 ms), and looked for or wrapped a span with the read lock held 0.000 ms a frame in 0 \
             (longest 0.00 ms)"
        );
        // No frame counted yet: as one.
        assert!(wraps_wait_text(0, [[2_000_000, 1, 2_000_000], [0; 3], [0; 3]]).contains("(1 frames): writers waited 2.000 ms a frame in 1"));
    }

    #[test]
    fn the_wraps_lock_reads_line_names_each_source_and_the_long_waits() {
        let mut reads = [[[0u64; 4]; 2]; reads_from::COUNT];
        reads[usize::from(reads_from::SUBMISSION)][0] = [1000, 5_000_000, 3, 2_000_000];
        reads[usize::from(reads_from::HEAPS)][1] = [20, 10_000, 0, 0];
        let line = wraps_reads_text(10, reads, [2, 4_000_000], [1410, 26_000_000, 5, 9_000_000], [125, 640], None);
        assert_eq!(
            line,
            "wraps lock reads by source (10 frames; ms a frame, summed over the threads): recording: ranges 0 a frame, 0.000 ms, of \
             them from 50 us on 0 in all, 0.000 ms; root views 0 a frame, 0.000 ms, of them from 50 us on 0 in all, 0.000 ms; \
             submission: ranges 100 a frame, 0.500 ms, of them from 50 us on 3 in all, 0.200 ms; root views 0 a frame, 0.000 ms, of \
             them from 50 us on 0 in all, 0.000 ms; heap sync: ranges 0 a frame, 0.000 ms, of them from 50 us on 0 in all, 0.000 ms; \
             root views 2 a frame, 0.001 ms, of them from 50 us on 0 in all, 0.000 ms; writers' waits from 50 us on 2 in all, 0.400 ms; \
             writers held it 141.0 times a frame, 2.600 ms, of them from 50 us on 5 in all, 0.900 ms; places may have moved 12.5 times \
             a frame, wraps or spans went 64.0 times a frame"
        );
    }

    #[test]
    fn the_wraps_lock_reads_line_ends_with_the_kept_root_views_when_they_are_kept() {
        let reads = [[[0u64; 4]; 2]; reads_from::COUNT];
        let line = wraps_reads_text(10, reads, [0; 2], [0; 4], [0; 2], Some((2, [30_000, 3000, 7, 125, 40, 15], [0; 6])));
        assert!(
            line.ends_with(
                "wraps or spans went 0.0 times a frame; root views kept between lists (VICTORY_METAL_ROOT_KEEP=2): found 3000 a \
                 frame, looked up 300 a frame, found and looked up after all (the places moved meanwhile) 7 in all, the kept ones let \
                 go 12.5 times a frame (the title's buffers changed 4.0 times a frame, of them \
                 one came or went 1.5 times a frame)"
            ),
            "{line}"
        );
        // `VICTORY_ARGS_LEAN=3` and `=check`: the places worked out from a wrap's range, said only when there are any.
        assert!(!line.contains("worked out"), "{line}");
        let line = wraps_reads_text(10, reads, [0; 2], [0; 4], [0; 2], Some((2, [30_000, 3000, 7, 125, 40, 15], [20_000, 5000, 3, 0, 2, 4])));
        assert!(
            line.ends_with("checked against the lookup: the same place 500 a frame, the same but for a pair's id given since 2 in all, another object over the same memory 3 in all, the object went while it was compared (the stamp another after the lookup) 4 in all, another place in the same object or an object that went, the stamp the same 0 in all (given is counted with VICTORY_METAL_CORE_WAIT=1)")
                && line.contains("(VICTORY_ARGS_LEAN=3, check): given 2000 a frame"),
            "{line}"
        );
    }

    #[test]
    fn the_root_views_are_kept_only_when_asked_and_by_the_buffers_bounds_with_two() {
        assert_eq!(root_keep_rule(None), RootKeep::Off);
        assert_eq!(root_keep_rule(Some("0")), RootKeep::Off);
        assert_eq!(root_keep_rule(Some("3")), RootKeep::Lookups);
        assert_eq!(root_keep_rule(Some("1")), RootKeep::Lookups);
        assert_eq!(root_keep_rule(Some(" 2 ")), RootKeep::Bounds);
    }

    #[test]
    fn a_kept_root_view_counts_until_the_stamp_is_another() {
        let place = |n: u64| Place { handle: n, offset: n, wrap_offset: 0, gpu: n, left: 16, id: None, wrap_id: n };
        let mut kept = RootsKept::new();
        let (a, b) = ([1, 1, 5, 1], [2, 1, 5, 1]);
        // Nothing yet, and nothing went.
        assert_eq!(kept.find(0x1000, a), (None, false));
        kept.keep(0x1000, a, place(1));
        assert_eq!(kept.find(0x1000, a), (Some(place(1)), false));
        assert_eq!(kept.find(0x1010, a), (None, false));
        // Found under a stamp that is the cache's no longer: not kept.
        kept.keep(0x1010, b, place(2));
        assert_eq!(kept.find(0x1010, a), (None, false));
        // Another stamp (an epoch, the frame): all of it goes, once.
        assert_eq!(kept.find(0x1000, b), (None, true));
        assert_eq!(kept.find(0x1000, b), (None, false));
        kept.keep(0x1000, b, place(3));
        assert_eq!(kept.find(0x1000, b), (Some(place(3)), false));
        // (The title's buffers' epoch.)
        assert_eq!(kept.find(0x1000, [2, 1, 5, 2]), (None, true));
        assert_eq!(kept.find(0x1000, [2, 1, 6, 2]), (None, true));
        // Three addresses of one set: the two asked for last stay.
        let c = [2, 1, 6, 2];
        let same = |i: u64| 0x2000 + (i << 24);
        assert_eq!(RootsKept::set(same(0)), RootsKept::set(same(1)));
        assert_eq!(RootsKept::set(same(0)), RootsKept::set(same(2)));
        kept.keep(same(0), c, place(10));
        kept.keep(same(1), c, place(11));
        assert_eq!(kept.find(same(0), c), (Some(place(10)), false));
        kept.keep(same(2), c, place(12));
        assert_eq!(kept.find(same(1), c), (None, false));
        assert_eq!(kept.find(same(0), c), (Some(place(10)), false));
        assert_eq!(kept.find(same(2), c), (Some(place(12)), false));
    }

    #[test]
    fn a_threads_reads_of_the_wraps_are_counted_as_what_it_does_and_then_as_before() {
        let now = || READS_FROM.with(std::cell::Cell::get);
        assert_eq!(now(), reads_from::RECORDING);
        {
            let _submitting = ReadsFrom::submission();
            assert_eq!(now(), reads_from::SUBMISSION);
            {
                let _heaps = ReadsFrom::of(reads_from::HEAPS);
                assert_eq!(now(), reads_from::HEAPS);
            }
            assert_eq!(now(), reads_from::SUBMISSION);
        }
        assert_eq!(now(), reads_from::RECORDING);
    }

    #[test]
    fn the_views_enter_without_the_lock_in_half_the_frames_only_when_asked() {
        assert_eq!(view_nolock_rule(false, None), ViewNolock::Off);
        assert_eq!(view_nolock_rule(false, Some("view_nolock")), ViewNolock::Off);
        assert_eq!(view_nolock_rule(true, None), ViewNolock::On);
        assert_eq!(view_nolock_rule(true, Some("delay")), ViewNolock::On);
        assert_eq!(view_nolock_rule(true, Some(" view_nolock ")), ViewNolock::Halves);
    }

    fn a_wrap(at: usize, len: usize, gpu: u64) -> Wrap {
        Wrap {
            len,
            handle: at as u64,
            base_offset: 0,
            gpu,
            id: Some(at as u32 >> 16),
            wrap_id: at as u64,
            owned: true,
            touched: AtomicBool::new(false),
            lazy: None,
        }
    }

    /// A table of its own (with the page directory where this thread's
    /// `VICTORY_METAL_WRAP_DIR` is on).
    fn map(wraps: &[(usize, usize, u64)]) -> WrapsTable {
        let mut table = WrapsTable::new();
        for &(at, len, gpu) in wraps {
            table.insert(at, a_wrap(at, len, gpu));
        }
        table
    }

    /// mac (`VICTORY_METAL_DIRECT_READ=1`, from macbox-gdk 68188b2): the bytes
    /// of a range that wraps hold are runs cut to the range, wraps that touch
    /// joined, a gap between wraps left out, and none where no wrap is.
    /// An unmapping's wait for the GPU: with a command buffer failed long
    /// before, it still waits for the work to finish, however long past the
    /// 200 ms it used to give up after; it is left for a failure that comes
    /// while it waits, and after its limit if nothing finishes.
    #[test]
    fn a_wait_for_the_gpu_is_not_left_for_an_old_failure() {
        use std::time::{Duration, Instant};
        let started = Instant::now();
        let done_after = |ms: u64| move || if started.elapsed() >= Duration::from_millis(ms) { 7 } else { 6 };
        let never = |_: Duration| -> u64 { panic!("the event is not waited for after a failure") };
        // One failure, before the wait: polled until the work is done.
        assert_eq!(wait_until(7, done_after(350), || 1, never, Duration::from_secs(2)), Ended::Finished);
        assert!(started.elapsed() >= Duration::from_millis(350));
        // A failure while it waits.
        let from = Instant::now();
        let failing = || if from.elapsed() >= Duration::from_millis(30) { 2 } else { 1 };
        assert_eq!(wait_until(9, || 6, failing, never, Duration::from_secs(2)), Ended::Failed);
        assert!(from.elapsed() < Duration::from_millis(500));
        // Nothing finishes: the limit.
        let from = Instant::now();
        assert_eq!(wait_until(9, || 6, || 1, never, Duration::from_millis(60)), Ended::GaveUp);
        assert!(from.elapsed() >= Duration::from_millis(60));
        // No failure ever: by the event, as long as it takes.
        let waits = std::cell::Cell::new(0);
        let by_event = |_: Duration| {
            waits.set(waits.get() + 1);
            if waits.get() == 3 { 9 } else { 6 }
        };
        assert_eq!(wait_until(9, || 6, || 0, by_event, Duration::ZERO), Ended::Finished);
        assert_eq!(waits.get(), 3);
        assert_eq!(wait_until(5, || 6, || 3, never, Duration::ZERO), Ended::Finished, "done already");
    }

    #[test]
    fn the_wrapped_spans_of_a_range_are_its_wraps_joined_and_cut_to_it() {
        const P: usize = 0x1_0000;
        // Three pages wrapped one by one, a gap of a page, a page more, and one far on.
        let table = map(&[(P, P, 1), (2 * P, P, 2), (3 * P, P, 3), (5 * P, P, 4), (9 * P, 2 * P, 5)]);
        assert_eq!(wrapped_spans_in(&table, P, 4 * P), [(P, 4 * P)], "wraps that touch are one run");
        assert_eq!(wrapped_spans_in(&table, P + 0x100, 3 * P + 0x200), [(P + 0x100, 3 * P + 0x200)], "cut to the range");
        assert_eq!(wrapped_spans_in(&table, 0, 7 * P), [(P, 4 * P), (5 * P, 6 * P)], "the gap is left out");
        assert_eq!(wrapped_spans_in(&table, 3 * P + 0x800, 5 * P + 0x800), [(3 * P + 0x800, 4 * P), (5 * P, 5 * P + 0x800)]);
        assert!(wrapped_spans_in(&table, 4 * P, 5 * P).is_empty(), "nothing wrapped");
        assert!(wrapped_spans_in(&table, 6 * P, 9 * P).is_empty());
        assert_eq!(wrapped_spans_in(&table, 10 * P, 12 * P), [(10 * P, 11 * P)], "a wrap that begins before the range");
        assert!(wrapped_spans_in(&table, 2 * P, 2 * P).is_empty(), "an empty range");
        assert!(wrapped_spans_in(&table, 3 * P, 2 * P).is_empty());
    }

    /// mac (`VICTORY_METAL_WRAP_DIR=1`, from macbox-gdk f69e6ff): through the
    /// page directory every address finds the wrap the tree finds, and every
    /// start the wrap that starts there: wraps of whole pages, of several,
    /// smaller than a page and sharing one, across a chunk's end; and again
    /// after wraps went, a shared page's last wrap found without the tree.
    #[test]
    fn the_page_directory_finds_what_the_tree_finds() {
        use crate::metal::streaming::{Switch, test_set};
        const PAGE: usize = 1 << DIR_PAGE_SHIFT;
        let chunk = DIR_CHUNK_PAGES * PAGE;
        let wraps = [
            (PAGE, 2 * PAGE, 0x9000_0000),
            // Two wraps on one page, and one that begins on it and runs on.
            (5 * PAGE, 0x4000, 0x7000_0000),
            (5 * PAGE + 0x8000, 0x4000, 0x7100_0000),
            (5 * PAGE + 0xc000, PAGE, 0x7200_0000),
            // Not page-aligned, a page and a half.
            (9 * PAGE + 0x1000, PAGE + 0x8000, 0x6000_0000),
            // Across the end of a chunk, and far away.
            (chunk - PAGE, 3 * PAGE, 0x5000_0000),
            (7 * chunk + 3 * PAGE, PAGE, 0x4000_0000),
        ];
        let same = |tree: &WrapsTable, paged: &WrapsTable, what: &str| {
            assert!(tree.dir.is_none() && paged.dir.is_some());
            let mut ends: Vec<usize> = wraps.iter().flat_map(|&(at, len, _)| [at, at + len]).collect();
            ends.extend([0, PAGE, 4 * PAGE, chunk, 8 * chunk]);
            for &edge in &ends {
                for va in [edge.saturating_sub(PAGE), edge.saturating_sub(1), edge, edge + 1, edge + 0x7fff, edge + PAGE] {
                    assert_eq!(paged.holding(va, false), tree.holding(va, false), "{what}: the wrap holding {va:#x}");
                    assert_eq!(paged.starts(va), tree.starts(va), "{what}: the wrap starting at {va:#x}");
                }
            }
        };
        let tree = {
            let _off = test_set(Switch::WrapDir, false);
            map(&wraps)
        };
        let paged = {
            let _on = test_set(Switch::WrapDir, true);
            map(&wraps)
        };
        same(&tree, &paged, "all wraps");
        assert_eq!(paged.holding(5 * PAGE + 0x9000, false).map(|w| w.gpu), Some(0x7100_0000), "a shared page, by the tree");
        assert_eq!(paged.holding(5 * PAGE + 0x5000, false), None, "a gap in a shared page");
        let (mut tree, mut paged) = (tree, paged);
        for gone in [5 * PAGE, 5 * PAGE + 0xc000, chunk - PAGE, PAGE] {
            assert_eq!(tree.remove(&gone).map(|w| w.gpu), paged.remove(&gone).map(|w| w.gpu));
            same(&tree, &paged, "after a wrap went");
        }
        let dir = paged.dir.as_ref().unwrap();
        let slot = &dir[&0].slots[5];
        assert!(slot.wraps == DirWraps::One && slot.held.start == 5 * PAGE + 0x8000, "the shared page holds one wrap again");
        assert!(!dir.contains_key(&((chunk / PAGE) >> DIR_CHUNK_SHIFT)), "a chunk goes with its last wrap");
        for (at, ..) in wraps {
            let _ = (tree.remove(&at), paged.remove(&at));
        }
        assert!(paged.dir.as_ref().unwrap().is_empty() && paged.is_empty(), "nothing is left of the directory");
    }

    /// Wraps scattered over more chunks of addresses than the directory may
    /// hold: it is given up, and every wrap is found through the tree.
    #[test]
    fn a_page_directory_of_too_many_chunks_is_given_up() {
        use crate::metal::streaming::{Switch, test_set};
        let _on = test_set(Switch::WrapDir, true);
        let chunk = DIR_CHUNK_PAGES << DIR_PAGE_SHIFT;
        let wraps: Vec<(usize, usize, u64)> = (1..=DIR_CHUNKS_MOST + 1).map(|k| (k * chunk, 0x1_0000, (k as u64) << 32)).collect();
        let mut m = map(&wraps[..DIR_CHUNKS_MOST]);
        assert_eq!(m.dir.as_ref().map(|d| d.len()), Some(DIR_CHUNKS_MOST));
        let (at, len, gpu) = wraps[DIR_CHUNKS_MOST];
        m.insert(at, a_wrap(at, len, gpu));
        assert!(m.dir.is_none() && m.given_up, "one chunk too many");
        for &(at, _, gpu) in &wraps {
            assert_eq!(find(&m, at + 0x8000).map(|p| p.gpu), Some(gpu + 0x8000));
        }
        m.insert(0x1_0000, a_wrap(0x1_0000, 0x1_0000, 7));
        assert!(m.dir.is_none(), "and not begun again");
        assert_eq!(m.starts(0x1_0000), Some(0x1_0000));
    }

    /// A lookup that hands a wrap out marks it (`Wrap::touched`, what an
    /// unmapping waits for the GPU by), through the page directory too.
    #[test]
    fn a_lookup_through_the_directory_marks_its_wrap_as_handed_out() {
        use crate::metal::streaming::{Switch, test_set};
        let _on = test_set(Switch::WrapDir, true);
        let m = map(&[(0x1_0000, 0x2_0000, 0x9000_0000)]);
        assert!(m.holding(0x1_8000, false).is_some());
        assert!(!m[&0x1_0000].touched.load(Ordering::Acquire), "looked at only");
        assert_eq!(find(&m, 0x2_8000).map(|p| (p.gpu, p.left)), Some((0x9001_8000, 0x8000)));
        assert!(m[&0x1_0000].touched.load(Ordering::Acquire), "handed out");
        assert_eq!(find(&m, 0x2_8000).map(|p| p.wrap_offset), Some(0x1_8000), "and again, the page marked");
    }

    /// mac (`VICTORY_METAL_WRAP_CACHE=1`, from macbox-gdk f69e6ff): the kept
    /// cache gives a wrap's places while its generation lasts: the wrap found
    /// last, two wraps a set (a third puts out the one found first), nothing
    /// once a wrap went or the frame is another.
    #[test]
    fn the_kept_cache_holds_two_wraps_a_set_until_a_wrap_goes() {
        let wrap = |start: u64, gpu: u64| CachedWrap {
            start,
            end: start + 0x1_0000,
            base_offset: 0x100,
            base_gpu: gpu,
            handle: start,
            id: Some(7),
            wrap_id: start,
        };
        let stride = (WRAP_CACHE_SETS as u64) << 16;
        let (a, b, c) = (0x1000_0000u64, 0x1000_0000 + stride, 0x1000_0000 + 2 * stride);
        let mut kept = KeptWraps::new();
        kept.enter(5, 100);
        assert!(kept.find(a + 0x400, a + 0x500).is_none(), "empty");
        kept.keep(a + 0x400, wrap(a, 0x9000_0000));
        let p = kept.find(a + 0x400, a + 0x500).expect("the wrap found last");
        assert_eq!((p.gpu, p.offset, p.wrap_offset, p.left, p.id), (0x9000_0400, 0x500, 0x400, 0xfc00, Some(7)));
        assert!(kept.find(a + 0xff00, a + 0x1_0100).is_none(), "a range past the wrap's end");
        kept.keep(b, wrap(b, 0x8000_0000));
        assert_eq!(kept.find(a, a + 1).map(|p| p.gpu), Some(0x9000_0000), "the set's second");
        assert_eq!(kept.find(b + 8, b + 9).map(|p| p.gpu), Some(0x8000_0008));
        // A third wrap of the set puts out the one found first of the two (a: b was found after it).
        kept.keep(c, wrap(c, 0x7000_0000));
        assert_eq!(kept.find(b, b + 1).map(|p| p.gpu), Some(0x8000_0000));
        assert_eq!(kept.find(c, c + 1).map(|p| p.gpu), Some(0x7000_0000));
        assert!(kept.find(a, a + 1).is_none(), "put out");
        // The same wrap found again takes its own entry.
        kept.keep(c + 0x10, wrap(c, 0x7000_0000));
        assert_eq!(kept.find(b, b + 1).map(|p| p.gpu), Some(0x8000_0000), "the other stays");
        kept.enter(5, 100);
        assert_eq!(kept.find(c, c + 1).map(|p| p.gpu), Some(0x7000_0000), "kept from one entry to the next");
        kept.enter(6, 100);
        assert!(kept.find(c, c + 1).is_none() && kept.find(b, b + 1).is_none(), "a wrap went");
        kept.keep(b, wrap(b, 0x8000_0000));
        kept.enter(6, 101);
        assert!(kept.find(b, b + 1).is_none(), "another frame");
    }

    #[test]
    fn an_address_finds_its_wrap_its_offset_and_what_is_left() {
        let m = map(&[(0x1_0000, 0x2_0000, 0x9000_0000), (0x5_0000, 0x1_0000, 0x7000_0000)]);
        assert_eq!(
            find(&m, 0x1_8000),
            Some(Place {
                handle: 0x1_0000,
                offset: 0x8000,
                wrap_offset: 0x8000,
                gpu: 0x9000_8000,
                left: 0x1_8000,
                id: Some(1),
                wrap_id: 0x1_0000,
            })
        );
        assert_eq!(find(&m, 0x5_0000).map(|p| p.gpu), Some(0x7000_0000));
        assert_eq!(find(&m, 0x3_0000), None, "past the first wrap's end");
        assert_eq!(find(&m, 0x8000), None, "before every wrap");
    }

    #[test]
    fn a_page_goes_to_the_wrap_holding_most_of_it() {
        let m = map(&[(0x1_0000, 0x1_8000, 0), (0x2_c000, 0x4000, 0), (0x3_0000, 0x1_0000, 0)]);
        assert_eq!(most_of(&m, 0x2_0000, 0x3_0000), Some((0x1, 0x8000)), "32 KiB of the page beats 16 KiB");
        assert_eq!(most_of(&m, 0x3_0000, 0x4_0000), Some((0x3, 0x1_0000)));
        assert_eq!(most_of(&m, 0x5_0000, 0x6_0000), None);
    }

    #[test]
    fn a_longer_span_from_the_same_start_does_not_orphan_the_shorter_one() {
        let name = "a_longer_span_from_the_same_start_does_not_orphan_the_shorter_one";
        if super::super::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        }
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        // SAFETY: three contiguous 64 KiB pages we wrap separately.
        let base = unsafe { VirtualAlloc(std::ptr::null(), 3 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(base, 0);
        for k in 0..3 {
            wrap(base + (k << 16), 1 << 16);
        }
        let short = translate(base as u64, 2 << 16).expect("2-page span");
        let long = translate(base as u64, 3 << 16).expect("3-page span");
        assert_ne!(short.handle, long.handle, "longer range made a second span");
        {
            let spans = SPANS.read().unwrap_or_else(|e| e.into_inner());
            assert!(spans.contains_key(&(base, 2 << 16)), "shorter span stays tracked");
            assert!(spans.contains_key(&(base, 3 << 16)), "longer span is tracked");
        }
        unwrap(base, 3 << 16);
        {
            let spans = SPANS.read().unwrap_or_else(|e| e.into_inner());
            assert!(!spans.contains_key(&(base, 2 << 16)), "shorter span removed on unwrap");
            assert!(!spans.contains_key(&(base, 3 << 16)), "longer span removed on unwrap");
        }
        // SAFETY: ours, no longer used.
        unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
    }

    #[test]
    fn metal_physical_heap_remaps_slices_coalesces_virtual_spans_and_isolates_unmaps() {
        let name = "metal_physical_heap_remaps_slices_coalesces_virtual_spans_and_isolates_unmaps";
        let Some(m) = super::super::metal() else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        if !crate::watch::rosetta() {
            println!("SKIPPED {name}: requires Rosetta mach_vm_remap");
            return;
        }
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        const PAGE: usize = 64 << 10;
        let heap = crate::alias::MetalPhysicalHeap::new(4 * PAGE).expect("MetalPhysicalHeap");
        // SAFETY: fresh 4-page VA range to remap onto `heap`.
        let base = unsafe { VirtualAlloc(std::ptr::null(), 4 * PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(base, 0);
        // SAFETY: fresh output buffer to receive GPU blit.
        let dst = unsafe { VirtualAlloc(std::ptr::null(), 4 * PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(dst, 0);
        wrap(dst, 4 * PAGE);

        for k in 0..4 {
            // SAFETY: `base + k * PAGE` is our committed view, `heap` outlives it.
            assert!(unsafe { heap.alias_view(base + k * PAGE, k * PAGE, PAGE) }, "alias_view page {k}");
            let (handle, off, gpu) = heap.slice(k * PAGE);
            wrap_slice(base + k * PAGE, PAGE, handle, off, gpu);
            // Write distinct sentinel into each page through title VA.
            // SAFETY: inside `base`.
            unsafe { ((base + k * PAGE) as *mut u32).write_volatile(0xa500_0000 | k as u32) };
        }

        // Translating across all 4 contiguous slices of one section must coalesce
        // into a virtual span without creating a new Metal buffer wrap.
        let whole = translate(base as u64, (4 * PAGE) as u64).expect("coalesced virtual span");
        assert!(
            SPANS.read().unwrap().get(&(base, 4 * PAGE)).is_some_and(|w| !w.owned),
            "virtual span must not create an owned Metal span"
        );
        let (sec_handle, _, sec_gpu) = heap.slice(0);
        assert_eq!(whole.handle, sec_handle);
        assert_eq!(whole.offset, 0);
        assert_eq!(whole.gpu, sec_gpu);
        assert_eq!(whole.left, 4 * PAGE);

        // GPU blit from the coalesced virtual span must see CPU writes across all 4 pages.
        let dst_place = translate(dst as u64, (4 * PAGE) as u64).expect("dst wrap");
        let mut s = super::super::Stream::default();
        s.copy((whole.handle, whole.offset), (dst_place.handle, dst_place.offset), (4 * PAGE) as u64);
        let serial = m.submit(&mut s).expect("submit blit");
        assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial);
        for k in 0..4 {
            // SAFETY: inside `dst`, GPU finished.
            let got = unsafe { ((dst + k * PAGE) as *const u32).read_volatile() };
            assert_eq!(got, 0xa500_0000 | k as u32, "page {k} GPU readback mismatch");
        }

        // Unmapping page 0 must remove page 0 and the virtual span, while leaving
        // page 1..3 intact and still readable on the GPU.
        let p1_before = translate((base + PAGE) as u64, PAGE as u64).expect("page 1 before");
        unwrap(base, PAGE);
        assert!(translate(base as u64, PAGE as u64).is_none(), "page 0 unmapped");
        let p1_after = translate((base + PAGE) as u64, PAGE as u64).expect("page 1 stays mapped");
        assert_eq!(p1_after.wrap_id, p1_before.wrap_id, "page 1 wrap_id preserved");
        assert_eq!(p1_after.offset, PAGE as u64);
        assert_eq!(p1_after.wrap_offset, 0, "slice wrap_offset is relative to slice start, not section");

        // Detaching page 0 via `metal_detach_view` replaces it with zeroed private
        // pages without disturbing the backing Metal heap or sibling page 1.
        // SAFETY: `base..base + PAGE` is inside our committed allocation.
        assert!(unsafe { crate::alias::metal_detach_view(base, PAGE) }, "metal_detach_view");
        // SAFETY: `base`, `base + PAGE`, and `heap.cpu_address()` are live readable memory.
        unsafe {
            assert_eq!((base as *const u32).read_volatile(), 0, "detached page is zeroed");
            (base as *mut u32).write_volatile(0xdead_beef);
            assert_eq!((heap.cpu_address() as *const u32).read_volatile(), 0xa500_0000, "heap isolated after detach");
            assert_eq!(((base + PAGE) as *const u32).read_volatile(), 0xa500_0001, "sibling page still aliased");
        }

        unwrap(base + PAGE, 3 * PAGE);
        unwrap(dst, 4 * PAGE);
        drop(heap);
        // SAFETY: ours, no longer used.
        unsafe {
            VirtualFree(base as *mut _, 0, MEM_RELEASE);
            VirtualFree(dst as *mut _, 0, MEM_RELEASE);
        }
    }

    /// A wrap is marked as handed to GPU work only through `Wrap::used`,
    /// which also sees to a buffer made without residency
    /// (`VICTORY_METAL_LAZY_WRAPS`): the mark is stored nowhere else in
    /// this file but for the directory's own page mark.
    #[test]
    fn a_wrap_is_marked_touched_only_through_used() {
        let source = include_str!("memory.rs");
        let needle = concat!("touched.store(", "true");
        let stores: Vec<&str> = source.lines().filter(|l| l.contains(needle)).map(str::trim).collect();
        assert_eq!(
            stores,
            [concat!("self.touched.store(", "true, Ordering::Release);"), concat!("slot.touched.store(", "true, Ordering::Release);")],
            "a new store of the mark: call `Wrap::used` there instead"
        );
    }
}
