//! mac (`VICTORY_METAL_ALIAS_SHARE=1`, off by default; the memory levers' plan,
//! lever C): the title's pool of render targets on Metal: its targets share
//! GPU memory where the title has them share physical pages.
//!
//! The title's render targets, the other textures its passes write and its
//! pass-lifetime buffers lie in one reservation, the pool, whose address
//! pages show few physical pages: resources whose passes do not overlap are
//! given the same pages. This backend makes one Metal texture for each
//! texture memory (`super::texture`), so the targets hold what their
//! addresses come to, not what the pages do (the "rt heaps" of the memory
//! lines).
//!
//! **The design** (winmac's, GPL-3.0, crates/winmac-gpu/src/metal/poolheap.rs,
//! whose scheme and packing this is, written for this tree; its census and
//! its governor's figures are not here): which reservation is the pool
//! ([`reservation`]: the three arguments only the pool's reservation has),
//! the members ([`member`], [`gone`]: the title's textures at addresses in
//! it), the physical pages under each from `victory_hle`
//! ([`mapped_pages_from`]), and the packing ([`pack`]): largest first, each
//! at the lowest offset where everything it would overlap shares a page
//! with it. Two members the title does not have share a page never overlap,
//! however far apart their passes are, so the title's own rule is enough:
//! it takes a resource into use with a discard or a clear, and what a
//! resource holds is undefined once another on its pages was written.
//!
//! **On Metal:** the heap is a placement heap and a member a texture made at
//! an offset in it (`Metal::placement_heap`, `Metal::placed_texture`, the
//! bridge's entry 30); Metal has two textures whose ranges meet share that
//! memory. Sizes and alignments are the device's. Buffers are not placed:
//! a buffer of the pool is the title's own pages wrapped.
//!
//! **With the switch:** the layout of a placement of the pool is made at the
//! first target asked for in it ([`place`], from `super::texture`'s making
//! of a texture): every target the title has made at an address of the pool
//! since it reserved it, its size and alignment from the device, the
//! physical pages under it, the packing, and one placement heap of what
//! that comes to. A target made after the layout, or one that takes more
//! than was laid out for its address, gets memory of its own as before
//! (counted), and so does every kind that is no target. A placed texture
//! holds its heap ([`PoolHeap`]); the heap goes back to the system with the
//! last texture in it.
//!
//! **The pool reserved again** (the title gives it back and reserves it
//! again at a change of its settings, with other pages under its
//! addresses): a texture placed for an earlier placement must not be found
//! for a resource of the new one, since what it overlaps is no longer what
//! shares its pages. `super::texture` makes such a texture again, at its
//! place in the new layout, when it is asked for, and lets the old ones go
//! once nothing holds them ([`stale`]). The new layout is made in the heap
//! there is, if it fits (a heap of its own for each placement stood beside
//! the old one for good in winmac's first version).
//!
//! `VICTORY_METAL_ALIAS_SHARE_SKIP=<bits>` (diagnostics, for finding which
//! kind of target a fault of the picture comes from; winmac saw coloured
//! noise on skin in some runs and did not explain it) leaves kinds out of
//! the layout: 1 depth targets, 2 targets made for unordered access, 4
//! targets with more than one level, 8 plain render targets (none of the
//! three), 16 those of 3840 texels or wider.
//!
//! Lock order: [`STATE`] is taken under `super::texture`'s table lock by a
//! texture's making; under it only `victory_hle`'s page table is asked,
//! without waiting.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use super::{Handle, TextureArgs};
use crate::resource::ResourceDesc;

const PAGE: usize = 64 << 10;

/// How the title reserves its pool of render targets:
/// `XMemVirtualAlloc(0, size, MEM_RESERVE | 64 KiB pages, 0x23, 0x2404)`,
/// the only one of its calls with these three (winmac's finding for the
/// same executable [to be confirmed here by the "XMem reservation" lines]).
const POOL: (u32, u64, u32) = (0x2040_2000, 0x23, 0x2404);

/// The pool's reservations now (start, end), and the bounds of them all for
/// a look without the lock.
static RANGES: RwLock<Vec<(usize, usize)>> = RwLock::new(Vec::new());
static LOW: AtomicUsize = AtomicUsize::new(usize::MAX);
static HIGH: AtomicUsize = AtomicUsize::new(0);
/// How many times the title has reserved its pool: once at its start and
/// once each time it gives it back and reserves it again.
static PLACEMENTS: AtomicU64 = AtomicU64::new(0);

/// `VICTORY_METAL_ALIAS_SHARE=1` (off unless set): the pool's render
/// targets share memory where the title has them share pages.
pub(crate) fn share() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = super::on() && crate::switch::on("VICTORY_METAL_ALIAS_SHARE");
        if on {
            tracing::info!(
                skip = skip_bits(),
                "VICTORY_METAL_ALIAS_SHARE: the render targets of the title's pool are placed in one Metal heap and share \
                 memory where the title has them share pages"
            );
        }
        on
    })
}

/// `victory_hle` reserved `[base, base + len)` for the title's
/// `XMemVirtualAlloc(.., kind, flags, protect)` (as the title gave them);
/// `title_placed`: at an address the title named. The pool's reservation is
/// noted; any other at an address of our choosing cuts what it covers out
/// of the pool's ranges (the pool that held those addresses was given
/// back). Nothing without the switch.
pub fn reservation(base: usize, len: usize, kind: u32, flags: u64, protect: u32, title_placed: bool) {
    let is_pool = (kind, flags, protect) == POOL;
    if (title_placed && !is_pool) || !share() {
        return;
    }
    let end = base.saturating_add(len);
    if !is_pool && (HIGH.load(Relaxed) <= base || end <= LOW.load(Relaxed)) {
        return;
    }
    let mut ranges = RANGES.write().unwrap_or_else(|e| e.into_inner());
    if is_pool {
        // The members of the pool before this one are not this one's, at whatever addresses it is reserved (the
        // title may get the same ones back): the title makes this pool's objects from here on. The count and the
        // members change under the state's lock, where `place` reads both: no layout of this placement is made
        // from the members of the one before.
        {
            let mut g = state();
            PLACEMENTS.fetch_add(1, Relaxed);
            if let Some(s) = g.as_mut() {
                s.known.clear();
            }
        }
        if !ranges.iter().any(|&(s, e)| s <= base && end <= e) {
            // One pool at a time: the title releases the whole pool before it reserves the next.
            ranges.clear();
            ranges.push((base, end));
        }
        tracing::info!(
            base = format_args!("{base:#x}"),
            mib = len >> 20,
            placement = PLACEMENTS.load(Relaxed),
            "metal: the title's pool of render targets reserved (VICTORY_METAL_ALIAS_SHARE)"
        );
    } else {
        let mut cut = Vec::new();
        for &(s, e) in ranges.iter() {
            if s < base {
                cut.push((s, e.min(base)));
            }
            if end < e {
                cut.push((s.max(end), e));
            }
        }
        cut.retain(|&(s, e)| s < e);
        *ranges = cut;
    }
    LOW.store(ranges.iter().map(|r| r.0).min().unwrap_or(usize::MAX), Relaxed);
    HIGH.store(ranges.iter().map(|r| r.1).max().unwrap_or(0), Relaxed);
}

/// How many times the title has reserved its pool: a reservation at
/// addresses an earlier one had is another placement, with other pages
/// under them.
pub(crate) fn placements() -> u64 {
    PLACEMENTS.load(Relaxed)
}

/// The pool's reservation that holds `address`.
pub(crate) fn range_of(address: usize) -> Option<(usize, usize)> {
    if address < LOW.load(Relaxed) || address >= HIGH.load(Relaxed) {
        return None;
    }
    RANGES.read().unwrap_or_else(|e| e.into_inner()).iter().copied().find(|&(s, e)| s <= address && address < e)
}

/// What `victory_hle`, which maps the title's physical pages
/// (`XMemMapPhysicalPages`), says is mapped in `[from, to)` now: for each
/// 64 KiB page of title memory there that shows a physical page, its
/// address and that page as two numbers, the same for one physical page at
/// every address it is mapped at. `false`, with nothing listed, where it
/// cannot say now without waiting.
pub type MappedPages = fn(from: usize, to: usize, out: &mut Vec<(usize, [usize; 2])>) -> bool;

static MAPPED_PAGES: OnceLock<MappedPages> = OnceLock::new();

/// `victory_hle` gives the way to ask what physical pages are mapped where.
pub fn mapped_pages_from(pages: MappedPages) {
    let _ = MAPPED_PAGES.set(pages);
}

fn pool_pages(from: usize, to: usize) -> Option<Vec<(usize, [usize; 2])>> {
    let mut pages = Vec::new();
    MAPPED_PAGES.get()?(from, to, &mut pages).then_some(pages)
}

/// A title texture at an address of the pool.
#[derive(Clone, Copy)]
struct Member {
    object: usize,
    /// The end of its title memory.
    end: usize,
    desc: ResourceDesc,
}

#[derive(Default)]
struct State {
    /// By address: the title's live textures there (several may be made at
    /// one address).
    members: BTreeMap<usize, Vec<Member>>,
    /// By address, for the pool reserved now: the member made there last,
    /// live or not (the title makes a pool's objects before it uses any,
    /// and may let one go and make it again).
    known: BTreeMap<usize, Member>,
    layouts: Vec<Layout>,
    /// The heap the last layout was made in: the next one's too, if it fits.
    heap: Option<Arc<PoolHeap>>,
    /// Reservations (with their placement) no heap could be made for: not
    /// tried again.
    refused: Vec<(usize, usize, u64)>,
}

/// A placement heap of the pool's, held by the layout it was made for and
/// by every texture placed in it; released (as any object, once no list
/// may still name it) with the last of them.
pub(crate) struct PoolHeap {
    handle: Handle,
    size: u64,
}

impl PoolHeap {
    pub(crate) fn handle(&self) -> Handle {
        self.handle
    }
}

impl Drop for PoolHeap {
    fn drop(&mut self) {
        HEAPS[0].fetch_sub(1, Relaxed);
        HEAPS[1].fetch_sub(self.size, Relaxed);
        COUNT[HEAPS_GONE].fetch_add(1, Relaxed);
        super::memory::bury(self.handle);
    }
}

/// Placement heaps alive now and their bytes.
static HEAPS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The bytes of the pool's placement heaps alive now (the memory ledger's
/// device line counts them among the parts).
pub(crate) fn heaps_bytes() -> u64 {
    HEAPS[1].load(Relaxed)
}

/// Where a member's texture lies, the bytes laid out for it, and what it
/// was laid out as: kind, format, width, height, depth, layers, levels and
/// samples.
struct Place {
    offset: u64,
    size: u64,
    shape: [u64; 8],
}

fn shape(a: &TextureArgs) -> [u64; 8] {
    [a.kind, a.format, a.width, a.height, a.depth.max(1), a.layers.max(1), a.levels.max(1), a.samples.max(1)]
}

fn skip_bits() -> u32 {
    static BITS: OnceLock<u32> = OnceLock::new();
    *BITS.get_or_init(|| std::env::var("VICTORY_METAL_ALIAS_SHARE_SKIP").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

/// Whether `bits` (`VICTORY_METAL_ALIAS_SHARE_SKIP`) leave a target out of
/// the layout: `depth` a depth target, `unordered` made for unordered
/// access, `levels` with more than one level, `width` its texels across.
fn skipped_by(bits: u32, depth: bool, unordered: bool, levels: bool, width: u64) -> bool {
    bits & 1 != 0 && depth
        || bits & 2 != 0 && unordered
        || bits & 4 != 0 && levels
        || bits & 8 != 0 && !depth && !unordered && !levels
        || bits & 16 != 0 && width >= 3840
}

fn skipped(desc: &ResourceDesc) -> bool {
    let bits = skip_bits();
    bits != 0 && skipped_by(bits, desc.flags & 2 != 0, desc.flags & 4 != 0, crate::resource::mip_count(desc) > 1, desc.width)
}

/// A reservation's layout.
struct Layout {
    range: (usize, usize),
    placement: u64,
    heap: Arc<PoolHeap>,
    places: HashMap<usize, Place>,
    /// What the pages under the reservation were when it was laid out
    /// ([`pages_mark`]): the layout is made once, and holds only while the
    /// title leaves the same physical pages at the same addresses.
    pages: u64,
}

/// A number for which physical page lies at which address of a reservation.
fn pages_mark(pages: &[(usize, [usize; 2])]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    pages.hash(&mut h);
    h.finish()
}

// Since the start.
const LAID_OUT: usize = 0;
const PLACED: usize = 1;
/// A target asked for at a pool address that the layout does not have (made
/// after it, or with no pages under it then), and one of another description
/// than was laid out at its address.
const LATE: usize = 2;
const UNLIKE: usize = 3;
/// The pages could not be asked without waiting; a heap was refused; a
/// placement was refused (the texture is then made on its own).
const BUSY: usize = 4;
const NO_HEAP: usize = 5;
const REFUSED: usize = 6;
const HEAPS_GONE: usize = 7;
/// Textures of an earlier placement made again for this one, and those let
/// go ([`stale`]).
pub(crate) const REPLACED: usize = 8;
pub(crate) const STALE_GONE: usize = 9;
const COUNTS: usize = 10;
static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];
/// Of the layout made last: members, the bytes of a texture each, the
/// packing's bytes.
static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(crate) fn count(which: usize, n: u64) {
    COUNT[which].fetch_add(n, Relaxed);
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title made texture `object` of `desc` at `[address, end)`: a member,
/// if the address is in the pool.
pub(crate) fn member(object: usize, address: usize, end: usize, desc: ResourceDesc) {
    if range_of(address).is_none() {
        return;
    }
    let mut g = state();
    let s = g.get_or_insert_with(State::default);
    let member = Member { object, end, desc };
    s.members.entry(address).or_default().push(member);
    s.known.insert(address, member);
}

/// `object` at `address` ended.
pub(crate) fn gone(object: usize, address: usize) {
    if address < LOW.load(Relaxed) || address >= HIGH.load(Relaxed) {
        return;
    }
    let mut g = state();
    let Some(s) = g.as_mut() else { return };
    if let Some(list) = s.members.get_mut(&address) {
        list.retain(|m| m.object != object);
        if list.is_empty() {
            s.members.remove(&address);
        }
    }
}

/// What Metal is asked for, for a member of `desc` (a target: whole, with
/// the usage `super::texture` makes it with at first).
fn args_for(desc: &ResourceDesc) -> Option<(TextureArgs, bool)> {
    const TEXTURE_3D: u32 = 4;
    let d = super::texture::described(desc, 0)?;
    let depth = if desc.dimension == TEXTURE_3D { u64::from(desc.depth_or_array_size) } else { 1 };
    Some((
        TextureArgs {
            kind: d.kind,
            format: d.format,
            width: desc.width.max(1),
            height: u64::from(desc.height.max(1)),
            depth,
            layers: u64::from(d.layers),
            levels: u64::from(crate::resource::mip_count(desc)),
            samples: u64::from(d.samples),
            usage: d.usage,
            storage: 2,
            ..Default::default()
        },
        d.target,
    ))
}

/// Where the texture of `args` for the target at `memory` is placed: the
/// heap, the offset and which placement of the pool the place is of
/// ([`stale`]). `None`: it is made with memory of its own.
pub(crate) fn place(memory: usize, args: &TextureArgs) -> Option<(Arc<PoolHeap>, u64, u64)> {
    let range = range_of(memory)?;
    if !share() {
        return None;
    }
    let m = super::metal()?;
    let mut g = state();
    // (Under the lock: `reservation` counts a placement and clears the members under it.)
    let placement = placements();
    let s = g.as_mut()?;
    if !s.layouts.iter().any(|l| l.range == range && l.placement == placement) {
        // The layouts of placements before this one go: their heaps stay with what is still placed in them.
        s.layouts.retain(|l| l.placement == placement);
        s.refused.retain(|r| r.2 == placement);
        if s.refused.contains(&(range.0, range.1, placement)) {
            return None;
        }
        match lay_out(m, &s.known, range, placement, s.heap.clone()) {
            Ok(layout) => {
                s.heap = Some(layout.heap.clone());
                s.layouts.push(layout);
            }
            Err(Why::Busy) => {
                COUNT[BUSY].fetch_add(1, Relaxed);
                return None;
            }
            Err(Why::NoHeap) => {
                COUNT[NO_HEAP].fetch_add(1, Relaxed);
                s.refused.push((range.0, range.1, placement));
                return None;
            }
        }
    }
    let layout = s.layouts.iter().find(|l| l.range == range && l.placement == placement)?;
    let Some(place) = layout.places.get(&memory) else {
        COUNT[LATE].fetch_add(1, Relaxed);
        return None;
    };
    // Only a texture of the description laid out is placed. Another resource the title made at the address
    // (another format or shape) gets memory of its own, as before; with more usage than the member had when laid
    // out (one made again for a resource that writes it) it is placed if it still fits.
    let fits = shape(args) == place.shape
        && m.heap_texture_size(args).is_some_and(|(size, align)| size <= place.size && place.offset.is_multiple_of(align));
    if !fits {
        COUNT[UNLIKE].fetch_add(1, Relaxed);
        return None;
    }
    COUNT[PLACED].fetch_add(1, Relaxed);
    Some((layout.heap.clone(), place.offset, placement))
}

/// mac (`VICTORY_ATOMIC_TEXTURES`, log only): the members that lie in the
/// three times its size after the end of the one laid out for `memory`: how
/// far each begins after that end (0: over it), its Metal format, width and
/// height, the nearest first. `None`: the pool's layout has none there.
pub(crate) fn behind(memory: usize) -> Option<Vec<(u64, u64, u64, u64)>> {
    let range = range_of(memory)?;
    let placement = placements();
    let g = state();
    let layout = g.as_ref()?.layouts.iter().find(|l| l.range == range && l.placement == placement)?;
    behind_in(&layout.places, memory)
}

fn behind_in(places: &HashMap<usize, Place>, memory: usize) -> Option<Vec<(u64, u64, u64, u64)>> {
    let it = places.get(&memory)?;
    let end = it.offset + it.size;
    let mut after: Vec<_> = places
        .iter()
        .filter(|&(&at, p)| at != memory && p.offset < end + 3 * it.size && p.offset + p.size > end)
        .map(|(_, p)| (p.offset.saturating_sub(end), p.shape[1], p.shape[2], p.shape[3]))
        .collect();
    after.sort_unstable();
    Some(after)
}

/// A placement Metal refused: the caller made the texture on its own.
pub(crate) fn refused() {
    COUNT[REFUSED].fetch_add(1, Relaxed);
}

enum Why {
    Busy,
    NoHeap,
}

/// The layout of reservation `range`, the pool's `placement`th, for the
/// targets among `known`, in the heap `had` if it fits there.
fn lay_out(
    m: &super::Metal,
    known: &BTreeMap<usize, Member>,
    range: (usize, usize),
    placement: u64,
    had: Option<Arc<PoolHeap>>,
) -> Result<Layout, Why> {
    let pages = pool_pages(range.0, range.1).ok_or(Why::Busy)?;
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut sized: Vec<(u64, u64)> = Vec::new();
    let mut shapes: Vec<[u64; 8]> = Vec::new();
    for (&address, member) in known.range(range.0..range.1) {
        let Some((args, true)) = args_for(&member.desc) else { continue };
        if skipped(&member.desc) {
            continue;
        }
        let Some((mut size, mut align)) = m.heap_texture_size(&args) else { continue };
        // With `VICTORY_METAL_RT_LAZY_USAGE` a target is made at first without shader write and pixel format
        // views, and Metal may ask more bytes or a coarser alignment for that one than for the one with them
        // (on the M1 Max a 64x64 RGBA8 target: 16512 bytes aligned to 128 against 16384): room for either.
        if super::rt_usage::lazy() {
            let Some((lazy_size, lazy_align)) = m.heap_texture_size(&TextureArgs { usage: args.usage & !(2 | 0x10), ..args }) else { continue };
            size = size.max(lazy_size);
            align = align.max(lazy_align);
        }
        spans.push((address, member.end));
        sized.push((size, align));
        shapes.push(shape(&args));
    }
    // One the title gave no pages has no memory of the pool's.
    let (shares, any) = sharing(&spans, &pages);
    let with_pages: Vec<usize> = (0..spans.len()).filter(|&i| any[i]).collect();
    let ones: Vec<(u64, u64)> = with_pages.iter().map(|&i| sized[i]).collect();
    let (offsets, top) = pack(&ones, |a, b| shares[with_pages[a]][with_pages[b]]);
    let reused = had.filter(|h| top != 0 && h.size >= top);
    let again = reused.is_some();
    let heap = match reused {
        Some(heap) => heap,
        None => {
            // An eighth more than this layout takes, on 16 MiB (winmac's: the packing of another render size's
            // targets came to a little more with fewer bytes of targets, and a layout that does not fit leaves
            // the old heap standing beside the new one).
            let room = (top + top / 8).next_multiple_of(16 << 20);
            let Some((handle, size)) = (top != 0).then(|| m.placement_heap(room)).flatten() else {
                tracing::warn!(
                    bytes = top,
                    members = ones.len(),
                    "metal render targets' pool: no heap for its render targets: each gets memory of its own"
                );
                return Err(Why::NoHeap);
            };
            HEAPS[0].fetch_add(1, Relaxed);
            HEAPS[1].fetch_add(size, Relaxed);
            Arc::new(PoolHeap { handle, size })
        }
    };
    let own: u64 = ones.iter().map(|o| o.0).sum();
    COUNT[LAID_OUT].fetch_add(1, Relaxed);
    LAST[0].store(ones.len() as u64, Relaxed);
    LAST[1].store(own, Relaxed);
    LAST[2].store(top, Relaxed);
    tracing::info!(
        "metal render targets' pool: {:#x}+{} MiB, placement {placement}, laid out: {} render targets of {} textures made in \
         it, {} MiB as a texture each, {} MiB packed, overlapping only where the title has them share a page; in {} of {} MiB",
        range.0,
        (range.1 - range.0) >> 20,
        ones.len(),
        known.range(range.0..range.1).count(),
        own >> 20,
        top >> 20,
        if again { "the heap there was" } else { "a new heap" },
        heap.size >> 20,
    );
    let places = with_pages
        .iter()
        .enumerate()
        .map(|(k, &i)| (spans[i].0, Place { offset: offsets[k], size: ones[k].0, shape: shapes[i] }))
        .collect();
    Ok(Layout { range, placement, heap, places, pages: pages_mark(&pages) })
}

/// Whether a texture placed for the pool's `placement`th placement is of an
/// earlier one than the pool reserved now: not to be found for a resource
/// of this one.
pub(crate) fn stale(placement: u64) -> bool {
    placement != placements()
}

/// The packing: `ones` (size, alignment), largest first (ties by index),
/// each at the lowest offset (0, or the end of one placed, on its
/// alignment) where everything placed that it would overlap shares a page
/// with it (`shares`). The offsets and the top.
pub(crate) fn pack(ones: &[(u64, u64)], shares: impl Fn(usize, usize) -> bool) -> (Vec<u64>, u64) {
    let mut order: Vec<usize> = (0..ones.len()).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(ones[i].0), i));
    let mut placed: Vec<(u64, u64, usize)> = Vec::new();
    let mut ends: Vec<u64> = vec![0];
    let mut offsets = vec![0u64; ones.len()];
    for &i in &order {
        let (size, alignment) = (ones[i].0, ones[i].1.max(1));
        let at = ends
            .iter()
            .map(|&end| end.next_multiple_of(alignment))
            .find(|&at| placed.iter().all(|&(from, to, j)| to <= at || from >= at + size || shares(i, j)))
            .unwrap_or(0);
        offsets[i] = at;
        placed.push((at, at + size, i));
        if let Err(spot) = ends.binary_search(&(at + size)) {
            ends.insert(spot, at + size);
        }
    }
    (offsets, placed.iter().map(|p| p.1).max().unwrap_or(0))
}

/// Which pairs of `spans` (start, end, in title memory) share a physical
/// page, given the `pages` mapped there in address order: a matrix, and for
/// each span whether any page lies under it.
fn sharing(spans: &[(usize, usize)], pages: &[(usize, [usize; 2])]) -> (Vec<Vec<bool>>, Vec<bool>) {
    let mut by_page: HashMap<[usize; 2], Vec<usize>> = HashMap::new();
    let mut any = vec![false; spans.len()];
    for (i, &(from, to)) in spans.iter().enumerate() {
        let first = pages.partition_point(|p| p.0 < from & !(PAGE - 1));
        for p in pages[first..].iter().take_while(|p| p.0 < to) {
            let there = by_page.entry(p.1).or_default();
            if there.last() != Some(&i) {
                there.push(i);
            }
            any[i] = true;
        }
    }
    let mut shares = vec![vec![false; spans.len()]; spans.len()];
    for there in by_page.values() {
        for &i in there {
            for &j in there {
                shares[i][j] = i != j;
            }
        }
    }
    (shares, any)
}

/// From `super::texture::evict_unused`'s pass: the line of what is shared,
/// once in 1,500 frames with the switch on and the pool reserved.
pub(crate) fn frame(frame: u64) {
    const EVERY: u64 = 1500;
    if !share() || !frame.is_multiple_of(EVERY) {
        return;
    }
    if placements() == 0 {
        // (The switch then does nothing at all: said, a few times.)
        static SAID: AtomicU64 = AtomicU64::new(0);
        if frame != 0 && SAID.fetch_add(1, Relaxed) < 3 {
            tracing::warn!(
                "metal render targets' pool (VICTORY_METAL_ALIAS_SHARE): frame {frame} and no reservation with the pool's \
                 arguments (kind {:#x}, flags {:#x}, protect {:#x}) was seen: nothing is shared; the \"XMem reservation\" \
                 lines say what this executable reserves",
                POOL.0,
                POOL.1,
                POOL.2
            );
        }
        return;
    }
    // Whether the pages under each layout of this placement are still those it was laid out by (the title mapping
    // other pages there with no new reservation would leave targets overlapping that share no page any more).
    let (layouts, changed, unread) = {
        let g = state();
        let now = placements();
        let mut out = (0u32, 0u32, 0u32);
        for l in g.iter().flat_map(|s| s.layouts.iter()).filter(|l| l.placement == now) {
            out.0 += 1;
            match pool_pages(l.range.0, l.range.1) {
                Some(pages) if pages_mark(&pages) != l.pages => out.1 += 1,
                Some(_) => {}
                None => out.2 += 1,
            }
        }
        out
    };
    let pages = if changed != 0 {
        format!("THE PAGES UNDER {changed} OF {layouts} LAYOUTS CHANGED SINCE THEY WERE LAID OUT")
    } else if unread != 0 {
        format!("the pages under {unread} of {layouts} layouts not read (the page table busy)")
    } else {
        format!("the pages under {layouts} layouts as when laid out")
    };
    let c: [u64; COUNTS] = std::array::from_fn(|i| COUNT[i].load(Relaxed));
    let ranges = RANGES.read().unwrap_or_else(|e| e.into_inner()).clone();
    let (targets, in_pool, placed_now, stale_now) = super::texture::targets_in(&ranges);
    tracing::info!(
        "metal render targets' pool shared (VICTORY_METAL_ALIAS_SHARE, skip {}): frame {frame}, placement {}; layouts made {}, \
         the last of {} targets, {} MiB as a texture each, {} MiB packed; pool heaps alive {} of {} MiB, given back {}; \
         textures placed since the start {}, made on their own: {} not in the layout, {} of another description than laid \
         out, {} refused by Metal, {} with the page table busy, {} heaps refused; of an earlier placement: {} made again, \
         {} let go, {stale_now} waiting; targets now {targets}, at pool addresses {in_pool}, placed {placed_now}; {pages}",
        skip_bits(),
        placements(),
        c[LAID_OUT],
        LAST[0].load(Relaxed),
        LAST[1].load(Relaxed) >> 20,
        LAST[2].load(Relaxed) >> 20,
        HEAPS[0].load(Relaxed),
        HEAPS[1].load(Relaxed) >> 20,
        c[HEAPS_GONE],
        c[PLACED],
        c[LATE],
        c[UNLIKE],
        c[REFUSED],
        c[BUSY],
        c[NO_HEAP],
        c[REPLACED],
        c[STALE_GONE],
    );
}

/// For `super::texture`'s test of a pool reserved again: a reservation with
/// the pool's arguments at an address the title named.
#[cfg(test)]
pub(crate) fn test_reservation(base: usize, len: usize) {
    reservation(base, len, POOL.0, POOL.1, POOL.2, true);
}

/// For the same test: the pages `victory_hle` would say are mapped (this
/// crate's tests have no page table of the title's), and the heaps alive.
#[cfg(test)]
pub(crate) fn test_pages(pages: Vec<(usize, [usize; 2])>) {
    static PAGES: Mutex<Vec<(usize, [usize; 2])>> = Mutex::new(Vec::new());
    fn said(from: usize, to: usize, out: &mut Vec<(usize, [usize; 2])>) -> bool {
        out.extend(PAGES.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|p| from <= p.0 && p.0 < to));
        true
    }
    *PAGES.lock().unwrap_or_else(|e| e.into_inner()) = pages;
    mapped_pages_from(said);
}

#[cfg(test)]
pub(crate) fn test_heaps() -> (u64, u64) {
    (HEAPS[0].load(Relaxed), HEAPS[1].load(Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    // (The packing's and the sharing's tests are winmac's.)

    #[test]
    fn what_lies_behind_a_member_is_said_nearest_first() {
        let place = |offset, size, format| Place { offset, size, shape: [2, format, 320, 180, 1, 1, 1, 1] };
        // 1 ends at 200; 2 lies over its end, 3 begins 100 after it, 4 past three times its size, 5 before it.
        let places = HashMap::from([(1, place(100, 100, 13)), (2, place(150, 100, 10)), (3, place(300, 50, 53)), (4, place(500, 50, 20)), (5, place(0, 200, 25))]);
        assert_eq!(behind_in(&places, 1), Some(vec![(0, 10, 320, 180), (100, 53, 320, 180)]));
        assert_eq!(behind_in(&places, 4), Some(Vec::new()));
        assert_eq!(behind_in(&places, 9), None);
    }

    #[test]
    fn only_sharers_of_a_page_overlap_and_the_largest_goes_first() {
        // 0 and 1 share a page, 2 shares none: 1 lies over 0's start, 2 behind 0.
        let ones = [(300u64, 100u64), (100, 100), (200, 100)];
        let (offsets, top) = pack(&ones, |a, b| (a.min(b), a.max(b)) == (0, 1));
        assert_eq!(offsets, vec![0, 0, 300]);
        assert_eq!(top, 500);
        // Nothing shares: one after another, each on its alignment.
        let ones = [(150u64, 100u64), (100, 100), (64, 64)];
        let (offsets, top) = pack(&ones, |_, _| false);
        assert_eq!(offsets, vec![0, 200, 320]);
        assert_eq!(top, 384);
        // All share: all at 0.
        let (offsets, top) = pack(&ones, |a, b| a != b);
        assert_eq!(offsets, vec![0, 0, 0]);
        assert_eq!(top, 150);
    }

    #[test]
    fn one_that_shares_with_one_of_two_neighbours_does_not_lie_over_the_other() {
        // 0 and 1 are apart and fill 0..200 and 200..400; 2 shares with 1 only: it goes over 1, not over 0.
        let ones = [(200u64, 1u64), (200, 1), (150, 1)];
        let (offsets, top) = pack(&ones, |a, b| (a.min(b), a.max(b)) == (1, 2));
        assert_eq!(offsets, vec![0, 200, 200]);
        assert_eq!(top, 400);
    }

    /// Whatever shares: two that share no page never overlap, and the top is
    /// no more than the sum.
    #[test]
    fn the_packing_never_overlaps_two_that_share_no_page() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..200 {
            let n = 2 + (next() % 12) as usize;
            let ones: Vec<(u64, u64)> = (0..n).map(|_| (1 + next() % 5000, 1 << (next() % 9))).collect();
            let pairs: Vec<Vec<bool>> = (0..n).map(|_| (0..n).map(|_| next() % 3 == 0).collect()).collect();
            let shares = |a: usize, b: usize| a != b && (pairs[a.min(b)][a.max(b)]);
            let (offsets, top) = pack(&ones, shares);
            for i in 0..n {
                assert!(offsets[i].is_multiple_of(ones[i].1), "on its alignment");
                for j in 0..i {
                    let apart = offsets[i] + ones[i].0 <= offsets[j] || offsets[j] + ones[j].0 <= offsets[i];
                    assert!(apart || shares(i, j), "{i} and {j} overlap and share no page: {ones:?} {offsets:?}");
                }
            }
            let sum: u64 = ones.iter().map(|o| o.0.next_multiple_of(o.1)).sum::<u64>() + ones.iter().map(|o| o.1).sum::<u64>();
            assert!(top <= sum, "{top} of {sum}");
        }
    }

    #[test]
    fn spans_share_where_one_physical_page_lies_under_both() {
        // Three address pages; the first and the third show physical page 7, the second page 8.
        let pages = [(0x10000, [1, 7]), (0x20000, [1, 8]), (0x30000, [1, 7])];
        let spans = [(0x10000, 0x18000), (0x20000, 0x30000), (0x30000, 0x38000), (0x50000, 0x60000)];
        let (shares, any) = sharing(&spans, &pages);
        assert!(shares[0][2] && shares[2][0]);
        assert!(!shares[0][1] && !shares[1][2] && !shares[0][0]);
        assert_eq!(any, vec![true, true, true, false]);
        // A span that starts inside a page has that page under it.
        let (_, any) = sharing(&[(0x18000, 0x19000)], &pages);
        assert_eq!(any, vec![true]);
    }

    #[test]
    fn the_pool_is_the_reservation_with_its_three_arguments() {
        assert_eq!(POOL, (0x2040_2000, 0x23, 0x2404));
    }

    /// `VICTORY_METAL_ALIAS_SHARE_SKIP`: each bit leaves its kind out.
    #[test]
    fn the_skip_bits_leave_kinds_out() {
        assert!(!skipped_by(0, true, true, true, 4000));
        assert!(skipped_by(1, true, false, false, 1920) && !skipped_by(1, false, true, true, 1920));
        assert!(skipped_by(2, false, true, false, 1920) && !skipped_by(2, true, false, false, 1920));
        assert!(skipped_by(4, false, false, true, 1920) && !skipped_by(4, false, false, false, 1920));
        assert!(skipped_by(8, false, false, false, 1920) && !skipped_by(8, true, false, false, 1920));
        assert!(skipped_by(16, true, false, false, 3840) && !skipped_by(16, true, false, false, 3839));
        assert!(skipped_by(1 | 8, false, false, false, 64) && skipped_by(1 | 8, true, false, false, 64));
    }
}
