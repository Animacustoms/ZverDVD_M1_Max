//! mac: the card side of the mip handles (`crate::mips`,
//! `VICTORY_MIPS_ON_CARD`), written for Metal. The
//! order it keeps is `crate::mips`'s ("Order").
//!
//! **A change's texture** ([`Hosted`]): a Metal texture of the levels from
//! the change's first on (`crate::metal::texture::for_handle`), with no title
//! memory behind it: no write-watch tracker, no checksum, never refreshed,
//! never resized, not in the table by memory. Made by the first that needs
//! it (the detiling of a read on a storage worker, or the drain).
//!
//! **The registry** by handle: the texture shown, and the heap slots made at
//! the handle. A handle shows nothing until the drain that records its
//! first exchange; a slot made before that is null and is written at that
//! drain. A slot made between a later completion and its drain gets the
//! texture shown before.
//!
//! **The drain** ([`drain`], on the submit thread, ahead of the frame's
//! lists and ahead of `crate::descriptor::metal::take_late` in the same
//! stream): the uploads and card copies in the order queued, and at each
//! exchange the slots showing the handle are given their new entries late,
//! written by the GPU after those copies. Work the GPU already has reads
//! the old entry and the old texture, which each slot held until now and
//! the late entry holds until the GPU has run it; lists submitted after
//! read the new one, filled ahead of them. This is what the earlier own
//! attempt (`VICTORY_METAL_TEX_VIEW_LEVELS`) lacked.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use victory_formats::texture::{Dimension, Layout};

#[cfg(windows)]
use super::Stream;
#[cfg(windows)]
use super::texture::{MetalTexture, Staging};
#[cfg(windows)]
use crate::mips::Op;
use crate::resource::ResourceDesc;

/// A placed resource description as it is compared: words 1 and 13 are
/// struct padding where the title leaves stack values.
pub(crate) fn desc_key(desc: &[u32; 14]) -> [u32; 14] {
    let mut key = *desc;
    key[1] = 0;
    key[13] = 0;
    key
}

/// The first level a placed texture's view shows:
/// every view kind with levels has it in the same word, and the title's
/// rewrite after a mip swap writes it into each.
pub(crate) fn first_mip(view: &[u32]) -> u32 {
    match *view {
        [_, 4 | 5 | 8 | 9 | 10, _, _, first, ..] => first.min(15),
        _ => 0,
    }
}

fn resource_desc(key: &[u32; 14]) -> ResourceDesc {
    // SAFETY: 56 bytes in the description's layout.
    unsafe { key.as_ptr().cast::<ResourceDesc>().read_unaligned() }
}

/// The console layout of plane 0 of a texture of description `desc`
/// (words); none for a buffer or a description the layout library does not
/// know.
pub(crate) fn placed_layout(desc: &[u32; 14]) -> Option<Layout> {
    let d = resource_desc(desc);
    if d.dimension == 1 {
        return None;
    }
    Some(crate::resource::texture_layout(&d)?.planes.first()?.layout.clone())
}

/// A handle's texture of one description from one first level: the full
/// description's console layout, which says where a read's levels lie.
pub(crate) struct Shape {
    layout: Layout,
    key: [u32; 14],
    first: u32,
}

impl Shape {
    pub(crate) fn layout(&self) -> &Layout {
        &self.layout
    }
}

type Shapes = HashMap<([u32; 14], u32), Option<Arc<Shape>>>;
static SHAPES: Mutex<Option<Shapes>> = Mutex::new(None);

/// The shape of a mip handle's texture of description `key` that holds the
/// levels from `first` on; none where the layout library does not know the
/// description, or it has no such level. One per description and level for
/// the run (the title has a few hundred classes).
pub(crate) fn handle_shape(key: &[u32; 14], first: u32) -> Option<Arc<Shape>> {
    let mut shapes = SHAPES.lock().unwrap_or_else(|e| e.into_inner());
    shapes
        .get_or_insert_with(HashMap::new)
        .entry((*key, first))
        .or_insert_with(|| {
            let layout = placed_layout(key)?;
            (first < layout.desc.mips).then(|| Arc::new(Shape { layout, key: *key, first }))
        })
        .clone()
}

/// A change's texture: the levels from `first` on of the description `key`.
pub(crate) struct Hosted {
    key: [u32; 14],
    first: u32,
    mips: u32,
    /// Array slices (1 for a volume, whose depth is `depth`).
    slices: u32,
    width: u32,
    height: u32,
    depth: u32,
    /// The bytes of its levels as they are uploaded.
    bytes: u64,
    #[cfg(windows)]
    texture: OnceLock<Option<Arc<MetalTexture>>>,
    /// mac: a thread has begun to make it ([`Self::texture`]): one that
    /// comes meanwhile waits for that thread, and its wait is counted.
    #[cfg(windows)]
    making: std::sync::atomic::AtomicBool,
}

/// mac: asks for a handle's texture that found another thread making it,
/// the time they waited for it (ns) and the longest such wait, since the
/// line (`crate::mips::line`). With `VICTORY_MIPS_TEXTURE_EARLY=1` the
/// maker may be a storage worker and the one that waits the drain on the
/// submitting thread, which is on the frame's path (Timur's review of 18
/// December): this is where it shows.
static MET_MAKING: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// [`MET_MAKING`] since the last call: asks, ns waited, the longest wait.
pub(crate) fn take_met_making() -> [u64; 3] {
    [0, 1, 2].map(|i| MET_MAKING[i].swap(0, Relaxed))
}

static MADE: AtomicU64 = AtomicU64::new(0);
static MADE_BYTES: AtomicU64 = AtomicU64::new(0);
/// Bytes of the levels uploaded into them: what the reads brought, without
/// the levels copied on the card.
static UPLOADED: AtomicU64 = AtomicU64::new(0);
static GONE: AtomicU64 = AtomicU64::new(0);
static GONE_BYTES: AtomicU64 = AtomicU64::new(0);
static NOT_MADE: AtomicU64 = AtomicU64::new(0);

impl Hosted {
    /// A texture of `shape`, not made yet.
    pub(crate) fn for_handle(shape: &Shape) -> Option<Arc<Hosted>> {
        let l = &shape.layout;
        let three_d = l.desc.dimension == Dimension::Tex3d;
        let slices = if three_d { 1 } else { l.slices };
        let bytes: u64 = (shape.first..l.desc.mips)
            .map(|level| {
                let m = &l.mips[level as usize];
                u64::from(m.width)
                    * u64::from(l.desc.element_bytes)
                    * u64::from(m.height)
                    * u64::from(l.subresource_depth(level))
                    * u64::from(slices)
            })
            .sum();
        Some(Arc::new(Hosted {
            key: shape.key,
            first: shape.first,
            mips: l.desc.mips,
            slices,
            width: l.desc.width,
            height: l.desc.height,
            depth: if three_d { l.desc.depth.max(1) } else { 1 },
            bytes,
            #[cfg(windows)]
            texture: OnceLock::new(),
            #[cfg(windows)]
            making: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    /// Whether it holds title level `level` of slice `slice`.
    pub(crate) fn holds(&self, level: u32, slice: u32) -> bool {
        level >= self.first && level < self.mips && slice < self.slices
    }

    /// The texels of title level `level`, `depth` slices deep.
    pub(crate) fn texels(&self, level: u32, depth: u32) -> [u32; 3] {
        [(self.width >> level).max(1), (self.height >> level).max(1), depth.max(1)]
    }

    /// The Metal texture, made here if it is not yet; none: Metal made none.
    #[cfg(windows)]
    pub(crate) fn texture(&self) -> Option<&Arc<MetalTexture>> {
        // Made already: the usual case, one load.
        if let Some(made) = self.texture.get() {
            return made.as_ref();
        }
        // mac: another thread has begun to make it: this one waits for it
        // below, and the wait is counted (log only).
        let waiting = self.making.swap(true, Relaxed).then(std::time::Instant::now);
        let made = self.texture_made();
        if let Some(waiting) = waiting {
            let ns = waiting.elapsed().as_nanos() as u64;
            MET_MAKING[0].fetch_add(1, Relaxed);
            MET_MAKING[1].fetch_add(ns, Relaxed);
            MET_MAKING[2].fetch_max(ns, Relaxed);
        }
        made
    }

    /// [`Self::texture`]: made here unless it is made, or being made (then
    /// this waits for it).
    #[cfg(windows)]
    fn texture_made(&self) -> Option<&Arc<MetalTexture>> {
        self.texture
            .get_or_init(|| {
                let made = super::texture::for_handle(&resource_desc(&self.key), self.first).map(Arc::new);
                match &made {
                    Some(_) => {
                        MADE.fetch_add(1, Relaxed);
                        MADE_BYTES.fetch_add(self.bytes, Relaxed);
                    }
                    None => {
                        NOT_MADE.fetch_add(1, Relaxed);
                    }
                }
                made
            })
            .as_ref()
    }

    /// mac (`VICTORY_MEMORY_LEDGER`): its Metal texture's handle, if made.
    pub(crate) fn handle(&self) -> Option<u64> {
        #[cfg(windows)]
        {
            self.texture.get().and_then(Option::as_ref).map(|t| t.handle)
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    /// Whether Metal was asked for it yet (it made one or none).
    #[cfg(windows)]
    pub(crate) fn asked(&self) -> bool {
        self.texture.get().is_some()
    }

    /// Whether Metal was asked for it and made none.
    pub(crate) fn unmade(&self) -> bool {
        #[cfg(windows)]
        { matches!(self.texture.get(), Some(None)) }
        #[cfg(not(windows))]
        { false }
    }

    /// Its bytes on the card; none for one Metal did not make.
    pub(crate) fn bytes(&self) -> Option<u64> {
        (!self.unmade()).then_some(self.bytes)
    }
}

#[cfg(windows)]
impl Drop for Hosted {
    fn drop(&mut self) {
        if matches!(self.texture.get(), Some(Some(_))) {
            GONE.fetch_add(1, Relaxed);
            GONE_BYTES.fetch_add(self.bytes, Relaxed);
        }
    }
}

/// A heap slot made at a handle: the record key it was made from and its
/// view (resource description, view description with the handle).
type Slot = (u64, [u32; 14], [u32; 16]);

#[derive(Default)]
struct Entry {
    shown: Option<Arc<Hosted>>,
    /// mac: the frame (plus one) a slot was first made null at this handle while it showed nothing; 0: none.
    first_null: u64,
    /// mac: which texture of the title's the handle's levels are (its mip file's path hash and texinfo index), 0
    /// when it has no name: two handles with the same are two level sets of one texture.
    ident: u64,
    /// By heap (its address) and index.
    slots: HashMap<(usize, u32), Slot>,
}

static REGISTRY: Mutex<Option<HashMap<u64, Entry>>> = Mutex::new(None);

/// mac: by [`Entry::ident`], the handle that last began showing a texture of it. Taken under the registry's lock
/// or alone, never the other way round.
static BY_IDENT: Mutex<Option<HashMap<u64, u64>>> = Mutex::new(None);

fn with_by_ident<R>(f: impl FnOnce(&mut HashMap<u64, u64>) -> R) -> R {
    f(BY_IDENT.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new))
}

fn with_registry<R>(f: impl FnOnce(&mut HashMap<u64, Entry>) -> R) -> R {
    // mac: counted with `VICTORY_METAL_DELIVERY_LOG=1` (`crate::lock_count`).
    f(crate::lock_count::lock(crate::lock_count::Lock::Registry, &REGISTRY).get_or_insert_with(HashMap::new))
}

/// `handle` is handed out: known from here on, showing nothing, so that a
/// slot made at it before its first exchange is noted and written then.
pub(crate) fn handle_made(handle: u64, ident: u64) {
    with_registry(|r| {
        r.entry(handle).or_default().ident = ident;
    });
}

/// `hosted` will be `handle`'s texture at the drain that takes its exchange
/// (`crate::mips`, `exchange`, under the queue's lock, with the exchange's
/// op queued behind it): nothing changes here, the drain does it
/// ([`drain`]), so that no slot is made at a texture whose copies are not
/// recorded yet.
pub(crate) fn handle_shows(handle: u64, _key: [u32; 14], _first: u32, _shape: Arc<Shape>, _hosted: Arc<Hosted>) {
    let _ = handle;
}

/// `handle` is released: it shows nothing, and its slots are forgotten
/// (each keeps the texture it shows until the title writes it again).
pub(crate) fn handle_released(handle: u64) {
    let gone = with_registry(|r| {
        let gone = r.remove(&handle);
        if let Some(e) = &gone
            && e.ident != 0
        {
            with_by_ident(|b| {
                if b.get(&e.ident) == Some(&handle) {
                    b.remove(&e.ident);
                }
            });
        }
        gone
    });
    drop(gone);
}

/// mac: a slot was made null at `handle` because it shows nothing yet (black until its first exchange).
pub(crate) fn note_null(handle: u64) {
    with_registry(|r| {
        if let Some(e) = r.get_mut(&handle)
            && e.first_null == 0
        {
            e.first_null = crate::frame::current() + 1;
        }
    });
}

/// mac: handles that first showed a texture after slots were made null at them, by the frames from the first
/// such slot to the exchange: 0, 1, 2-3, 4-15, 16 and more.
static NULL_WAITS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

fn note_null_wait(frames: u64) {
    let bucket = match frames {
        0 => 0,
        1 => 1,
        2..=3 => 2,
        4..=15 => 3,
        _ => 4,
    };
    NULL_WAITS[bucket].fetch_add(1, Relaxed);
}

/// mac: [`NULL_WAITS`] since the last call.
pub(crate) fn take_null_waits() -> [u64; 5] {
    std::array::from_fn(|i| NULL_WAITS[i].swap(0, Relaxed))
}

/// mac: the texture `handle` shows now (none before its first exchange) and its [`Entry::ident`]. With `stand_in`,
/// a handle that shows none yet gets the texture another handle of the same texture of the title's shows (another
/// level set of it), and says so (the third value).
#[cfg(windows)]
pub(crate) fn shown_and_ident(handle: u64, stand_in: bool) -> (Option<Arc<MetalTexture>>, u64, bool) {
    let visible = |e: &Entry| Some(e.shown.as_ref()?.texture()?.clone());
    with_registry(|r| {
        let Some(e) = r.get(&handle) else { return (None, 0, false) };
        let ident = e.ident;
        if let Some(t) = visible(e) {
            return (Some(t), ident, false);
        }
        if !stand_in || ident == 0 {
            return (None, ident, false);
        }
        let other = with_by_ident(|b| b.get(&ident).copied());
        let t = other.filter(|&o| o != handle).and_then(|o| visible(r.get(&o)?));
        let stood = t.is_some();
        (t, ident, stood)
    })
}

/// Slot `index` of the heap at `heap` was made from record `key` as the view
/// `(resource, desc)` of `handle`: written again when the handle's texture
/// changes.
pub(crate) fn slot_made(handle: u64, heap: usize, index: u32, key: u64, resource: &[u32; 14], desc: &[u32; 16]) {
    with_registry(|r| {
        if let Some(e) = r.get_mut(&handle) {
            e.slots.insert((heap, index), (key, *resource, *desc));
        }
    });
}

/// The slots of `stale`, each as it was when noted from that record, show
/// `handle` no longer: forgotten, but for one noted again since from another
/// record, which shows it.
#[cfg(windows)]
fn forget_slots(handle: u64, stale: &[((usize, u32), u64)]) {
    if stale.is_empty() {
        return;
    }
    with_registry(|r| {
        let Some(e) = r.get_mut(&handle) else { return };
        for (at, key) in stale {
            if e.slots.get(at).is_some_and(|slot| slot.0 == *key) {
                e.slots.remove(at);
            }
        }
    });
}

/// Frames between two lines.
const LINE_FRAMES: u64 = 600;
static LINE_AT: AtomicU64 = AtomicU64::new(0);

/// Records what waits for the handles (`crate::mips::take`) into `stream`,
/// in order: uploads, card copies, and at each exchange the late entries of
/// the slots showing the handle (queued for `take_late`, which the caller
/// runs on the same stream after this). The staging memory to keep until
/// the GPU ran the stream, and how many ops it holds, for [`drained`]. One at
/// a time from here until then (`crate::metal::queue::hold_late`): two
/// streams keep the ops' order.
#[cfg(windows)]
pub(crate) fn drain(stream: &mut Stream) -> (Vec<Staging>, u64) {
    if !crate::mips::pending() {
        return (Vec::new(), 0);
    }
    crate::mips::submission();
    let ops = crate::mips::take();
    let n = ops.len() as u64;
    (record(stream, ops), n)
}

/// Once a submission with the switch on: the lines, every so many frames.
#[cfg(windows)]
pub(crate) fn tick() {
    let frame = crate::frame::current();
    let last = LINE_AT.load(Relaxed);
    if frame >= last + LINE_FRAMES && LINE_AT.compare_exchange(last, frame, Relaxed, Relaxed).is_ok() {
        crate::mips::line(frame - last);
    }
}

/// The stream [`drain`] recorded `n` ops into is queued.
#[cfg(windows)]
pub(crate) fn drained(n: u64) {
    crate::mips::queued(n);
}

/// Whether a submission must [`drain`] or wait for another's
/// (`crate::mips::pending`).
#[cfg(windows)]
pub(crate) fn pending() -> bool {
    crate::mips::pending()
}

#[cfg(windows)]
fn record(stream: &mut Stream, ops: impl IntoIterator<Item = Op>) -> Vec<Staging> {
    let mut staging = Vec::new();
    let mut remade = 0u64;
    // mac: for the slow frame's line (`crate::slow_frame`, log only): the
    // operations, the bytes uploaded, the textures Metal was asked for here.
    let (mut count, mut uploaded, mut made) = (0u64, 0u64, 0u64);
    let asks = |hosted: &Hosted| u64::from(!hosted.asked());
    for op in ops {
        count += 1;
        match op {
            Op::Upload { into, buffer, staging: memory, pieces } => {
                made += asks(&into);
                if let Some(t) = into.texture() {
                    let bytes = |p: &crate::mips::Piece| p.image * u64::from(p.size[2]);
                    let sum: u64 = pieces.iter().map(bytes).sum();
                    uploaded += sum;
                    UPLOADED.fetch_add(sum, Relaxed);
                    for p in &pieces {
                        stream.upload(buffer, p.offset, p.row, p.image, t.handle, p.level - into.first, p.slice, [0; 3], p.size);
                    }
                }
                staging.push(memory);
            }
            Op::Copy { from, into, pieces } => {
                made += asks(&from) + asks(&into);
                if let (Some(a), Some(b)) = (from.texture(), into.texture()) {
                    for (level, slice) in pieces {
                        let size = into.texels(level, into.depth >> level);
                        stream.copy_texture((a.handle, level - from.first, slice), [0; 3], size, (b.handle, level - into.first, slice), [0; 3]);
                    }
                }
            }
            Op::Shows { handle, hosted, asked } => {
                if let Some(asked) = asked {
                    note_delivery(asked.elapsed());
                }
                // Made here if no read needed it (a change of kept levels
                // alone), so that the slots find it.
                made += asks(&hosted);
                let _ = hosted.texture();
                let slots: Vec<((usize, u32), Slot)> = with_registry(|r| match r.get_mut(&handle) {
                    // Released since: nothing shows it.
                    None => Vec::new(),
                    Some(e) => {
                        if e.shown.is_none() && e.first_null != 0 {
                            note_null_wait(crate::frame::current().saturating_sub(e.first_null - 1));
                        }
                        if e.ident != 0 {
                            with_by_ident(|b| b.insert(e.ident, handle));
                        }
                        e.shown = Some(hosted);
                        e.slots.iter().map(|(&at, &slot)| (at, slot)).collect()
                    }
                });
                // Outside the registry's lock: a making takes its heap's
                // stripe lock, then the registry's ([`shown`], [`slot_made`]).
                let mut stale = Vec::new();
                for ((heap, index), (key, resource, desc)) in slots {
                    if crate::descriptor::metal::remake_mip(heap, index, key, &resource, &desc) {
                        remade += 1;
                    } else {
                        stale.push(((heap, index), key));
                    }
                }
                forget_slots(handle, &stale);
            }
        }
    }
    if remade > 0 {
        crate::mips::remade(remade);
    }
    crate::slow_frame::drained(count, uploaded, made);
    staging
}

/// How long changes that read took, from the title's asking for the levels
/// to the submission that shows them (ms), since the last line; at most
/// [`DELIVERIES`] of them.
static DELIVERED: Mutex<Vec<u32>> = Mutex::new(Vec::new());
const DELIVERIES: usize = 1 << 16;

fn note_delivery(took: std::time::Duration) {
    let mut all = DELIVERED.lock().unwrap_or_else(|e| e.into_inner());
    if all.len() < DELIVERIES {
        all.push(took.as_millis().min(u128::from(u32::MAX)) as u32);
    }
}

/// Median, 95th percentile and most of `all`, and how many; sorts it.
fn spread(all: &mut [u32]) -> [u32; 4] {
    all.sort_unstable();
    let at = |q: usize| all.get((all.len() * q / 100).min(all.len().saturating_sub(1))).copied().unwrap_or(0);
    [at(50), at(95), all.last().copied().unwrap_or(0), all.len() as u32]
}

/// With the frame summary, with the switch on or `VICTORY_METAL_DELIVERY_LOG=1`:
/// how much of the textures' new bytes went by handles and how much from
/// title memory, there as uploaded and as it would be without
/// `VICTORY_METAL_TEX_MIP_DROP` (the share is of that); what the latter hold
/// now, both ways; and how long the handles' changes took.
pub(crate) fn cover_log() {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| crate::mips::on() || crate::switch::on("VICTORY_METAL_DELIVERY_LOG")) {
        return;
    }
    static SEEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    let since = |k: usize, now: u64| now - SEEN[k].swap(now, Relaxed);
    let (handles, bytes) = (since(0, MADE.load(Relaxed)), since(1, UPLOADED.load(Relaxed)));
    let [old, old_bytes, old_full] = super::texture::take_first_uploads();
    let [held, held_bytes, held_full] = super::texture::from_memory();
    let mib = |n: u64| n as f64 / (1 << 20) as f64;
    let share = 100.0 * bytes as f64 / ((bytes + old_full) as f64).max(1.0);
    let [half, p95, most, n] = spread(&mut std::mem::take(&mut *DELIVERED.lock().unwrap_or_else(|e| e.into_inner())));
    tracing::info!(
        "mips cover: handles {:.1} MiB uploaded, {handles} textures made, old path {:.1} MiB/{old} uploaded, {:.1} MiB with every level; handles' share {share:.0} %; \
         old path holds {held} textures, {:.0} MiB, {:.0} MiB with every level; handles hold {:.0} MiB; delivery of {n} changes \
         (asked for to shown) median {half} ms, p95 {p95} ms, most {most} ms",
        mib(bytes),
        mib(old_bytes),
        mib(old_full),
        mib(held_bytes),
        mib(held_full),
        mib(MADE_BYTES.load(Relaxed).saturating_sub(GONE_BYTES.load(Relaxed))),
    );
}

/// The bytes uploaded into the handles' textures since the start.
#[cfg(test)]
pub(crate) fn uploaded() -> u64 {
    UPLOADED.load(Relaxed)
}

/// The handles' textures that stand now.
#[cfg(test)]
pub(crate) fn standing() -> u64 {
    MADE.load(Relaxed) - GONE.load(Relaxed)
}

/// For the line: the handles' textures made and gone since the start.
pub(crate) fn figures() -> String {
    let (made, gone) = (MADE.load(Relaxed), GONE.load(Relaxed));
    let (made_bytes, gone_bytes) = (MADE_BYTES.load(Relaxed), GONE_BYTES.load(Relaxed));
    format!(
        "the handles' textures since the start: {made} made, {gone} gone, {} standing with {:.1} MiB; Metal made none for {}",
        made.saturating_sub(gone),
        made_bytes.saturating_sub(gone_bytes) as f64 / (1 << 20) as f64,
        NOT_MADE.load(Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// mac: the handle a texture's ident names is forgotten with it, and only by it.
    #[test]
    fn a_released_handle_leaves_the_ident_map_only_for_itself() {
        let (a, b, ident) = (0x7_1000_0001_u64, 0x7_1000_0002_u64, 0x8000_00ab_0000_0003_u64);
        handle_made(a, ident);
        handle_made(b, ident);
        with_by_ident(|m| m.insert(ident, b));
        handle_released(a);
        assert_eq!(with_by_ident(|m| m.get(&ident).copied()), Some(b), "another handle's release leaves it");
        handle_released(b);
        assert_eq!(with_by_ident(|m| m.get(&ident).copied()), None, "its own release forgets it");
        assert!(with_registry(|r| !r.contains_key(&b)));
        #[cfg(windows)]
        {
            let (shown, id, stood) = shown_and_ident(b, true);
            assert!(shown.is_none() && id == 0 && !stood, "a released handle shows nothing");
        }
    }

    /// A slot the title wrote again while an exchange found its old record
    /// gone is still the handle's; one not written again is forgotten.
    #[cfg(windows)]
    #[test]
    fn a_slot_noted_again_meanwhile_is_not_forgotten() {
        let handle = 0x7_1000_0003_u64;
        handle_made(handle, 0);
        let (resource, desc) = ([0u32; 14], [0u32; 16]);
        slot_made(handle, 1, 5, 11, &resource, &desc);
        slot_made(handle, 1, 6, 12, &resource, &desc);
        let collected = [((1usize, 5u32), 11u64), ((1, 6), 12)];
        slot_made(handle, 1, 5, 13, &resource, &desc);
        forget_slots(handle, &collected);
        let left = with_registry(|r| r[&handle].slots.iter().map(|(&at, slot)| (at, slot.0)).collect::<Vec<_>>());
        assert_eq!(left, [((1, 5), 13)]);
        handle_released(handle);
    }

    #[test]
    fn the_spread_is_of_what_there_is() {
        assert_eq!(spread(&mut []), [0; 4]);
        assert_eq!(spread(&mut [7]), [7, 7, 7, 1]);
        let mut all: Vec<u32> = (1..=100).rev().collect();
        assert_eq!(spread(&mut all), [51, 96, 100, 100]);
    }

    /// mac: how long handles stayed null, by bucket.
    #[test]
    fn null_waits_are_bucketed_by_frames() {
        let _ = take_null_waits();
        for frames in [0, 1, 2, 3, 4, 15, 16, 900] {
            note_null_wait(frames);
        }
        let w = take_null_waits();
        // Other tests may add to the counts meanwhile: at least these.
        assert!(w[0] >= 1 && w[1] >= 1 && w[2] >= 2 && w[3] >= 2 && w[4] >= 2, "{w:?}");
    }
}
