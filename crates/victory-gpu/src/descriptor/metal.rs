//! mac: a shader-visible title heap's Metal twin (`VICTORY_GPU=metal`): an
//! array of Apple's shader-converter descriptor entries (24 bytes: GPU
//! address, texture view id, metadata) in the title's slot order, in memory
//! of ours wrapped for the GPU. Translated shaders index it at the title's
//! slot positions, as they index the D3D12 path's host heap.
//!
//! Entries come from the views the title's records name (`view_at`): a
//! buffer or constant buffer is its range's GPU address (through the wraps
//! of title memory, `crate::metal::memory`) and size; a sampler, a Metal
//! sampler state (one per distinct description); a texture, its Metal
//! view's id.
//!
//! A view heap's twin also serves shaders that read title memory at
//! addresses they compute: after the title's slots, a pair of entries per
//! wrap and a page table naming them (`crate::metal::pages`), and the view
//! addresses (`victory_shader::emit`, "View addresses"), four dwords per
//! slot as the D3D12 path's host heap keeps them. Draws and dispatches with
//! no view heap bound use a twin of our own with no title slots ([`own`]).
//!
//! As translated shaders expect of the host's heaps (`victory_shader::emit`,
//! "Heap indices" and "Buffer views at computed heap indices"): a view
//! heap's twin has at least `HEAP_VIEWS` entries and a sampler heap's
//! `HEAP_SAMPLERS`, those past the title's slots and the pairs null (the
//! null raw views at `NULL_BUFFER_VIEW` and the index below among them), and
//! a view heap's twin keeps the view-stride table (root SRV `t255`), a dword
//! per index: the stride and integer kind of the buffer view there, 0 for
//! none. Without them shaders indexing the heap read past its end (wild
//! descriptors) and found no buffer view at computed indices.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};

use super::{VIEW_TAG, View, view_at};
use crate::metal::pages::{self, Ours, Table};
use crate::metal::{Handle, SamplerArgs};
use crate::object::This;

/// One entry, as the converter's runtime lays it out.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) gpu: u64,
    pub(crate) view: u64,
    pub(crate) metadata: u64,
}

/// Writes a 24-byte converter descriptor entry without exposing a torn
/// `(gpu, metadata)` pair to a concurrently executing GPU shader: zeroes
/// `metadata` first (bounds = 0), updates `view` and `gpu`, then publishes
/// the new `metadata`.
///
/// # Safety
/// `dst` must point to a valid, 8-byte-aligned `Entry` in writable memory.
pub(crate) unsafe fn write_entry(dst: *mut Entry, entry: Entry) {
    // SAFETY: `Entry` is `#[repr(C)]` of three `u64`s (8-byte aligned).
    let words = unsafe { &*(dst.cast::<[AtomicU64; 3]>()) };
    words[2].store(0, Ordering::Release);
    words[1].store(entry.view, Ordering::Release);
    words[0].store(entry.gpu, Ordering::Release);
    words[2].store(entry.metadata, Ordering::Release);
}

/// mac (`VICTORY_MEMORY_COUNT`): the bytes of the threads' short forms of
/// the placed views' shapes (`VICTORY_SLOT_DIRECT`), and those threads.
pub(super) fn short_forms_held() -> (usize, usize) {
    direct::held()
}

/// Sentinel stored in `MetalHeap::keys` by [`forget_uses`] so `mirror` still
/// re-syncs a forgotten slot if the title later writes or clears it, while
/// clean unwritten null slots (`0`) can be skipped without locking.
const FORGOTTEN_KEY: u64 = u64::MAX;

/// Stripes of per-slot locks on [`MetalHeap`]: concurrent `mirror` calls
/// cannot tear `entries[index]` against `keys[index]`.
const SLOT_LOCKS: usize = 256;
/// Chunk size (`1 << WRAP_CHUNK_SHIFT` = 1,024 slots) used by [`USES`] so
/// per-slot buffer rewrites stay lock-free once their wrap is registered in the
/// chunk, while `forget_uses` only scans chunks that touched the gone wrap.
const WRAP_CHUNK_SHIFT: usize = 10;

/// Metadata collected while building one Metal heap entry (avoids TLS traffic).
#[derive(Default)]
struct SlotMeta {
    wrap_id: u64,
    /// mac (`made`): the wrap's (or span's) object, which a lookup pins for
    /// the segment being recorded; a slot written from what was kept pins it
    /// the same (`crate::metal::memory::pin`).
    wrap_handle: u64,
    null_view: u64,
    missed_va: u64,
    texture: Option<Arc<crate::metal::texture::MetalTexture>>,
    depth: Option<(Arc<crate::metal::texture::MetalTexture>, bool)>,
    texback: Option<usize>,
    /// A texture view's title resource (0: no texture view), whatever the
    /// view's format, levels or twin: [`MetalHeap::slot_resource`].
    tex_root: u64,
    /// mac: what the slot was made, for the heap sync's counts
    /// (`crate::metal::upload_stats::kind`; log only).
    kind: u8,
    /// mac (`VICTORY_HEAP_SYNC_CACHE=1`, [`made`]): set where the entry may
    /// be kept by its view record: a raw or structured buffer view, or a
    /// constant buffer view, all of whose bytes one wrap holds (and with
    /// `VICTORY_HEAP_SYNC_TYPED=1` a typed one with a texture buffer of its
    /// own over that wrap); the memory named for the page table at its
    /// making (address, bytes).
    named: Option<(u64, u64)>,
    /// mac (`made`, log only): why a buffer or constant buffer view's entry
    /// may not be kept ([`unkept`]; 0: it may, or it is no such view).
    unkept: u8,
    /// mac (`VICTORY_HEAP_SYNC_TYPED=1`): what a typed buffer view was made
    /// from ([`made::typed`]; `made::typed::NO`: it is none).
    typed: u8,
    /// `VICTORY_MIPS_ON_CARD`: the view is of a mip handle: which texture its
    /// levels are (`mipcard::shown_and_ident`), and whether the handle showed
    /// none yet (the entry made is null).
    mip: bool,
    mip_ident: u64,
    mip_null: bool,
}

/// mac (`VICTORY_HEAP_SYNC_CACHE=1`, log only): a line for every frame
/// summary, over its `frames` frames, of what the slots written from what
/// was kept did besides: the wraps they pinned that their segment had not
/// pinned yet. `None` without the switch.
///
/// And how often the places may have moved and a wrap or span went (the
/// steps of `memory`'s two epochs a frame), and with
/// `VICTORY_HEAP_SYNC_CACHE_CHECK=1` what the check found.
pub(crate) fn kept_line(frames: f64) -> Option<String> {
    made::on().then(|| {
        let line = made::line(frames.max(1.0), made::take_pinned(), made::take_epochs(), made::checking().then(made::take_checked));
        // mac (`VICTORY_HEAP_SYNC_TYPED=1`; without it why typed views are not kept is said all the same).
        let line = line + &made::typed_line(frames.max(1.0), made::typed_mode(), made::take_typed());
        if made::by_thread2() {
            line + &made::thread2_line(frames.max(1.0), made::take_thread2())
        } else if made::by_thread() {
            line + &made::thread_line(frames.max(1.0), made::take_thread())
        } else {
            line
        }
    })
}

/// Why a buffer or constant buffer view is not kept by its view record
/// (`crate::metal::upload_stats::add_unkept` counts them).
mod unkept {
    /// A typed view: its texture buffer has a life of its own. (With
    /// `VICTORY_HEAP_SYNC_TYPED=1` only one that may not be kept even so.)
    pub(super) const TYPED: u8 = 1;
    /// A wrap holds only the first part of it.
    pub(super) const PART: u8 = 2;
    /// No wrap holds it (yet).
    pub(super) const NO_WRAP: u8 = 3;
}

/// mac: `VICTORY_BUILDING_SHORT=1` (off by default; from arch/ds-queue
/// 53d5201c, its readers' part alone): a heap sync's batch
/// (`MetalHeap::sync_changed`, where it takes `BUILDING` itself) lets the
/// lock go and takes it again about every [`SHORT_CHUNK`] slots, after
/// noting the uses of the slots made so far.
///
/// Why: an exclusive take (a mapped view entering or going, 197 a frame)
/// waits for the batch to end, and every shared take that comes meanwhile
/// queues behind it: 6.9 of the recording threads' 9.1 ms a frame of waiting
/// (runs p3_1 and p3_c, 14 Dec 2026). The batches held it 4.0 ms a frame in
/// 14.8 holds, 5 ms the longest of a typical window.
///
/// What stays: a slot is made whole under one hold (a release cannot fall
/// between finding its wrap, making the slot and noting the use). What
/// changes: a wrap may be released between two pieces of one batch; the
/// slots made from it earlier in the batch are then made null and listed to
/// be made again, as any slot of a wrap released is.
///
/// Not taken from 53d5201c: `wrap` making its Metal buffer before the lock
/// (0.1 takes a frame in those runs).
fn building_short() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if cfg!(test) && BUILDING_SHORT_TEST.load(Ordering::Relaxed) {
        return true;
    }
    *ON.get_or_init(|| {
        let on = crate::switch::on("VICTORY_BUILDING_SHORT");
        if on {
            tracing::info!(
                "VICTORY_BUILDING_SHORT=1: a heap sync lets BUILDING go about every 256 slots (the \"building holds\" line \
                 counts the times)"
            );
        }
        on
    })
}

/// Slots a heap sync makes under one hold of `BUILDING` with the switch
/// (to the end of the stripe it is in).
pub(crate) const SHORT_CHUNK: usize = 256;

/// mac (`VICTORY_SLOT_NULLS`): slots of empty references.
pub(crate) mod nulls;

/// mac: the typed views no slot names any more (`VICTORY_TYPED_VIEW_SWEEP`).
pub(crate) mod typed_sweep;

/// mac: slots made while mapped views enter and leave, many threads at once.
#[cfg(test)]
mod stress;

/// Held by each test that turns `VICTORY_MIRROR_VIEW_NOLOCK` on or off for
/// the process (`crate::metal::memory::VIEW_NOLOCK_TEST`), that holds
/// `BUILDING` for long, or that needs it free, so that no two run at once.
/// Why: one of them enters a view from inside a slot's making, which holds
/// `BUILDING` shared; had another turned the switch off just then, the view
/// would take `BUILDING` alone on the thread that holds it, and wait for
/// ever (the descriptor tests hung so, 14 Dec 2026). And one holds it
/// shared with a view waiting to take it alone, for tens of milliseconds:
/// the tests of slots put off, which try to take it and must not fail to,
/// failed whenever they ran in that time.
#[cfg(test)]
pub(super) static BUILDING_TESTS: Mutex<()> = Mutex::new(());

/// The stress test turns the stalls on ([`stall_point`]).
#[cfg(test)]
pub(crate) static STALLS_TEST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A point between two steps of a slot's making, of a view's entering, or
/// of the forgotten slots' sync, where the stress test (`stress`) makes the
/// thread stand for a while now and then: the steps are nanoseconds apart,
/// and what another thread does between them shows only when one is held
/// there. Nothing outside tests, and nothing in a test that has not turned
/// [`STALLS_TEST`] on.
#[cfg(test)]
pub(crate) fn stall_point() {
    thread_local! {
        static TURN: std::cell::Cell<u64> = const { std::cell::Cell::new(0x9e37_79b9_7f4a_7c15) };
    }
    if !STALLS_TEST.load(Ordering::Relaxed) {
        return;
    }
    let turn = TURN.with(|t| {
        let mut x = t.get() ^ (t.as_ptr() as u64);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        t.set(x);
        x
    });
    // One time in 24 it stands for a while (a few thousand turns of a spin:
    // long enough for a view to enter and wake its slots).
    if turn.is_multiple_of(24) {
        for _ in 0..2_000 + turn % 6_000 {
            std::hint::spin_loop();
        }
    }
}

/// Tests turn the switch on and off for the process.
static BUILDING_SHORT_TEST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    /// What a test does at each step of a slot that found no wrap
    /// (`MetalHeap::write_made_in_stripe`): called with the step's number on
    /// the thread that makes the slot.
    pub(super) static MISSED_STOP: std::cell::RefCell<Option<Box<dyn Fn(u8)>>> = const { std::cell::RefCell::new(None) };
}

/// A step of a slot that found no wrap, for the test that lets a view enter
/// at each of them: 0 before the slot notes itself as waiting, 1 once it
/// has, 2 once its key is stored, 3 after its look at the wraps' count.
#[cfg(test)]
fn missed_stop(step: u8) {
    stall_point();
    // Taken out while it runs: what it does may make slots of its own.
    let stop = MISSED_STOP.with(|s| s.borrow_mut().take());
    if let Some(stop) = stop {
        stop(step);
        MISSED_STOP.with(|s| *s.borrow_mut() = Some(stop));
    }
}

/// What a slot is made: its entry and what is written with it
/// ([`MetalHeap::write_made_in_stripe`]).
/// What writing a slot gives back ([`MetalHeap::write_made_in_stripe`]):
/// what to drop outside the locks, and the wrap to note for the slot's chunk.
type Written = (
    Option<(
        Option<super::ViewPin>,
        Option<Arc<crate::metal::texture::MetalTexture>>,
        Option<(Arc<crate::metal::texture::MetalTexture>, bool)>,
    )>,
    Option<(u64, u32)>,
);

/// How a view's pin comes to a slot's writing. Owned: by value, moved from
/// function to function and into the list of what to drop (the pin with
/// its view is 128 to 144 bytes, copied at each move). Lent (mac,
/// `VICTORY_SLOT_MOVES_LEAN=1`): by reference, and taken out of its place
/// once, where it goes into that list: only a pin that holds references,
/// whose drop must wait until the locks are let go. What is left in the
/// lender's place holds none, and is dropped where the lender drops it.
enum Pin<'a> {
    Owned(Option<super::ViewPin>),
    Lent(&'a mut Option<super::ViewPin>),
}

impl Pin<'_> {
    fn get(&self) -> Option<&super::ViewPin> {
        match self {
            Pin::Owned(pin) => pin.as_ref(),
            Pin::Lent(pin) => pin.as_ref(),
        }
    }

    /// The pin itself, out of its place.
    fn take(self) -> Option<super::ViewPin> {
        match self {
            Pin::Owned(pin) => pin,
            Pin::Lent(pin) => pin.take(),
        }
    }
}

/// mac: `VICTORY_SLOT_MOVES_LEAN=1` (off by default; the
/// specification of 21 December for the copies in our code, with the
/// rule for lists that hold destructors): on the way of a slot made from
/// its view, the view's pin is lent to the functions that write the slot
/// and not moved through them ([`Pin`]), and a heap sync's lists of plain
/// data (the keys of a stripe's batch, its slots, the wraps to note) are
/// the thread's own, kept between syncs with the room they grew to, where
/// each sync made them anew and grew them again. The lists that hold pins
/// (the views of a batch, what to drop once the locks are free) stay where
/// they were, made and dropped as before: a pin's drop lets go of the
/// title's resources, which takes locks of its own. What is written is the
/// same either way. In a profile of 20 December the moves were 0.9 ms a
/// frame over the recording threads and the lists' growth 0.8.
fn moves_lean() -> bool {
    #[cfg(test)]
    if TEST_MOVES_LEAN.load(Ordering::Relaxed) {
        return true;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_SLOT_MOVES_LEAN").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("VICTORY_SLOT_MOVES_LEAN=1: a view's pin is lent to its slot's writing, and a heap sync's lists of plain data are the thread's own");
        }
        on
    })
}

/// Tests turn `VICTORY_SLOT_MOVES_LEAN` on for the process.
#[cfg(test)]
static TEST_MOVES_LEAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Tests: called once, when the thread named next makes a slot from its
/// view, after the view's entry is made and before the slot is written.
#[cfg(test)]
static AT_ENTRY: Mutex<Option<(std::thread::ThreadId, Box<dyn FnOnce() + Send>)>> = Mutex::new(None);

/// A heap sync's lists of plain data, the thread's own between syncs
/// (`VICTORY_SLOT_MOVES_LEAN=1`): taken whole for a sync and given back
/// empty, so that a sync inside a sync finds none and makes its own.
#[derive(Default)]
struct SyncLists {
    noted: Vec<(u64, u32)>,
    stripe_live: Vec<(u32, u64)>,
    batch_keys: Vec<(u32, u32)>,
}

thread_local! {
    static SYNC_LISTS: std::cell::Cell<SyncLists> = const { std::cell::Cell::new(SyncLists { noted: Vec::new(), stripe_live: Vec::new(), batch_keys: Vec::new() }) };
}

/// What [`MetalHeap::direct`] did of a slot (`VICTORY_SLOT_DIRECT`).
enum Direct {
    No,
    Checked,
    Written(Written),
}

struct MadeSlot {
    entry: Entry,
    meta: SlotMeta,
    /// The slot's address words, and its stride and kind word.
    words: [u32; 4],
    stride: u32,
    /// Whether the record named a current view (else the slot is unwritten).
    has_view: bool,
    /// `crate::metal::memory::wrap_epoch` before the entry was made.
    epoch_before: u64,
}

/// The CPU-fed texture each slot of a stripe views, by the slot's place
/// among the stripe's slots ([`SlotTextures::place`]): a pointer a slot, no
/// hashing. Grown to the highest slot that held one. Asked as the map it
/// replaces was: by slot index.
struct SlotTextures<T>(Vec<Option<T>>);

impl<T> SlotTextures<T> {
    const fn new() -> Self {
        Self(Vec::new())
    }

    /// Slot `index`'s place among its stripe's slots: the stripes take the
    /// heap's blocks of 256 slots in turn (`(index >> 8) & (SLOT_LOCKS - 1)`),
    /// so a stripe's blocks are every `SLOT_LOCKS`th.
    #[inline]
    fn place(index: u32) -> usize {
        ((index as usize >> 8) / SLOT_LOCKS) << 8 | (index as usize & 0xff)
    }

    #[inline]
    fn get(&self, index: &u32) -> Option<&T> {
        self.0.get(Self::place(*index))?.as_ref()
    }

    /// Slot `index` holds `value` from now on: what it held.
    #[inline]
    fn insert(&mut self, index: u32, value: T) -> Option<T> {
        let at = Self::place(index);
        if self.0.len() <= at {
            self.0.resize_with(at + 1, || None);
        }
        self.0[at].replace(value)
    }

    /// Slot `index` holds nothing from now on: what it held.
    #[inline]
    fn remove(&mut self, index: &u32) -> Option<T> {
        self.0.get_mut(Self::place(*index))?.take()
    }

    /// No slot holds anything from now on: what they held.
    fn take_all(&mut self) -> impl Iterator<Item = T> + use<T> {
        std::mem::take(&mut self.0).into_iter().flatten()
    }
}

#[cfg(test)]
mod slot_textures_tests {
    use super::{SLOT_LOCKS, SlotTextures};
    use std::collections::HashMap;

    /// The stripes' arrays answer as the maps by slot index they replace:
    /// the same answers to the same inserts, removals and lookups, each slot
    /// asked of its own stripe, over slots of every stripe and of several
    /// blocks of one stripe.
    #[test]
    fn the_array_by_slot_answers_as_the_map_by_slot_index_did() {
        let stripe_of = |index: u32| (index as usize >> 8) & (SLOT_LOCKS - 1);
        let mut arrays: Vec<SlotTextures<u64>> = (0..SLOT_LOCKS).map(|_| SlotTextures::new()).collect();
        let mut maps: Vec<HashMap<u32, u64>> = (0..SLOT_LOCKS).map(|_| HashMap::new()).collect();
        // Slots up to five blocks of every stripe, and the last slot of a heap of a million.
        let slots = (SLOT_LOCKS as u32 * 256 * 5).max(1 << 12);
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for step in 0..200_000u64 {
            let r = next();
            let index = if r & 0xff == 0 { 999_999 } else { (r >> 8) as u32 % slots };
            let s = stripe_of(index);
            match (r >> 40) % 4 {
                0 | 1 => assert_eq!(arrays[s].insert(index, step), maps[s].insert(index, step), "insert at {index}"),
                2 => assert_eq!(arrays[s].remove(&index), maps[s].remove(&index), "remove at {index}"),
                _ => assert_eq!(arrays[s].get(&index), maps[s].get(&index), "get at {index}"),
            }
        }
        // What is left is the same, slot by slot, and nothing else is held.
        let mut held = 0usize;
        for index in (0..slots).chain([999_999]) {
            let s = stripe_of(index);
            assert_eq!(arrays[s].get(&index), maps[s].get(&index), "left at {index}");
            held += usize::from(arrays[s].get(&index).is_some());
        }
        assert_eq!(held, maps.iter().map(HashMap::len).sum::<usize>());
        assert_eq!(arrays.iter().map(|a| a.0.iter().flatten().count()).sum::<usize>(), held);
        assert!(held > 1000, "the test holds something: {held}");
        // Taken all at once (a heap's end), they are what the maps hold, and the arrays hold nothing more.
        let mut taken: Vec<u64> = arrays.iter_mut().flat_map(|a| a.take_all().collect::<Vec<_>>()).collect();
        let mut expected: Vec<u64> = maps.iter().flat_map(|m| m.values().copied()).collect();
        taken.sort_unstable();
        expected.sort_unstable();
        assert_eq!(taken, expected);
        assert!(arrays.iter().all(|a| a.0.is_empty()));
    }

    /// Two slots of one stripe never share a place, and a stripe's places
    /// are as many as its slots.
    #[test]
    fn a_slots_place_is_its_own_in_its_stripe() {
        let slots = SLOT_LOCKS as u32 * 256 * 3;
        let mut taken = vec![vec![false; 256 * 3]; SLOT_LOCKS];
        for index in 0..slots {
            let stripe = (index as usize >> 8) & (SLOT_LOCKS - 1);
            let place = SlotTextures::<u64>::place(index);
            assert!(place < 256 * 3, "slot {index} at {place}");
            assert!(!std::mem::replace(&mut taken[stripe][place], true), "slot {index} shares place {place}");
        }
    }
}

/// mac: `VICTORY_HEAP_SYNC_CACHE=1` (off by default): what a buffer or
/// constant buffer view was made is kept by its view record (index and
/// generation), and a heap sync that finds a changed slot naming a record
/// kept writes the slot from it: no view pinned, no buffer or wrap looked
/// up, no address words made again.
///
/// Why: the title writes its tables anew each frame from the same views:
/// 81 % of the records a heap sync made into a slot it had made within the
/// last 8 frames, and of 57,500 changed slots a frame 48,500 were buffers
/// and constants (run morn_1, 14 Dec 2026, 9586f6d4).
///
/// What is kept ([`Made`]): only an entry that depends on nothing but the
/// view and the wrap its memory lies in: a buffer or constant buffer view
/// whose whole range one wrap holds, raw or structured (the stand-in
/// texture buffer for typed accesses lives for the run). Not kept: texture
/// views (the texture may be remade, promoted or evicted, and a slot's
/// making marks and lists it), samplers, typed buffer views (their texture
/// buffers and shadows have a life of their own), a view no wrap holds yet
/// or holds in part, and null views.
///
/// When a kept one goes:
/// - its wrap is released ([`wrap_gone`]): the wrap's GPU addresses are
///   gone. Each kept entry carries the count of wraps released when it was
///   made or last found good; one found later is good only if its wrap is
///   not among those released since ([`made::RELEASED`] of them are
///   remembered: with more since, it goes);
/// - its view's resource is released (`super::forget`): the record's
///   generation is spent, and the entry is taken out by its key;
/// - another record takes its place in the table.
/// mac: `VICTORY_SLOT_DIRECT=1` (off by default; the design of 21
/// December for views made from their record): a slot whose record names a
/// constant buffer view or a placed buffer view that is not typed is made
/// from the record's two words, without the view being built from them and
/// an entry made of the view (`View`, [`entry`], the address words and the
/// stride from the view): the address is in the record, and what the view's
/// shape gives (its range for the entry, its stand-in, its address words'
/// offset and record count, its stride and kind) is worked out once a shape
/// by the functions the usual way calls ([`direct::Short`], kept by the
/// thread). The wrap is looked up as ever ([`crate::metal::memory::translate`]:
/// the thread's kept wraps, the pin for the segment, a lazy wrap made
/// resident), the memory is named for the page table, and the slot is
/// written with the same book-keeping ([`MetalHeap::write_made_in_stripe`]:
/// its wrap, so that the wrap's release finds it). Only a view all of which
/// one wrap holds goes this way, as only such a one is kept by its record
/// ([`made`]); anything else (no wrap, part of a wrap, a typed view, a
/// texture, a mip handle, a view of a resource object) is made the usual
/// way. The view is not held for the slot, as with what is kept.
///
/// `=check`: every slot that would go this way is worked out so and then
/// made the usual way; the two are compared whole and the differences
/// counted, with the slots given to the usual way (so that no difference
/// with nothing compared does not read as good). The line after the frame
/// summary says them. A run with `=1` is for after one with `=check`.
///
/// Only with `VICTORY_VIEW_SHAPE_PADDING=2` (the measured set has it; said
/// and left off without): a thread keeps a short form by shape number, and
/// without that switch the title's shapes run to millions (every view of a
/// buffer a shape of its own), hundreds of megabytes a thread.
/// mac: `VICTORY_SLOT_COUNT_LOCAL=1` (off by default; an audit of the hot
/// path of 21 December): the counts of slots made direct (by kind), given
/// to the usual way (by why) and of kept records found
/// (`VICTORY_HEAP_SYNC_CACHE=thread2`) are added up by each thread in cells
/// of its own and poured into the shared counters once a sync of changed
/// slots (`MetalHeap::sync_changed`), not written into them for every slot:
/// about 62,000 atomic writes a frame from ten threads into one cache line.
/// The lines say the same numbers.
fn count_local() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_SLOT_COUNT_LOCAL").is_ok_and(|v| v == "1");
        if on {
            tracing::info!("VICTORY_SLOT_COUNT_LOCAL=1: the slots' counts (made direct, given, kept records found) are added up by thread and poured out once a sync");
        }
        on
    })
}

/// What a thread counted in cells of its own ([`count_local`]) goes into the
/// shared counters when this is dropped: at the end of a sync of changed slots.
struct CountsPoured;

impl Drop for CountsPoured {
    fn drop(&mut self) {
        direct::pour();
        nulls::pour();
        made::pour();
    }
}

mod direct {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

    use super::{Entry, MadeSlot, SlotMeta};
    use crate::descriptor::{View, inline};
    use crate::metal::memory_count::{Arrays, Counted};
    use crate::metal::upload_stats::kind;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Mode {
        Off,
        On,
        Check,
    }

    pub(super) fn mode_of(value: Option<&str>) -> Mode {
        match value.map(str::trim) {
            Some("1") => Mode::On,
            Some("check") => Mode::Check,
            _ => Mode::Off,
        }
    }

    /// Tests set the mode for the process (0: the environment's).
    pub(super) static TEST_MODE: AtomicU8 = AtomicU8::new(0);

    pub(super) fn mode() -> Mode {
        if cfg!(test) {
            match TEST_MODE.load(Ordering::Relaxed) {
                1 => return Mode::On,
                2 => return Mode::Check,
                _ => {}
            }
        }
        static MODE: OnceLock<Mode> = OnceLock::new();
        *MODE.get_or_init(|| {
            let mode = mode_of(std::env::var("VICTORY_SLOT_DIRECT").ok().as_deref());
            // A thread keeps a short form by shape number: only where shapes are few.
            if mode != Mode::Off && !inline::shapes_are_few() {
                tracing::warn!(
                    "VICTORY_SLOT_DIRECT does nothing without VICTORY_VIEW_SHAPE_PADDING=2: without it nearly every view of a buffer is \
                     a shape of its own, and each thread would keep a short form for each"
                );
                return Mode::Off;
            }
            match mode {
                Mode::On => tracing::info!(
                    "VICTORY_SLOT_DIRECT=1: slots of constant buffer views and of placed buffer views that are not typed are made from \
                     their records' words (the \"slots made direct\" line after the frame summary)"
                ),
                Mode::Check => tracing::info!(
                    "VICTORY_SLOT_DIRECT=check: such slots are worked out from their records' words, made the usual way and compared \
                     (the \"slots made direct\" line after the frame summary)"
                ),
                Mode::Off => {}
            }
            mode
        })
    }

    /// What a placed buffer view's shape gives a slot, whatever the address.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct Short {
        /// The view's range in its resource for the entry ([`super::buffer_range`]).
        offset: u64,
        size: u64,
        /// The stand-in of its format's kind.
        stand: u64,
        /// The address words at address 0 of the resource, and whether
        /// words 0 and 1 move with the address (`host::buffer_range` gives
        /// the view a range; else they are as here whatever the address).
        words: [u32; 4],
        moves: bool,
        /// The stride and kind word.
        stride: u32,
    }

    /// Two addresses a placed view's words are made at to see how they go by the address.
    const PROBES: [u64; 2] = [0x12_3456_0000, 0x65_4321_0000];

    fn address_of(words: [u32; 4]) -> u64 {
        u64::from(words[0]) | u64::from(words[1]) << 32
    }

    /// The short form of shape `number`: `None` if a view of the shape does
    /// not go the direct way (no buffer, a typed view) or if its address
    /// words and stride are not what an address and the shape alone give
    /// (made at two addresses by the usual functions and compared).
    pub(super) fn short_of(number: usize, records: bool) -> Option<Short> {
        let made = PROBES.map(|base| {
            let view = inline::placed_view(number, base)?;
            let stride = crate::descriptor::host::view_stride(&view) | crate::descriptor::host::view_kind(&view);
            let words = crate::descriptor::host::address_words(Some(&view), records);
            Some((view, words, stride))
        });
        let [Some((View::Placed(unordered, resource, desc), words_a, stride_a)), Some((_, words_b, stride_b))] = made else { return None };
        if resource[0] != 1 {
            return None;
        }
        let d: [u32; 10] = desc[..10].try_into().ok()?;
        // (As `buffer_view` tells a typed view.)
        let at = if unordered { 2 } else { 4 };
        if d[1] == 1 && d[0] != 0 && d[8] & 1 == 0 && d[at + 3] == 0 {
            return None;
        }
        let len = u64::from(resource[4]) | u64::from(resource[5]) << 32;
        let (offset, size) = super::buffer_range(&d, unordered, len);
        if stride_a != stride_b || words_a[2..] != words_b[2..] {
            return None;
        }
        let (a, b) = (address_of(words_a), address_of(words_b));
        let moves = if a == b {
            false
        } else if a.wrapping_sub(PROBES[0]) == b.wrapping_sub(PROBES[1]) && a >= PROBES[0] {
            true
        } else {
            return None;
        };
        let at_zero = if moves { a - PROBES[0] } else { a };
        // (Word 1 keeps 16 bits of the address: a view whose words at address 0 already pass them is left.)
        if at_zero >> 48 != 0 {
            return None;
        }
        let words = [at_zero as u32, (at_zero >> 32) as u32, words_a[2], words_a[3]];
        Some(Short { offset, size, stand: super::stand_in(d[0]).unwrap_or(0), words, moves, stride: stride_a })
    }

    thread_local! {
        /// The short forms this thread has worked out, by shape number
        /// (`None`: not yet; a number is never given to another shape).
        static SHORTS: std::cell::RefCell<Counted<Option<Option<Short>>>> = const { std::cell::RefCell::new(Counted::new(&HELD)) };
    }

    /// The threads' [`SHORTS`] together (`VICTORY_MEMORY_COUNT`'s line).
    static HELD: Arrays = Arrays::new();

    /// `VICTORY_SHAPES_SHARED=1`: the short forms by shape number, one table
    /// for every thread in place of the threads' [`SHORTS`]: written by the
    /// first that works one out (a form goes by the shape and the process's
    /// switches alone, so two that do it at once write the same).
    static ALL_SHORTS: crate::descriptor::shared::Shared<Option<Short>> = crate::descriptor::shared::Shared::new();

    /// (their bytes, those threads: none that has a table of its own with `VICTORY_SHAPES_SHARED=1`.)
    pub(super) fn held() -> (usize, usize) {
        let (bytes, threads, _) = HELD.now();
        (bytes + ALL_SHORTS.bytes(), threads)
    }

    pub(super) fn short(number: usize, records: bool) -> Option<Short> {
        if inline::shapes_shared() {
            if let Some(known) = ALL_SHORTS.get(number) {
                return *known;
            }
            // (Not kept while there is no shape or no stand-in, as below.)
            inline::placed_view(number, 0)?;
            super::stand_in(0)?;
            let made = short_of(number, records);
            ALL_SHORTS.set(number, made);
            return made;
        }
        short_own(number, records)
    }

    /// [`short`] without `VICTORY_SHAPES_SHARED`.
    fn short_own(number: usize, records: bool) -> Option<Short> {
        SHORTS.with_borrow_mut(|shorts| {
            if let Some(Some(known)) = shorts.array.get(number) {
                return *known;
            }
            // (A shape not in the table yet is asked for again next time; and so is any shape while there
            // is no stand-in to keep with it, before the device is there: none would be kept as 0.)
            inline::placed_view(number, 0)?;
            super::stand_in(0)?;
            let made = short_of(number, records);
            if shorts.array.len() <= number {
                shorts.array.resize(number + 1, None);
                shorts.count();
            }
            shorts.array[number] = Some(made);
            made
        })
    }

    /// Why a slot is given to the usual way.
    pub(super) const NO_WRAP: usize = 0;
    pub(super) const PART: usize = 1;
    pub(super) const SHAPE: usize = 2;
    pub(super) const OTHER: usize = 3;

    /// Since the last [`take`]: slots made direct (constant buffer views,
    /// buffer views); slots given to the usual way, by why (no wrap holds
    /// the view, a wrap holds part of it, its shape does not go this way,
    /// its record is of no kind that does); with the check, slots compared
    /// and those that differed.
    static MADE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    static GIVEN: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    static CHECKED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

    /// The slot of record words `i`, `generation` as the direct way makes
    /// it, for a heap with or without its address and stride tables; or why
    /// it is given to the usual way. `BUILDING` is held shared, as for
    /// [`super::entry`].
    pub(super) fn slot(i: u32, generation: u32, addresses: bool, strides: bool) -> Result<MadeSlot, usize> {
        let records = crate::shader_cache::descriptor_as_data();
        let (address, size, stand, slot_kind, words, stride) = if let Some((address, size)) = inline::constant(i, generation) {
            // (A constant buffer view: no range for its address words, read as a raw buffer: `host`.)
            let view = View::Constant(address, size);
            let words = if addresses { crate::descriptor::host::address_words(Some(&view), records) } else { [0; 4] };
            let stride = if strides { crate::descriptor::host::view_stride(&view) | crate::descriptor::host::view_kind(&view) } else { 0 };
            (address, u64::from(size), super::stand_in(0).unwrap_or(0), kind::CONSTANTS, words, stride)
        } else if let Some((base, number)) = inline::placed(i, generation) {
            let Some(short) = short(number, records) else { return Err(SHAPE) };
            let words = if !addresses {
                [0; 4]
            } else if short.moves {
                let at = base + address_of(short.words);
                if at >> 48 != 0 {
                    return Err(SHAPE);
                }
                [at as u32, (at >> 32) as u32, short.words[2], short.words[3]]
            } else {
                short.words
            };
            (base + short.offset, short.size, short.stand, kind::BUFFER, words, if strides { short.stride } else { 0 })
        } else {
            return Err(OTHER);
        };
        if size == 0 {
            return Err(PART);
        }
        let epoch_before = crate::metal::memory::wrap_epoch();
        // Shaders may reach it at computed addresses too (`crate::metal::pages`).
        crate::metal::pages::name_holding(address, size);
        let place = crate::metal::memory::translate(address, size);
        let whole = place.as_ref().is_some_and(|p| p.wrap_id != 0 && size <= p.left as u64);
        if !whole {
            // The usual way makes the slot next, under the same hold of `BUILDING`: it takes what
            // was found here ([`translate`]) and does not look again (a view longer than its wrap
            // is a walk of the spans' tree). Not with the check, which is to compare two lookups.
            if mode() == Mode::On {
                FOUND.with_borrow_mut(|f| f.push((address, size, epoch_before, place)));
            }
            return Err(if place.is_some() { PART } else { NO_WRAP });
        }
        let Some(p) = place else { return Err(NO_WRAP) };
        let meta = SlotMeta {
            wrap_id: p.wrap_id,
            wrap_handle: p.handle,
            null_view: stand,
            kind: slot_kind,
            named: Some((address, size)),
            ..SlotMeta::default()
        };
        Ok(MadeSlot { entry: Entry { gpu: p.gpu, view: stand, metadata: size & 0xffff_ffff }, meta, words, stride, has_view: true, epoch_before })
    }

    thread_local! {
        /// What [`slot`] found for the views it gave to the usual way and
        /// the usual way has not made yet: address, bytes, the wraps'
        /// epoch read before the lookup, the place.
        static FOUND: std::cell::RefCell<Vec<(u64, u64, u64, Option<crate::metal::memory::Place>)>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// `crate::metal::memory::translate` for a view's entry made the usual
    /// way: what [`slot`] found for the same bytes when it gave the slot
    /// over, if it did (taken out) and no wrap has entered since, else a
    /// lookup; a lookup and nothing else without `=1`.
    ///
    /// A wrap can enter under a shared hold of `BUILDING`
    /// (`VICTORY_MIRROR_VIEW_NOLOCK=1`). The usual way's guard against one
    /// that enters while a slot with no wrap is being made is the wraps'
    /// epoch, read before its lookup and again when the slot is written
    /// (`write_made_in_stripe`): an answer found before the usual way read
    /// its epoch would pass that guard as if it were the usual way's own,
    /// and leave the slot empty, or cut short, beside the wrap that came
    /// (a review's note on da3d9cac). So what was found counts only
    /// while the epoch is the one read before it was found.
    pub(super) fn translate(address: u64, size: u64) -> Option<crate::metal::memory::Place> {
        if mode() != Mode::On {
            return crate::metal::memory::translate(address, size);
        }
        let found = FOUND.with_borrow_mut(|f| {
            if f.is_empty() {
                return None;
            }
            f.iter().position(|x| (x.0, x.1) == (address, size)).map(|i| f.swap_remove(i))
        });
        match found {
            Some((_, _, epoch, place)) if epoch == crate::metal::memory::wrap_epoch() => place,
            _ => crate::metal::memory::translate(address, size),
        }
    }

    thread_local! {
        /// `VICTORY_SLOT_COUNT_LOCAL=1`: this thread's counts not poured out yet: made (2), given (4).
        static LOCAL: std::cell::Cell<[u64; 6]> = const { std::cell::Cell::new([0; 6]) };
    }

    fn local(at: usize) {
        LOCAL.with(|c| {
            let mut counts = c.get();
            counts[at] += 1;
            c.set(counts);
        });
    }

    /// The thread's counts go into the shared ones (`super::CountsPoured`).
    pub(super) fn pour() {
        let counts = LOCAL.with(|c| c.replace([0; 6]));
        for (shared, n) in MADE.iter().chain(&GIVEN).zip(counts) {
            if n != 0 {
                shared.fetch_add(n, Ordering::Relaxed);
            }
        }
    }

    /// A slot was made direct, of this kind.
    pub(super) fn made(slot_kind: u8) {
        let at = usize::from(slot_kind == kind::BUFFER);
        if super::count_local() {
            return local(at);
        }
        MADE[at].fetch_add(1, Ordering::Relaxed);
    }

    /// A slot was given to the usual way.
    pub(super) fn given(why: usize) {
        if super::count_local() {
            return local(2 + why);
        }
        GIVEN[why].fetch_add(1, Ordering::Relaxed);
    }

    thread_local! {
        /// The check: what the direct way worked out for the slots this thread is about to make the usual way.
        static EXPECTED: std::cell::RefCell<Vec<(u64, MadeSlot)>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// The check: the slot of record `key` is made the usual way next, on this thread.
    pub(super) fn expect(key: u64, slot: MadeSlot) {
        EXPECTED.with_borrow_mut(|e| e.push((key, slot)));
    }

    /// Whether two slots are the same in all that is written and kept of a
    /// slot (not when they were made).
    pub(super) fn same(a: &MadeSlot, b: &MadeSlot) -> bool {
        let meta = |m: &SlotMeta| {
            (
                (m.wrap_id, m.wrap_handle, m.null_view, m.missed_va),
                (m.texture.is_some(), m.depth.is_some(), m.texback, m.tex_root),
                (m.kind, m.named, m.unkept),
                (m.mip, m.mip_ident, m.mip_null),
            )
        };
        (a.entry, a.words, a.stride, a.has_view) == (b.entry, b.words, b.stride, b.has_view) && meta(&a.meta) == meta(&b.meta)
    }

    /// The check: the slot of record `key` was just made the usual way as
    /// `usual`; compared with what the direct way worked out for it, if
    /// this thread expects it.
    pub(super) fn check(key: u64, usual: &MadeSlot) {
        let Some((_, direct)) = EXPECTED.with_borrow_mut(|e| e.iter().position(|x| x.0 == key).map(|i| e.swap_remove(i))) else { return };
        CHECKED[0].fetch_add(1, Ordering::Relaxed);
        if !same(&direct, usual) {
            CHECKED[1].fetch_add(1, Ordering::Relaxed);
            if CHECKED[2].fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::warn!(
                    key = format_args!("{key:#x}"),
                    direct = ?(direct.entry, direct.words, direct.stride, direct.meta.wrap_id, direct.meta.null_view, direct.meta.kind, direct.meta.named, direct.meta.unkept),
                    usual = ?(usual.entry, usual.words, usual.stride, usual.meta.wrap_id, usual.meta.null_view, usual.meta.kind, usual.meta.named, usual.meta.unkept, usual.meta.missed_va),
                    "VICTORY_SLOT_DIRECT=check: a slot made the usual way is not what its record's words gave"
                );
            }
        }
    }

    /// The slots this thread gave to the usual way or expected of it are
    /// all made, before `BUILDING` is let go: what was found for them and
    /// not taken is forgotten (a wrap may go once the lock is free), and
    /// with the check a slot the usual way did not come to make is counted
    /// (it was not compared).
    pub(super) fn all_made() {
        FOUND.with_borrow_mut(Vec::clear);
        super::nulls::all_made();
        let unmet = EXPECTED.with_borrow_mut(|e| std::mem::take(e).len());
        if unmet != 0 {
            UNMET.fetch_add(unmet as u64, Ordering::Relaxed);
        }
    }

    /// With the check: slots worked out that the usual way did not make, so far.
    static UNMET: AtomicU64 = AtomicU64::new(0);

    /// The line's counts since the last call: made (constants, buffers),
    /// given (by why), checked and differed, and differed since the start.
    pub(super) fn take() -> ([u64; 2], [u64; 4], [u64; 3]) {
        (
            std::array::from_fn(|i| MADE[i].swap(0, Ordering::Relaxed)),
            std::array::from_fn(|i| GIVEN[i].swap(0, Ordering::Relaxed)),
            [CHECKED[0].swap(0, Ordering::Relaxed), CHECKED[1].swap(0, Ordering::Relaxed), CHECKED[2].load(Ordering::Relaxed)],
        )
    }

    /// The line for `frames` frames of these counts.
    pub(super) fn line(mode: Mode, frames: f64, (made, given, checked): ([u64; 2], [u64; 4], [u64; 3])) -> String {
        let a = |n: u64| n as f64 / frames;
        let check = if mode == Mode::Check {
            format!(
                "; check: {:.0} slots a frame worked out from their words and made the usual way, {} of them not the same ({} since the start), \
                 {} so far worked out and not made by the usual way (not compared)",
                a(checked[0]),
                checked[1],
                checked[2],
                UNMET.load(Ordering::Relaxed)
            )
        } else {
            String::new()
        };
        format!(
            "slots made direct (VICTORY_SLOT_DIRECT={}): {:.0} a frame of constant buffer views, {:.0} of buffer views; given to the usual way: \
             {:.0} with no wrap, {:.0} with part of a wrap or no bytes, {:.0} whose shape does not go this way (a texture, a typed view), \
             {:.0} whose record is of another kind{check}",
            if mode == Mode::Check { "check" } else { "1" },
            a(made[0]),
            a(made[1]),
            a(given[NO_WRAP]),
            a(given[PART]),
            a(given[SHAPE]),
            a(given[OTHER]),
        )
    }
}

/// mac (`VICTORY_SLOT_DIRECT`, log only): its line for every frame summary,
/// `None` without the switch.
pub(crate) fn direct_line(frames: f64) -> Option<String> {
    let mode = direct::mode();
    (mode != direct::Mode::Off).then(|| direct::line(mode, frames.max(1.0), direct::take()))
}

mod made {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    use super::Entry;

    /// Whether the switch is on (read once, said once).
    pub(super) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        if cfg!(test) && TEST_ON.load(Ordering::Relaxed) {
            return true;
        }
        *ON.get_or_init(|| {
            let on = crate::switch::on("VICTORY_HEAP_SYNC_CACHE");
            if on {
                tracing::info!(
                    "VICTORY_HEAP_SYNC_CACHE=1: a heap sync writes a changed slot from what its buffer or constant buffer \
                     view was made before, kept by view record until its wrap or its resource is released (the frame \
                     line's \"metal heap sync split\")"
                );
            }
            on
        })
    }

    /// Tests turn the switch on for the process.
    pub(super) static TEST_ON: AtomicBool = AtomicBool::new(false);

    /// What a view record was made, to write a slot from.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(super) struct Made {
        /// The view record: generation << 32 | index (never 0).
        pub(super) key: u64,
        /// [`released`] when it was made or last found good.
        pub(super) seq: u64,
        pub(super) entry: Entry,
        /// The slot's address words and its stride and kind word.
        pub(super) words: [u32; 4],
        pub(super) stride: u32,
        /// The wrap its memory lies in (never 0) and the stand-in the slot
        /// takes when the wrap goes.
        pub(super) wrap_id: u64,
        pub(super) null_view: u64,
        /// The wrap's object (0: not known), pinned at each writing from
        /// this as a lookup pins it.
        pub(super) wrap_handle: u64,
        /// The memory named for the page table at each making: address, bytes.
        pub(super) named: (u64, u64),
        /// `crate::metal::upload_stats::kind`.
        pub(super) kind: u8,
        /// A typed view's ([`typed_mode`]): its entry names a texture buffer
        /// over the wrap, which is given back when the wrap goes.
        pub(super) typed: bool,
    }

    /// What a typed buffer view was made from (`SlotMeta::typed`).
    pub(super) mod typed {
        /// No typed view.
        pub(crate) const NO: u8 = 0;
        /// A texture buffer over the wrap that holds all of it: this one may be kept.
        pub(crate) const WHOLE: u8 = 1;
        /// A shadow copy (a format of three channels, or an offset Metal does
        /// not take): with `VICTORY_SHADOW_TYPED_REFILL=1` it is filled again
        /// at every lookup, and a sweep may take it.
        pub(crate) const SHADOW: u8 = 2;
        /// Its wrap ends inside it.
        pub(crate) const CUT: u8 = 3;
        /// No wrap holds it (yet).
        pub(crate) const NO_WRAP: u8 = 4;
        /// No texture buffer was made (a format or offset not taken): the stand-in.
        pub(crate) const REFUSED: u8 = 5;
    }

    /// Whether typed buffer views are kept.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Typed {
        Off,
        On,
        /// In every other 64 frames (`VICTORY_METAL_AB=typed`).
        Halves,
    }

    /// The setting for `VICTORY_HEAP_SYNC_TYPED` (`on`), whether the records
    /// are kept by thread by the ring of wraps released (`thread2`), and
    /// `VICTORY_METAL_AB`; and what does nothing, to be said.
    pub(super) fn typed_rule(on: bool, thread2: bool, ab: Option<&str>) -> (Typed, Option<&'static str>) {
        let halves = ab.map(str::trim) == Some("typed");
        match (on, thread2, halves) {
            (true, true, false) => (Typed::On, None),
            (true, true, true) => (Typed::Halves, None),
            (true, false, _) => (Typed::Off, Some("VICTORY_HEAP_SYNC_TYPED=1 does nothing without VICTORY_HEAP_SYNC_CACHE=thread2")),
            (false, _, true) => (Typed::Off, Some("VICTORY_METAL_AB=typed does nothing: its switch (VICTORY_HEAP_SYNC_TYPED=1) is off")),
            (false, _, false) => (Typed::Off, None),
        }
    }

    /// Tests set the mode for the process (0: the environment's; else 1 off, 2 on).
    #[cfg(test)]
    pub(super) static TEST_TYPED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

    /// mac: `VICTORY_HEAP_SYNC_TYPED=1` (off by default; only with
    /// `VICTORY_HEAP_SYNC_CACHE=thread2`): a typed buffer view's slot is kept
    /// by its view record too, where one wrap holds all of the view and its
    /// texture buffer is one over that wrap ([`typed::WHOLE`]). About 6,700
    /// such slots a frame were made the usual way in the runs of 22 December,
    /// at about 2.4 us each against 0.6 to 0.8 for one written from what was
    /// kept.
    ///
    /// A kept record goes as every other's does. The texture buffer it names
    /// lives exactly as long as its wrap: `super::wrap_gone` puts the wrap
    /// into the ring first and only then gives its views back, both under
    /// `BUILDING` held alone, and a slot is written from a record under
    /// `BUILDING` held shared. That order must stay: Metal may give the
    /// number of a view that went to a new one, and a record found past its
    /// wrap would then show other data, not zeros.
    pub(super) fn typed_mode() -> Typed {
        #[cfg(test)]
        match TEST_TYPED.load(Ordering::Relaxed) {
            1 => return Typed::Off,
            2 => return Typed::On,
            _ => {}
        }
        static MODE: OnceLock<Typed> = OnceLock::new();
        *MODE.get_or_init(|| {
            let (mode, nothing) =
                typed_rule(crate::switch::on("VICTORY_HEAP_SYNC_TYPED"), on() && by_thread2(), std::env::var("VICTORY_METAL_AB").ok().as_deref());
            if let Some(why) = nothing {
                tracing::warn!("{why}");
            }
            if mode != Typed::Off {
                tracing::info!(
                    halves = mode == Typed::Halves,
                    "VICTORY_HEAP_SYNC_TYPED=1: typed buffer views whose bytes one wrap holds are kept by view record too (the \"typed views\" \
                     part of the \"heap sync cache\" line after the frame summary)"
                );
            }
            mode
        })
    }

    /// Whether typed views are kept, and written from what is kept, in the frame now.
    pub(super) fn typed_now() -> bool {
        match typed_mode() {
            Typed::Off => false,
            Typed::On => true,
            Typed::Halves => crate::frame::half_b(crate::frame::current()),
        }
    }

    /// The counts of typed views: found kept; made and kept; made and not
    /// kept though they may be (the switch is off, or it is half A); then
    /// not kept by why ([`typed::SHADOW`] and on).
    pub(super) const TYPED_FOUND: usize = 0;
    pub(super) const TYPED_KEPT: usize = 1;
    pub(super) const TYPED_LEFT: usize = 2;
    pub(super) const TYPED_COUNTS: usize = TYPED_LEFT + typed::REFUSED as usize;

    /// Since the last [`take_typed`], by half (A, and all without halves; B).
    static TYPED_SAID: [[AtomicU64; TYPED_COUNTS]; 2] = [const { [const { AtomicU64::new(0) }; TYPED_COUNTS] }; 2];

    thread_local! {
        /// `VICTORY_SLOT_COUNT_LOCAL=1`: this thread's, not poured out yet.
        static TYPED_LOCAL: std::cell::Cell<[[u64; TYPED_COUNTS]; 2]> = const { std::cell::Cell::new([[0; TYPED_COUNTS]; 2]) };
    }

    fn typed_count(at: usize) {
        let half = usize::from(typed_mode() == Typed::Halves && typed_now());
        if super::count_local() {
            TYPED_LOCAL.with(|c| {
                let mut counts = c.get();
                counts[half][at] += 1;
                c.set(counts);
            });
        } else {
            TYPED_SAID[half][at].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A typed view was made the usual way from `what` ([`typed`]), and kept or not.
    pub(super) fn typed_made(what: u8, kept: bool) {
        typed_count(match what {
            typed::WHOLE if kept => TYPED_KEPT,
            typed::WHOLE => TYPED_LEFT,
            why => TYPED_LEFT + usize::from(why - typed::WHOLE),
        });
    }

    /// The counts by half since the last call, and the frames of each half.
    pub(super) fn take_typed() -> [(u64, [u64; TYPED_COUNTS]); 2] {
        static FROM: AtomicU64 = AtomicU64::new(0);
        let now = crate::frame::current();
        let frames = crate::list::metal::frames_by_half(FROM.swap(now, Ordering::Relaxed), now);
        std::array::from_fn(|half| (frames[half], std::array::from_fn(|at| TYPED_SAID[half][at].swap(0, Ordering::Relaxed))))
    }

    /// What [`super::kept_line`] says of the typed views: over `frames`
    /// frames, or with halves each half's over its own.
    pub(super) fn typed_line(frames: f64, mode: Typed, halves: [(u64, [u64; TYPED_COUNTS]); 2]) -> String {
        let text = |frames: f64, counts: [u64; TYPED_COUNTS]| {
            let [found, kept, left, shadow, cut, no_wrap, refused] = counts.map(|n| n as f64 / frames);
            format!(
                "{found:.0} a frame found kept, {kept:.0} made and kept, {left:.0} made that may be kept and were not; not to be kept: \
                 {shadow:.0} of a shadow copy, {cut:.0} cut short by their wrap's end, {no_wrap:.0} with no wrap, {refused:.0} refused"
            )
        };
        let [(in_a, a), (in_b, b)] = halves;
        match mode {
            Typed::Halves => format!(
                "; typed views (VICTORY_HEAP_SYNC_TYPED=1, VICTORY_METAL_AB=typed): A, {in_a} frames: {}; B, {in_b} frames: {}",
                text(in_a.max(1) as f64, a),
                text(in_b.max(1) as f64, b)
            ),
            mode => {
                let all = std::array::from_fn(|at| a[at] + b[at]);
                format!("; typed views (VICTORY_HEAP_SYNC_TYPED={}): {}", u8::from(mode == Typed::On), text(frames, all))
            }
        }
    }

    const SLOTS: usize = 1 << 17;

    fn table() -> &'static [Mutex<Option<Made>>] {
        static TABLE: OnceLock<Box<[Mutex<Option<Made>>]>> = OnceLock::new();
        TABLE.get_or_init(|| (0..SLOTS).map(|_| Mutex::new(None)).collect())
    }

    fn place(key: u64) -> &'static Mutex<Option<Made>> {
        &table()[(key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as usize & (SLOTS - 1)]
    }

    /// The wraps released last, by their turn ([`released`] modulo this).
    pub(super) const RELEASED: usize = 256;
    static RING: [AtomicU64; RELEASED] = [const { AtomicU64::new(0) }; RELEASED];
    static SEQ: AtomicU64 = AtomicU64::new(0);
    static RELEASING: Mutex<()> = Mutex::new(());

    /// Wraps released so far.
    pub(super) fn released() -> u64 {
        SEQ.load(Ordering::Acquire)
    }

    /// Wrap `wrap_id` is released: an entry made from it is no longer good.
    pub(super) fn wrap_gone(wrap_id: u64) {
        let _one = RELEASING.lock().unwrap_or_else(|e| e.into_inner());
        let seq = SEQ.load(Ordering::Acquire);
        RING[seq as usize % RELEASED].store(wrap_id, Ordering::Release);
        SEQ.store(seq + 1, Ordering::Release);
    }

    /// The wraps released from `since` up to `now` (a reading of [`released`]),
    /// if all of them are still remembered: none if more than the ring holds
    /// were released since, or the ring went on over them while it was read.
    pub(super) fn released_between(since: u64, now: u64) -> Option<Vec<u64>> {
        if now.wrapping_sub(since) > RELEASED as u64 {
            return None;
        }
        let gone = (since..now).map(|seq| RING[seq as usize % RELEASED].load(Ordering::Acquire)).collect();
        (released().wrapping_sub(since) <= RELEASED as u64).then_some(gone)
    }

    /// Whether wrap `wrap_id`, there when [`released`] was `since`, is still
    /// there as far as is remembered: not among the wraps released from then
    /// on, all of which are still remembered; and the count now.
    fn wrap_there(wrap_id: u64, since: u64) -> (bool, u64) {
        let now = released();
        if now.wrapping_sub(since) > RELEASED as u64 {
            return (false, now);
        }
        let gone = (since..now).any(|seq| RING[seq as usize % RELEASED].load(Ordering::Acquire) == wrap_id);
        // More released meanwhile may have taken the places just read.
        (!gone && released().wrapping_sub(since) <= RELEASED as u64, now)
    }

    /// What the view record `key` was made, if it is kept and still good;
    /// one no longer good is taken out (`stale` then counts it).
    pub(super) fn get(key: u64, stale: &mut u64) -> Option<Made> {
        // mac (`VICTORY_HEAP_SYNC_CACHE=thread2`): the thread's own, by the wraps released.
        if by_thread2() {
            let found = RING_THREAD.with_borrow_mut(|t| {
                t.sync_now();
                t.get(key)
            });
            // mac (`VICTORY_HEAP_SYNC_TYPED=1`): a typed view's, but in half A of its halves.
            let found = found.filter(|m| !m.typed || typed_now());
            if let Some(m) = &found {
                if m.typed {
                    typed_count(TYPED_FOUND);
                }
                // mac (`VICTORY_SLOT_COUNT_LOCAL=1`): counted by the thread, poured out once a sync.
                if super::count_local() {
                    FOUND_LOCAL.with(|c| c.set(c.get() + 1));
                } else {
                    THREAD2_SAID[0].fetch_add(1, Ordering::Relaxed);
                }
            }
            return found;
        }
        // mac (`VICTORY_HEAP_SYNC_CACHE=thread`): the thread's own.
        if by_thread() {
            let stamp = stamp();
            let (found, emptied) = THREAD.with_borrow_mut(|t| t.get(key, stamp));
            if let Some(why) = emptied {
                THREAD_SAID[1 + why].fetch_add(1, Ordering::Relaxed);
            }
            if found.is_some() {
                THREAD_SAID[0].fetch_add(1, Ordering::Relaxed);
            }
            return found;
        }
        let mut kept = place(key).lock().unwrap_or_else(|e| e.into_inner());
        let made = kept.as_mut().filter(|m| m.key == key)?;
        if made.seq != released() {
            let (there, now) = wrap_there(made.wrap_id, made.seq);
            if !there {
                *kept = None;
                *stale += 1;
                return None;
            }
            made.seq = now;
        }
        Some(*made)
    }

    /// Wraps pinned at a writing from what was kept that were not pinned
    /// already, since the last [`take_pinned`] (log only).
    static PINNED: AtomicU64 = AtomicU64::new(0);

    pub(super) fn pinned() {
        PINNED.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn take_pinned() -> u64 {
        PINNED.swap(0, Ordering::Relaxed)
    }

    /// `memory`'s two epochs at the line before.
    static EPOCHS_SAID: [AtomicU64; 2] = [const { AtomicU64::new(1) }; 2];

    /// The steps of `memory`'s two epochs since the last call.
    pub(super) fn take_epochs() -> [u64; 2] {
        let now = crate::metal::memory::epochs();
        std::array::from_fn(|i| now[i].saturating_sub(EPOCHS_SAID[i].swap(now[i], Ordering::Relaxed)))
    }

    /// [`super::kept_line`] from its counts: the wraps pinned, the epochs'
    /// steps, and with the check its slots checked, those that differed, and
    /// those since the start.
    pub(super) fn line(frames: f64, pinned: u64, epochs: [u64; 2], checked: Option<[u64; 3]>) -> String {
        let check = checked.map_or_else(String::new, |[checked, differed, in_all]| {
            format!(
                "; check (VICTORY_HEAP_SYNC_CACHE_CHECK=1): {:.0} slots a frame found kept and made the usual way, {differed} of them not as kept ({in_all} since the start)",
                checked as f64 / frames
            )
        });
        format!(
            "heap sync cache (VICTORY_HEAP_SYNC_CACHE=1): slots written from what was kept pinned {:.1} wraps a frame that their segment had not pinned; \
             places may have moved {:.1} times a frame, wraps or spans went {:.1} times a frame{check}",
            pinned as f64 / frames,
            epochs[0] as f64 / frames,
            epochs[1] as f64 / frames,
        )
    }

    /// What [`super::kept_line`] ends with for the threads' tables.
    pub(super) fn thread_line(frames: f64, [found, moved, went, spent, replaced]: [u64; 5]) -> String {
        let a = |n: u64| n as f64 / frames;
        format!(
            "; kept by thread (VICTORY_HEAP_SYNC_CACHE=thread): {:.0} records a frame found; a thread's records let go {:.1} times a frame for \
             places moved, {:.1} for a wrap or span gone, {:.1} for a view's resource released; {:.0} records a frame took another's place",
            a(found),
            a(moved),
            a(went),
            a(spent),
            a(replaced)
        )
    }

    /// Tests turn the check on for the process.
    #[cfg(test)]
    pub(super) static TEST_CHECK: AtomicBool = AtomicBool::new(false);

    /// mac: `VICTORY_HEAP_SYNC_CACHE_CHECK=1` (off by default; with
    /// `VICTORY_HEAP_SYNC_CACHE=1`): a slot found kept is not written from
    /// what was kept but made the usual way, as without the cache, and what
    /// is made is compared with what was kept (the entry, the address words,
    /// the stride): the differences are counted for [`super::kept_line`]
    /// and the first eight said. What a run with the cache would have
    /// written wrong is seen so, with nothing wrong written. A run with it
    /// measures the check, not the cache.
    pub(super) fn checking() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        #[cfg(test)]
        if TEST_CHECK.load(Ordering::Relaxed) {
            return true;
        }
        *ON.get_or_init(|| {
            let on = crate::switch::on("VICTORY_HEAP_SYNC_CACHE_CHECK");
            if on {
                tracing::info!(
                    "VICTORY_HEAP_SYNC_CACHE_CHECK=1: slots found kept are made the usual way and compared with what was kept \
                     (the \"heap sync cache\" line after the frame summary)"
                );
            }
            on
        })
    }

    thread_local! {
        /// The check: what this thread found kept for slots it is about to make the usual way.
        static EXPECTED: std::cell::RefCell<Vec<Made>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// The check's counts: slots checked and slots that differed since the
    /// last [`take_checked`], and those that differed since the start.
    static CHECKED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

    pub(super) fn take_checked() -> [u64; 3] {
        [CHECKED[0].swap(0, Ordering::Relaxed), CHECKED[1].swap(0, Ordering::Relaxed), CHECKED[2].load(Ordering::Relaxed)]
    }

    /// The check: the slot of `kept`'s view record is made the usual way next, on this thread.
    pub(super) fn expect(kept: Made) {
        EXPECTED.with_borrow_mut(|e| e.push(kept));
    }

    fn differed(kept: &Made, made: Option<(&Entry, &[u32; 4], u32)>) {
        CHECKED[1].fetch_add(1, Ordering::Relaxed);
        if CHECKED[2].fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::warn!(
                key = format_args!("{:#x}", kept.key),
                kept = ?(kept.entry, kept.words, kept.stride),
                made = ?made,
                wrap_id = kept.wrap_id,
                named = ?kept.named,
                "VICTORY_HEAP_SYNC_CACHE_CHECK: a slot made the usual way is not what was kept for its view record"
            );
        }
    }

    /// The check: the slot of view record `key` was just made the usual way
    /// as `entry`, `words`, `stride`; compared with what was found kept for
    /// it, if this thread expects it ([`expect`]).
    pub(super) fn check(key: u64, entry: &Entry, words: &[u32; 4], stride: u32) {
        if !checking() {
            return;
        }
        let Some(kept) = EXPECTED.with_borrow_mut(|e| e.iter().position(|m| m.key == key).map(|i| e.swap_remove(i))) else { return };
        CHECKED[0].fetch_add(1, Ordering::Relaxed);
        if (&kept.entry, &kept.words, kept.stride) != (entry, words, stride) {
            differed(&kept, Some((entry, words, stride)));
        }
    }

    /// The check: the slots this thread expected are all made; one that the
    /// usual way did not come to make counts as differing.
    pub(super) fn all_made() {
        if !checking() {
            return;
        }
        for kept in EXPECTED.with_borrow_mut(std::mem::take) {
            CHECKED[0].fetch_add(1, Ordering::Relaxed);
            differed(&kept, None);
        }
    }

    /// How many times the threads were told to let their records go
    /// ([`FORGOTTEN`]; never 0): what [`put_since`] is given.
    pub(super) fn let_go() -> u64 {
        FORGOTTEN.load(Ordering::Acquire)
    }

    /// Every thread lets all it keeps go before it next takes or keeps a
    /// record (`super::typed_sweep`, its step 2; with `=thread2`).
    pub(super) fn forget_all() {
        FORGOTTEN.fetch_add(1, Ordering::AcqRel);
    }

    /// Tests: [`put_since`] keeps whatever it is given, to show what it is for.
    #[cfg(test)]
    pub(super) static TEST_KEEP_STALE: AtomicBool = AtomicBool::new(false);

    /// [`put`] of what was made from a lookup after [`let_go`] was `since`
    /// (0: not asked): not kept if the records were let go meanwhile. Whether
    /// it was kept. Compared with what the thread's table was just brought up
    /// to, not with the count read again: a sweep could step it between the two.
    pub(super) fn put_since(made: Made, since: u64) -> bool {
        #[cfg(test)]
        let since = if TEST_KEEP_STALE.load(Ordering::Relaxed) { 0 } else { since };
        if since == 0 || !by_thread2() {
            put(made);
            return true;
        }
        let kept = RING_THREAD.with_borrow_mut(|t| {
            t.sync_now();
            (t.forgotten == since).then(|| t.put(made))
        });
        if kept == Some(true) {
            THREAD2_SAID[4].fetch_add(1, Ordering::Relaxed);
        }
        kept.is_some()
    }

    /// Keeps `made` (in the place of whatever record was there).
    pub(super) fn put(made: Made) {
        // mac (`VICTORY_HEAP_SYNC_CACHE=thread2`): in the thread's own.
        if by_thread2() {
            let replaced = RING_THREAD.with_borrow_mut(|t| {
                t.sync_now();
                t.put(made)
            });
            if replaced {
                THREAD2_SAID[4].fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        // mac (`VICTORY_HEAP_SYNC_CACHE=thread`): in the thread's own.
        if by_thread() {
            let stamp = stamp();
            let (emptied, replaced) = THREAD.with_borrow_mut(|t| t.put(made, stamp));
            if let Some(why) = emptied {
                THREAD_SAID[1 + why].fetch_add(1, Ordering::Relaxed);
            }
            if replaced {
                THREAD_SAID[4].fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        *place(made.key).lock().unwrap_or_else(|e| e.into_inner()) = Some(made);
    }

    /// mac: `VICTORY_HEAP_SYNC_CACHE=thread` (off by default; `=1` is the
    /// one table as before): each thread keeps what the view records it met
    /// were made in a table of its own ([`ThreadMade`]), read and written
    /// with no lock; the shared table is not used. Finding a record in the
    /// shared table cost about what making its slot does (a lock for every
    /// place of 131,072, and the ring of wraps released), which is why the
    /// switch gained nothing in its one run. WinMac came to the same and
    /// keeps its buffer entries by thread (875d165, GPL-3.0).
    ///
    /// What a thread keeps counts while three counts are what they were
    /// when it was kept ([`stamp`]): the places of wraps (`MOVE_EPOCH`), the
    /// wraps and spans released (`UNMAP_EPOCH`), and the view records spent
    /// ([`FORGOTTEN`]: a record's resource released, which `forget` took out
    /// of the shared table by its key and cannot reach in a thread's). They
    /// are read at every finding and keeping; at another stamp all the
    /// thread keeps goes. A wrap is released under `BUILDING`'s write lock
    /// and a slot is written under its read lock, so between a finding and
    /// the slot's writing no wrap goes.
    pub(super) fn by_thread() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        #[cfg(test)]
        if TEST_THREAD.load(Ordering::Relaxed) {
            return true;
        }
        *ON.get_or_init(|| {
            let on = std::env::var("VICTORY_HEAP_SYNC_CACHE").is_ok_and(|v| v.trim() == "thread");
            if on {
                tracing::info!(
                    "VICTORY_HEAP_SYNC_CACHE=thread: what view records were made is kept by each thread, good while no wrap \
                     moved or went and no view's resource was released (the \"heap sync cache\" line after the frame summary)"
                );
            }
            on
        })
    }

    /// Tests turn the threads' tables on for the process.
    #[cfg(test)]
    pub(super) static TEST_THREAD: AtomicBool = AtomicBool::new(false);

    /// mac: `VICTORY_HEAP_SYNC_CACHE=thread2` (off by default; the
    /// reviewer's specification of 21 December, N-532): the threads' tables
    /// as `=thread`, but a table lets go only the records of wraps that
    /// went, as the shared table does by the ring of wraps released
    /// ([`wrap_gone`]), where `=thread` let everything go at any step of its
    /// three counts: over a hundred times a frame in session 7, with 41 % of
    /// the slots written from what was kept. A table knows up to which
    /// release it is checked ([`ThreadRing::seen`]); at a finding or keeping
    /// after more releases it takes their wraps from the ring and lets go
    /// the records made from them, or everything if more went than the ring
    /// remembers ([`RELEASED`]). It keeps how many of its records are of
    /// each wrap, so a wrap none of them is of costs one lookup and no walk
    /// (the specification's mask of 64 bits by the wrap's number would be
    /// full with the thousands of records a table holds). A table has
    /// [`RING_SLOTS`] places.
    ///
    /// The places of wraps (`MOVE_EPOCH`) are not looked at, as the shared
    /// table does not: it steps when a wrap or span that was used goes,
    /// which the ring tells of by the wrap or by the span, and when a new
    /// wrap lands beside a used one, which changes nothing of a record
    /// already made. A record is kept if one wrap holds all its bytes or a
    /// span over a run of adjacent wraps does; a span goes when any of its
    /// wraps does (`memory::remove_in` lets the spans over the range go
    /// first), and takes the records made from it with it, by its own
    /// number.
    /// A view record spent ([`FORGOTTEN`]) still lets everything go: it is
    /// rare (under one a frame).
    pub(super) fn by_thread2() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        #[cfg(test)]
        if TEST_THREAD2.load(Ordering::Relaxed) {
            return true;
        }
        *ON.get_or_init(|| {
            let on = std::env::var("VICTORY_HEAP_SYNC_CACHE").is_ok_and(|v| v.trim() == "thread2");
            if on {
                tracing::info!(
                    "VICTORY_HEAP_SYNC_CACHE=thread2: what view records were made is kept by each thread; a wrap that goes takes \
                     only its own records with it (the \"heap sync cache\" line after the frame summary)"
                );
            }
            on
        })
    }

    /// Whether the records are kept by thread, either way.
    #[cfg(test)]
    pub(super) fn by_threads() -> bool {
        by_thread() || by_thread2()
    }

    #[cfg(test)]
    pub(super) static TEST_THREAD2: AtomicBool = AtomicBool::new(false);

    /// Places in a thread's table with `=thread2`.
    pub(super) const RING_SLOTS: usize = 16384;

    /// The wraps released since a table was last checked.
    pub(super) enum Gone {
        /// These (at most [`RELEASED`]).
        Wraps(Vec<u64>),
        /// More than are remembered.
        TooMany,
    }

    /// The wraps released from `seen` on, and the count they are told up to.
    fn gone_since(seen: u64) -> (Gone, u64) {
        let now = released();
        if now.wrapping_sub(seen) > RELEASED as u64 {
            return (Gone::TooMany, now);
        }
        let wraps: Vec<u64> = (seen..now).map(|seq| RING[seq as usize % RELEASED].load(Ordering::Acquire)).collect();
        // More released meanwhile may have taken the places just read.
        if released().wrapping_sub(seen) > RELEASED as u64 { (Gone::TooMany, released()) } else { (Gone::Wraps(wraps), now) }
    }

    /// A thread's kept records with `=thread2` ([`by_thread2`]).
    pub(super) struct ThreadRing {
        /// [`released`] up to which the table is checked, and [`FORGOTTEN`] then.
        seen: u64,
        forgotten: u64,
        /// By place: the record's wrap (0: none kept there), and the record.
        wraps: Vec<u64>,
        records: Vec<Made>,
        /// How many of the records are of each wrap.
        of_wrap: std::collections::HashMap<u64, u32, crate::fast_keys::Keys>,
    }

    impl ThreadRing {
        pub(super) fn new() -> Self {
            Self { seen: 0, forgotten: 0, wraps: Vec::new(), records: Vec::new(), of_wrap: Default::default() }
        }

        fn place(key: u64) -> usize {
            (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as usize & (RING_SLOTS - 1)
        }

        fn clear(&mut self) {
            self.wraps.fill(0);
            self.of_wrap.clear();
        }

        /// Brings the table up to the releases and spent records of now.
        fn sync_now(&mut self) {
            let forgotten = FORGOTTEN.load(Ordering::Acquire);
            if released() == self.seen && forgotten == self.forgotten {
                return;
            }
            let (gone, now) = gone_since(self.seen);
            let [all, removed] = self.sync(forgotten, gone, now);
            THREAD2_SAID[1].fetch_add(all, Ordering::Relaxed);
            THREAD2_SAID[2].fetch_add(removed, Ordering::Relaxed);
            THREAD2_SAID[3].fetch_add(u64::from(removed != 0), Ordering::Relaxed);
        }

        /// At `forgotten` records spent and `gone` wraps released up to
        /// `now`: whether everything kept went (1) and how many records
        /// went with their wraps.
        pub(super) fn sync(&mut self, forgotten: u64, gone: Gone, now: u64) -> [u64; 2] {
            let kept = !self.of_wrap.is_empty();
            let spent = std::mem::replace(&mut self.forgotten, forgotten) != forgotten;
            self.seen = now;
            let wraps = match gone {
                Gone::Wraps(wraps) if !spent => wraps,
                _ => {
                    self.clear();
                    return [u64::from(kept), 0];
                }
            };
            // The wraps this table has records of, taken out of the count: the walk lets their records go.
            let ours: Vec<u64> = wraps.into_iter().filter(|w| self.of_wrap.remove(w).is_some()).collect();
            if ours.is_empty() {
                return [0, 0];
            }
            let mut removed = 0;
            for wrap in self.wraps.iter_mut().filter(|w| **w != 0) {
                if ours.contains(wrap) {
                    *wrap = 0;
                    removed += 1;
                }
            }
            [0, removed]
        }

        /// What record `key` was made, if this thread keeps it.
        pub(super) fn get(&self, key: u64) -> Option<Made> {
            let at = Self::place(key);
            (*self.wraps.get(at)? != 0).then(|| self.records[at]).filter(|m| m.key == key)
        }

        /// Keeps `made`; whether another record's place was taken.
        pub(super) fn put(&mut self, made: Made) -> bool {
            if self.wraps.is_empty() {
                self.wraps = vec![0; RING_SLOTS];
                self.records = vec![made; RING_SLOTS];
            }
            let at = Self::place(made.key);
            let was = std::mem::replace(&mut self.wraps[at], made.wrap_id);
            let replaced = was != 0 && self.records[at].key != made.key;
            if was != 0 && was != made.wrap_id {
                if let Some(n) = self.of_wrap.get_mut(&was) {
                    *n -= 1;
                    if *n == 0 {
                        self.of_wrap.remove(&was);
                    }
                }
            }
            if was != made.wrap_id {
                *self.of_wrap.entry(made.wrap_id).or_insert(0) += 1;
            }
            self.records[at] = made;
            replaced
        }
    }

    thread_local! {
        static RING_THREAD: std::cell::RefCell<ThreadRing> = std::cell::RefCell::new(ThreadRing::new());
    }

    /// `=thread2`, all threads, since the last [`take_thread2`]: records
    /// found; times a thread let everything go; records let go with their
    /// wraps, and the walks that did it; records that took another's place.
    static THREAD2_SAID: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

    thread_local! {
        /// `VICTORY_SLOT_COUNT_LOCAL=1`: records this thread found, not poured out yet.
        static FOUND_LOCAL: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    /// The thread's count goes into the shared one (`super::CountsPoured`).
    pub(super) fn pour() {
        let n = FOUND_LOCAL.with(|c| c.replace(0));
        if n != 0 {
            THREAD2_SAID[0].fetch_add(n, Ordering::Relaxed);
        }
        let typed = TYPED_LOCAL.with(|c| c.replace([[0; TYPED_COUNTS]; 2]));
        for (shared, n) in TYPED_SAID.iter().flatten().zip(typed.into_iter().flatten()) {
            if n != 0 {
                shared.fetch_add(n, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn take_thread2() -> [u64; 5] {
        std::array::from_fn(|i| THREAD2_SAID[i].swap(0, Ordering::Relaxed))
    }

    /// What [`super::kept_line`] ends with for `=thread2`.
    pub(super) fn thread2_line(frames: f64, [found, all, removed, walks, replaced]: [u64; 5]) -> String {
        let a = |n: u64| n as f64 / frames;
        format!(
            "; kept by thread (VICTORY_HEAP_SYNC_CACHE=thread2): {:.0} records a frame found; a thread let all its records go {:.2} times a frame \
             (a view's resource released, or more wraps gone than are remembered); {:.0} records a frame went with their wrap in {:.1} walks; \
             {:.0} records a frame took another's place",
            a(found),
            a(all),
            a(removed),
            a(walks),
            a(replaced)
        )
    }

    /// View records spent so far ([`forget`]).
    static FORGOTTEN: AtomicU64 = AtomicU64::new(1);

    /// What a thread's kept records count under: `MOVE_EPOCH`, `UNMAP_EPOCH`, [`FORGOTTEN`].
    fn stamp() -> [u64; 3] {
        let [moved, went] = crate::metal::memory::epochs();
        [moved, went, FORGOTTEN.load(Ordering::Acquire)]
    }

    /// Places in a thread's table: a record's place is its key's, and a
    /// record that comes to a place taken takes it.
    const THREAD_SLOTS: usize = 4096;

    /// A thread's kept records ([`by_thread`]). A place counts while its
    /// turn is the table's, which moves on when the stamp is another.
    pub(super) struct ThreadMade {
        stamp: [u64; 3],
        turn: u64,
        places: Vec<(u64, Made)>,
    }

    impl ThreadMade {
        pub(super) const fn new() -> Self {
            Self { stamp: [0; 3], turn: 0, places: Vec::new() }
        }

        fn place(key: u64) -> usize {
            (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as usize & (THREAD_SLOTS - 1)
        }

        /// At `stamp`: all that was kept under another goes; which count
        /// differed (0 the places, 1 a wrap gone, 2 a record spent), if any
        /// did and something was kept.
        fn at(&mut self, stamp: [u64; 3]) -> Option<usize> {
            if self.turn != 0 && self.stamp == stamp {
                return None;
            }
            let why = (self.turn != 0).then(|| (0..3).find(|&i| self.stamp[i] != stamp[i]).unwrap_or(0));
            self.stamp = stamp;
            self.turn += 1;
            why
        }

        /// What record `key` was made, if this thread kept it under
        /// `stamp`; and why all it kept went just now, if it did.
        pub(super) fn get(&mut self, key: u64, stamp: [u64; 3]) -> (Option<Made>, Option<usize>) {
            let emptied = self.at(stamp);
            let found = self.places.get(Self::place(key)).filter(|(turn, m)| *turn == self.turn && m.key == key).map(|(_, m)| *m);
            (found, emptied)
        }

        /// Keeps `made` under `stamp`; why all that was kept went just now,
        /// if it did, and whether another record's place was taken.
        pub(super) fn put(&mut self, made: Made, stamp: [u64; 3]) -> (Option<usize>, bool) {
            let emptied = self.at(stamp);
            if self.places.is_empty() {
                self.places = vec![(0, made); THREAD_SLOTS];
            }
            let at = &mut self.places[Self::place(made.key)];
            let replaced = at.0 == self.turn && at.1.key != made.key;
            *at = (self.turn, made);
            (emptied, replaced)
        }
    }

    thread_local! {
        static THREAD: std::cell::RefCell<ThreadMade> = const { std::cell::RefCell::new(ThreadMade::new()) };
    }

    /// The threads' tables, all threads, since the last [`take_thread`]:
    /// records found; times a thread's records went for the places moved,
    /// for a wrap gone, for a record spent; records that took another's place.
    static THREAD_SAID: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

    pub(super) fn take_thread() -> [u64; 5] {
        std::array::from_fn(|i| THREAD_SAID[i].swap(0, Ordering::Relaxed))
    }

    /// The view record `key` is spent (its resource released): not kept.
    pub(super) fn forget(key: u64) {
        // mac (`VICTORY_HEAP_SYNC_CACHE=thread`): the threads' tables see the step.
        FORGOTTEN.fetch_add(1, Ordering::AcqRel);
        let mut kept = place(key).lock().unwrap_or_else(|e| e.into_inner());
        if kept.as_ref().is_some_and(|m| m.key == key) {
            *kept = None;
        }
    }

    /// Held by each test that keeps a record and then looks for it: one of
    /// them releases more wraps than are remembered ([`RELEASED`]), after
    /// which a record another has just kept cannot be told good and is taken
    /// out (`a_record_kept_is_found_…` failed so in two runs of five of the
    /// tests under "metal::", 14 Dec 2026).
    #[cfg(test)]
    pub(super) static RING_TESTS: Mutex<()> = Mutex::new(());

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Records and wraps of these tests' own (other tests make slots and release wraps meanwhile).
        fn made(key: u64, wrap_id: u64) -> Made {
            Made {
                key,
                seq: released(),
                entry: Entry { gpu: key ^ 0x55, view: 7, metadata: 64 },
                words: [1, 2, 3, 4],
                stride: 16,
                wrap_id,
                null_view: 9,
                wrap_handle: 0,
                named: (0x1000, 64),
                kind: crate::metal::upload_stats::kind::BUFFER,
                typed: false,
            }
        }

        /// `VICTORY_HEAP_SYNC_CACHE=thread`: a record a thread kept is found
        /// under the stamp it was kept under and under no other, whichever
        /// of the three counts stepped (after WinMac's
        /// `buffer_entries_are_kept_only_within_their_move_epoch`); a record
        /// that comes to a place taken takes it; and the line says them.
        #[test]
        fn a_threads_records_are_found_only_under_the_stamp_they_were_kept_under() {
            let mut t = ThreadMade::new();
            let (a, b) = (0xfff2_0000_0000_0021u64, 0xfff2_0000_0000_0022u64);
            let stamp = [5, 9, 3];
            assert_eq!(t.get(a, stamp), (None, None), "nothing kept, nothing let go");
            assert_eq!(t.put(made(a, 0xa0), stamp), (None, false));
            assert_eq!(t.put(made(b, 0xb0), stamp), (None, false));
            assert_eq!(t.get(a, stamp).0.map(|m| (m.key, m.wrap_id)), Some((a, 0xa0)));
            assert_eq!(t.get(b, stamp).0.map(|m| m.key), Some(b));
            for (step, why) in [([6, 9, 3], 0), ([6, 10, 3], 1), ([6, 10, 4], 2)] {
                assert_eq!(t.put(made(a, 0xa0), stamp_before(step, why)), (None, false));
                assert!(t.get(a, stamp_before(step, why)).0.is_some());
                assert_eq!(t.get(a, step), (None, Some(why)), "found past a step of count {why}");
                assert_eq!(t.get(a, step), (None, None), "let go once");
                assert_eq!(t.get(b, step).0, None);
            }
            // Kept at the stamp's step: what was kept before goes with it.
            let now = [6, 10, 4];
            assert_eq!(t.put(made(a, 0xa1), now), (None, false));
            assert_eq!(t.put(made(b, 0xb1), [6, 11, 4]), (Some(1), false));
            assert_eq!(t.get(a, [6, 11, 4]).0, None);
            assert_eq!(t.get(b, [6, 11, 4]).0.map(|m| m.wrap_id), Some(0xb1));
            // Two records of one place: the one that came later has it.
            let now = [6, 11, 4];
            let other = (1u64..).map(|i| 0xfff2_0000_0000_0100 + i).find(|&k| ThreadMade::place(k) == ThreadMade::place(b)).unwrap();
            assert_eq!(t.put(made(other, 0xc0), now), (None, true));
            assert_eq!(t.get(b, now).0, None);
            assert_eq!(t.get(other, now).0.map(|m| m.key), Some(other));
            assert_eq!(t.put(made(other, 0xc1), now), (None, false), "the same record again takes no other's place");
            assert_eq!(
                thread_line(10.0, [400_000, 30, 640, 15, 20]),
                "; kept by thread (VICTORY_HEAP_SYNC_CACHE=thread): 40000 records a frame found; a thread's records let go 3.0 times a frame \
                 for places moved, 64.0 for a wrap or span gone, 1.5 for a view's resource released; 2 records a frame took another's place"
            );
        }

        /// `VICTORY_HEAP_SYNC_TYPED=1` is on only with `=thread2`, by halves
        /// with `VICTORY_METAL_AB=typed`, and what does nothing is said; the
        /// line gives each half's counts over its own frames.
        #[test]
        fn typed_views_are_kept_by_the_switch_and_its_halves_and_the_line_says_them() {
            assert_eq!(typed_rule(false, true, None), (Typed::Off, None));
            assert_eq!(typed_rule(true, true, None), (Typed::On, None));
            assert_eq!(typed_rule(true, true, Some("record")), (Typed::On, None));
            assert_eq!(typed_rule(true, true, Some(" typed ")), (Typed::Halves, None));
            for (on, thread2, ab, said) in [
                (true, false, None, "without VICTORY_HEAP_SYNC_CACHE=thread2"),
                (true, false, Some("typed"), "without VICTORY_HEAP_SYNC_CACHE=thread2"),
                (false, true, Some("typed"), "its switch (VICTORY_HEAP_SYNC_TYPED=1) is off"),
            ] {
                let (mode, why) = typed_rule(on, thread2, ab);
                assert_eq!(mode, Typed::Off);
                assert!(why.is_some_and(|why| why.contains(said)), "{why:?}");
            }
            let halves = [(4, [0, 0, 26_400, 400, 40, 8, 4]), (2, [12_000, 1_200, 0, 200, 20, 4, 2])];
            assert_eq!(
                typed_line(6.0, Typed::Halves, halves),
                "; typed views (VICTORY_HEAP_SYNC_TYPED=1, VICTORY_METAL_AB=typed): A, 4 frames: 0 a frame found kept, 0 made and kept, \
                 6600 made that may be kept and were not; not to be kept: 100 of a shadow copy, 10 cut short by their wrap's end, 2 with no \
                 wrap, 1 refused; B, 2 frames: 6000 a frame found kept, 600 made and kept, 0 made that may be kept and were not; not to be \
                 kept: 100 of a shadow copy, 10 cut short by their wrap's end, 2 with no wrap, 1 refused"
            );
            assert_eq!(
                typed_line(6.0, Typed::Off, halves),
                "; typed views (VICTORY_HEAP_SYNC_TYPED=0): 2000 a frame found kept, 200 made and kept, 4400 made that may be kept and were \
                 not; not to be kept: 100 of a shadow copy, 10 cut short by their wrap's end, 2 with no wrap, 1 refused"
            );
        }

        /// The stamp one step of count `why` before `step`.
        fn stamp_before(mut step: [u64; 3], why: usize) -> [u64; 3] {
            step[why] -= 1;
            step
        }

        #[test]
        fn a_record_kept_is_found_until_its_resource_or_its_wrap_is_released() {
            let _alone = RING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
            // (The shared table's own test: with `VICTORY_HEAP_SYNC_CACHE=thread` for the process it is not used.)
            if by_threads() {
                println!("SKIPPED a_record_kept_is_found_until_its_resource_or_its_wrap_is_released: VICTORY_HEAP_SYNC_CACHE=thread keeps the records by thread");
                return;
            }
            let (a, b, c) = (0xfff1_0000_0000_0011u64, 0xfff1_0000_0000_0012u64, 0xfff1_0000_0000_0013u64);
            let (wrap_a, wrap_b) = (0xfff1_0000_0000_00a0u64, 0xfff1_0000_0000_00b0u64);
            let mut stale = 0;
            assert_eq!(get(a, &mut stale), None, "never made");
            put(made(a, wrap_a));
            put(made(b, wrap_b));
            put(made(c, wrap_a));
            assert_eq!(get(a, &mut stale).map(|m| (m.key, m.entry.gpu, m.wrap_id)), Some((a, a ^ 0x55, wrap_a)));
            // Its resource released: that record alone goes.
            forget(a);
            assert_eq!(get(a, &mut stale), None);
            assert!(get(b, &mut stale).is_some() && get(c, &mut stale).is_some());
            forget(0xfff1_0000_0000_0099);
            assert_eq!(stale, 0);
            // Another wrap released: both stay, found good as of now.
            wrap_gone(0xfff1_0000_0000_00c0);
            assert!(get(b, &mut stale).is_some() && get(c, &mut stale).is_some(), "their wraps are there");
            assert_eq!(stale, 0);
            // Its wrap released: every record made from it goes, the others stay.
            put(made(a, wrap_a));
            wrap_gone(wrap_a);
            assert_eq!(get(a, &mut stale), None);
            assert_eq!(get(c, &mut stale), None);
            assert_eq!(stale, 2);
            assert!(get(b, &mut stale).is_some());
            // Made again from the wrap that came in its place, it is found again.
            put(made(a, 0xfff1_0000_0000_00a1));
            assert!(get(a, &mut stale).is_some());
            forget(a);
            forget(b);
        }

        #[test]
        fn a_record_not_looked_at_while_more_wraps_went_than_are_remembered_goes() {
            let _alone = RING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
            // (The shared table's own test: with `VICTORY_HEAP_SYNC_CACHE=thread` for the process it is not used.)
            if by_threads() {
                println!("SKIPPED a_record_not_looked_at_while_more_wraps_went_than_are_remembered_goes: VICTORY_HEAP_SYNC_CACHE=thread keeps the records by thread");
                return;
            }
            let (d, wrap_d) = (0xfff2_0000_0000_0021u64, 0xfff2_0000_0000_00d0u64);
            let mut stale = 0;
            put(made(d, wrap_d));
            // (Half of what is remembered: other tests may release wraps of theirs meanwhile.)
            for i in 0..RELEASED as u64 / 2 {
                wrap_gone(0xfff2_0000_0001_0000 + i);
            }
            assert!(get(d, &mut stale).is_some(), "fewer than are remembered, none of them its own");
            for i in 0..=RELEASED as u64 {
                wrap_gone(0xfff2_0000_0002_0000 + i);
            }
            assert_eq!(get(d, &mut stale), None, "one more than is remembered: it cannot be told");
            assert_eq!(stale, 1);
            assert_eq!(get(d, &mut stale), None, "taken out");
            assert_eq!(stale, 1);
        }

        #[test]
        fn a_wrap_released_before_a_record_was_made_from_its_successor_does_not_take_it() {
            let _alone = RING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
            // (The shared table's own test: with `VICTORY_HEAP_SYNC_CACHE=thread` for the process it is not used.)
            if by_threads() {
                println!("SKIPPED a_wrap_released_before_a_record_was_made_from_its_successor_does_not_take_it: VICTORY_HEAP_SYNC_CACHE=thread keeps the records by thread");
                return;
            }
            let (e, wrap_e) = (0xfff3_0000_0000_0031u64, 0xfff3_0000_0000_00e0u64);
            let mut stale = 0;
            // The count is read before the entry is made (`MetalHeap::write_view_in_stripe`): a wrap
            // released between the two is looked for at the next finding.
            let before = released();
            wrap_gone(wrap_e);
            put(Made { seq: before, ..made(e, wrap_e) });
            assert_eq!(get(e, &mut stale), None, "its wrap went after the count was read");
            put(made(e, wrap_e));
            assert!(get(e, &mut stale).is_some(), "made after it went: another wrap of that id is not the one released");
            forget(e);
        }

        /// `VICTORY_HEAP_SYNC_CACHE=thread2`: a wrap that goes takes its own
        /// records with it and no other's; more wraps gone than are
        /// remembered, or a view record spent, take everything; a record
        /// that comes to a place taken takes it, and the count of its wrap's
        /// records follows.
        #[test]
        fn a_threads_records_go_with_their_own_wrap_alone() {
            let mut t = ThreadRing::new();
            let (a, b, c) = (0xfff5_0000_0000_0011u64, 0xfff5_0000_0000_0012u64, 0xfff5_0000_0000_0013u64);
            assert_eq!(t.get(a), None);
            assert_eq!(t.sync(1, Gone::Wraps(vec![]), 10), [0, 0], "nothing kept, nothing let go");
            assert!(!t.put(made(a, 0xa0)));
            assert!(!t.put(made(b, 0xb0)));
            assert!(!t.put(made(c, 0xa0)));
            // Another's wrap goes: nothing of this table's, and no walk.
            assert_eq!(t.sync(1, Gone::Wraps(vec![0xd0, 0xd1]), 12), [0, 0]);
            assert_eq!((t.get(a).map(|m| m.wrap_id), t.get(b).map(|m| m.wrap_id), t.get(c).map(|m| m.wrap_id)), (Some(0xa0), Some(0xb0), Some(0xa0)));
            // Its own: both its records, and the other wrap's stays.
            assert_eq!(t.sync(1, Gone::Wraps(vec![0xd2, 0xa0]), 14), [0, 2]);
            assert_eq!((t.get(a), t.get(c), t.get(b).map(|m| m.key)), (None, None, Some(b)));
            assert_eq!(t.sync(1, Gone::Wraps(vec![0xa0]), 15), [0, 0], "gone already");
            // Kept again from the wrap that came.
            assert!(!t.put(made(a, 0xa1)));
            assert_eq!(t.get(a).map(|m| m.wrap_id), Some(0xa1));
            // Two records of one place: the later has it, and the first's wrap has no record here any more.
            let other = (1u64..).map(|i| 0xfff5_0001_0000_0000 + i).find(|&k| ThreadRing::place(k) == ThreadRing::place(b)).unwrap();
            assert!(t.put(made(other, 0xc0)));
            assert_eq!((t.get(b), t.get(other).map(|m| m.key)), (None, Some(other)));
            assert_eq!(t.sync(1, Gone::Wraps(vec![0xb0]), 16), [0, 0], "no record of the wrap is left to walk for");
            assert!(!t.put(made(other, 0xc0)), "the same record again takes no other's place");
            // More gone than are remembered: everything.
            assert_eq!(t.sync(1, Gone::TooMany, 400), [1, 0]);
            assert_eq!((t.get(a), t.get(other)), (None, None));
            assert_eq!(t.sync(1, Gone::TooMany, 800), [0, 0], "nothing was kept");
            // A view record spent: everything.
            assert!(!t.put(made(a, 0xa1)));
            assert_eq!(t.sync(2, Gone::Wraps(vec![]), 800), [1, 0]);
            assert_eq!(t.get(a), None);
            assert_eq!(
                thread2_line(10.0, [400_000, 5, 640, 30, 20]),
                "; kept by thread (VICTORY_HEAP_SYNC_CACHE=thread2): 40000 records a frame found; a thread let all its records go 0.50 times a frame \
                 (a view's resource released, or more wraps gone than are remembered); 64 records a frame went with their wrap in 3.0 walks; \
                 2 records a frame took another's place"
            );
        }

        /// `=thread2` by the ring itself: a record this thread keeps is found
        /// while other wraps are released, goes when its own is, and goes
        /// when more are released than the ring remembers.
        #[test]
        fn a_threads_records_follow_the_ring_of_wraps_released() {
            let _alone = RING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
            if checking() || by_thread() {
                println!("SKIPPED a_threads_records_follow_the_ring_of_wraps_released: another mode of VICTORY_HEAP_SYNC_CACHE is on for the process");
                return;
            }
            // (A thread of its own: the table is the thread's.)
            std::thread::spawn(|| {
                /// The switch for the process while this lives, whatever the test's end.
                struct On;
                impl Drop for On {
                    fn drop(&mut self) {
                        TEST_THREAD2.store(false, Ordering::Relaxed);
                    }
                }
                TEST_THREAD2.store(true, Ordering::Relaxed);
                let _on = On;
                let (a, b) = (0xfff6_0000_0000_0011u64, 0xfff6_0000_0000_0012u64);
                let mut stale = 0;
                // (Another test's resource released meanwhile lets go all this thread keeps, by the switch's
                // own rule, and its wraps released count towards those remembered: tried again then, with
                // wraps of the try's own.)
                let followed = (0..200u64).any(|attempt| {
                    let (wrap_a, wrap_b) = (0xfff6_0000_0100_00a0 + (attempt << 8), 0xfff6_0000_0100_00b0 + (attempt << 8));
                    put(made(a, wrap_a));
                    put(made(b, wrap_b));
                    wrap_gone(0xfff6_0000_0200_0000 + attempt);
                    if get(a, &mut stale).is_none() || get(b, &mut stale).is_none() {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        return false;
                    }
                    wrap_gone(wrap_a);
                    assert_eq!(get(a, &mut stale), None, "kept after its wrap went");
                    get(b, &mut stale).is_some()
                });
                assert!(followed, "a record went with another's wrap, or stayed after its own, 200 times");
                put(made(b, 0xfff6_0000_0000_00b0));
                for i in 0..=RELEASED as u64 {
                    wrap_gone(0xfff6_0000_0001_0000 + i);
                }
                assert_eq!(get(b, &mut stale), None, "more wraps went than are remembered");
            })
            .join()
            .unwrap();
        }

        /// `=thread2`: a record made from a span over two adjacent wraps (a
        /// view across their boundary) is kept by the span's number, and
        /// goes when one of the span's wraps is released: the span goes with
        /// it and is told of in the ring.
        #[test]
        fn a_record_made_from_a_span_goes_when_one_of_its_wraps_does() {
            let name = "a_record_made_from_a_span_goes_when_one_of_its_wraps_does";
            if crate::metal::metal().is_none() {
                println!("SKIPPED {name}: no Metal bridge");
                return;
            }
            let _alone = RING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
            if checking() || by_thread() {
                println!("SKIPPED {name}: another mode of VICTORY_HEAP_SYNC_CACHE is on for the process");
                return;
            }
            use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
            // SAFETY: a fresh allocation of ours, two 64 KiB halves.
            let at = unsafe { VirtualAlloc(std::ptr::null(), 2 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
            crate::metal::memory::wrap(at as usize, 1 << 16);
            crate::metal::memory::wrap(at as usize + (1 << 16), 1 << 16);
            let halves = [at, at + (1 << 16)].map(|a| crate::metal::memory::translate(a, 1).expect("wrapped").wrap_id);
            // 512 bytes across the boundary: a span's place, of a number of its own.
            let across = crate::metal::memory::translate(at + 0xff00, 512).expect("wrapped");
            if across.wrap_id == 0 || halves.contains(&across.wrap_id) || (across.left as u64) < 512 {
                println!("SKIPPED {name}: the two halves are not two wraps with a span over them ({halves:?}, {across:?})");
            } else {
                std::thread::spawn(move || {
                    struct On;
                    impl Drop for On {
                        fn drop(&mut self) {
                            TEST_THREAD2.store(false, Ordering::Relaxed);
                        }
                    }
                    TEST_THREAD2.store(true, Ordering::Relaxed);
                    let _on = On;
                    let key = 0xfff7_0000_0000_0011u64;
                    let mut stale = 0;
                    // (Another test's resource released meanwhile lets go all this thread keeps: tried again then.)
                    let kept = (0..200).any(|_| {
                        put(made(key, across.wrap_id));
                        let there = get(key, &mut stale).is_some();
                        if !there {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        there
                    });
                    assert!(kept, "{name}: a record of the span is not kept");
                    // The second half is released: the span over the two goes with it.
                    crate::metal::memory::unwrap(at as usize + (1 << 16), 0);
                    assert_eq!(get(key, &mut stale), None, "{name}: kept after one of the span's wraps went");
                })
                .join()
                .unwrap();
            }
            crate::metal::memory::unwrap(at as usize, 0);
            crate::metal::memory::unwrap(at as usize + (1 << 16), 0);
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }

        #[test]
        fn another_record_at_the_same_place_takes_it() {
            let _alone = RING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
            let f = 0xfff4_0000_0000_0041u64;
            let other = (1u64..).map(|i| 0xfff4_0001_0000_0000 + i).find(|&k| std::ptr::eq(place(k), place(f))).unwrap();
            let mut stale = 0;
            put(made(f, 0xfff4_0000_0000_00f0));
            put(made(other, 0xfff4_0000_0000_00f0));
            assert_eq!(get(f, &mut stale), None);
            assert!(get(other, &mut stale).is_some());
            assert_eq!(stale, 0);
            forget(other);
        }
    }
}

/// What a view heap's slot names, for the dry run of compute waves
/// (`crate::metal::barrier_stats`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotResource {
    /// A null or unwritten slot: reads give zeros, writes go nowhere.
    Null,
    /// A buffer view: its GPU address and bytes.
    Buffer(u64, u64),
    /// A texture view: its title resource.
    Texture(u64),
    /// Not known (past the heap, a slot whose wrap was forgotten).
    Unknown,
}

/// What a slot names by the title's record ([`MetalHeap::slot_now`]).
pub(crate) struct SlotNow {
    pub(crate) resource: SlotResource,
    /// The slot is not made from the record yet: what it holds is another's.
    pub(crate) unmade: bool,
    /// Then, of a texture, the one its resource has, if it has one.
    pub(crate) texture: Option<Arc<crate::metal::texture::MetalTexture>>,
}

/// mac (log only, [`MetalHeap::slot_now`]): what a title descriptor record
/// names, from the record alone: nothing is made, wrapped or marked as used.
/// As [`entry`] makes it, but that a texture is said by its resource whether
/// or not a view of it could be made, and that memory with no wrap is not
/// known (`entry` makes a null view of it). With a texture's Metal texture,
/// if it has one, looked up while the view holds the resource.
fn recorded([tag, i, generation]: [u32; 3]) -> (SlotResource, Option<Arc<crate::metal::texture::MetalTexture>>) {
    // Cleared, or a record no longer current: the slot will be an unwritten one.
    let view = if tag != VIEW_TAG || (i, generation) == (0, 0) { None } else { view_at(i, generation) };
    let resource = view.as_deref().map_or(SlotResource::Null, named);
    let texture = match resource {
        SlotResource::Texture(root) => crate::metal::texture::known(root as usize as This),
        _ => None,
    };
    (resource, texture)
}

/// mac (`VICTORY_ATOMIC_TEXTURES`, log only): the texture a title descriptor
/// record names, from the record alone as [`recorded`] reads it: whether the
/// view is an unordered one, and the texture as the counter says it, with the
/// title memory it lies at.
pub(crate) fn texture_viewed([tag, i, generation]: [u32; 3]) -> Result<(bool, crate::list::atomic_textures::Texture, usize), &'static str> {
    if tag != VIEW_TAG || (i, generation) == (0, 0) {
        return Err("an empty slot");
    }
    let view = view_at(i, generation).ok_or("a record no longer current")?;
    let resource = match named(&view) {
        SlotResource::Texture(resource) => resource,
        SlotResource::Buffer(..) => return Err("a buffer"),
        SlotResource::Null => return Err("a null view"),
        SlotResource::Unknown => return Err("its resource is not known"),
    };
    let (unordered, format) = match &*view {
        View::Shader(_, desc) => (false, desc.map_or(0, |d| d[0])),
        View::Unordered(_, _, desc) => (true, desc.map_or(0, |d| d[0])),
        View::Placed(unordered, _, desc) => (*unordered, desc[0]),
        _ => return Err("not a texture's view"),
    };
    let (memory, desc, _) = crate::resource::texture_memory_keyed(resource as usize as This).ok_or("its resource is no texture")?;
    let made = crate::metal::texture::known(resource as usize as This);
    let bytes = crate::resource::element(if format != 0 { format } else { desc.format }).map_or(0, |(bytes, _)| bytes);
    Ok((
        unordered,
        crate::list::atomic_textures::Texture {
            bits: bytes * 8,
            title: desc.format,
            view: format,
            metal: made.as_ref().map_or(0, |t| t.format),
            size: [desc.width, u64::from(desc.height), u64::from(desc.depth_or_array_size)],
            levels: crate::resource::mip_count(&desc),
            pool: made.as_ref().is_some_and(|t| t.in_pool()),
            resource,
        },
        memory as usize,
    ))
}

/// [`recorded`] of the record's view.
fn named(view: &View) -> SlotResource {
    let memory = |at: u64, len: u64| match crate::metal::memory::peek(at) {
        _ if at == 0 || len == 0 => SlotResource::Null,
        Some((gpu, left)) => SlotResource::Buffer(gpu, len.min(left)),
        None => SlotResource::Unknown,
    };
    let part = |at: u64, len: u64, desc: Option<&[u32; 10]>, unordered: bool| {
        let (offset, size) = desc.map_or((0, len), |d| buffer_range(d, unordered, len));
        memory(at + offset, size)
    };
    match view {
        View::Constant(address, size) => memory(*address, u64::from(*size)),
        View::Shader(resource, desc) | View::Unordered(resource, _, desc) => match crate::resource::buffer_bytes(*resource as This) {
            Some((at, len)) => part(at as u64, len, desc.as_ref(), matches!(view, View::Unordered(..))),
            None if *resource == 0 => SlotResource::Null,
            None => SlotResource::Texture(*resource as u64),
        },
        View::Placed(unordered, resource, desc) => {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            if resource[0] == 1 {
                let len = u64::from(resource[4]) | u64::from(resource[5]) << 32;
                return part(address, len, desc[..10].try_into().ok(), *unordered);
            }
            // (A mip handle's texture is no title resource: `crate::metal::mipcard`.)
            if address != 0 && crate::mips::is_handle(address) {
                return SlotResource::Unknown;
            }
            match (address != 0).then(|| crate::resource::texture_found_at(address, resource)) {
                None | Some(Some(None)) => SlotResource::Null,
                Some(Some(Some(texture))) => SlotResource::Texture(texture as u64),
                Some(None) => SlotResource::Unknown,
            }
        }
        _ => SlotResource::Null,
    }
}

/// A title heap's Metal twin.
pub(crate) struct MetalHeap {
    sampler: bool,
    count: u32,
    entries: *mut Entry,
    bytes: usize,
    handle: Handle,
    /// The record key each slot was made from (generation << 32 | index;
    /// 0: null or never made).
    keys: Box<[AtomicU64]>,
    /// The wrap instance id currently referenced by each slot (0 if none),
    /// and the stand-in texture buffer id used if that wrap is forgotten.
    slot_wraps: Box<[AtomicU64]>,
    slot_nulls: Box<[AtomicU64]>,
    /// Per-chunk 8-entry lock-free cache of `wrap_id`s already registered in
    /// [`USES`] for `(self, chunk)` (`Release`-stored only after `USES` insert).
    chunk_seen: Box<[[AtomicU64; 8]]>,
    /// Per-slot stripe locks guarding `entries`/`addresses`/`strides`/`keys`
    /// and the currently-bound CPU-fed texture per slot (for `live_slots`).
    ///
    /// mac: the textures in an array by slot ([`SlotTextures`]), where a
    /// map by slot index was hashed into for every slot that gains, loses
    /// or changes its texture (a heap sync's changed texture slots).
    slot_locks: Box<[Mutex<SlotTextures<Arc<crate::metal::texture::MetalTexture>>>]>,
    /// Lock-free bitset mirroring the slots held in `slot_locks` so non-texture slots skip the lookup.
    tex_bits: Box<[AtomicU64]>,
    /// The frame of the last whole scan.
    scanned: AtomicU64,
    /// Slots made null by [`forget_uses`] waiting to be re-mirrored once new
    /// wraps arrive, and the wrap epoch when we last checked them.
    forgotten: Mutex<Vec<u32>>,
    forgotten_epoch: AtomicU64,
    /// A view heap's page table, view addresses and view marks.
    memory: Option<(Arc<Table>, Ours, Ours)>,
    /// A view heap's view-stride table.
    strides: Option<Ours>,
    /// Slots currently viewing a depth/stencil texture: `(texture, unordered)`.
    depth_slots: RwLock<HashMap<u32, (Arc<crate::metal::texture::MetalTexture>, bool)>>,
    /// Lock-free bitset mirroring keys in `depth_slots` so non-depth slots skip locking.
    depth_bits: Box<[AtomicU64]>,
    /// Slots holding an unordered view of a texture kind named by `crate::texback`.
    texback_slots: RwLock<HashMap<u32, usize>>,
    /// Lock-free bitset mirroring keys in `texback_slots`.
    texback_bits: Box<[AtomicU64]>,
    /// Log only, with `VICTORY_METAL_WAVE_DRY_RUN=1` (none otherwise): per
    /// slot, the title resource of the texture it views (`SlotMeta::tex_root`).
    slot_tex_root: Option<Box<[AtomicU64]>>,
    /// mac (`VICTORY_MIRROR_PUT_OFF=1`, `crate::put_off`): changed slots a
    /// recording thread put off, `(index, record address)`, for the next heap
    /// sync ([`MetalHeap::sync_put_off`]).
    put_off: Mutex<Vec<(u32, u64)>>,
    /// mac (`crate::put_off`): held from taking the slots put off to having
    /// made them, so that a heap sync never finds the list empty while
    /// another thread still makes the slots it took (and its submission
    /// goes ahead of them).
    draining: Mutex<()>,
    /// Slots with an entry the GPU has yet to write ([`MetalHeap::set`]), a
    /// bit each: every later entry of such a slot goes the same way.
    late_bits: Box<[AtomicU64]>,
    /// Its late entries no submission wrote, which the CPU did ([`written`]).
    late_missed: AtomicU64,
    /// `VICTORY_MIPS_ON_CARD`: the [`SlotMeta::mip_ident`] of the mip handle's
    /// texture each slot shows (0: none, or another view); empty for samplers
    /// and without the switch.
    slot_mip_idents: Box<[AtomicU64]>,
}

/// mac (`crate::put_off`): what a draw needs at once of a slot put off: the
/// depth texture it views `(texture, unordered)` ([`MetalHeap::depth_at`])
/// and the copy-back texture it writes ([`MetalHeap::texback_at`]).
pub(crate) type PutOffUse = (Option<(Arc<crate::metal::texture::MetalTexture>, bool)>, Option<This>);

// SAFETY: the entries are plain memory written slot by slot; the handle is a
// retained Metal object.
unsafe impl Send for MetalHeap {}
// SAFETY: as above.
unsafe impl Sync for MetalHeap {}

impl MetalHeap {
    /// A twin of `count` slots, all null. Returned in `Arc` so its address is
    /// fixed in memory before any slot registers itself in [`USES`].
    pub(crate) fn new(sampler: bool, count: u32) -> Option<Arc<MetalHeap>> {
        let m = crate::metal::metal()?;
        // A view heap's pairs after its slots (`crate::metal::pages`), below
        // the null views; at least as many entries as shaders may index.
        let (views, samplers) = (victory_shader::emit::HEAP_VIEWS as usize, victory_shader::emit::HEAP_SAMPLERS as usize);
        let entries_count = if sampler {
            (count as usize).max(samplers)
        } else {
            let pairs_end = count as usize + pages::PAIR_ENTRIES as usize;
            if pairs_end > victory_shader::emit::NULL_BUFFER_VIEW as usize - 1 {
                tracing::warn!(count, "metal: a view heap too large for its pairs below the null views");
            }
            pairs_end.max(views)
        };
        let bytes = (entries_count * size_of::<Entry>()).next_multiple_of(1 << 16);
        // SAFETY: a fresh, zeroed allocation of ours.
        let entries = unsafe { VirtualAlloc(std::ptr::null(), bytes, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<Entry>();
        if entries.is_null() {
            return None;
        }
        let Some(w) = m.wrap(entries.cast(), bytes) else {
            // SAFETY: ours, unused.
            unsafe { VirtualFree(entries.cast(), 0, MEM_RELEASE) };
            return None;
        };
        let keys = (0..count).map(|_| AtomicU64::new(0)).collect();
        let slot_wraps = (0..count).map(|_| AtomicU64::new(0)).collect();
        let slot_nulls = (0..count).map(|_| AtomicU64::new(0)).collect();
        let chunks = (count as usize).div_ceil(1 << WRAP_CHUNK_SHIFT);
        let chunk_seen = (0..chunks).map(|_| [const { AtomicU64::new(0) }; 8]).collect();
        // Every entry a null one to begin with: the title's unwritten slots
        // and indices past them read as the console reads zeroed
        // descriptors (nothing, of any type), where an entry of zeros names
        // texture or sampler id 0, which faults the GPU.
        let null = unwritten(sampler);
        for i in 0..entries_count {
            // SAFETY: inside the entries.
            unsafe { entries.add(i).write(null) };
        }
        let mut heap = MetalHeap {
            sampler,
            count,
            entries,
            bytes,
            handle: w.handle,
            keys,
            slot_wraps,
            slot_nulls,
            chunk_seen,
            slot_locks: (0..SLOT_LOCKS).map(|_| Mutex::new(SlotTextures::new())).collect(),
            tex_bits: (0..(count as usize).div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            scanned: AtomicU64::new(u64::MAX),
            forgotten: Mutex::new(Vec::new()),
            forgotten_epoch: AtomicU64::new(0),
            memory: None,
            strides: None,
            depth_slots: RwLock::new(HashMap::new()),
            depth_bits: (0..(count as usize).div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            texback_slots: RwLock::new(HashMap::new()),
            texback_bits: (0..(count as usize).div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            slot_tex_root: (!sampler && (cfg!(test) || crate::metal::barrier_stats::wave_dry() || crate::list::light_sets::on())).then(|| (0..count).map(|_| AtomicU64::new(0)).collect()),
            put_off: Mutex::new(Vec::new()),
            draining: Mutex::new(()),
            late_bits: (0..(count as usize).div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            late_missed: AtomicU64::new(0),
            slot_mip_idents: if sampler || !crate::mips::on() { Box::default() } else { (0..count).map(|_| AtomicU64::new(0)).collect() },
        };
        if !sampler {
            // The null views shaders read where a slot holds no buffer view:
            // null raw views with a stand-in for typed accesses (a texture
            // buffer id 0 faults the GPU).
            // (mac: with `pages::null_guard` over memory of ours, the
            // unordered one's scratch: address 0 faults without bounds checks.)
            for (i, unordered) in [(victory_shader::emit::NULL_BUFFER_VIEW - 1, true), (victory_shader::emit::NULL_BUFFER_VIEW, false)] {
                let null = Entry { gpu: pages::null_gpu(unordered), view: stand_in(0).unwrap_or(0), metadata: 0 };
                if (i as usize) < entries_count {
                    // SAFETY: inside the entries.
                    unsafe { entries.add(i as usize).write(null) };
                }
            }
            // Pairs are raw buffer views: stride 4.
            heap.strides = Ours::new((entries_count * 4).next_multiple_of(1 << 16));
            if let Some(strides) = &heap.strides {
                for i in count as usize..(count as usize + pages::PAIR_ENTRIES as usize).min(entries_count) {
                    // SAFETY: inside the table, a dword per entry.
                    unsafe { strides.at.cast::<u32>().add(i).write(4) };
                }
            }
            let addresses = Ours::new((entries_count * 16).next_multiple_of(1 << 16));
            let marks = pages::unmarked(entries_count);
            heap.memory = pages::table(entries, count).zip(addresses).zip(marks).map(|((t, a), m)| (t, a, m));
            if heap.memory.is_none() {
                tracing::warn!(count, "metal: no page table for a view heap: its title memory reads read 0");
            }
        }
        let heap = Arc::new(heap);
        LIVE.lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(HashMap::new)
            .insert(Arc::as_ptr(&heap) as usize, Arc::downgrade(&heap));
        Some(heap)
    }

    /// A view heap's page table and view addresses (GPU addresses, the
    /// root SRVs `t0` and `t1` in the memory space).
    pub(crate) fn memory(&self) -> Option<(u64, u64)> {
        self.memory.as_ref().map(|(t, a, _)| (t.gpu(), a.gpu))
    }

    /// A view heap's view-stride table (GPU address, the root SRV `t255`).
    pub(crate) fn strides(&self) -> Option<u64> {
        self.strides.as_ref().map(|s| s.gpu)
    }

    /// A view heap's view marks (GPU address, the root SRV `VIEW_MARKS` in
    /// the memory space): none marks anything on Metal.
    pub(crate) fn marks(&self) -> Option<u64> {
        self.memory.as_ref().map(|(_, _, m)| m.gpu)
    }

    /// A view heap's index of wrap `id`'s raw SRV (its UAV is next), else
    /// of the null pair (`crate::metal::pages`).
    pub(crate) fn pair_index(&self, id: Option<u32>) -> Option<u32> {
        self.memory.as_ref().map(|(t, _, _)| t.pair_index(id))
    }

    /// Where a view heap's pairs start among its entries.
    pub(crate) fn pair_first(&self) -> Option<u32> {
        self.memory.as_ref().map(|(t, _, _)| t.first())
    }

    /// What slot `index` holds now, for a test with no thread writing it.
    #[cfg(test)]
    pub(super) fn entry_at(&self, index: u32) -> Entry {
        assert!(index < self.count);
        // SAFETY: inside the entries.
        unsafe { self.entries.add(index as usize).read() }
    }

    /// The Metal buffer of its entries, to bind at buffer 0 or 1.
    pub(crate) fn handle(&self) -> Handle {
        self.handle
    }

    /// Log only (`VICTORY_METAL_WAVE_DRY_RUN=1`, `crate::metal::barrier_stats`):
    /// what slot `index` names now, read without its lock (a slot being
    /// written while a list that binds it is recorded is the title's race).
    pub(crate) fn slot_resource(&self, index: u32) -> SlotResource {
        let idx = index as usize;
        let Some(roots) = self.slot_tex_root.as_ref().filter(|_| idx < self.count as usize) else {
            return SlotResource::Unknown;
        };
        match self.keys[idx].load(Ordering::Acquire) {
            0 => return SlotResource::Null,
            FORGOTTEN_KEY => return SlotResource::Unknown,
            _ => {}
        }
        let root = roots[idx].load(Ordering::Relaxed);
        if root != 0 {
            return SlotResource::Texture(root);
        }
        // SAFETY: inside our entries, which live as long as `self`; plain words.
        let e = unsafe { self.entries.add(idx).read_volatile() };
        // A null view (of a null resource, or of a texture that is not there): memory of ours.
        if e.gpu != 0 && (e.gpu == pages::null_gpu(false) || e.gpu == pages::null_gpu(true)) {
            return SlotResource::Null;
        }
        // A buffer view's entry: its GPU address, and its bytes in the low half of the metadata.
        let bytes = e.metadata & 0xffff_ffff;
        if e.gpu != 0 && bytes != 0 { SlotResource::Buffer(e.gpu, bytes) } else { SlotResource::Unknown }
    }

    /// mac (log only: `VICTORY_LIGHT_SETS`, `VICTORY_CHAIN_PLACES`,
    /// `VICTORY_FRAME_SEAM`, the dry run of compute waves): what slot `index`
    /// names by the title's descriptor `record`, and whether the slot is made
    /// from another one still. [`Self::slot_resource`] alone tells what the
    /// slot was made from last, which may be a resource of frames ago: a
    /// table's slot changes when a list that reads it is recorded, one a
    /// program takes from the heap itself (and one put off,
    /// `crate::put_off`) not before the heap sync at the submission. Only
    /// read: no slot is made for it. (`None`: a heap of ours, with no records.)
    pub(crate) fn slot_now(&self, index: u32, record: Option<[u32; 3]>) -> SlotNow {
        match record {
            Some(record) if self.slot_tex_root.is_some() && index < self.count && self.differs(index, record) => {
                let (resource, texture) = recorded(record);
                SlotNow { resource, unmade: true, texture }
            }
            _ => SlotNow { resource: self.slot_resource(index), unmade: false, texture: None },
        }
    }

    /// mac (`VICTORY_FRAME_SEAM`, log only): `f` of the texture slot `index`
    /// holds, if it holds one, under the slot's lock (its title resource may
    /// be gone by now, the texture is the slot's own).
    pub(crate) fn slot_texture<R>(&self, index: u32, f: impl FnOnce(&crate::metal::texture::MetalTexture) -> R) -> Option<R> {
        if index >= self.count {
            return None;
        }
        let stripe = self.slot_locks[(index as usize >> 8) & (SLOT_LOCKS - 1)].lock().unwrap_or_else(|e| e.into_inner());
        stripe.get(&index).map(|t| f(t))
    }

    /// If slot `index` views a depth/stencil texture, returns `(texture, unordered)`.
    pub(crate) fn depth_at(&self, index: u32) -> Option<(Arc<crate::metal::texture::MetalTexture>, bool)> {
        let idx = index as usize;
        if idx >= self.count as usize || (self.depth_bits[idx >> 6].load(Ordering::Acquire) & (1u64 << (idx & 63))) == 0 {
            return None;
        }
        self.depth_slots.read().unwrap_or_else(|e| e.into_inner()).get(&index).cloned()
    }

    /// If slot `index` holds an unordered view of a `crate::texback` texture, returns its title resource.
    pub(crate) fn texback_at(&self, index: u32) -> Option<This> {
        let idx = index as usize;
        if idx >= self.count as usize || (self.texback_bits[idx >> 6].load(Ordering::Acquire) & (1u64 << (idx & 63))) == 0 {
            return None;
        }
        self.texback_slots.read().unwrap_or_else(|e| e.into_inner()).get(&index).map(|&r| r as This)
    }

    /// Makes every slot's entry again where its record changed: slot `i`'s
    /// record at `start + i * step`.
    pub(crate) fn scan(&self, start: u64, step: u64) {
        // Check region readability with `source_region` (one `VirtualQuery` per
        // committed region instead of a `ReadProcessMemory` syscall per 64 KiB page).
        let mut reg_end = 0u64;
        let mut reg_ok = false;
        for i in 0..self.count {
            let at = start + u64::from(i) * step;
            if at >= reg_end {
                let (end, ok) = crate::host::source_region(at as usize);
                reg_end = end as u64;
                reg_ok = ok;
            }
            if reg_ok {
                self.mirror(i, at);
            }
        }
    }

    /// Re-mirrors any slots forgotten by [`forget_uses`] once new wraps have
    /// arrived since the last check.
    pub(crate) fn sync_forgotten(&self, start: u64, step: u64) {
        let epoch = crate::metal::memory::wrap_epoch();
        if self.forgotten_epoch.load(Ordering::Acquire) == epoch {
            return;
        }
        #[cfg(test)]
        stall_point();
        let mut slots = {
            let mut list = self.forgotten.lock().unwrap_or_else(|e| e.into_inner());
            if list.is_empty() {
                self.forgotten_epoch.store(epoch, Ordering::Release);
                return;
            }
            self.forgotten_epoch.store(epoch, Ordering::Release);
            std::mem::take(&mut *list)
        };
        slots.sort_unstable();
        slots.dedup();
        #[cfg(test)]
        stall_point();
        let mut reg_end = 0u64;
        let mut reg_ok = false;
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        for i in slots {
            if i >= self.count {
                continue;
            }
            let at = start + u64::from(i) * step;
            if at >= reg_end {
                let (end, ok) = crate::host::source_region(at as usize);
                reg_end = end as u64;
                reg_ok = ok;
            }
            if reg_ok {
                match ranges.last_mut() {
                    Some((_, last)) if *last == i => *last = i + 1,
                    _ => ranges.push((i, i + 1)),
                }
            }
        }
        if !ranges.is_empty() {
            self.sync_ranges(&ranges, start, step);
        }
    }

    /// Whether frame `frame` has not had its whole scan yet (and takes it).
    pub(crate) fn scan_due(&self, frame: u64) -> bool {
        self.scanned.swap(frame, Ordering::Relaxed) != frame
    }

    /// Lock-free check whether slot `index` at `handle` differs from its mirrored key.
    #[inline]
    pub(crate) fn needs_mirror(&self, index: u32, handle: u64) -> bool {
        if index >= self.count {
            return false;
        }
        // SAFETY: the caller passes a mapped descriptor slot in title memory.
        self.differs(index, unsafe { (handle as *const [u32; 3]).read_unaligned() })
    }

    /// Whether slot `index`, one of the heap's, is made from another record than this one.
    #[inline]
    fn differs(&self, index: u32, [tag, i, generation]: [u32; 3]) -> bool {
        let key = u64::from(generation) << 32 | u64::from(i);
        let cur = self.keys[index as usize].load(Ordering::Acquire);
        !((tag == VIEW_TAG && key != 0 && cur == key) || ((tag != VIEW_TAG || key == 0) && cur == 0))
    }

    /// Mirrors a batch of changed `(index, handle)` slots, sorting by slot index
    /// so adjacent slots in the same stripe share one stripe lock, one `VIEWS`
    /// read lock, one `WrapCacheGuard`, and one sharded `USES` update.
    ///
    /// mac: with `VICTORY_MIRROR_PUT_OFF=1` (`crate::put_off`), when
    /// `BUILDING` is busy the batch is put off to the next heap sync instead,
    /// and what the draw needs of its slots at once is returned, one per
    /// distinct slot; `None`: the slots were made, so [`Self::depth_at`] and
    /// [`Self::texback_at`] tell.
    pub(crate) fn sync_indices(&self, slots: &mut [(u32, u64)]) -> Option<Vec<PutOffUse>> {
        self.sync_indices_with(slots, crate::put_off::on())
    }

    /// [`Self::sync_indices`], putting off or not as `put_off` says.
    fn sync_indices_with(&self, slots: &mut [(u32, u64)], put_off: bool) -> Option<Vec<PutOffUse>> {
        if slots.is_empty() {
            return None;
        }
        // mac: a recording thread's mirroring (`VICTORY_MIRROR_COVER=1`, counts only).
        let _recording = crate::mirror_cover::Recording::enter();
        let mut w = slots.len();
        if slots.len() > 1 {
            slots.sort_unstable_by_key(|&(idx, _)| idx);
            w = 1usize;
            for r in 1..slots.len() {
                if slots[r].0 != slots[w - 1].0 {
                    slots[w] = slots[r];
                    w += 1;
                }
            }
        }
        let slots = &slots[..w];
        crate::mirror_cover::found(self as *const Self as usize, slots);
        if put_off {
            crate::put_off::tried();
            match crate::metal::memory::BUILDING.try_read() {
                Ok(building) => {
                    crate::mirror_cover::tried(true, slots.len(), false);
                    self.sync_changed(slots, Some(building));
                    return None;
                }
                Err(std::sync::TryLockError::Poisoned(e)) => {
                    crate::mirror_cover::tried(true, slots.len(), false);
                    self.sync_changed(slots, Some(e.into_inner()));
                    return None;
                }
                Err(std::sync::TryLockError::WouldBlock) => match self.put_off_uses(slots) {
                    Ok(uses) => {
                        crate::mirror_cover::tried(false, slots.len(), true);
                        crate::put_off::put(slots.len());
                        self.put_off.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(slots);
                        return Some(uses);
                    }
                    Err(why) => {
                        crate::mirror_cover::tried(false, slots.len(), false);
                        crate::put_off::after(why);
                    }
                },
            }
        }
        self.sync_changed(slots, None);
        None
    }

    /// mac (`crate::put_off`): what a draw needs at once of `slots` (distinct,
    /// changed) were they made now, from their view records, without
    /// `BUILDING` and without making anything; `Err` where that would need a
    /// texture made or promoted, or a title resource made at placed memory.
    ///
    /// As [`entry`] and `texture_entry` set `SlotMeta::depth` and
    /// `SlotMeta::texback`, but where `texture_entry` then fails to make a
    /// view (no depth twin plane, a cube without six slices) the slot would be
    /// null and need neither: here it still has them, which costs a sync or a
    /// copy-back, nothing wrong.
    fn put_off_uses(&self, slots: &[(u32, u64)]) -> Result<Vec<PutOffUse>, crate::put_off::After> {
        use crate::put_off::After;
        let mut out = Vec::with_capacity(slots.len());
        for &(_, handle) in slots {
            // SAFETY: the caller passes mapped descriptor slots in title memory.
            let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
            let key = u64::from(generation) << 32 | u64::from(i);
            // Cleared, or a record no longer current: the slot is made unwritten.
            let view = if tag != VIEW_TAG || key == 0 { None } else { view_at(i, generation) };
            let Some(view) = view else {
                out.push((None, None));
                continue;
            };
            let (resource, dxgi, unordered) = match &*view {
                View::Shader(resource, desc) => (*resource as This, desc.map_or(0, |d| d[0]), false),
                View::Unordered(resource, _, desc) => (*resource as This, desc.map_or(0, |d| d[0]), true),
                // As `entry`: a buffer's range, a null view, or the view of
                // the title texture at that memory (`host::placed_texture`).
                View::Placed(unordered, resource, desc) => {
                    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                    // (A mip handle's texture is no depth one, and has no copy back.)
                    if resource[0] == 1 || address == 0 || crate::mips::is_handle(address) {
                        out.push((None, None));
                        continue;
                    }
                    let Some(found) = crate::resource::texture_found_at(address, resource) else {
                        return Err(After::Placed);
                    };
                    let Some(texture) = found else {
                        out.push((None, None));
                        continue;
                    };
                    (texture, desc[0], *unordered)
                }
                _ => {
                    out.push((None, None));
                    continue;
                }
            };
            out.push(Self::texture_uses(resource, dxgi, unordered)?);
        }
        Ok(out)
    }

    /// [`Self::put_off_uses`] of a view of title resource `resource` in
    /// format `dxgi`, as `texture_entry` gives them.
    fn texture_uses(resource: This, dxgi: u32, unordered: bool) -> Result<PutOffUse, crate::put_off::After> {
        use crate::metal::format;
        if crate::resource::buffer_bytes(resource).is_some() {
            return Ok((None, None));
        }
        let Some(made) = crate::metal::texture::texture_made(resource, dxgi) else {
            return Err(crate::put_off::After::Texture);
        };
        let Some(mut t) = made else { return Ok((None, None)) };
        if unordered {
            if crate::metal::texture::would_promote(&t) {
                return Err(crate::put_off::After::Texture);
            }
            if let Some(n) = t.promoted() {
                t = n;
            }
        }
        let depth = (format::has_depth(t.format) || format::has_stencil(t.format)).then(|| (t.clone(), unordered));
        let texback = (unordered && crate::texback::wanted(resource)).then_some(resource);
        Ok((depth, texback))
    }

    /// mac (`crate::put_off`): at a list's Close, the recording thread makes
    /// the slots put off itself when nothing holds them up: `BUILDING` free
    /// and no other thread making them. Else it leaves them to the heap sync
    /// before the submission ([`Self::sync_put_off`]). Never waits.
    pub(crate) fn sync_put_off_now(&self) {
        if self.put_off.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            return;
        }
        let _draining = match self.draining.try_lock() {
            Ok(held) => held,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                crate::put_off::left_at_close(crate::put_off::Left::Making);
                return;
            }
        };
        let building = match crate::metal::memory::BUILDING.try_read() {
            Ok(held) => held,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                crate::put_off::left_at_close(crate::put_off::Left::Building);
                return;
            }
        };
        let mut slots = std::mem::take(&mut *self.put_off.lock().unwrap_or_else(|e| e.into_inner()));
        if slots.is_empty() {
            return;
        }
        let making = std::time::Instant::now();
        crate::put_off::distinct(&mut slots);
        // mac: built before the submission, as the heap sync would (`VICTORY_MIRROR_COVER=1`, counts only).
        crate::mirror_cover::visited(self as *const Self as usize, &crate::put_off::ranges(&slots));
        self.sync_changed(&slots, Some(building));
        crate::put_off::made_at_close(slots.len(), making);
    }

    /// mac (`crate::put_off`): makes the slots recording threads put off and
    /// Close left, before the submission, on the submitting thread. A slot made since
    /// (by a later draw, or by this sync's other work) is passed over as any
    /// unchanged one.
    ///
    /// `ExecuteCommandLists` may come from several threads at once
    /// (`metal::queue::execute` takes no lock before its heap sync). Here a
    /// sync that finds another thread making the slots it took waits for it
    /// to finish (counted), so it never goes on to its submission while
    /// slots its lists read are still being made.
    pub(crate) fn sync_put_off(&self) {
        let _draining = match self.draining.try_lock() {
            Ok(held) => held,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                crate::put_off::met_drain();
                self.draining.lock().unwrap_or_else(|e| e.into_inner())
            }
        };
        let mut slots = std::mem::take(&mut *self.put_off.lock().unwrap_or_else(|e| e.into_inner()));
        if slots.is_empty() {
            return;
        }
        let making = std::time::Instant::now();
        // mac (`VICTORY_PUT_OFF_SKIP_READY=1`, off by default).
        let taken = slots.len();
        if crate::put_off::skip_ready() {
            self.leave_out_ready(&mut slots);
        }
        crate::put_off::taken(taken, taken - slots.len());
        if slots.is_empty() {
            return;
        }
        crate::put_off::distinct(&mut slots);
        // mac: they are this sync's (`VICTORY_MIRROR_COVER=1`, counts only).
        crate::mirror_cover::visited(self as *const Self as usize, &crate::put_off::ranges(&slots));
        // On this thread alone: rayon's workers waited for BUILDING here and
        // took cores from the streaming threads (series pa, 12 Dec).
        self.sync_changed(&slots, None);
        crate::put_off::made(slots.len(), making);
    }

    /// Leaves in `slots`, put off and taken with `draining` held, those whose
    /// record in title memory now is not what they were last made from
    /// ([`Self::needs_mirror`], as [`Self::sync_ranges`] begins); one whose
    /// uses were forgotten stays whatever its record says.
    fn leave_out_ready(&self, slots: &mut Vec<(u32, u64)>) {
        slots.retain(|&(index, handle)| self.keys[index as usize].load(Ordering::Acquire) == FORGOTTEN_KEY || self.needs_mirror(index, handle));
    }

    /// Mirrors changed slots across mapped slot ranges `ranges` (each `[first, last)`
    /// in ascending order), fast-skipping unchanged/clean-null slots inline and
    /// hoisting `BUILDING.read()`, `WrapCacheGuard`, per-stripe locks, `VIEWS.read()`,
    /// and sharded `USES` updates across all ranges.
    pub(crate) fn sync_ranges(&self, ranges: &[(u32, u32)], start: u64, step: u64) {
        // mac: what a heap sync visits (`VICTORY_MIRROR_COVER=1`, counts only).
        crate::mirror_cover::visited(self as *const Self as usize, ranges);
        // mac: the changed slots by what they become, and their writing's time
        // (`crate::metal::upload_stats`, log only).
        use crate::metal::upload_stats::{self as stats, C as Stat};
        let mut cleared = 0u64;
        let mut changed = Vec::new();
        // mac (`VICTORY_HEAP_SYNC_REPORT=1`, log only): of the slots made a view,
        // those whose view record was made into a slot before.
        let report = stats::report();
        let mut seen = 0u64;
        // mac (log only): of the slots made a view, those of the view records
        // sampled (every 8th index), and of those the ones made into a slot in
        // the last 8 frames: what a table of made entries by view record
        // would answer.
        let frame = crate::frame::current();
        let (mut sampled, mut recent) = (0u64, 0u64);
        // (Only with `VICTORY_HEAP_SYNC_STATS=1`: two exchanges a sampled slot.)
        let sampling = stats::detail();
        for &(first, last) in ranges {
            let end = last.min(self.count);
            for idx in first..end {
                let handle = start + u64::from(idx) * step;
                // SAFETY: caller verified the region containing `handle` is mapped.
                let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
                let key = u64::from(generation) << 32 | u64::from(i);
                let cur = self.keys[idx as usize].load(Ordering::Acquire);
                if (tag == VIEW_TAG && key != 0 && cur == key) || ((tag != VIEW_TAG || key == 0) && cur == 0) {
                    continue;
                }
                let clears = tag != VIEW_TAG || key == 0;
                cleared += u64::from(clears);
                if report && !clears {
                    seen += u64::from(stats::seen_before(key));
                }
                if sampling && !clears && stats::recent_sampled(key) {
                    sampled += 1;
                    recent += u64::from(stats::seen_recently(key, frame));
                }
                changed.push((idx, handle));
            }
        }
        if changed.is_empty() {
            return;
        }
        if sampled != 0 {
            stats::add(Stat::RecentSampled, sampled);
            stats::add(Stat::RecentSeen, recent);
        }
        if seen != 0 {
            stats::add(Stat::SeenBefore, seen);
        }
        stats::add(Stat::Changed, changed.len() as u64);
        // mac (`VICTORY_HEAP_SYNC_AHEAD=1`, log only; one load without it): made before a call, or in it.
        super::metal_ahead::changed(changed.len());
        stats::add(Stat::Cleared, cleared);
        stats::add(Stat::Written, changed.len() as u64 - cleared);
        let writing = std::time::Instant::now();
        self.sync_changed(&changed, None);
        stats::since(Stat::ChangedNs, writing);
    }

    /// Makes `changed` slots (sorted, distinct) under `BUILDING.read()`:
    /// `held` where the caller took it (mac: `crate::put_off`), else taken here.
    fn sync_changed(&self, changed: &[(u32, u64)], held: Option<std::sync::RwLockReadGuard<'static, ()>>) {
        // mac: the slots made, by what (`crate::metal::upload_stats::kind`; log
        // only), added once when the sync is done.
        use crate::metal::upload_stats::{self as stats, kind};
        let mut kinds = [0u64; kind::COUNT];
        // mac (`VICTORY_SLOT_COUNT_LOCAL=1`): what this thread counts below is poured out when this sync ends.
        let _poured = count_local().then_some(CountsPoured);
        // mac (`VICTORY_HEAP_SYNC_CACHE=1`, `made`): a slot whose view record
        // was made before and kept is written from that; asked, found, and
        // found no longer good (its wrap released), counted for the line.
        let keeping = self.keeps_made();
        // mac (`VICTORY_SLOT_NULLS`): what this sync does of empty references, asked once for all its slots.
        let nulls_now = nulls::now();
        let (mut asked, mut found, mut stale) = (0u64, 0u64, 0u64);
        if changed.len() == 1 {
            let (idx, handle) = changed[0];
            let mut drop_item = None;
            {
                // mac: tried first and timed with `VICTORY_MIRROR_COVER=1`; else the plain take.
                // mac (`VICTORY_HEAP_SYNC_STATS=1`, `crate::sync_split`; a thread-local load outside a share
                // of a sync shared out): the two waits of a share, here and in the batches below.
                let waiting = crate::sync_split::clock();
                let _building = held.unwrap_or_else(|| crate::mirror_cover::read(&crate::metal::memory::BUILDING, 1));
                crate::sync_split::waited(crate::sync_split::BUILDING, waiting);
                let _wrap_cache = crate::metal::memory::WrapCacheGuard::enter();
                let sid = (idx as usize >> 8) & (SLOT_LOCKS - 1);
                let mut stripe = crate::sync_split::stripe(&self.slot_locks[sid]);
                // SAFETY: the caller verified the page containing `handle` is mapped.
                let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
                let key = u64::from(generation) << 32 | u64::from(i);
                let cur = self.keys[idx as usize].load(Ordering::Acquire);
                let noted = if (tag == VIEW_TAG && key != 0 && cur == key) || ((tag != VIEW_TAG || key == 0) && cur == 0) {
                    None
                } else if tag != VIEW_TAG || key == 0 {
                    drop_item = self.clear_in_stripe(&mut stripe, idx);
                    kinds[usize::from(kind::EMPTY)] += 1;
                    None
                } else {
                    // mac (`VICTORY_SLOT_DIRECT`): from the record's words, if it is of a kind that goes so.
                    let direct = self.direct(&mut stripe, idx, key, i, generation, &mut kinds, nulls_now);
                    let (d, n) = if let Direct::Written(written) = direct {
                        written
                    } else {
                        // mac: every 64th asking of a thread is timed (log only).
                        let timer = if keeping { stats::kind_timer() } else { None };
                        // (A slot the direct way's check compares is made the usual way, not from what is kept.)
                        let kept = if keeping && !matches!(direct, Direct::Checked) {
                            asked += 1;
                            made::get(key, &mut stale)
                        } else {
                            None
                        };
                        match kept {
                            Some(kept) if !made::checking() => {
                                found += 1;
                                let written = self.write_kept_in_stripe(&mut stripe, idx, key, &kept, &mut kinds);
                                if let Some(started) = timer {
                                    stats::kept_timed(started);
                                }
                                written
                            }
                            kept => {
                                // mac (`VICTORY_HEAP_SYNC_CACHE_CHECK=1`): found kept, made the usual way and compared.
                                if let Some(kept) = kept {
                                    found += 1;
                                    made::expect(kept);
                                }
                                // mac (`VICTORY_SLOT_MOVES_LEAN=1`): the pin lent, not moved; what is left
                                // of it here holds no reference (one that does went to be dropped later).
                                let mut view = view_at(i, generation);
                                let written = if moves_lean() {
                                    self.write_view_in_stripe(&mut stripe, idx, key, Pin::Lent(&mut view), &mut kinds)
                                } else {
                                    self.write_view_in_stripe(&mut stripe, idx, key, Pin::Owned(view.take()), &mut kinds)
                                };
                                debug_assert!(!view.as_ref().is_some_and(|v| v.has_held()));
                                made::all_made();
                                written
                            }
                        }
                    };
                    // (Whichever way made it: what the direct way found for it is not kept past this hold.)
                    direct::all_made();
                    drop_item = d;
                    n
                };
                drop(stripe);
                if let Some((wrap_id, chunk)) = noted {
                    self.note_use_chunk(wrap_id, chunk);
                }
            }
            drop(drop_item);
            stats::add_kinds(&kinds);
            stats::add_made(asked, found, stale);
            return;
        }
        let mut drops = Vec::new();
        // mac (`VICTORY_BUILDING_SHORT=1`, [`building_short`]): where this sync
        // takes BUILDING itself, it lets it go about every SHORT_CHUNK slots,
        // the uses of the slots made so far noted first; one hold otherwise.
        let chunk = if held.is_none() && building_short() { SHORT_CHUNK } else { usize::MAX };
        let mut held = held;
        // mac (`VICTORY_SLOT_MOVES_LEAN=1`): the thread's own lists, taken whole and given back empty at
        // the end; new ones for each sync without the switch.
        let lean_lists = moves_lean();
        let SyncLists { mut noted, mut stripe_live, mut batch_keys } = if lean_lists { SYNC_LISTS.take() } else { SyncLists::default() };
        let mut pos = 0usize;
        while pos < changed.len() {
            if pos > 0 {
                crate::mirror_cover::let_go();
            }
            let piece = (changed.len() - pos).min(chunk);
            // mac: tried first and timed with `VICTORY_MIRROR_COVER=1`; else the plain take.
            let waiting = crate::sync_split::clock();
            let _building = held.take().unwrap_or_else(|| crate::mirror_cover::read(&crate::metal::memory::BUILDING, piece));
            crate::sync_split::waited(crate::sync_split::BUILDING, waiting);
            // mac: how long a batch holds it shared (`crate::mirror_cover`, log only).
            let _held = (piece >= crate::mirror_cover::LONG_BATCH)
                .then(|| crate::mirror_cover::SharedHold::begin(crate::mirror_cover::Shared::HeapSync));
            let _wrap_cache = crate::metal::memory::WrapCacheGuard::enter();
            let until = pos.saturating_add(chunk);
            while pos < changed.len() && pos < until {
                let sid = (changed[pos].0 as usize >> 8) & (SLOT_LOCKS - 1);
                let mut end_pos = pos + 1;
                while end_pos < changed.len() && ((changed[end_pos].0 as usize >> 8) & (SLOT_LOCKS - 1)) == sid {
                    end_pos += 1;
                }
                let mut stripe = crate::sync_split::stripe(&self.slot_locks[sid]);
                stripe_live.clear();
                batch_keys.clear();
                for &(idx, handle) in &changed[pos..end_pos] {
                    // Re-read under the stripe lock so a slower thread cannot overwrite a newer record.
                    // SAFETY: the caller verified the page containing `handle` is mapped.
                    let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
                    let key = u64::from(generation) << 32 | u64::from(i);
                    let cur = self.keys[idx as usize].load(Ordering::Acquire);
                    if (tag == VIEW_TAG && key != 0 && cur == key) || ((tag != VIEW_TAG || key == 0) && cur == 0) {
                        continue;
                    }
                    if tag != VIEW_TAG || key == 0 {
                        if let Some(d) = self.clear_in_stripe(&mut stripe, idx) {
                            drops.push(d);
                        }
                        kinds[usize::from(kind::EMPTY)] += 1;
                    } else {
                        // mac (`VICTORY_SLOT_DIRECT`): from the record's words, if it is of a kind that goes so.
                        let direct = self.direct(&mut stripe, idx, key, i, generation, &mut kinds, nulls_now);
                        if let Direct::Written((drop_item, use_item)) = direct {
                            if let Some(d) = drop_item {
                                drops.push(d);
                            }
                            if let Some(u) = use_item {
                                noted.push(u);
                            }
                            continue;
                        }
                        // (A slot the direct way's check compares is made the usual way, not from what is kept.)
                        if keeping && !matches!(direct, Direct::Checked) {
                            asked += 1;
                            // mac: every 64th asking of a thread is timed (log only).
                            let timer = stats::kind_timer();
                            if let Some(kept) = made::get(key, &mut stale).filter(|kept| {
                                // mac (`VICTORY_HEAP_SYNC_CACHE_CHECK=1`): found kept, made the usual way below and compared.
                                let check = made::checking();
                                if check {
                                    found += 1;
                                    made::expect(*kept);
                                }
                                !check
                            }) {
                                found += 1;
                                let (drop_item, use_item) = self.write_kept_in_stripe(&mut stripe, idx, key, &kept, &mut kinds);
                                if let Some(started) = timer {
                                    stats::kept_timed(started);
                                }
                                if let Some(d) = drop_item {
                                    drops.push(d);
                                }
                                if let Some(u) = use_item {
                                    noted.push(u);
                                }
                                continue;
                            }
                        }
                        stripe_live.push((idx, key));
                        batch_keys.push((i, generation));
                    }
                }
                if !batch_keys.is_empty() {
                    // mac (`VICTORY_SLOT_MOVES_LEAN=1`): each pin lent from the batch's list, not moved out of
                    // it; the list, made and dropped here as before, is then left with pins that hold nothing.
                    let lean = moves_lean();
                    let mut pins = super::views_at_batch(&batch_keys);
                    for ((idx, key), pin) in stripe_live.iter().copied().zip(pins.iter_mut()) {
                        let pin = if lean { Pin::Lent(pin) } else { Pin::Owned(pin.take()) };
                        let (drop_item, use_item) = self.write_view_in_stripe(&mut stripe, idx, key, pin, &mut kinds);
                        if let Some(d) = drop_item {
                            drops.push(d);
                        }
                        if let Some(u) = use_item {
                            noted.push(u);
                        }
                    }
                    // (What is left of the batch's pins, dropped here, holds no reference.)
                    debug_assert!(!pins.iter().flatten().any(|v| v.has_held()));
                }
                made::all_made();
                direct::all_made();
                pos = end_pos;
            }
            #[cfg(test)]
            stall_point();
            // Before the lock is let go: a release finds the slots made from its wrap.
            if !noted.is_empty() {
                self.note_uses_batch(&mut noted);
                noted.clear();
            }
        }
        if lean_lists {
            noted.clear();
            stripe_live.clear();
            batch_keys.clear();
            SYNC_LISTS.set(SyncLists { noted, stripe_live, batch_keys });
        }
        drop(drops);
        stats::add_kinds(&kinds);
        stats::add_made(asked, found, stale);
    }

    #[inline]
    fn chunk_has_wrap(&self, chunk: u32, wrap_id: u64) -> bool {
        for s in &self.chunk_seen[chunk as usize] {
            if s.load(Ordering::Acquire) == wrap_id {
                return true;
            }
        }
        false
    }

    #[inline]
    fn chunk_mark_wrap(&self, chunk: u32, wrap_id: u64) {
        let row = &self.chunk_seen[chunk as usize];
        for s in row {
            let cur = s.load(Ordering::Relaxed);
            if cur == wrap_id {
                return;
            }
            if cur == 0 && s.compare_exchange(0, wrap_id, Ordering::Release, Ordering::Relaxed).is_ok() {
                return;
            }
        }
        let slot = ((wrap_id ^ (wrap_id >> 17)) as usize) & 7;
        row[slot].store(wrap_id, Ordering::Release);
    }

    /// Clears slot `index` to unwritten while holding `BUILDING.read()` and its stripe lock.
    #[allow(clippy::type_complexity)]
    fn clear_in_stripe(
        &self,
        stripe: &mut SlotTextures<Arc<crate::metal::texture::MetalTexture>>,
        index: u32,
    ) -> Option<(
        Option<super::ViewPin>,
        Option<Arc<crate::metal::texture::MetalTexture>>,
        Option<(Arc<crate::metal::texture::MetalTexture>, bool)>,
    )> {
        let idx_u = index as usize;
        let bit = 1u64 << (idx_u & 63);
        let mut old_tex = None;
        let mut old_depth = None;
        if (self.tex_bits[idx_u >> 6].load(Ordering::Relaxed) & bit) != 0 {
            self.tex_bits[idx_u >> 6].fetch_and(!bit, Ordering::Release);
            old_tex = stripe.remove(&index);
            if let Some(old) = &old_tex {
                crate::metal::texture::remove_slot(old);
            }
        }
        if (self.depth_bits[idx_u >> 6].load(Ordering::Relaxed) & bit) != 0 {
            old_depth = self.depth_slots.write().unwrap_or_else(|e| e.into_inner()).remove(&index);
            self.depth_bits[idx_u >> 6].fetch_and(!bit, Ordering::Release);
        }
        if (self.texback_bits[idx_u >> 6].load(Ordering::Relaxed) & bit) != 0 {
            self.texback_slots.write().unwrap_or_else(|e| e.into_inner()).remove(&index);
            self.texback_bits[idx_u >> 6].fetch_and(!bit, Ordering::Release);
        }
        self.slot_wraps[idx_u].store(0, Ordering::Relaxed);
        self.slot_nulls[idx_u].store(0, Ordering::Relaxed);
        if let Some(roots) = &self.slot_tex_root {
            roots[idx_u].store(0, Ordering::Relaxed);
        }
        self.set(index, unwritten(self.sampler), false, old_tex.as_ref());
        if let Some((_, addresses, _)) = &self.memory {
            // SAFETY: the view addresses hold 16 bytes per slot.
            unsafe { addresses.at.cast::<[u32; 4]>().add(idx_u).write([0; 4]) };
        }
        if let Some(strides) = &self.strides {
            // SAFETY: the stride table holds a dword per slot.
            unsafe { strides.at.cast::<u32>().add(idx_u).write_volatile(0) };
        }
        self.keys[idx_u].store(0, Ordering::Release);
        (old_tex.is_some() || old_depth.is_some()).then_some((None, old_tex, old_depth))
    }

    /// Writes slot `index`'s entry, every entry of a title slot's: at once,
    /// or, when it is `late` or the slot has a late entry still to write, by
    /// the GPU, after what was submitted before ([`take_late`]). Work
    /// submitted already reads the old entry until then, and `old`, the
    /// texture that one views, is kept. The caller holds the slot's stripe
    /// (or, in [`forget_uses`], `BUILDING.write()`).
    ///
    /// From the WinMac port (GPL-3.0), where a general switch sends every
    /// entry of a texture waiting for its upload this way; that switch is
    /// not here.
    fn set(&self, index: u32, entry: Entry, late: bool, old: Option<&Arc<crate::metal::texture::MetalTexture>>) {
        let i = index as usize;
        if let Some(s) = self.slot_mip_idents.get(i) {
            s.store(0, Ordering::Relaxed);
        }
        let bit = 1u64 << (i & 63);
        if !late && self.late_bits[i >> 6].load(Ordering::Acquire) & bit == 0 {
            // SAFETY: inside our entries.
            unsafe { write_entry(self.entries.add(i), entry) };
            return;
        }
        let me = self as *const MetalHeap as usize;
        let mut slots = LATE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        let turn = LATE_TURN.fetch_add(1, Ordering::Relaxed);
        let waits = slots.get_or_insert_with(HashMap::new).entry((me, index)).or_default();
        waits.waiting.push(Waiting { turn, entry, staged: 0 });
        waits.last = (turn, entry);
        self.late_bits[i >> 6].fetch_or(bit, Ordering::Release);
        LATE_PENDING.fetch_add(1, Ordering::Release);
        LATE.lock().unwrap_or_else(|e| e.into_inner()).push(Late { heap: me, index, turn, _old: old.cloned() });
        LATE_WRITES.fetch_add(1, Ordering::Relaxed);
    }

    /// `VICTORY_MIPS_ON_CARD`, [`remake_mip`]: slot `index`, if it is still made
    /// from record `key`, takes the entry of `view` (a view of a mip handle
    /// whose texture changed) late: written by the GPU after the uploads
    /// recorded before the next [`take_late`]. The slot holds the new texture
    /// from here; the old one is held by the late entry until the GPU has run
    /// it. False: the slot was written since.
    fn remake(&self, index: u32, key: u64, view: &View) -> bool {
        if index >= self.count {
            return false;
        }
        let i = index as usize;
        let bit = 1u64 << (i & 63);
        let old = {
            let _building = crate::metal::memory::BUILDING.read().unwrap_or_else(|e| e.into_inner());
            let mut stripe = self.slot_locks[(i >> 8) & (SLOT_LOCKS - 1)].lock().unwrap_or_else(|e| e.into_inner());
            if self.keys[i].load(Ordering::Acquire) != key {
                return false;
            }
            let mut meta = SlotMeta::default();
            let entry = entry(view, self.sampler, &mut meta);
            let ident = if meta.mip_null { 0 } else { meta.mip_ident };
            let old = match meta.texture {
                Some(t) => {
                    self.tex_bits[i >> 6].fetch_or(bit, Ordering::Release);
                    stripe.insert(index, t)
                }
                None => {
                    self.tex_bits[i >> 6].fetch_and(!bit, Ordering::Release);
                    stripe.remove(&index)
                }
            };
            if let Some(old) = &old {
                crate::metal::texture::remove_slot(old);
            }
            self.set(index, entry, true, old.as_ref());
            if let Some(s) = self.slot_mip_idents.get(i) {
                s.store(ident, Ordering::Relaxed);
            }
            old
        };
        drop(old);
        true
    }

    /// The entries slot `index` still waits for, given to `look` under their
    /// lock; nothing for a slot written at once. Read it before the slot's
    /// own entry: one the GPU wrote meanwhile is there.
    fn waiting(&self, index: usize, look: impl FnOnce(&mut SlotWaits)) {
        if self.late_bits[index >> 6].load(Ordering::Acquire) & 1u64 << (index & 63) == 0 {
            return;
        }
        let me = self as *const MetalHeap as usize;
        let mut slots = LATE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = slots.as_mut().and_then(|m| m.get_mut(&(me, index as u32))) {
            look(w);
        }
    }

    /// Writes resolved `view` for `key` into slot `index` while holding
    /// `BUILDING.read()` and its stripe lock.
    #[allow(clippy::type_complexity)]
    fn write_view_in_stripe(
        &self,
        stripe: &mut SlotTextures<Arc<crate::metal::texture::MetalTexture>>,
        index: u32,
        key: u64,
        view: Pin,
        kinds: &mut [u64; crate::metal::upload_stats::kind::COUNT],
    ) -> (
        Option<(
            Option<super::ViewPin>,
            Option<Arc<crate::metal::texture::MetalTexture>>,
            Option<(Arc<crate::metal::texture::MetalTexture>, bool)>,
        )>,
        Option<(u64, u32)>,
    ) {
        // mac: every 64th making of a thread is timed, by what the slot is
        // made (`crate::metal::upload_stats`, the heap sync split's line).
        let timer = crate::metal::upload_stats::kind_timer();
        let mut meta = SlotMeta::default();
        // (The view itself, by reference, however its pin came.)
        let the_view: Option<&View> = view.get().map(|pin| &**pin);
        let epoch_before = crate::metal::memory::wrap_epoch();
        // mac (`VICTORY_HEAP_SYNC_CACHE=1`): the wraps released so far, read
        // before the entry is made from one.
        let keeping = self.keeps_made();
        let released = if keeping { made::released() } else { 0 };
        // mac (`VICTORY_TYPED_VIEW_SWEEP`): how many times records were let go so far, read before a typed
        // view is looked up: a record kept after a sweep has begun since would outlive the view it names.
        let let_go = if keeping && typed_sweep::gives_back() { made::let_go() } else { 0 };
        // `VICTORY_MIPS_ON_CARD`: a view of a mip handle is noted before its
        // entry is made, under the stripe's lock: an exchange of the handle's
        // texture that runs meanwhile finds the slot and writes it again when
        // this is done ([`remake_mip`]).
        if let Some(View::Placed(_, resource, desc)) = the_view
            && resource[0] != 1
            && crate::mips::is_handle(u64::from(desc[11]) << 32)
        {
            let handle = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            crate::metal::mipcard::slot_made(handle, self as *const MetalHeap as usize, index, key, resource, desc);
        }
        let entry = match the_view {
            Some(v) => entry(v, self.sampler, &mut meta),
            None => unwritten(self.sampler),
        };
        #[cfg(test)]
        stall_point();
        #[cfg(test)]
        {
            let mut hook = AT_ENTRY.lock().unwrap_or_else(|e| e.into_inner());
            if hook.as_ref().is_some_and(|h| h.0 == std::thread::current().id())
                && let Some((_, call)) = hook.take()
            {
                drop(hook);
                call();
            }
        }
        // mac: a timed making's parts (log only): the entry made, then its words, then its writing.
        let entry_made = timer.map(|_| std::time::Instant::now());
        let words = if self.memory.is_some() {
            super::host::address_words(the_view, crate::shader_cache::descriptor_as_data())
        } else {
            [0; 4]
        };
        let stride = if self.strides.is_some() {
            the_view.map_or(0, |v| super::host::view_stride(v) | super::host::view_kind(v))
        } else {
            0
        };
        let has_view = the_view.is_some();
        let words_made = timer.map(|_| std::time::Instant::now());
        if keeping {
            // mac (`VICTORY_HEAP_SYNC_CACHE_CHECK=1`; one load without it): against what was found kept.
            made::check(key, &entry, &words, stride);
        }
        let mut kept_now = false;
        if keeping
            && has_view
            && let Some(named) = meta.named
            && meta.wrap_id != 0
            && meta.missed_va == 0
            && meta.texture.is_none()
            && meta.depth.is_none()
            && meta.texback.is_none()
        {
            let typed = meta.typed != made::typed::NO;
            let made = made::Made {
                key,
                seq: released,
                entry,
                words,
                stride,
                wrap_id: meta.wrap_id,
                null_view: meta.null_view,
                wrap_handle: meta.wrap_handle,
                named,
                kind: meta.kind,
                typed,
            };
            kept_now = made::put_since(made, if typed { let_go } else { 0 });
        } else if keeping && has_view && meta.unkept != 0 {
            // mac (log only): why a buffer view is not kept.
            crate::metal::upload_stats::add_unkept(meta.unkept);
        }
        if keeping && meta.typed != made::typed::NO {
            // mac (log only): what the typed views are made from, with `VICTORY_HEAP_SYNC_TYPED=1` or not.
            made::typed_made(meta.typed, kept_now);
        }
        let kind = meta.kind;
        let slot = MadeSlot { entry, meta, words, stride, has_view, epoch_before };
        // mac (`VICTORY_SLOT_DIRECT=check`; one load without it): against what the record's words gave.
        if direct::mode() == direct::Mode::Check {
            direct::check(key, &slot);
        }
        // mac (`VICTORY_SLOT_NULLS=check`; one load without it): against what was kept of the record.
        if nulls::mode() == nulls::Mode::Check {
            nulls::check(key, &slot);
        }
        let written = self.write_made_in_stripe(stripe, index, key, view, slot, kinds);
        if let (Some(started), Some(entry_made), Some(words_made)) = (timer, entry_made, words_made) {
            crate::metal::upload_stats::kind_timed(started, kind);
            crate::metal::upload_stats::parts_timed(entry_made - started, words_made - entry_made, words_made.elapsed());
        }
        written
    }

    /// mac (`VICTORY_SLOT_DIRECT`, [`direct`]): slot `index` of record `key`
    /// (words `i`, `generation`) from the record's words, while holding
    /// `BUILDING.read()` and its stripe lock: written so with `=1`
    /// ([`Direct::Written`], with what [`Self::write_made_in_stripe`] gives
    /// back: the wrap to note for the slots' chunk before the lock is let
    /// go, as for a slot made the usual way); with `=check` worked out and
    /// left for the usual way to make and compare ([`Direct::Checked`]).
    /// [`Direct::No`]: the usual way makes it (the switch is off, the heap
    /// is no view heap, or the slot is given to the usual way, counted).
    /// `nulls`: what this sync does of empty references ([`nulls`]).
    #[allow(clippy::too_many_arguments)]
    fn direct(
        &self,
        stripe: &mut SlotTextures<Arc<crate::metal::texture::MetalTexture>>,
        index: u32,
        key: u64,
        i: u32,
        generation: u32,
        kinds: &mut [u64; crate::metal::upload_stats::kind::COUNT],
        nulls: nulls::Now,
    ) -> Direct {
        // mac (`VICTORY_SLOT_NULLS`): an empty reference, from what its record gave once.
        if nulls != nulls::Now::Off
            && !self.sampler
            && let Some((slot, from)) = nulls::slot(i, generation, self.memory.is_some(), self.strides.is_some())
        {
            if nulls == nulls::Now::Check {
                nulls::expect(key, slot);
                return Direct::Checked;
            }
            nulls::made(from);
            return Direct::Written(self.write_made_in_stripe(stripe, index, key, Pin::Owned(None), slot, kinds));
        }
        let mode = direct::mode();
        if mode == direct::Mode::Off || self.sampler {
            return Direct::No;
        }
        match direct::slot(i, generation, self.memory.is_some(), self.strides.is_some()) {
            Err(why) => {
                direct::given(why);
                Direct::No
            }
            Ok(slot) if mode == direct::Mode::Check => {
                direct::expect(key, slot);
                Direct::Checked
            }
            Ok(slot) => {
                direct::made(slot.meta.kind);
                Direct::Written(self.write_made_in_stripe(stripe, index, key, Pin::Owned(None), slot, kinds))
            }
        }
    }

    /// mac (`VICTORY_HEAP_SYNC_CACHE=1`, [`made`]): whether this heap's slots
    /// are written from what view records were made before: a view heap with
    /// its address and stride tables (what is kept holds their words).
    fn keeps_made(&self) -> bool {
        !self.sampler && self.memory.is_some() && self.strides.is_some() && made::on()
    }

    /// mac (`VICTORY_HEAP_SYNC_CACHE=1`): writes slot `index` from `kept`,
    /// what its view record `key` was made before ([`made::get`]), while
    /// holding `BUILDING.read()` and its stripe lock: as
    /// [`Self::write_view_in_stripe`] writes a buffer view just made, the
    /// view's memory named for the page table again.
    #[allow(clippy::type_complexity)]
    fn write_kept_in_stripe(
        &self,
        stripe: &mut SlotTextures<Arc<crate::metal::texture::MetalTexture>>,
        index: u32,
        key: u64,
        kept: &made::Made,
        kinds: &mut [u64; crate::metal::upload_stats::kind::COUNT],
    ) -> (
        Option<(
            Option<super::ViewPin>,
            Option<Arc<crate::metal::texture::MetalTexture>>,
            Option<(Arc<crate::metal::texture::MetalTexture>, bool)>,
        )>,
        Option<(u64, u32)>,
    ) {
        // The wrap is pinned for the segment being recorded, as the lookup of the slot's first making
        // pinned it for that one (`memory::translate`): what is kept asks no lookup, and without the pin
        // a segment whose slot came from here did not hold the wrap it names; released by the title
        // before the GPU was past that segment, the wrap was buried without waiting for it.
        if kept.wrap_handle != 0 && crate::metal::memory::pin(kept.wrap_handle) {
            made::pinned();
        }
        pages::name_holding(kept.named.0, kept.named.1);
        let meta = SlotMeta { wrap_id: kept.wrap_id, null_view: kept.null_view, kind: kept.kind, ..SlotMeta::default() };
        let slot = MadeSlot { entry: kept.entry, meta, words: kept.words, stride: kept.stride, has_view: true, epoch_before: 0 };
        self.write_made_in_stripe(stripe, index, key, Pin::Owned(None), slot, kinds)
    }

    /// Writes what slot `index` was made (`made`, from the view `view` of
    /// record `key`, or from what was kept of it) while holding
    /// `BUILDING.read()` and its stripe lock.
    #[allow(clippy::type_complexity)]
    fn write_made_in_stripe(
        &self,
        stripe: &mut SlotTextures<Arc<crate::metal::texture::MetalTexture>>,
        index: u32,
        key: u64,
        view: Pin,
        slot: MadeSlot,
        kinds: &mut [u64; crate::metal::upload_stats::kind::COUNT],
    ) -> (
        Option<(
            Option<super::ViewPin>,
            Option<Arc<crate::metal::texture::MetalTexture>>,
            Option<(Arc<crate::metal::texture::MetalTexture>, bool)>,
        )>,
        Option<(u64, u32)>,
    ) {
        let idx_u = index as usize;
        let bit = 1u64 << (idx_u & 63);
        let had_tex = (self.tex_bits[idx_u >> 6].load(Ordering::Relaxed) & bit) != 0;
        let mut old_tex = None;
        let mut old_depth = None;
        let MadeSlot { entry, mut meta, words, stride: stride_val, has_view, epoch_before } = slot;
        // mac (`VICTORY_TYPED_VIEW_SWEEP=hold`; one load without it): against the views kept aside.
        typed_sweep::slot_takes(entry.view);
        // A view of a mip handle that shows no texture yet, in a slot showing
        // another level set of the same texture, keeps that one until the
        // handle's exchange writes the slot again ([`remake_mip`]) instead of
        // reading zeros meanwhile ([`mip_keep_on`]).
        let keep = meta.mip_null
            && mip_keep_on()
            && keeps_level_set(
                meta.mip_null,
                meta.mip_ident,
                had_tex,
                self.slot_mip_idents.get(idx_u).map_or(0, |s| s.load(Ordering::Relaxed)),
                self.late_bits[idx_u >> 6].load(Ordering::Acquire) & bit != 0,
            )
            && match stripe.get(&index) {
                Some(old) => {
                    meta.texture = Some(old.clone());
                    true
                }
                None => false,
            };
        // (Not for nothing to add: the heap sync's threads share its cache
        // line, and wrote it for every slot they made.)
        if keep {
            MIP_KEPT.fetch_add(1, Ordering::Relaxed);
        }
        let mip_ident = if keep || !meta.mip_null { meta.mip_ident } else { 0 };
        let late = meta.mip;
        // mac: by what it was made, for the heap sync split's line (log only).
        kinds[usize::from(meta.kind)] += 1;
        let new_tex = meta.texture;
        let new_depth = meta.depth;
        let new_texback = meta.texback;
        let wrap_id = meta.wrap_id;
        let null_view = meta.null_view;
        let defer_view = view.get().is_some_and(|v| v.has_held());
        self.slot_nulls[idx_u].store(null_view, Ordering::Relaxed);
        self.slot_wraps[idx_u].store(wrap_id, Ordering::Relaxed);
        if let Some(roots) = &self.slot_tex_root {
            roots[idx_u].store(meta.tex_root, Ordering::Relaxed);
        }
        let chunk = index >> WRAP_CHUNK_SHIFT;
        let wrap_noted = (wrap_id != 0 && !self.chunk_has_wrap(chunk, wrap_id)).then_some((wrap_id, chunk));
        if new_tex.is_some() || had_tex {
            let same_tex = match (if had_tex { stripe.get(&index) } else { None }, new_tex.as_ref()) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            };
            if !same_tex {
                old_tex = match new_tex {
                    Some(t) => {
                        crate::metal::texture::add_slot(&t);
                        self.tex_bits[idx_u >> 6].fetch_or(bit, Ordering::Release);
                        stripe.insert(index, t)
                    }
                    None => {
                        self.tex_bits[idx_u >> 6].fetch_and(!bit, Ordering::Release);
                        stripe.remove(&index)
                    }
                };
                if let Some(old) = &old_tex {
                    crate::metal::texture::remove_slot(old);
                }
            }
        }
        if let Some(dt) = new_depth {
            old_depth = self.depth_slots.write().unwrap_or_else(|e| e.into_inner()).insert(index, dt);
            self.depth_bits[idx_u >> 6].fetch_or(bit, Ordering::Release);
        } else if (self.depth_bits[idx_u >> 6].load(Ordering::Relaxed) & bit) != 0 {
            old_depth = self.depth_slots.write().unwrap_or_else(|e| e.into_inner()).remove(&index);
            self.depth_bits[idx_u >> 6].fetch_and(!bit, Ordering::Release);
        }
        if let Some(tb) = new_texback {
            self.texback_slots.write().unwrap_or_else(|e| e.into_inner()).insert(index, tb);
            self.texback_bits[idx_u >> 6].fetch_or(bit, Ordering::Release);
        } else if (self.texback_bits[idx_u >> 6].load(Ordering::Relaxed) & bit) != 0 {
            self.texback_slots.write().unwrap_or_else(|e| e.into_inner()).remove(&index);
            self.texback_bits[idx_u >> 6].fetch_and(!bit, Ordering::Release);
        }
        // (A kept slot's entry is the one it holds: not written again.)
        // A view of a mip handle is written late whenever it is made: the
        // title writes its views again, in the same slots, once the reads
        // have landed, when the handle shows a texture whose uploads may be
        // queued behind work that still reads the slot. (WinMac writes it at
        // once.) The lists that read it are submitted after the next
        // [`take_late`].
        if !keep {
            self.set(index, entry, late, old_tex.as_ref());
            if let Some(s) = self.slot_mip_idents.get(idx_u) {
                s.store(mip_ident, Ordering::Relaxed);
            }
        }
        #[cfg(test)]
        stall_point();
        if let Some((_, addresses, _)) = &self.memory {
            // SAFETY: the view addresses hold 16 bytes per slot.
            unsafe { addresses.at.cast::<[u32; 4]>().add(idx_u).write(words) };
        }
        if let Some(strides) = &self.strides {
            // SAFETY: the stride table holds a dword per slot.
            unsafe { strides.at.cast::<u32>().add(idx_u).write_volatile(stride_val) };
        }
        if meta.missed_va != 0 {
            let heap_addr = self as *const MetalHeap as usize;
            let page = meta.missed_va >> 16;
            // The slot notes itself as waiting, stores its key, and only
            // then looks whether a wrap came meanwhile. In that order a wrap
            // that enters at any point is not lost: one counted before the
            // look sends the slot to be made again here; one counted after
            // it runs `wraps_arrived` after the key is stored, and its mark
            // stays. (mac: the key was stored after the look, which held
            // while `BUILDING` kept a slot's making and a wrap's entering
            // apart; with `VICTORY_MIRROR_VIEW_NOLOCK=1` a view entered
            // between the two, `wraps_arrived` marked the slot, the slot's
            // key went over the mark, and the slot stayed null: run bd_w of
            // 14 Dec 2026, characters without faces.)
            #[cfg(test)]
            missed_stop(0);
            note_missed_slot(page, heap_addr, index);
            #[cfg(test)]
            missed_stop(1);
            self.keys[idx_u].store(if has_view { key } else { 0 }, Ordering::Release);
            #[cfg(test)]
            missed_stop(2);
            let retry_now = crate::metal::memory::wrap_epoch() != epoch_before
                && crate::metal::memory::translate(meta.missed_va, 1).is_some();
            #[cfg(test)]
            stall_point();
            if retry_now {
                self.keys[idx_u].store(FORGOTTEN_KEY, Ordering::Release);
                self.forgotten.lock().unwrap_or_else(|e| e.into_inner()).push(index);
                self.forgotten_epoch.store(u64::MAX, Ordering::Release);
            }
            #[cfg(test)]
            missed_stop(3);
        } else {
            self.keys[idx_u].store(if has_view { key } else { 0 }, Ordering::Release);
        }
        let drop_item = (defer_view || old_tex.is_some() || old_depth.is_some()).then_some((
            if defer_view { view.take() } else { None },
            old_tex,
            old_depth,
        ));
        (drop_item, wrap_noted)
    }

    /// `VICTORY_SAMPLER_SECOND_BIAS=1` with `VICTORY_METAL_AB=bias2`, at a
    /// turn of the halves: every slot of this sampler heap (its title slots
    /// from `start`, `step` apart) that holds a console sampler with a
    /// second bias is made again from its record, as it is now to be; the
    /// slots made. A slot written meanwhile is left to its writer.
    pub(crate) fn remake_biased_samplers(&self, start: u64, step: u64) -> u64 {
        if !self.sampler {
            return 0;
        }
        let mut made = 0;
        for index in 0..self.count {
            let i = index as usize;
            let key = self.keys[i].load(Ordering::Acquire);
            if key == 0 || key == FORGOTTEN_KEY {
                continue;
            }
            // (The pin is dropped after the locks below, outside them.)
            let Some((view, recorded)) = super::view_and_key(start + u64::from(index) * step) else { continue };
            let View::ConsoleSampler(words) = &*view else { continue };
            if recorded != key || !crate::sampler::has_second_bias(words) {
                continue;
            }
            let _building = crate::metal::memory::BUILDING.read().unwrap_or_else(|e| e.into_inner());
            let _stripe = self.slot_locks[(i >> 8) & (SLOT_LOCKS - 1)].lock().unwrap_or_else(|e| e.into_inner());
            if self.keys[i].load(Ordering::Acquire) != key {
                continue;
            }
            let mut meta = SlotMeta::default();
            let entry = entry(&view, true, &mut meta);
            self.set(index, entry, false, None);
            made += 1;
        }
        made
    }

    /// Makes slot `index`'s entry from the title's record at `handle`.
    pub(crate) fn mirror(&self, index: u32, handle: u64) {
        if index >= self.count {
            return;
        }
        // SAFETY: the caller passes a descriptor slot in title memory.
        let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
        let key = u64::from(generation) << 32 | u64::from(i);
        let slot = &self.keys[index as usize];
        let cur = slot.load(Ordering::Acquire);
        if (tag == VIEW_TAG && key != 0 && cur == key) || ((tag != VIEW_TAG || key == 0) && cur == 0) {
            return;
        }
        let drop_item = {
            let _building = crate::metal::memory::BUILDING.read().unwrap_or_else(|e| e.into_inner());
            let mut stripe = self.slot_locks[(index as usize >> 8) & (SLOT_LOCKS - 1)].lock().unwrap_or_else(|e| e.into_inner());
            // Re-read under the stripe lock so a slower thread cannot overwrite a newer record.
            // SAFETY: the caller passes a descriptor slot in title memory.
            let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
            let key = u64::from(generation) << 32 | u64::from(i);
            let cur = slot.load(Ordering::Acquire);
            let (drop_item, noted) = if (tag == VIEW_TAG && key != 0 && cur == key) || ((tag != VIEW_TAG || key == 0) && cur == 0) {
                (None, None)
            } else if tag != VIEW_TAG || key == 0 {
                (self.clear_in_stripe(&mut stripe, index), None)
            } else {
                let view = view_at(i, generation);
                // (mac: a slot made outside a heap sync is not in its counts by kind.)
                self.write_view_in_stripe(&mut stripe, index, key, Pin::Owned(view), &mut [0; crate::metal::upload_stats::kind::COUNT])
            };
            drop(stripe);
            if let Some((wrap, chunk)) = noted {
                self.note_use_chunk(wrap, chunk);
            }
            drop_item
        };
        drop(drop_item);
    }

    /// Records that chunk `chunk` of this heap references wrap `wrap_id`, then
    /// publishes `wrap_id` in `chunk_seen[chunk]` so subsequent slots in this
    /// chunk referencing the same wrap skip `USES` completely.
    fn note_use_chunk(&self, wrap_id: u64, chunk: u32) {
        let me = self as *const MetalHeap as usize;
        {
            let mut uses = use_shard(wrap_id).lock().unwrap_or_else(|e| e.into_inner());
            uses.get_or_insert_with(UseMap::default).entry(wrap_id).or_default().insert((me, chunk));
        }
        self.chunk_mark_wrap(chunk, wrap_id);
    }

    /// Records a batch of `(wrap_id, chunk)` uses grouped by shard so each
    /// shard lock is acquired at most once per batch.
    fn note_uses_batch(&self, items: &mut [(u64, u32)]) {
        let me = self as *const MetalHeap as usize;
        if items.len() == 1 {
            let (wrap_id, chunk) = items[0];
            self.note_use_chunk(wrap_id, chunk);
            return;
        }
        items.sort_unstable_by_key(|&(wrap_id, chunk)| ((wrap_id as usize) & (USE_SHARDS - 1), wrap_id, chunk));
        let mut i = 0;
        while i < items.len() {
            let shard = (items[i].0 as usize) & (USE_SHARDS - 1);
            let mut j = i + 1;
            while j < items.len() && ((items[j].0 as usize) & (USE_SHARDS - 1)) == shard {
                j += 1;
            }
            {
                let mut uses = USES[shard].lock().unwrap_or_else(|e| e.into_inner());
                let map = uses.get_or_insert_with(UseMap::default);
                let mut prev = (0u64, u32::MAX);
                for &(wrap_id, chunk) in &items[i..j] {
                    if (wrap_id, chunk) == prev {
                        continue;
                    }
                    prev = (wrap_id, chunk);
                    map.entry(wrap_id).or_default().insert((me, chunk));
                }
            }
            let mut prev = (0u64, u32::MAX);
            for &(wrap_id, chunk) in &items[i..j] {
                if (wrap_id, chunk) == prev {
                    continue;
                }
                prev = (wrap_id, chunk);
                self.chunk_mark_wrap(chunk, wrap_id);
            }
            i = j;
        }
    }
}

/// A view heap twin of our own with no title slots, for draws and
/// dispatches that bind none (title memory through its page table only).
pub(crate) fn own() -> Option<&'static MetalHeap> {
    static OWN: std::sync::OnceLock<Option<Arc<MetalHeap>>> = std::sync::OnceLock::new();
    OWN.get_or_init(|| MetalHeap::new(false, 0)).as_deref()
}

/// Live heap twins by pinned `Arc::as_ptr` address (`Weak` so upgrading is
/// memory-safe and a moved stack value can never be registered).
static LIVE: Mutex<Option<HashMap<usize, Weak<MetalHeap>>>> = Mutex::new(None);

/// mac (`VICTORY_METAL_RT_LAZY_USAGE`, `crate::metal::texture::repoint_promoted`):
/// every title slot of every live view heap that names one of `ids`' old
/// texture ids (a promoted texture's own and its views') names the new one
/// instead; the slots rewritten. Each slot is looked at under its stripe
/// lock, which a slot's writer holds from looking its texture up until its
/// entry is written: a writer that found the old texture before the
/// promotion has written it by then, and one after it finds the new one.
/// Only the view word changes (one atomic store): a shader reading the
/// entry meanwhile reads the old id or the new one, never a torn entry.
///
/// A slot whose late entry ([`MetalHeap::set`]) names an old id would take it
/// back when the GPU writes it: the entry is changed where it waits, in the
/// staging memory too if a stream copies it from there already; and as the
/// GPU may have read that before, the slot gets one more late entry, with
/// the new id.
pub(crate) fn repoint(ids: &HashMap<u64, u64>) -> u64 {
    let heaps: Vec<Arc<MetalHeap>> = {
        let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        live.iter().flat_map(|m| m.values()).filter_map(Weak::upgrade).collect()
    };
    let mut rewritten = 0;
    for heap in heaps.iter().filter(|h| !h.sampler) {
        let count = heap.count as usize;
        let mut first = 0;
        while first < count {
            let end = (first + 256).min(count);
            let _stripe = heap.slot_locks[(first >> 8) & (SLOT_LOCKS - 1)].lock().unwrap_or_else(|e| e.into_inner());
            for idx in first..end {
                let mut again = None;
                heap.waiting(idx, |waits| {
                    let last = &mut waits.last;
                    if let Some(&new) = ids.get(&last.1.view) {
                        last.1.view = new;
                    }
                    for w in waits.waiting.iter_mut() {
                        let Some(&new) = ids.get(&w.entry.view) else { continue };
                        w.entry.view = new;
                        rewritten += 1;
                        if w.staged != 0 {
                            // SAFETY: an entry in staging memory of ours, kept (with this record of it,
                            // which goes first) until the GPU has copied it; 8-byte aligned.
                            unsafe { &*((w.staged + std::mem::offset_of!(Entry, view)) as *const AtomicU64) }.store(new, Ordering::Release);
                            // (Not for one before the slot's last: that one is to stay, also where it is written already.)
                            if w.turn == last.0 {
                                again = Some(w.entry);
                            }
                        }
                    }
                });
                if let Some(entry) = again {
                    heap.set(idx as u32, entry, true, None);
                }
                // SAFETY: inside the entries; `Entry` is three `u64`s, 8-byte aligned.
                let words = unsafe { &*(heap.entries.add(idx).cast::<[AtomicU64; 3]>()) };
                if let Some(&new) = ids.get(&words[1].load(Ordering::Acquire)) {
                    words[1].store(new, Ordering::Release);
                    rewritten += 1;
                }
            }
            first = end;
        }
    }
    rewritten
}
/// Sharded by wrap instance id: the `(twin, chunk)` 1,024-slot chunks that
/// contain slots made from that wrap (`forget_uses` scans each chunk's
/// `slot_wraps` under `BUILDING.write()`).
const USE_SHARDS: usize = 64;
type UseMap = HashMap<u64, std::collections::HashSet<(usize, u32), crate::fast_keys::Keys>, crate::fast_keys::Keys>;
static USES: [Mutex<Option<UseMap>>; USE_SHARDS] = [const { Mutex::new(None) }; USE_SHARDS];

#[inline]
fn use_shard(wrap_id: u64) -> &'static Mutex<Option<UseMap>> {
    &USES[(wrap_id as usize) & (USE_SHARDS - 1)]
}

/// Slots forgotten because the wrap they named went.
static FORGOTTEN: AtomicU64 = AtomicU64::new(0);

/// Slots made null because their wrap went, so far.
#[cfg(test)]
pub(crate) fn forgotten() -> u64 {
    FORGOTTEN.load(Ordering::Relaxed)
}

/// Wrap instance `wrap_id` is gone: every slot still made from it is null
/// until made again (a typed view's texture buffer and the wrap's GPU
/// addresses are gone).
fn forget_uses(wrap_id: u64) {
    let Some(list) = use_shard(wrap_id).lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|u| u.remove(&wrap_id)) else {
        return;
    };
    let heaps: HashMap<usize, Arc<MetalHeap>> = {
        let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        live.iter().flatten().filter_map(|(&addr, w)| Some((addr, w.upgrade()?))).collect()
    };
    let default_stand = stand_in(0).unwrap_or(0);
    for (heap, chunk) in list {
        let Some(h) = heaps.get(&heap) else {
            continue;
        };
        let first = (chunk as usize) << WRAP_CHUNK_SHIFT;
        let last = ((chunk as usize + 1) << WRAP_CHUNK_SHIFT).min(h.count as usize);
        let mut added = Vec::new();
        for slot in first..last {
            if h.slot_wraps[slot].load(Ordering::Relaxed) == wrap_id {
                h.slot_wraps[slot].store(0, Ordering::Relaxed);
                h.keys[slot].store(FORGOTTEN_KEY, Ordering::Release);
                let null_view = h.slot_nulls[slot].load(Ordering::Relaxed);
                let view = if null_view != 0 { null_view } else { default_stand };
                // (Under `BUILDING.write()`: no slot's making runs beside it.)
                h.set(slot as u32, Entry { gpu: pages::null_gpu(false), view, metadata: 0 }, false, None);
                added.push(slot as u32);
            }
        }
        if !added.is_empty() {
            FORGOTTEN.fetch_add(added.len() as u64, Ordering::Relaxed);
            h.forgotten.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&added);
            // (After the list, as wherever it grows: the next sync looks at it whether or not a wrap entered since.)
            h.forgotten_epoch.store(u64::MAX, Ordering::Release);
        }
    }
}

/// Slots whose buffer lookup missed a wrap, keyed by 64 KiB page (`va >> 16`),
/// so only newly arriving wraps covering that exact page re-queue those slots.
static MISSED_WAITS: Mutex<Option<HashMap<u64, Vec<(usize, u32)>>>> = Mutex::new(None);
static MISSED_WAITS_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn note_missed_slot(page: u64, heap: usize, slot: u32) {
    let mut map = MISSED_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    let list = map.get_or_insert_with(HashMap::new).entry(page).or_default();
    if !list.contains(&(heap, slot)) {
        list.push((heap, slot));
        MISSED_WAITS_COUNT.fetch_add(1, Ordering::Release);
    }
}

/// Wakes any descriptor slots waiting on pages inside `[at .. at + len)`.
pub(crate) fn wraps_arrived(at: u64, len: u64) {
    if len == 0 || MISSED_WAITS_COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let first_page = at >> 16;
    let last_page = at.saturating_add(len - 1) >> 16;
    let woken: Vec<(usize, u32)> = {
        let mut guard = MISSED_WAITS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(map) = guard.as_mut() else { return };
        let pages: Vec<u64> = if (last_page - first_page) < map.len() as u64 {
            (first_page..=last_page).filter(|p| map.contains_key(p)).collect()
        } else {
            map.keys().copied().filter(|&p| p >= first_page && p <= last_page).collect()
        };
        if pages.is_empty() {
            return;
        }
        let mut out = Vec::new();
        for p in pages {
            if let Some(list) = map.remove(&p) {
                MISSED_WAITS_COUNT.fetch_sub(list.len(), Ordering::Release);
                out.extend(list);
            }
        }
        out
    };
    if woken.is_empty() {
        return;
    }
    #[cfg(test)]
    stall_point();
    let heaps: HashMap<usize, Arc<MetalHeap>> = {
        let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        live.iter().flatten().filter_map(|(&addr, w)| Some((addr, w.upgrade()?))).collect()
    };
    let mut by_heap: HashMap<usize, Vec<u32>> = HashMap::new();
    for (heap, slot) in woken {
        by_heap.entry(heap).or_default().push(slot);
    }
    for (heap, slots) in by_heap {
        let Some(h) = heaps.get(&heap) else { continue };
        for &slot in &slots {
            if (slot as usize) < h.keys.len() {
                h.keys[slot as usize].store(FORGOTTEN_KEY, Ordering::Release);
            }
        }
        h.forgotten.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&slots);
        h.forgotten_epoch.store(u64::MAX, Ordering::Release);
    }
}

fn forget_missed_heap(heap: usize) {
    if MISSED_WAITS_COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut guard = MISSED_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = guard.as_mut() else { return };
    let mut removed = 0usize;
    map.retain(|_, list| {
        let before = list.len();
        list.retain(|&(h, _)| h != heap);
        removed += before - list.len();
        !list.is_empty()
    });
    if removed > 0 {
        MISSED_WAITS_COUNT.fetch_sub(removed, Ordering::Release);
    }
}

/// `VICTORY_MIPS_ON_CARD`: slot `index` of the heap at `heap`, made from
/// record `key` as the view `(resource, desc)` of a mip handle, is written
/// again for the texture the handle shows now, late ([`MetalHeap::remake`]).
/// False: the heap is gone or the slot was written since, and the handle
/// forgets it.
pub(crate) fn remake_mip(heap: usize, index: u32, key: u64, resource: &[u32; 14], desc: &[u32; 16]) -> bool {
    let live = LIVE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|l| l.get(&heap)?.upgrade());
    live.is_some_and(|h| h.remake(index, key, &View::Placed(false, *resource, *desc)))
}

/// An entry for the GPU to write ([`MetalHeap::set`]): its slot, its turn
/// (what it is, is in [`LATE_SLOTS`]) and the texture the slot viewed.
struct Late {
    heap: usize,
    index: u32,
    turn: u64,
    _old: Option<Arc<crate::metal::texture::MetalTexture>>,
}

/// An entry a slot waits for.
#[derive(Clone, Copy, Debug)]
struct Waiting {
    turn: u64,
    entry: Entry,
    /// Where a stream copies it from (0: in none yet, or a later entry of the
    /// slot is copied in its place).
    staged: usize,
}

/// What a slot waits for.
#[derive(Default, Debug)]
struct SlotWaits {
    /// The entries the GPU has yet to write, oldest first.
    waiting: Vec<Waiting>,
    /// The last one made (its turn), also once it is no longer among those:
    /// submissions are not settled in their order, and one may fail.
    last: (u64, Entry),
}

/// The late entries no stream has yet, in their order.
static LATE: Mutex<Vec<Late>> = Mutex::new(Vec::new());
/// Per (heap, slot) with an entry the GPU has yet to write. Taken after a
/// slot's stripe and before [`LATE`].
static LATE_SLOTS: Mutex<Option<HashMap<(usize, u32), SlotWaits>>> = Mutex::new(None);
static LATE_TURN: AtomicU64 = AtomicU64::new(0);
/// Late entries whose stream is not queued for submission yet
/// ([`late_queued`]).
static LATE_PENDING: AtomicU64 = AtomicU64::new(0);
/// Entries made late so far, and those found not written once their
/// submission was over, which the CPU wrote then (none, unless a stream
/// stopped).
static LATE_WRITES: AtomicU64 = AtomicU64::new(0);
static LATE_MISSED: AtomicU64 = AtomicU64::new(0);

/// (entries made late, those the GPU did not write) so far.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn late_writes() -> (u64, u64) {
    (LATE_WRITES.load(Ordering::Relaxed), LATE_MISSED.load(Ordering::Relaxed))
}

/// Whether a submission must take the late entries before its lists, or wait
/// for another thread's that has taken them and not queued them yet
/// (`crate::metal::queue`): its lists may read the slots.
pub(crate) fn late_pending() -> bool {
    LATE_PENDING.load(Ordering::Acquire) != 0
}

/// Late entries whose stream is recorded: the `.0` of them are over, as far
/// as [`late_pending`] goes, once the stream is queued ([`late_queued`]).
#[must_use]
pub(crate) struct Taken(u64);

/// The stream that holds what [`take_late`] recorded is queued.
pub(crate) fn late_queued(taken: Taken) {
    LATE_PENDING.fetch_sub(taken.0, Ordering::Release);
}

/// Entries a submission writes: their slots take entries at once again
/// when it is dropped, once the GPU ran it.
pub(crate) struct Published(Vec<(Arc<MetalHeap>, Late)>);

impl Drop for Published {
    fn drop(&mut self) {
        let mut slots = LATE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        for (h, late) in &self.0 {
            written(&mut slots, late, Some(h));
        }
        // (The heaps and textures go after the lock: a heap's end takes it.)
        drop(slots);
    }
}

/// A late entry was written (or its heap went: no `h`). Once a slot waits for
/// none its entry is the last one made, or the CPU makes it so: that one's
/// stream stopped. (The last made, not the last to be settled: several
/// threads pay submissions, and a later one may be paid first.)
fn written(slots: &mut Option<HashMap<(usize, u32), SlotWaits>>, late: &Late, h: Option<&MetalHeap>) {
    let Some(map) = slots.as_mut() else { return };
    let key = (late.heap, late.index);
    let Some(waits) = map.get_mut(&key) else { return };
    waits.waiting.retain(|w| w.turn != late.turn);
    if !waits.waiting.is_empty() {
        return;
    }
    let (_, last) = waits.last;
    map.remove(&key);
    if let Some(h) = h {
        let i = late.index as usize;
        // SAFETY: inside a live heap's entries.
        unsafe {
            if h.entries.add(i).read_volatile() != last {
                h.late_missed.fetch_add(1, Ordering::Relaxed);
                LATE_MISSED.fetch_add(1, Ordering::Relaxed);
                write_entry(h.entries.add(i), last);
            }
        }
        h.late_bits[i >> 6].fetch_and(!(1u64 << (i & 63)), Ordering::Release);
    }
}

/// Heap `heap` went: its entries are not written, nor into a heap made at
/// its address.
fn forget_late(heap: usize) {
    if !late_pending() {
        return;
    }
    let mut slots = LATE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    let gone: Vec<Late> = LATE.lock().unwrap_or_else(|e| e.into_inner()).extract_if(.., |e| e.heap == heap).collect();
    for late in &gone {
        written(&mut slots, late, None);
    }
    drop(slots);
    LATE_PENDING.fetch_sub(gone.len() as u64, Ordering::Release);
}

/// Records into `stream`, after the uploads it holds, the GPU's writes of
/// the late entries: each slot's last. The staging memory to keep until the
/// GPU ran it, and what to hand to [`late_queued`] once the stream is
/// queued. One at a time, from here until then (`crate::metal::queue`): two
/// streams' entries for a slot are written in the order they were made.
///
/// From the WinMac port (GPL-3.0).
pub(crate) fn take_late(stream: &mut crate::metal::Stream) -> (Option<crate::metal::texture::Staging>, Taken) {
    let (late, heaps) = {
        let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        let late = std::mem::take(&mut *LATE.lock().unwrap_or_else(|e| e.into_inner()));
        let heaps: HashMap<usize, Arc<MetalHeap>> =
            late.iter().filter_map(|l| Some((l.heap, live.as_ref()?.get(&l.heap)?.upgrade()?))).collect();
        (late, heaps)
    };
    let taken = Taken(late.len() as u64);
    if late.is_empty() {
        return (None, taken);
    }
    // Each slot's last, in slot order.
    let last: std::collections::BTreeMap<(usize, u32), u64> =
        late.iter().filter(|l| heaps.contains_key(&l.heap)).map(|l| ((l.heap, l.index), l.turn)).collect();
    let size = size_of::<Entry>();
    let staged = (!last.is_empty()).then(|| crate::metal::texture::stage(last.len() * size)).flatten();
    let mut runs: Vec<(usize, u32, usize, u32)> = Vec::new();
    let mut slots = LATE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, at, _)) = &staged {
        for (k, (&(heap, index), &turn)) in last.iter().enumerate() {
            let waiting = slots.as_mut().and_then(|m| m.get_mut(&(heap, index))).and_then(|w| w.waiting.iter_mut().find(|w| w.turn == turn));
            let Some(w) = waiting else { unreachable!("a late entry without its slot's record") };
            // SAFETY: inside the staging memory, page-aligned.
            let to = unsafe { at.cast::<Entry>().add(k) };
            // SAFETY: as above; the GPU reads it once the stream runs.
            unsafe { to.write(w.entry) };
            w.staged = to as usize;
            match runs.last_mut() {
                Some((h, first, _, n)) if *h == heap && *first + *n == index => *n += 1,
                _ => runs.push((heap, index, k, 1)),
            }
        }
    }
    let mut kept = Vec::with_capacity(late.len());
    for l in late {
        match heaps.get(&l.heap) {
            Some(h) => kept.push((h.clone(), l)),
            None => written(&mut slots, &l, None),
        }
    }
    drop(slots);
    // Without staging memory the CPU writes them, as this goes ([`written`]).
    let published = Published(kept);
    let Some((buffer, _, mut staging)) = staged else { return (None, taken) };
    for (heap, first, k, n) in runs {
        let to = u64::from(first) * size as u64;
        stream.copy((buffer, (k * size) as u64), (heaps[&heap].handle, to), u64::from(n) * size as u64);
    }
    staging.keep(published);
    (Some(staging), taken)
}

impl Drop for MetalHeap {
    fn drop(&mut self) {
        let self_addr = self as *const MetalHeap as usize;
        forget_missed_heap(self_addr);
        forget_late(self_addr);
        for stripe in self.slot_locks.iter() {
            let textures = stripe.lock().unwrap_or_else(|e| e.into_inner()).take_all();
            for t in textures {
                crate::metal::texture::remove_slot(&t);
            }
        }
        if let Some(live) = LIVE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            live.remove(&self_addr);
        }
        // The page table writes pairs into the entries: no longer.
        if let Some((table, _, _)) = &self.memory {
            pages::forget(table);
        }
        // Lists recorded or running may still read it: released and freed
        // frames on (`metal::memory::bury`).
        crate::metal::memory::bury(self.handle);
        crate::metal::memory::bury_memory(self.entries.cast());
        let _ = self.bytes;
    }
}

/// A buffer view's range from its description words: (offset, size) in
/// bytes, given the buffer's size. SRV and UAV descriptions differ in where
/// the buffer fields are.
pub(crate) fn buffer_range(desc: &[u32; 10], unordered: bool, len: u64) -> (u64, u64) {
    let (format, dimension) = (desc[0], desc[1]);
    const BUFFER: u32 = 1;
    const RAW: u32 = 1;
    if dimension != BUFFER {
        return (0, len);
    }
    // SRV: union at word 4; UAV: at word 2 (no component mapping).
    let at = if unordered { 2 } else { 4 };
    let first = u64::from(desc[at]) | u64::from(desc[at + 1]) << 32;
    let (elements, stride) = (u64::from(desc[at + 2]), u64::from(desc[at + 3]));
    // The flags are word 8 in both.
    let flags = desc[8];
    let size = if flags & RAW != 0 {
        4
    } else if stride != 0 {
        stride
    } else {
        crate::resource::element(format).map_or(4, |(bytes, _)| bytes)
    };
    let offset = (first * size).min(len);
    (offset, (elements * size).min(len - offset))
}

fn entry(view: &View, sampler: bool, meta: &mut SlotMeta) -> Entry {
    // mac: what the slot is made, for the heap sync's counts (log only): a
    // null view, and a view nothing is made for, stay `kind::EMPTY`.
    use crate::metal::upload_stats::kind;
    match view {
        View::Constant(address, size) => {
            pages::name_holding(*address, u64::from(*size));
            let e = buffer(*address, u64::from(*size), meta);
            meta.kind = kind::CONSTANTS;
            e
        }
        View::Shader(resource, desc) | View::Unordered(resource, _, desc) => {
            let unordered = matches!(view, View::Unordered(..));
            match crate::resource::buffer_bytes(*resource as This) {
                Some((at, len)) => {
                    let e = buffer_view(at as u64, len, desc.as_ref(), unordered, meta);
                    meta.kind = kind::BUFFER;
                    e
                }
                None => match texture_entry(*resource as This, desc.as_ref(), unordered, meta) {
                    Some(e) => {
                        meta.kind = kind::TEXTURE;
                        e
                    }
                    None => {
                        meta.depth = None;
                        meta.texback = None;
                        meta.tex_root = 0;
                        null_view(desc.as_ref(), unordered)
                    }
                },
            }
        }
        // Views of memory the title placed itself, as the D3D12 path makes
        // them: a texture's as a view of the title texture made at that
        // memory, a buffer's as a view of the memory's range.
        View::Placed(unordered, resource, desc) => {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            if resource[0] == 1 {
                let len = u64::from(resource[4]) | u64::from(resource[5]) << 32;
                let words: Option<[u32; 10]> = desc[..10].try_into().ok();
                let e = buffer_view(address, len, words.as_ref(), *unordered, meta);
                meta.kind = kind::BUFFER;
                e
            } else if address == 0 {
                null_view(desc[..10].try_into().ok(), *unordered)
            } else if crate::mips::is_handle(address) {
                // `VICTORY_MIPS_ON_CARD`: a view of a mip handle is a view of
                // the texture the handle shows now (`crate::metal::mipcard`),
                // the view's levels the title's (`MetalTexture::view` takes the
                // texture's first level off); null while it shows none, and
                // written again when its texture changes ([`remake_mip`]).
                let words: Option<&[u32; 10]> = desc[..10].try_into().ok();
                let (shown, ident, stood) = crate::metal::mipcard::shown_and_ident(address, mip_keep_on());
                meta.mip = true;
                meta.mip_ident = ident;
                MIP_STOOD_IN.fetch_add(u64::from(stood), Ordering::Relaxed);
                let made = shown.and_then(|t| texture_entry_of(t, std::ptr::null(), words, *unordered, meta));
                match made {
                    Some(e) => {
                        meta.kind = kind::TEXTURE;
                        e
                    }
                    None => {
                        MIP_NULLS.fetch_add(1, Ordering::Relaxed);
                        meta.mip_null = true;
                        crate::metal::mipcard::note_null(address);
                        meta.texture = None;
                        meta.depth = None;
                        null_view(words, *unordered)
                    }
                }
            } else {
                match super::host::placed_texture(view) {
                    Some(v) => entry(&v, sampler, meta),
                    None => {
                        note_placed_miss(resource, desc);
                        null_view(desc[..10].try_into().ok(), *unordered)
                    }
                }
            }
        }
        View::Sampler(words) if sampler => {
            meta.kind = kind::SAMPLER;
            if crate::sampler::takes_an_extreme(words[0]) {
                crate::sampler::note_extreme(words[0], words);
            }
            sampler_entry(*words)
        }
        View::ConsoleSampler(words) if sampler => {
            meta.kind = kind::SAMPLER;
            // mac (`VICTORY_SAMPLER_SECOND_BIAS=1`): with its second bias, in the halves that have it.
            let d = crate::sampler::console_with(words, true, crate::sampler::second_bias_now());
            if crate::sampler::takes_an_extreme(d.Filter.0 as u32) {
                crate::sampler::note_extreme(d.Filter.0 as u32, words);
            }
            let b = d.BorderColor;
            let second = crate::sampler::has_second_bias(words);
            let made = sampler_entry([
                d.Filter.0 as u32,
                d.AddressU.0 as u32,
                d.AddressV.0 as u32,
                d.AddressW.0 as u32,
                d.MipLODBias.to_bits(),
                d.MaxAnisotropy,
                d.ComparisonFunc.0 as u32,
                b[0].to_bits(),
                b[1].to_bits(),
                b[2].to_bits(),
                b[3].to_bits(),
                d.MinLOD.to_bits(),
                d.MaxLOD.to_bits(),
            ]);
            second_bias::written(made.gpu, second);
            made
        }
        _ => unwritten(sampler),
    }
}

/// The entry of a slot the title has not written (or holds no view of
/// ours): for views, a 2D null texture over zeros (its type unknown; a
/// mismatch reads nothing, id 0 faults); for samplers, a linear, clamped
/// sampler.
fn unwritten(sampler: bool) -> Entry {
    static ENTRIES: std::sync::OnceLock<[Entry; 2]> = std::sync::OnceLock::new();
    let e = ENTRIES.get_or_init(|| {
        // (mac: what kind of view a shader takes it for is not known, so
        // with `pages::null_guard` it is the zeros, which a write through it
        // as an unordered buffer view would change for every reader.)
        let view = Entry { gpu: pages::null_gpu(false), view: null_texture(2, 0, false).unwrap_or(0), metadata: 0 };
        // D3D12_SAMPLER_DESC: linear, clamp, no bias, anisotropy 1, never,
        // border 0, LOD 0 to max.
        let sampler = sampler_entry([0x15, 3, 3, 3, 0, 1, 1, 0, 0, 0, 0, 0, f32::MAX.to_bits()]);
        [view, sampler]
    });
    e[usize::from(sampler)]
}

/// The entry of a view Metal has nothing for (D3D12's null views, made
/// with no resource, and views of textures not made): reads give 0 and
/// writes are dropped, as through D3D12's null view of that dimension, the
/// D3D12 path's `null_like`. A typed access must still find a texture of
/// the view's type and kind: through id 0 it faults or hangs the GPU.
fn null_view(desc: Option<&[u32; 10]>, unordered: bool) -> Entry {
    let (dxgi, dimension) = desc.map_or((0, 4), |d| (d[0], d[1]));
    // A buffer: no range, and a texture buffer for typed accesses.
    if dimension == 1 {
        return Entry { gpu: pages::null_gpu(unordered), view: stand_in(dxgi).unwrap_or(0), metadata: 0 };
    }
    // Metal texture types by D3D12 view dimension, as `texture_entry`, but
    // 1D as 2D: the title fills empty slots with null 1D views its shaders
    // read as 2D textures; D3D12's null views (and the console's) have no
    // type, Metal's textures do (shader validation: "Invalid texture type
    // MTLTextureType1D bound to shader, expected MTLTextureType2D").
    let kind = match dimension {
        2 => 2,
        3 => 3,
        5 => 3,
        6 => 4,
        7 => 8,
        8 => 7,
        9 => 5,
        10 => 6,
        _ => 2,
    };
    Entry { gpu: pages::null_gpu(unordered), view: null_texture(kind, dxgi, unordered).unwrap_or(0), metadata: 0 }
}

/// A 1×1 texture of Metal type `kind` over zeros of ours, of DXGI format
/// `dxgi`'s kind (float, unsigned or signed): what null views of that type
/// name. Made once per type and kind; shaders may write the ones not
/// multisampled.
fn null_texture(kind: u64, dxgi: u32, _unordered: bool) -> Option<u64> {
    use crate::metal::format::mtl;
    static FAST_NULLS: [[AtomicU64; 3]; 9] = [const { [const { AtomicU64::new(0) }; 3] }; 9];
    static MADE_NULLS: Mutex<Option<HashMap<(u64, u64), u64>>> = Mutex::new(None);
    let (fk, format) = match super::host::integer_format(crate::resource::pc_format(dxgi)) {
        Some(false) => (1usize, mtl::RGBA32_UINT),
        Some(true) => (2usize, mtl::RGBA32_SINT),
        None => (0usize, mtl::RGBA32_FLOAT),
    };
    if let Some(cell) = FAST_NULLS.get(kind as usize).and_then(|row| row.get(fk)) {
        let id = cell.load(Ordering::Acquire);
        if id != 0 {
            return Some(id);
        }
    }
    let mut made = MADE_NULLS.lock().unwrap_or_else(|e| e.into_inner());
    let made = made.get_or_insert_with(HashMap::new);
    if let Some(&id) = made.get(&(kind, format)) {
        if let Some(cell) = FAST_NULLS.get(kind as usize).and_then(|row| row.get(fk)) {
            cell.store(id, Ordering::Release);
        }
        return Some(id);
    }
    let multisampled = kind == 4 || kind == 8;
    let t = crate::metal::metal()?.texture(crate::metal::TextureArgs {
        kind,
        format,
        width: 1,
        height: 1,
        depth: 1,
        layers: 1,
        levels: 1,
        samples: if multisampled { 4 } else { 1 },
        // Shader read and write (not multisampled), pixel-format views.
        usage: 1 | 0x10 | if multisampled { 0 } else { 2 },
        // Shared: fresh pages of zeros.
        storage: 0,
        ..Default::default()
    })?;
    crate::metal::ledger::texture_kind(t.handle, crate::metal::ledger::TexKind::Null);
    made.insert((kind, format), t.resource_id);
    if let Some(cell) = FAST_NULLS.get(kind as usize).and_then(|row| row.get(fk)) {
        cell.store(t.resource_id, Ordering::Release);
    }
    Some(t.resource_id)
}

/// Views of memory the title placed itself with no title texture there
/// (`host::placed_texture`): counted, the first few logged.
static PLACED_MISSES: AtomicU64 = AtomicU64::new(0);

/// Slots made null because the mip handle they view showed no texture yet
/// (they read zeros, black, until the handle's first change completes and
/// [`remake_mip`] writes them again); of them, those that kept the other
/// level set of the same texture they showed instead; and views that took the
/// texture another handle of the same texture shows (both
/// `VICTORY_METAL_MIP_KEEP`).
static MIP_NULLS: AtomicU64 = AtomicU64::new(0);
static MIP_KEPT: AtomicU64 = AtomicU64::new(0);
static MIP_STOOD_IN: AtomicU64 = AtomicU64::new(0);

/// `VICTORY_METAL_MIP_KEEP` (on; `0` off): a slot made at a mip handle with no
/// texture yet shows another level set of the same texture, the one another
/// handle shows or the one the slot showed.
fn mip_keep_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_METAL_MIP_KEEP").map_or(true, |v| v.trim() != "0"))
}

/// Whether a slot keeps the texture it shows for a view of a mip handle
/// ([`mip_keep_on`]): the view's handle shows none yet (`null`), its texture
/// is known (`ident`, 0: not), the slot shows a texture, the texture of the
/// same `ident` (`slot_ident`), and has no late entry still to write (whose
/// order a kept entry would break).
fn keeps_level_set(null: bool, ident: u64, had_tex: bool, slot_ident: u64, late: bool) -> bool {
    null && ident != 0 && had_tex && slot_ident == ident && !late
}

/// `VICTORY_MIPS_ON_CARD`: for the handles' line, since the last call: slots
/// made null at a handle showing nothing, those that kept another level set,
/// and views another handle's texture stood in for.
pub(crate) fn take_mip_slots() -> [u64; 3] {
    [&MIP_NULLS, &MIP_KEPT, &MIP_STOOD_IN].map(|n| n.swap(0, Ordering::Relaxed))
}

fn note_placed_miss(resource: &[u32; 14], desc: &[u32; 16]) {
    if PLACED_MISSES.fetch_add(1, Ordering::Relaxed) < 6 {
        tracing::warn!(?resource, ?desc, "metal: a placed texture view with no title texture at its memory");
    }
}

/// D3D12 `Shader4ComponentMapping` plus format channel-order differences as
/// Metal's packed `ViewArgs.swizzle` (0 for identity; bit 32 marks a non-identity
/// swizzle so an all-zero channel map is not mistaken for identity).
fn srv_swizzle(format: u64, mapping: u32) -> u64 {
    use crate::metal::format::mtl;
    // MTLTextureSwizzle: Zero=0, One=1, Red=2, Green=3, Blue=4, Alpha=5.
    let base: [u8; 4] = match format {
        // D3D12 X32_TYPELESS_G8X24_UINT / X24_TYPELESS_G8_UINT places stencil in G;
        // Metal X32_Stencil8 places stencil in R.
        mtl::X32_STENCIL8 => [0, 2, 0, 1],
        // D3D12 B4G4R4A4_UNORM [B,G,R,A] vs Metal ABGR4Unorm [A,B,G,R].
        mtl::ABGR4_UNORM => [3, 4, 5, 2],
        _ => [2, 3, 4, 5],
    };
    let m = if mapping == 0 { 0x1688 } else { mapping };
    let mut ch = [0u8; 4];
    for (c, out) in ch.iter_mut().enumerate() {
        *out = match (m >> (3 * c)) & 7 {
            s @ 0..=3 => base[s as usize],
            4 => 0,
            5 => 1,
            _ => base[c],
        };
    }
    if ch == [2, 3, 4, 5] {
        0
    } else {
        u64::from(ch[0])
            | (u64::from(ch[1]) << 8)
            | (u64::from(ch[2]) << 16)
            | (u64::from(ch[3]) << 24)
            | (1u64 << 32)
    }
}

/// A texture entry for a shader-resource (or unordered-access) view of title
/// texture `resource` with D3D12 view description `desc` (none: all of it
/// in its own format): its Metal view's id. The texture is listed for the
/// uploads before submissions (`crate::metal::texture::refresh_viewed`).
fn texture_entry(resource: This, desc: Option<&[u32; 10]>, unordered: bool, meta: &mut SlotMeta) -> Option<Entry> {
    // In the view's format where Metal views the texture's so, else the
    // memory's texture in that format.
    let t = match desc.map(|d| d[0]) {
        Some(dxgi) if dxgi != 0 => crate::metal::texture::texture_as(resource, dxgi)?,
        _ => crate::metal::texture::texture(resource)?,
    };
    meta.tex_root = resource as u64;
    texture_entry_of(t, resource, desc, unordered, meta)
}

/// Tests: the heap entry of `resource`'s view of `desc`, as a slot gets it.
#[cfg(test)]
pub(crate) fn texture_entry_for_test(resource: This, desc: &[u32; 10], unordered: bool) -> Option<[u64; 3]> {
    texture_entry(resource, Some(desc), unordered, &mut SlotMeta::default()).map(|e| [e.gpu, e.view, e.metadata])
}

/// [`texture_entry`] of the texture `t` found for `resource` (null: a mip
/// handle's texture, which has no resource object).
fn texture_entry_of(
    mut t: Arc<crate::metal::texture::MetalTexture>,
    resource: This,
    desc: Option<&[u32; 10]>,
    unordered: bool,
    meta: &mut SlotMeta,
) -> Option<Entry> {
    use crate::metal::format;
    // mac: an unordered view of a render target made without shader write
    // promotes it first (`VICTORY_METAL_RT_LAZY_USAGE`); the entry names the
    // promoted texture.
    if unordered {
        crate::metal::texture::note_unordered(&t);
        if let Some(n) = t.promoted() {
            t = n;
        }
    }
    if !t.target {
        meta.texture = Some(t.clone());
    }
    if format::has_depth(t.format) || format::has_stencil(t.format) {
        meta.depth = Some((t.clone(), unordered));
    }
    let all = |n: u32, of: u32| if n == u32::MAX || n == 0 { of } else { n };
    if unordered {
        if !resource.is_null() && crate::texback::wanted(resource) {
            meta.texback = Some(resource as usize);
        }
        // Depth/stencil textures written via compute UAV route to their writable
        // colour twin (matching `crate::twin` on D3D12, e.g. 16-bit material depth
        // and shadow-map copies).
        if format::has_depth(t.format) || format::has_stencil(t.format) {
            let twin = t.depth_twin()?;
            let (dxgi, dimension, level, slice, slices, plane) = match desc {
                Some(d) => {
                    let w = &d[2..];
                    let plane = match d[1] {
                        4 => w[1] as usize,
                        5 => w[3] as usize,
                        _ => 0,
                    };
                    let (lvl, sl, sls) = match d[1] {
                        3 | 5 => (w[0], w[1], all(w[2], t.depth_or_layers.saturating_sub(w[1]))),
                        _ => (w[0], 0, 1),
                    };
                    (d[0], d[1], lvl, sl, sls, plane)
                }
                None => (0, 4, 0, 0, 1, 0),
            };
            let pt = twin.planes.get(plane)?;
            let kind = match dimension {
                2 => 2,
                3 => 3,
                4 => 2,
                5 => 3,
                _ => pt.kind,
            };
            let level = level.min(pt.mips.saturating_sub(1));
            let max_slices = pt.depth_or_layers.max(1);
            let slice = slice.min(max_slices.saturating_sub(1));
            let slices = if matches!(kind, 0 | 2) { 1 } else { slices.min(max_slices.saturating_sub(slice)).max(1) };
            let pc = if dxgi == 0 { 0 } else { crate::resource::pc_format(dxgi) };
            let is_int = super::host::integer_format(pc).is_some() || matches!(pc, 22 | 47);
            let view_format = if plane == 1 {
                format::mtl::R8_UINT
            } else if twin.is_u16 {
                if pc == 0 || is_int { format::mtl::R16_UINT } else { format::mtl::R16_UNORM }
            } else if pc == 0 || is_int {
                format::mtl::R32_UINT
            } else {
                format::mtl::R32_FLOAT
            };
            let view = pt.view((view_format, kind, level, 1, slice, slices, 0))?;
            return Some(Entry { gpu: 0, view: view.resource_id, metadata: 0 });
        }
    }
    // Single-sample RGB9E5_FLOAT textures are backed by R32_UINT so aliased
    // UAVs can write them without remaking; default/format-0 SRVs view as RGB9E5.
    let rgb9e5_default = |res: This| -> bool {
        !unordered
            && t.format == format::mtl::R32_UINT
            && !res.is_null()
            && crate::resource::texture_memory(res).is_some_and(|(_, rd)| crate::resource::pc_format(rd.format) == 67)
    };
    let Some(d) = desc else {
        crate::metal::texture::note_viewed_mip(&t, 0);
        let format = if rgb9e5_default(resource) { format::mtl::RGB9E5_FLOAT } else { t.format };
        let swizzle = if unordered { 0 } else { srv_swizzle(format, 0x1688) };
        if format != t.format || swizzle != 0 {
            let slices = if t.kind == 7 { 1 } else { t.depth_or_layers.max(1) };
            let view = t.view((format, t.kind, 0, t.mips, 0, slices, swizzle))?;
            return Some(Entry { gpu: 0, view: view.resource_id, metadata: 0 });
        }
        return Some(Entry { gpu: 0, view: t.resource_id, metadata: 0 });
    };
    let (dxgi, dimension) = (d[0], d[1]);
    // Metal texture types by D3D12 view dimension (SRV and UAV numbering
    // agree for these): 1D/1D array are backed by 2D/2D array of height 1
    // because Apple's Metal Shader Converter lowers DXIL Texture1D/1DArray
    // accesses to texture2d / texture2d_array; 2D, 2D array, 2D MS, 2D MS
    // array, 3D, cube, cube array.
    let raw_kind = match dimension {
        2 => 2,
        3 => 3,
        4 => 2,
        5 => 3,
        6 => 4,
        7 => 8,
        8 => 7,
        9 => 5,
        10 => 6,
        _ => t.kind,
    };
    let kind = if t.kind == 7 { 7 } else { raw_kind };
    // The view's mips and slices: SRVs (most detailed mip, mip count, then
    // first slice and count for arrays) from word 4; UAVs (one mip, then
    // first slice and count) from word 2.
    let (level, levels, slice, slices) = if unordered {
        let w = &d[2..];
        match dimension {
            3 | 5 => (w[0], 1, w[1], all(w[2], t.depth_or_layers.saturating_sub(w[1]))),
            _ => (w[0], 1, 0, 1),
        }
    } else {
        let w = &d[4..];
        let levels = |first: u32, n: u32| all(n, t.mips.saturating_sub(first)).min(t.mips.saturating_sub(first)).max(1);
        match dimension {
            3 | 5 => (w[0], levels(w[0], w[1]), w[2], all(w[3], t.depth_or_layers.saturating_sub(w[2]))),
            7 => (0, 1, w[0], all(w[1], t.depth_or_layers.saturating_sub(w[0]))),
            6 => (0, 1, 0, 1),
            10 => (w[0], levels(w[0], w[1]), w[2], all(w[3].saturating_mul(6), t.depth_or_layers.saturating_sub(w[2]))),
            9 => (w[0], levels(w[0], w[1]), 0, 6.min(t.depth_or_layers)),
            _ => (w[0], levels(w[0], w[1]), 0, 1),
        }
    };
    // Clamp level/levels and slice/slices to the texture's actual extents:
    // console/D3D12 descriptors frequently pass 15 / 4095 for "all remaining".
    let level = level.min(t.mips.saturating_sub(1));
    let levels = levels.min(t.mips.saturating_sub(level)).max(1);
    crate::metal::texture::note_viewed_mip(&t, level);
    let max_slices = if t.kind == 7 { 1 } else { t.depth_or_layers.max(1) };
    let slice = if t.kind == 7 { 0 } else { slice.min(max_slices.saturating_sub(1)) };
    let avail = max_slices.saturating_sub(slice).max(1);
    let mut slices = if t.kind == 7 || matches!(kind, 0 | 2 | 4) { 1 } else { slices.min(avail).max(1) };
    if kind == 5 {
        if avail < 6 {
            return None;
        }
        slices = 6;
    } else if kind == 6 {
        if avail < 6 {
            return None;
        }
        slices = (slices / 6).max(1) * 6;
    }
    let requested = if dxgi == 0 { format::mtl::INVALID } else { format::pixel(crate::resource::pc_format(dxgi)) };
    let format = if t.format == format::mtl::DEPTH32_FLOAT_STENCIL8 && requested == format::mtl::X32_STENCIL8 {
        format::mtl::X32_STENCIL8
    } else if dxgi == 0 {
        if rgb9e5_default(resource) { format::mtl::RGB9E5_FLOAT } else { t.format }
    } else if format::has_depth(t.format) || format::has_stencil(t.format) || requested == format::mtl::INVALID {
        t.format
    } else {
        requested
    };
    let swizzle = if unordered { 0 } else { srv_swizzle(format, d[2]) };
    let Some(view) = t.view((format, kind, level, levels, slice, slices, swizzle)) else {
        static VIEW_FAILS: AtomicU64 = AtomicU64::new(0);
        if VIEW_FAILS.fetch_add(1, Ordering::Relaxed) < 12 {
            tracing::warn!(
                t_fmt = t.format, t_kind = t.kind, t_mips = t.mips, t_layers = t.depth_or_layers,
                format, kind, level, levels, slice, slices, swizzle = format_args!("{swizzle:#x}"),
                unordered, ?d, "metal: texture_entry view failed"
            );
        }
        return None;
    };
    let min_lod_bits = if unordered {
        0u32
    } else {
        let w = &d[4..];
        let raw = match dimension {
            2 | 8 | 9 => w[2],
            4 => w[3],
            3 | 10 => w[4],
            5 => w[5],
            _ => 0,
        };
        let clamp = f32::from_bits(raw);
        // (A handle's texture starts at a title level of its own, which the view's first may lie below.)
        let level = if t.card { level.max(t.drop) } else { level };
        if clamp.is_finite() && clamp > 0.0 {
            (clamp - level as f32).max(0.0).to_bits()
        } else {
            0
        }
    };
    Some(Entry { gpu: 0, view: view.resource_id, metadata: u64::from(min_lod_bits) })
}

/// A buffer view's entry: `len` bytes of title memory at `at`, as view
/// description `desc` (none: all of it) of a shader-resource or unordered
/// view says. Typed views are counted: made as raw ones for now.
fn buffer_view(at: u64, len: u64, desc: Option<&[u32; 10]>, unordered: bool, meta: &mut SlotMeta) -> Entry {
    let (offset, size) = desc.map_or((0, len), |d| buffer_range(d, unordered, len));
    // Shaders may reach it at computed addresses too (`crate::metal::pages`).
    pages::name_holding(at + offset, size);
    // A typed view (a format, neither raw nor structured): a texture buffer
    // in its format, starting where the view does.
    let typed = desc.filter(|d| {
        let words = if unordered { 2 } else { 4 };
        d[1] == 1 && d[0] != 0 && d[8] & 1 == 0 && d[words + 3] == 0
    });
    // mac (`VICTORY_SLOT_DIRECT`): what the direct way found when it gave the slot over, else a lookup.
    let place = direct::translate(at + offset, size);
    let entry = match place {
        Some(p) => {
            meta.wrap_id = p.wrap_id;
            meta.wrap_handle = p.handle;
            // mac (`made`): kept by its view record if one wrap holds all of
            // it and it is no typed view (those have texture buffers of
            // their own, made and swept apart).
            if typed.is_none() && p.wrap_id != 0 && size <= p.left as u64 {
                meta.named = Some((at + offset, size));
            } else {
                meta.unkept = if typed.is_some() { unkept::TYPED } else { unkept::PART };
            }
            Entry { gpu: p.gpu, view: 0, metadata: size.min(p.left as u64) & 0xffff_ffff }
        }
        None => {
            if at + offset != 0 {
                meta.missed_va = at + offset;
            }
            meta.unkept = if typed.is_some() { unkept::TYPED } else { unkept::NO_WRAP };
            Entry { gpu: pages::null_gpu(unordered), ..Entry::default() }
        }
    };
    // What the slot takes when its wrap goes: a stand-in, typed or not.
    let stand = stand_in(desc.map_or(0, |d| d[0])).unwrap_or(0);
    meta.null_view = stand;
    if let Some(d) = typed {
        let made_typed = typed_view(place, at + offset, size, d[0], unordered, meta);
        meta.typed = match (&made_typed, &place) {
            (_, None) => made::typed::NO_WRAP,
            (Ok(_), Some(_)) if meta.typed == made::typed::SHADOW => made::typed::SHADOW,
            (Ok(_), Some(p)) if p.wrap_id == 0 => made::typed::NO_WRAP,
            (Ok(_) | Err(3), Some(p)) if size > p.left as u64 => made::typed::CUT,
            (Ok(_), Some(_)) => made::typed::WHOLE,
            (Err(_), Some(_)) => made::typed::REFUSED,
        };
        // mac (`VICTORY_HEAP_SYNC_TYPED=1`, [`made::typed_mode`]): a texture buffer over the wrap that
        // holds all of the view lives as long as the wrap: kept by the view record as other buffer views are.
        if meta.typed == made::typed::WHOLE && made::typed_now() {
            meta.named = Some((at + offset, size));
            meta.unkept = 0;
        }
        match made_typed {
            Ok(id) => return Entry { view: id, ..entry },
            // A typed access must find a texture buffer: id 0 faults the GPU
            // where D3D12's null view takes it. A stand-in of the format's
            // kind reads 0 and takes the writes.
            Err(why) => {
                if why == 3 && at + offset != 0 {
                    meta.missed_va = at + offset;
                }
                return Entry { view: stand, ..entry };
            }
        }
    }
    // A raw or structured view: the console keeps a format in every buffer
    // descriptor, and shaders may issue typed accesses through views described
    // as raw or structured. A stand-in texture buffer prevents a GPU fault.
    Entry { view: stand, ..entry }
}

/// The default float stand-in texture buffer resource id (0 if unavailable).
pub(crate) fn stand_in_default() -> u64 {
    stand_in(0).unwrap_or(0)
}

/// A texture buffer typed accesses may go through where a view has none of
/// its own, for DXGI format `dxgi`'s kind (float, unsigned or signed
/// integer): 64K texels of four 32-bit channels over zeros of ours, made
/// once per kind.
fn stand_in(dxgi: u32) -> Option<u64> {
    use crate::metal::format::mtl;
    static STAND_INS: [std::sync::OnceLock<Option<(crate::metal::pages::Ours, u64)>>; 3] =
        [const { std::sync::OnceLock::new() }; 3];
    let (kind, format) = match super::host::integer_format(crate::resource::pc_format(dxgi)) {
        Some(false) => (1, mtl::RGBA32_UINT),
        Some(true) => (2, mtl::RGBA32_SINT),
        None => (0, mtl::RGBA32_FLOAT),
    };
    STAND_INS[kind]
        .get_or_init(|| {
            const TEXELS: u64 = 1 << 16;
            let zeros = crate::metal::pages::Ours::new((TEXELS * 16) as usize)?;
            let v = crate::metal::metal()?.buffer_view(zeros.handle(), 0, TEXELS, format, 16)?;
            Some((zeros, v.resource_id))
        })
        .as_ref()
        .map(|(_, id)| *id)
}

/// Sharded by wrap instance id: typed buffer views keyed by `wrap_id` ->
/// `(buffer handle, offset in it, texels, Metal format) -> its view` ([`typed_sweep`]).
/// Keying by `wrap_id` makes [`wrap_gone`] O(1) instead of scanning the shard.
const TYPED_SHARDS: usize = 16;
type TypedKey = (Handle, u64, u64, u64);
type TypedMap = HashMap<u64, HashMap<TypedKey, typed_sweep::TypedBuffer, crate::fast_keys::Keys>, crate::fast_keys::Keys>;
static TYPED: [RwLock<Option<TypedMap>>; TYPED_SHARDS] = [const { RwLock::new(None) }; TYPED_SHARDS];

#[inline]
fn typed_shard(wrap_id: u64) -> &'static RwLock<Option<TypedMap>> {
    &TYPED[(wrap_id as usize) & (TYPED_SHARDS - 1)]
}

/// Shadow typed SRV buffers for formats Metal lacks natively (`RGB32` `dxgi=6/7/8`,
/// widened 12->16 B/element to `RGBA32`) and for unaligned (`offset % 16 != 0`)
/// typed SRVs. Keyed by `wrap_id` so [`wrap_gone`] releases them in O(1).
struct ShadowTyped {
    view_handle: Handle,
    buf_handle: Handle,
    resource_id: u64,
    /// mac: [`SHADOW_EPOCH`] when last looked up ([`sweep_shadows`]).
    stamp: AtomicU64,
    /// mac: its buffer's CPU address, bytes and widening, to fill it again
    /// (`VICTORY_SHADOW_TYPED_REFILL=1`).
    buf_cpu: usize,
    alloc_len: u64,
    widen_w: Option<u32>,
}

/// mac: the typed shadows' sweep count; a shadow looked up takes the current
/// one, so a sweep leaves alone any looked up since it began.
static SHADOW_EPOCH: AtomicU64 = AtomicU64::new(1);

/// mac: `VICTORY_SHADOW_TYPED_EVICT=<frames>`: every that many frames, the
/// typed shadows no slot of any live view heap names any more go (0, the
/// default: never, a shadow lives as long as its wrap).
fn shadow_evict_frames() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_SHADOW_TYPED_EVICT").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

/// mac: `VICTORY_SHADOW_TYPED_REFILL=1`: a typed shadow found again is copied
/// again from title memory (it is filled once when made otherwise, and reads
/// stale data where the title rewrote it).
fn shadow_refill() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_SHADOW_TYPED_REFILL").is_ok_and(|v| v.trim() == "1"))
}

/// mac (`VICTORY_SHADOW_TYPED_EVICT`, called once a frame from
/// `crate::metal::memory::reap`): every N frames, on a thread of its own,
/// the typed shadows no slot names go ([`sweep_shadows`]).
pub(crate) fn maybe_sweep_shadows(frame: u64) {
    static SWEEPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let n = shadow_evict_frames();
    if n == 0 || frame == 0 || !frame.is_multiple_of(n) || SHADOW_TYPED_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    if SWEEPING.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new().name("shadow-sweep".into()).spawn(|| {
        sweep_shadows();
        SWEEPING.store(false, Ordering::Release);
    });
    if spawned.is_err() {
        SWEEPING.store(false, Ordering::Release);
    }
}

/// mac: the typed shadows that no slot of any live view heap names, and that
/// nobody looked up since this sweep began, go (their view and buffer
/// buried, so work in flight keeps them till it is done); the number gone.
/// Each slot is read under its stripe lock, which a slot's writer holds from
/// looking its shadow up until its entry is written ([`repoint`]): a writer
/// that found a shadow before the sweep began has written the slot by the
/// time the sweep reads it, and one after stamps the shadow with this
/// sweep's epoch, which keeps it.
fn sweep_shadows() -> usize {
    let started = std::time::Instant::now();
    let epoch = SHADOW_EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
    let mut unnamed: std::collections::HashSet<u64, crate::fast_keys::Keys> = {
        let guard = SHADOW_TYPED.read().unwrap_or_else(|e| e.into_inner());
        guard.iter().flat_map(|m| m.values()).flat_map(|w| w.values()).map(|s| s.resource_id).collect()
    };
    if unnamed.is_empty() {
        return 0;
    }
    let heaps: Vec<Arc<MetalHeap>> = {
        let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        live.iter().flat_map(|m| m.values()).filter_map(Weak::upgrade).collect()
    };
    let mut slots = 0usize;
    for heap in heaps.iter().filter(|h| !h.sampler) {
        let count = heap.count as usize;
        let mut first = 0;
        while first < count && !unnamed.is_empty() {
            let end = (first + 256).min(count);
            let _stripe = heap.slot_locks[(first >> 8) & (SLOT_LOCKS - 1)].lock().unwrap_or_else(|e| e.into_inner());
            for idx in first..end {
                // (And what the GPU is yet to write there, every entry of it: work submitted between
                // two of them reads the first.)
                heap.waiting(idx, |waits| {
                    unnamed.remove(&waits.last.1.view);
                    for w in waits.waiting.iter() {
                        unnamed.remove(&w.entry.view);
                    }
                });
                // SAFETY: inside the entries; `Entry` is three `u64`s, 8-byte aligned.
                let words = unsafe { &*(heap.entries.add(idx).cast::<[AtomicU64; 3]>()) };
                unnamed.remove(&words[1].load(Ordering::Acquire));
            }
            slots += end - first;
            first = end;
        }
    }
    let (mut gone, mut gone_bytes, mut kept) = (0usize, 0u64, 0usize);
    {
        let mut guard = SHADOW_TYPED.write().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = guard.as_mut() {
            for by_wrap in map.values_mut() {
                by_wrap.retain(|_, s| {
                    if unnamed.contains(&s.resource_id) && s.stamp.load(Ordering::Acquire) < epoch {
                        crate::metal::memory::bury_view(s.view_handle);
                        crate::metal::memory::bury(s.buf_handle);
                        gone += 1;
                        gone_bytes += s.alloc_len;
                        false
                    } else {
                        kept += 1;
                        true
                    }
                });
            }
            map.retain(|_, w| !w.is_empty());
        }
        SHADOW_TYPED_COUNT.fetch_sub(gone, Ordering::Relaxed);
    }
    SHADOWS_SWEPT.fetch_add(gone as u64, Ordering::Relaxed);
    tracing::info!(
        "typed shadows swept (VICTORY_SHADOW_TYPED_EVICT): {gone} gone ({:.1} MiB), {kept} kept, {} gone since the start; {slots} slots of {} heaps read in {:.1} ms",
        gone_bytes as f64 / 1048576.0,
        SHADOWS_SWEPT.load(Ordering::Relaxed),
        heaps.len(),
        started.elapsed().as_secs_f64() * 1000.0
    );
    gone
}

/// mac: typed shadows swept since the start.
static SHADOWS_SWEPT: AtomicU64 = AtomicU64::new(0);

type ShadowKey = (u64, u64, u32);
type ShadowMap = HashMap<u64, HashMap<ShadowKey, ShadowTyped>>;
static SHADOW_TYPED: RwLock<Option<ShadowMap>> = RwLock::new(None);
static SHADOW_TYPED_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// mac: the typed-view shadows now in the cache (the "buffer sources" line).
pub(crate) fn shadow_typed_count() -> usize {
    SHADOW_TYPED_COUNT.load(Ordering::Relaxed)
}

/// Copies (or widens 12->16 B/element when `widen_w` is `Some`) `src_bytes`
/// from title memory `address` into shared Metal buffer memory `dst_cpu`.
fn fill_shadow_typed(address: u64, src_bytes: usize, dst_cpu: usize, widen_w: Option<u32>, tmp: &mut Vec<u8>) -> bool {
    tmp.resize(src_bytes, 0);
    if !crate::host::read_into(address as *const u8, &mut tmp[..src_bytes]) {
        return false;
    }
    if let Some(w) = widen_w {
        let count = src_bytes / 12;
        // SAFETY: `dst_cpu` is a live Metal shared buffer of at least `count * 16` bytes.
        let dst = unsafe { std::slice::from_raw_parts_mut(dst_cpu as *mut u32, count * 4) };
        for i in 0..count {
            let s = i * 12;
            dst[i * 4] = u32::from_le_bytes(tmp[s..s + 4].try_into().unwrap());
            dst[i * 4 + 1] = u32::from_le_bytes(tmp[s + 4..s + 8].try_into().unwrap());
            dst[i * 4 + 2] = u32::from_le_bytes(tmp[s + 8..s + 12].try_into().unwrap());
            dst[i * 4 + 3] = w;
        }
    } else {
        // SAFETY: `dst_cpu` is a live Metal shared buffer of at least `src_bytes` bytes.
        let dst = unsafe { std::slice::from_raw_parts_mut(dst_cpu as *mut u8, src_bytes) };
        dst.copy_from_slice(&tmp[..src_bytes]);
    }
    true
}

fn shadow_typed_view(
    wrap_id: u64,
    address: u64,
    src_bytes: u64,
    dxgi: u32,
    mtl_format: u64,
    texels: u64,
    dst_elem_bytes: u64,
    widen_w: Option<u32>,
) -> Result<u64, usize> {
    const MAX_SHADOW_BYTES: u64 = 16 << 20;
    let dst_bytes = texels.checked_mul(dst_elem_bytes).ok_or(0usize)?;
    if src_bytes == 0 || dst_bytes == 0 || dst_bytes > MAX_SHADOW_BYTES {
        return Err(0);
    }
    let key = (address, src_bytes, dxgi);
    {
        let guard = SHADOW_TYPED.read().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = guard.as_ref().and_then(|m| m.get(&wrap_id)).and_then(|w| w.get(&key)) {
            s.stamp.fetch_max(SHADOW_EPOCH.load(Ordering::Acquire), Ordering::AcqRel);
            if shadow_refill() {
                // The buffer lives while its entry does, and a sweep takes it
                // out only under the write lock.
                let _ = fill_shadow_typed(address, src_bytes as usize, s.buf_cpu, s.widen_w, &mut Vec::new());
            }
            return Ok(s.resource_id);
        }
    }
    let m = crate::metal::metal().ok_or(4usize)?;
    // 64 KiB multiple so `make_buffer` suballocates from `buf_heaps` with no residency churn.
    let alloc_len = (dst_bytes as usize).next_multiple_of(65536);
    let buf = m.new_buffer_from(alloc_len, crate::metal::buffer_sources::Source::Shadow).ok_or(4usize)?;
    let mut tmp = Vec::new();
    let _ = fill_shadow_typed(address, src_bytes as usize, buf.cpu, widen_w, &mut tmp);
    let Some(v) = m.buffer_view(buf.handle, 0, texels, mtl_format, dst_elem_bytes) else {
        crate::metal::memory::bury(buf.handle);
        return Err(4);
    };
    let mut guard = SHADOW_TYPED.write().unwrap_or_else(|e| e.into_inner());
    let entry = guard.get_or_insert_with(HashMap::new).entry(wrap_id).or_default();
    if let Some(existing) = entry.get(&key) {
        existing.stamp.fetch_max(SHADOW_EPOCH.load(Ordering::Acquire), Ordering::AcqRel);
        crate::metal::memory::bury_view(v.handle);
        crate::metal::memory::bury(buf.handle);
        return Ok(existing.resource_id);
    }
    let id = v.resource_id;
    entry.insert(
        key,
        ShadowTyped {
            view_handle: v.handle,
            buf_handle: buf.handle,
            resource_id: id,
            stamp: AtomicU64::new(SHADOW_EPOCH.load(Ordering::Acquire)),
            buf_cpu: buf.cpu,
            alloc_len: alloc_len as u64,
            widen_w,
        },
    );
    SHADOW_TYPED_COUNT.fetch_add(1, Ordering::Relaxed);
    Ok(id)
}

/// A texture buffer for a typed view of `size` bytes of title memory at
/// `address` in DXGI format `dxgi`: its resource id. Widens `RGB32` SRVs
/// (`dxgi=6/7/8`) to `RGBA32`, clamps to the available contiguous wrap prefix,
/// and shadows unaligned (`offset % 16 != 0`) typed SRVs so shaders read real
/// data instead of zeros.
fn typed_view(
    place: Option<crate::metal::memory::Place>,
    address: u64,
    size: u64,
    dxgi: u32,
    unordered: bool,
    meta: &mut SlotMeta,
) -> Result<u64, usize> {
    use crate::metal::format;
    let pc = crate::resource::pc_format(dxgi);
    let (bytes, block) = crate::resource::element(dxgi).ok_or(0usize)?;
    if bytes == 0 || size < bytes {
        return Err(0);
    }
    if block != 1 {
        return Err(1);
    }
    let Some(place) = place else {
        if address >= 0x10000 {
            static SAID: AtomicU64 = AtomicU64::new(0);
            if SAID.fetch_add(1, Ordering::Relaxed) < 12 {
                tracing::warn!(address = format_args!("{address:#x}"), size, dxgi, "metal: a typed view outside any wrap");
            }
        }
        return Err(3);
    };
    let avail = place.left as u64;
    if avail < size {
        // Re-mirror this slot if tail pages arrive later, while reading the valid prefix now.
        if address != 0 {
            meta.missed_va = address.saturating_add(avail);
        }
        if avail < bytes {
            return Err(3);
        }
    }
    let effective = size.min(avail);
    // 3-channel 32-bit typed SRVs (`R32G32B32_FLOAT/UINT/SINT`, dxgi=6/7/8):
    // Metal has no 96-bit texture buffer format, so widen to RGBA32 (matching D3D12).
    if matches!(pc, 6..=8) {
        if unordered {
            return Err(0);
        }
        let (mtl_fmt, w) = match pc {
            6 => (format::mtl::RGBA32_FLOAT, 1.0f32.to_bits()),
            7 => (format::mtl::RGBA32_UINT, 1u32),
            _ => (format::mtl::RGBA32_SINT, 1u32),
        };
        let texels = effective / 12;
        meta.typed = made::typed::SHADOW;
        return shadow_typed_view(place.wrap_id, address, texels * 12, dxgi, mtl_fmt, texels, 16, Some(w));
    }
    let format = format::pixel(pc);
    if format == format::mtl::INVALID {
        return Err(0);
    }
    let width = effective / bytes;
    if place.offset % 16 != 0 {
        if unordered {
            return Err(2);
        }
        meta.typed = made::typed::SHADOW;
        return shadow_typed_view(place.wrap_id, address, width * bytes, dxgi, format, width, bytes, None);
    }
    let key = (place.handle, place.offset, width, format);
    let shard = typed_shard(place.wrap_id);
    {
        // (`found` stamps it for a sweep: under the shard's lock, which a sweep takes alone to let a view go.)
        let typed = shard.read().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = typed.as_ref().and_then(|m| m.get(&place.wrap_id)).and_then(|w| w.get(&key)) {
            return Ok(t.found());
        }
    }
    let mut typed = shard.write().unwrap_or_else(|e| e.into_inner());
    let by_wrap = typed.get_or_insert_with(TypedMap::default).entry(place.wrap_id).or_default();
    if let Some(t) = by_wrap.get(&key) {
        return Ok(t.found());
    }
    let v = crate::metal::metal().and_then(|m| m.buffer_view(place.handle, place.offset, width, format, bytes)).ok_or(4usize)?;
    by_wrap.insert(key, typed_sweep::TypedBuffer::new(v.handle, v.resource_id));
    Ok(v.resource_id)
}

/// mac (`VICTORY_HEAP_SYNC_CACHE=1`, [`made`]): the view record of table
/// entry `index` under `generation` is spent (`super::forget`: its resource
/// is released): what it was made is no longer kept.
pub(crate) fn forget_made(index: u32, generation: u32) {
    made::forget(u64::from(generation) << 32 | u64::from(index));
}

/// Wrap instance `wrap_id` is released (`crate::metal::memory`): the slots
/// made from it are made null, and its typed views are removed in O(1) and
/// returned to be buried once in-flight GPU work finishes.
/// mac (`VICTORY_METAL_WRAP_CACHE=ring`, `crate::metal::memory`): how many
/// wraps and spans were released so far, and those released from `since` up
/// to `now` (none if the ring of the last 256 no longer holds them all).
pub(crate) fn wraps_released() -> u64 {
    made::released()
}

pub(crate) fn wraps_gone_since(since: u64, now: u64) -> Option<Vec<u64>> {
    made::released_between(since, now)
}

/// mac: a wrap was put over another that started at the same address, with
/// no release (`WrapsTable::insert`; not known to happen): the ring of
/// released wraps is told, so that what was kept by the old one's number goes.
pub(crate) fn wrap_replaced(wrap_id: u64) {
    made::wrap_gone(wrap_id);
}

/// mac (`VICTORY_UNWRAP_BATCH=1`, `crate::metal::memory`): whether wrap
/// `wrap_id` has typed views ([`wrap_gone`] would give some back), asked
/// when the wrap leaves the wraps' map and its [`wrap_gone`] is put off.
pub(crate) fn wrap_has_views(wrap_id: u64) -> bool {
    if typed_shard(wrap_id).read().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.contains_key(&wrap_id)) {
        return true;
    }
    if typed_sweep::has_views(wrap_id) {
        return true;
    }
    SHADOW_TYPED_COUNT.load(Ordering::Relaxed) != 0
        && SHADOW_TYPED.read().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.contains_key(&wrap_id))
}

/// mac (`VICTORY_UNWRAP_BATCH=1`, its self-check; `BUILDING` held alone): how
/// many slots of the live heaps still name one of the wraps `ids`, which
/// [`wrap_gone`] has just been called for (none should). With `empty` each
/// one found is emptied as [`forget_uses`] empties a slot.
pub(crate) fn slots_naming(ids: &[u64], empty: bool) -> u64 {
    let heaps: Vec<Arc<MetalHeap>> = {
        let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        live.iter().flatten().filter_map(|(_, w)| w.upgrade()).collect()
    };
    let ids: std::collections::HashSet<u64, crate::fast_keys::Keys> = ids.iter().copied().collect();
    let default_stand = stand_in(0).unwrap_or(0);
    let mut found = 0u64;
    for h in &heaps {
        let mut emptied = Vec::new();
        for slot in 0..h.count as usize {
            let id = h.slot_wraps[slot].load(Ordering::Relaxed);
            if id == 0 || !ids.contains(&id) {
                continue;
            }
            found += 1;
            if empty {
                h.slot_wraps[slot].store(0, Ordering::Relaxed);
                h.keys[slot].store(FORGOTTEN_KEY, Ordering::Release);
                let null_view = h.slot_nulls[slot].load(Ordering::Relaxed);
                let view = if null_view != 0 { null_view } else { default_stand };
                // (Under `BUILDING.write()`: no slot's making runs beside it.)
                h.set(slot as u32, Entry { gpu: pages::null_gpu(false), view, metadata: 0 }, false, None);
                emptied.push(slot as u32);
            }
        }
        if !emptied.is_empty() {
            FORGOTTEN.fetch_add(emptied.len() as u64, Ordering::Relaxed);
            h.forgotten.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&emptied);
            // (After the list, as wherever it grows: the next sync looks at it whether or not a wrap entered since.)
            h.forgotten_epoch.store(u64::MAX, Ordering::Release);
        }
    }
    found
}

pub(crate) fn wrap_gone(wrap_id: u64) -> Vec<Handle> {
    // mac (`VICTORY_HEAP_SYNC_CACHE=1`): what was kept as made from it is no
    // longer good (remembered whether or not a slot still names the wrap).
    // (Before its typed views are given back below: a kept typed view's record names one of them, `made::typed_mode`.)
    made::wrap_gone(wrap_id);
    forget_uses(wrap_id);
    let mut views = Vec::new();
    if let Some(removed) = typed_shard(wrap_id)
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|m| m.remove(&wrap_id))
    {
        views.extend(removed.into_values().map(|t| t.view));
    }
    // (After the table: a sweep puts what it takes out aside before it lets go of the shard.)
    typed_sweep::wrap_gone(wrap_id, &mut views);
    if SHADOW_TYPED_COUNT.load(Ordering::Relaxed) != 0
        && let Some(removed) = SHADOW_TYPED
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .and_then(|m| m.remove(&wrap_id))
    {
        SHADOW_TYPED_COUNT.fetch_sub(removed.len(), Ordering::Relaxed);
        for s in removed.into_values() {
            views.push(s.view_handle);
            views.push(s.buf_handle);
        }
    }
    views
}

/// A buffer entry for `size` bytes of title memory at `address`: its GPU
/// address and size, or null where no wrap holds it.
fn buffer(address: u64, size: u64, meta: &mut SlotMeta) -> Entry {
    let view = stand_in(0).unwrap_or(0);
    // mac (`VICTORY_SLOT_DIRECT`): what the direct way found when it gave the slot over, else a lookup.
    match direct::translate(address, size) {
        Some(p) => {
            meta.wrap_id = p.wrap_id;
            meta.wrap_handle = p.handle;
            meta.null_view = view;
            // mac (`made`): kept by its view record if one wrap holds all of it.
            if p.wrap_id != 0 && size <= p.left as u64 {
                meta.named = Some((address, size));
            } else {
                meta.unkept = unkept::PART;
            }
            Entry { gpu: p.gpu, view, metadata: size.min(p.left as u64) & 0xffff_ffff }
        }
        None => {
            meta.unkept = unkept::NO_WRAP;
            if address != 0 {
                meta.missed_va = address;
            }
            Entry { gpu: pages::null_gpu(false), view, metadata: 0 }
        }
    }
}

/// Metal sampler states by D3D12 description, made once each.
static SAMPLERS: Mutex<Option<HashMap<[u32; 13], (Handle, u64)>>> = Mutex::new(None);

/// A sampler entry for a D3D12 sampler description (as 13 words: filter,
/// address U V W, LOD bias, anisotropy, compare, border RGBA, LOD min and
/// max): the Metal sampler's id, and its LOD bias in the metadata.
fn sampler_entry(words: [u32; 13]) -> Entry {
    let mut map = SAMPLERS.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    let id = match map.get(&words) {
        Some(&(_, id)) => id,
        None => {
            let Some(m) = crate::metal::metal() else { return Entry::default() };
            let Some(s) = m.sampler(sampler_args(&words)) else { return Entry::default() };
            map.insert(words, (s.handle, s.resource_id));
            s.resource_id
        }
    };
    Entry { gpu: id, view: 0, metadata: u64::from(words[4]) }
}

/// Log only: where the samplers the title gives a second LOD bias are (word
/// 12 of its description, which we leave out: `crate::sampler::console`).
/// Every 5 s in which there was one: how often such a sampler was written to
/// a heap, and how many written slots of the live sampler heaps hold one.
/// Which draws sample through them is not known here: a program takes its
/// sampler from the heap on the GPU, by an index the processor never sees.
///
/// A slot is told by the Metal sampler it holds. Our sampler has no second
/// bias, so a description with one and a description without, alike in all
/// else, make the same sampler: the slots of such samplers are said apart.
pub(crate) mod second_bias {
    use std::collections::HashMap;
    use std::sync::RwLock;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::time::{Duration, Instant};

    const PLAIN: u8 = 1;
    const SECOND: u8 = 2;

    /// Console samplers written to heaps since the last line: all, and those
    /// with a second bias.
    static WRITES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    /// Each Metal sampler's id with what descriptions it was made for.
    static MADE: RwLock<Option<HashMap<u64, u8>>> = RwLock::new(None);

    /// A console sampler was written to a heap as Metal sampler `id`.
    pub(super) fn written(id: u64, second: bool) {
        WRITES[0].fetch_add(1, Relaxed);
        if second {
            WRITES[1].fetch_add(1, Relaxed);
        }
        let flag = if second { SECOND } else { PLAIN };
        let known = MADE.read().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&id)).is_some_and(|f| f & flag != 0);
        if !known {
            *MADE.write().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().entry(id).or_default() |= flag;
        }
    }

    /// What the written slots of the sampler heaps hold.
    #[derive(Default, Debug, PartialEq, Eq)]
    pub(super) struct Slots {
        pub(super) heaps: u64,
        pub(super) written: u64,
        /// Those whose sampler was made for a description with a second
        /// bias, and of them those whose sampler was also made for one
        /// without.
        pub(super) second: u64,
        pub(super) both: u64,
    }

    impl Slots {
        /// A written slot holding Metal sampler `id`.
        pub(super) fn slot(&mut self, made: &HashMap<u64, u8>, id: u64) {
            self.written += 1;
            let flags = made.get(&id).copied().unwrap_or(0);
            self.second += u64::from(flags & SECOND != 0);
            self.both += u64::from(flags == PLAIN | SECOND);
        }
    }

    pub(super) fn line(writes: [u64; 2], slots: &Slots, made: &HashMap<u64, u8>) -> String {
        format!(
            "samplers with a second LOD bias (5 s; the bias is left out): written to heaps {} times of {} console sampler writes; \
             of {} written slots in {} live sampler heaps {} hold one ({} of them a sampler that descriptions without one make too); \
             {} Metal samplers made for console descriptions, {} of them for ones with a second bias",
            writes[1],
            writes[0],
            slots.written,
            slots.heaps,
            slots.second,
            slots.both,
            made.len(),
            made.values().filter(|&&f| f & SECOND != 0).count()
        )
    }

    /// A frame was presented: the line when it is due, if the title has made
    /// such a sampler at all.
    pub(crate) fn presented() {
        static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
        {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if now.duration_since(*last.get_or_insert(now)) < Duration::from_secs(5) {
                return;
            }
            *last = Some(now);
        }
        let writes = [WRITES[0].swap(0, Relaxed), WRITES[1].swap(0, Relaxed)];
        let made = MADE.read().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default();
        if !made.values().any(|&f| f & SECOND != 0) {
            return;
        }
        tracing::info!("{}", line(writes, &super::sampler_slots(&made), &made));
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_slot_is_told_by_what_its_sampler_was_made_for() {
            let made = HashMap::from([(10, PLAIN), (11, SECOND), (12, PLAIN | SECOND)]);
            let mut slots = Slots { heaps: 2, ..Slots::default() };
            for id in [10, 10, 11, 12, 12, 12, 99] {
                slots.slot(&made, id);
            }
            assert_eq!(slots, Slots { heaps: 2, written: 7, second: 4, both: 3 });
            assert_eq!(
                line([40, 3], &slots, &made),
                "samplers with a second LOD bias (5 s; the bias is left out): written to heaps 3 times of 40 console sampler writes; \
                 of 7 written slots in 2 live sampler heaps 4 hold one (3 of them a sampler that descriptions without one make too); \
                 3 Metal samplers made for console descriptions, 2 of them for ones with a second bias"
            );
        }

        #[test]
        fn what_a_sampler_was_made_for_is_kept_by_its_id() {
            // (Ids no other test's sampler has: the map is the process's.)
            let (a, b) = (u64::MAX - 7, u64::MAX - 8);
            written(a, false);
            written(a, true);
            written(b, true);
            written(b, true);
            let made = MADE.read().unwrap().clone().expect("made");
            assert_eq!((made[&a], made[&b]), (PLAIN | SECOND, SECOND));
        }
    }
}

/// [`second_bias`]: the written slots of the live sampler heaps, each by the
/// sampler it holds now (read as it stands: a slot written meanwhile is
/// counted as either).
fn sampler_slots(made: &HashMap<u64, u8>) -> second_bias::Slots {
    let heaps: Vec<Arc<MetalHeap>> = {
        let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        live.iter().flat_map(|m| m.values()).filter_map(Weak::upgrade).collect()
    };
    let mut slots = second_bias::Slots::default();
    for heap in heaps.iter().filter(|h| h.sampler) {
        slots.heaps += 1;
        for i in 0..heap.count as usize {
            if heap.keys[i].load(Ordering::Relaxed) != 0 {
                // SAFETY: the twin has `count` entries or more; plain words
                // another thread may write meanwhile.
                let id = unsafe { std::ptr::addr_of!((*heap.entries.add(i)).gpu).read_volatile() };
                slots.slot(made, id);
            }
        }
    }
    slots
}

/// The table Apple's converter adds after a root signature's parameters
/// when it has static samplers (its reflection: a `Table` of slot and space
/// −1 at the end of the top-level argument buffer): a sampler entry per
/// static sampler, in the root signature's order, as heap entries are. The
/// shaders read it for the samplers they do not make constant; without it
/// they read a pointer from past the arguments (shader validation: a load
/// at offset 32 of a 32-byte argument buffer). Tables are shared by every
/// pipeline with the same samplers; their GPU address.
pub(crate) fn static_sampler_table(samplers: &[victory_shader::emit::root::RootSampler]) -> Option<u64> {
    if samplers.is_empty() {
        return None;
    }
    // D3D12_SAMPLER_DESC words: the filter the host takes, address modes,
    // LOD bias, anisotropy, comparison, border colour, LOD range.
    let words: Vec<[u32; 13]> = samplers
        .iter()
        .map(|r| {
            let s = &r.sampler;
            // D3D12_STATIC_BORDER_COLOR: transparent black, opaque black,
            // opaque white (and their integer forms).
            let border = match s.border {
                1 | 3 => [0.0, 0.0, 0.0, 1.0],
                2 | 4 => [1.0, 1.0, 1.0, 1.0],
                _ => [0.0f32; 4],
            };
            [
                r.filter,
                s.address[0],
                s.address[1],
                s.address[2],
                s.mip_lod_bias.to_bits(),
                s.max_anisotropy,
                s.comparison,
                border[0].to_bits(),
                border[1].to_bits(),
                border[2].to_bits(),
                border[3].to_bits(),
                s.min_lod.to_bits(),
                s.max_lod.to_bits(),
            ]
        })
        .collect();
    struct Tables {
        made: HashMap<Vec<[u32; 13]>, u64>,
        blocks: Vec<pages::Ours>,
        used: usize,
    }
    static TABLES: Mutex<Option<Tables>> = Mutex::new(None);
    const BLOCK: usize = 1 << 20;
    let mut tables = TABLES.lock().unwrap_or_else(|e| e.into_inner());
    let t = tables.get_or_insert_with(|| Tables { made: HashMap::new(), blocks: Vec::new(), used: BLOCK });
    if let Some(&gpu) = t.made.get(&words) {
        return Some(gpu);
    }
    let bytes = words.len() * size_of::<Entry>();
    if bytes > BLOCK {
        return None;
    }
    if t.used + bytes > BLOCK {
        t.blocks.push(pages::Ours::new(BLOCK)?);
        t.used = 0;
    }
    let block = t.blocks.last()?;
    for (i, w) in words.iter().enumerate() {
        let e = sampler_entry(*w);
        // SAFETY: inside the block: `used + bytes` fits.
        unsafe { block.at.add(t.used).cast::<Entry>().add(i).write(e) };
    }
    let gpu = block.gpu + t.used as u64;
    t.used += bytes;
    t.made.insert(words, gpu);
    Some(gpu)
}

/// A D3D12 sampler description as Metal's.
fn sampler_args(w: &[u32; 13]) -> SamplerArgs {
    let filter = w[0];
    let linear = |bit: u32| u64::from(filter >> bit & 1);
    let anisotropic = filter & 0x40 != 0;
    let comparison = filter & 0x180 == 0x80;
    // D3D12 address modes (wrap 1, mirror 2, clamp 3, border 4, mirror
    // once 5) as Metal's.
    let address = |m: u32| match m {
        1 => 2,
        2 => 3,
        4 => 5,
        5 => 1,
        _ => 0,
    };
    // Metal's border colours: transparent black 0, opaque black 1, opaque
    // white 2. Depth/shadow samplers often specify (1, 0, 0, 0) for far-plane
    // white in R; map both (1, 1, 1, 1) and (1, 0, 0, 0) to opaque white.
    let (r, g, b, a) = (f32::from_bits(w[7]), f32::from_bits(w[8]), f32::from_bits(w[9]), f32::from_bits(w[10]));
    let border = if r >= 0.5 && (a >= 0.5 || (g < 0.5 && b < 0.5)) {
        2
    } else if a >= 0.5 {
        1
    } else {
        0
    };
    SamplerArgs {
        min: if anisotropic { 1 } else { linear(4) },
        mag: if anisotropic { 1 } else { linear(2) },
        // Metal: not mipmapped 0, nearest 1, linear 2.
        mip: 1 + linear(0),
        u: address(w[1]),
        v: address(w[2]),
        w: address(w[3]),
        compare: if comparison { crate::pipeline::metal::compare(windows::Win32::Graphics::Direct3D12::D3D12_COMPARISON_FUNC(w[6] as i32)) } else { 0 },
        anisotropy: if anisotropic { u64::from(w[5].clamp(1, 16)) } else { 1 },
        lod_min: u64::from(w[11]),
        lod_max: u64::from(w[12]),
        border,
        normalized: 1,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(victory_dxc_metal)]
    const TYPED: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/metal-typed.dxil"));

    /// Typed buffer views as texture buffers (`typed_view`): typed-test.hlsl
    /// reads 16 RGBA8 unorm texels through a typed SRV made from a view
    /// description and writes 3i + 1 through an R32 uint typed UAV, every
    /// value checked.
    #[cfg(victory_dxc_metal)]
    #[test]
    fn typed_buffer_views_read_and_write_in_their_format() {
        use victory_shader::emit::root::{Param, ParamKind, RootLayout, Visibility, with_root_signature};
        let name = "typed_buffer_views_read_and_write_in_their_format";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        let layout = RootLayout {
            params: vec![Param { kind: ParamKind::Constants { dwords: 4 }, register: 0, space: 0, visibility: Visibility::All }],
            samplers: Vec::new(),
            flags: RootLayout::flags_for(true),
        };
        let container = with_root_signature(TYPED, &layout.serialize()).expect("container");
        let pipeline = match m.compute_pipeline(&container) {
            Ok(p) => p,
            Err(e) if e.contains("VICTORY_MSC_LIB") => {
                println!("SKIPPED {name}: {e}");
                return;
            }
            Err(e) => panic!("pipeline: {e}"),
        };
        // SAFETY: fresh allocations of ours.
        let alloc = || unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        let (data, uav, out, heap) = (alloc(), alloc(), alloc(), alloc());
        for at in [data, uav, out] {
            crate::metal::memory::wrap(at as usize, 1 << 16);
            // Title buffers, so naming them leaves no window over memory
            // other tests take after (`pages::name_holding`).
            pages::name_buffer(at, 1 << 16);
        }
        // Texel k (from element 4, so 16 bytes in): bytes (k, 2k, 3k, 255).
        for k in 0..64u64 {
            // SAFETY: inside `data`.
            unsafe { ((data + (4 + k) * 4) as *mut [u8; 4]).write([k as u8, 2 * k as u8, 3 * k as u8, 255]) };
        }
        // An RGBA8_UNORM SRV of 64 elements from element 4; an R32_UINT UAV of 64.
        let mut srv = [0u32; 10];
        (srv[0], srv[1], srv[4], srv[6]) = (28, 1, 4, 64);
        let mut uav_desc = [0u32; 10];
        (uav_desc[0], uav_desc[1], uav_desc[4]) = (42, 1, 64);
        let entries = [
            Entry::default(),
            buffer_view(data, 1 << 16, Some(&srv), false, &mut SlotMeta::default()),
            buffer_view(uav, 1 << 16, Some(&uav_desc), true, &mut SlotMeta::default()),
            buffer(out, 1 << 16, &mut SlotMeta::default()),
        ];
        assert!(entries[1].view != 0 && entries[2].view != 0, "texture buffers made: {entries:?}");
        // SAFETY: the heap's first four entries.
        unsafe { std::ptr::copy_nonoverlapping(entries.as_ptr(), heap as *mut Entry, 4) };
        let heap_wrap = m.wrap(heap as *const u8, 1 << 16).expect("wrap the heap");
        let arguments: Vec<u8> = [1u32, 2, 3, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut s = crate::metal::Stream::default();
        s.dispatch(pipeline.handle, pipeline.threads, (heap_wrap.handle, 0), &arguments, [1, 1, 1]);
        let serial = m.submit(&mut s).expect("submit");
        assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "the GPU did not finish");
        assert_eq!(m.errors(), 0);
        // SAFETY: the outputs' first words; the GPU is done.
        let (floats, words) = unsafe { (std::slice::from_raw_parts(out as *const f32, 64), std::slice::from_raw_parts(uav as *const u32, 16)) };
        for k in 0..16 {
            let want = [k as f32 / 255.0, 2.0 * k as f32 / 255.0, 3.0 * k as f32 / 255.0, 1.0];
            for (j, w) in want.iter().enumerate() {
                assert!((floats[k * 4 + j] - w).abs() < 1e-3, "texel {k} channel {j}: {} for {w}", floats[k * 4 + j]);
            }
            assert_eq!(words[k], 3 * k as u32 + 1, "element {k} written in its format");
        }
        for at in [data, uav, out] {
            pages::buffer_released(at, 1 << 16);
            crate::metal::memory::unwrap(at as usize, 0);
        }
        m.release(heap_wrap.handle);
        m.release(pipeline.handle);
        for at in [data, uav, out, heap] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
    }

    /// Whether slot `index` of `h` takes its entries at once again, waited for:
    /// another test's submission may have taken the late ones too.
    fn settled(h: &MetalHeap, index: usize) -> bool {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while h.late_bits[index >> 6].load(Ordering::Acquire) & 1 << (index & 63) != 0 {
            if std::time::Instant::now() > until {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        true
    }

    /// Submits what is late, as `crate::metal::queue` does.
    fn submit_late() {
        crate::metal::queue::execute(crate::queue::for_test(), &[]);
    }

    fn numbered(v: u64) -> Entry {
        Entry { gpu: v, view: v + 1, metadata: v + 2 }
    }

    /// From the WinMac port (GPL-3.0).
    #[test]
    fn late_entries_are_written_by_the_gpu_and_hold_later_ones_back() {
        let Some(h) = MetalHeap::new(false, 8) else {
            println!("SKIPPED late_entries_are_written_by_the_gpu_and_hold_later_ones_back: no Metal bridge");
            return;
        };
        // SAFETY: inside the entries.
        let read = |i: usize| unsafe { h.entries.add(i).read_volatile() };
        // (Kept from the other tests' submissions until it goes.)
        let alone = crate::metal::queue::hold_late_alone();
        h.set(5, numbered(10), false, None);
        assert_eq!(read(5), numbered(10), "written at once");
        h.set(5, numbered(20), true, None);
        h.set(5, numbered(30), false, None);
        h.set(6, numbered(40), false, None);
        assert_eq!(read(6), numbered(40), "other slots are written at once");
        drop(alone);
        submit_late();
        assert!(settled(&h, 5), "the slot takes entries at once again");
        assert_eq!(read(5), numbered(30), "the GPU wrote the slot's last entry");
        h.set(5, numbered(50), false, None);
        assert_eq!(read(5), numbered(50));
        assert_eq!(h.late_missed.load(Ordering::Relaxed), 0, "none the GPU left out");
    }

    /// From the WinMac port (GPL-3.0).
    #[test]
    fn a_heap_that_goes_drops_its_late_entries() {
        let Some(h) = MetalHeap::new(false, 8) else {
            println!("SKIPPED a_heap_that_goes_drops_its_late_entries: no Metal bridge");
            return;
        };
        let _alone = crate::metal::queue::hold_late_alone();
        let at = Arc::as_ptr(&h) as usize;
        h.set(2, Entry::default(), true, None);
        drop(h);
        assert!(!LATE.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|e| e.heap == at), "no entry is left for a heap made at its address");
        let slots = LATE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!slots.iter().flatten().any(|((heap, _), _)| *heap == at));
    }

    /// A slot with a late entry to come, written again through each of the
    /// functions that write slots: the last entry is the one that stays.
    #[test]
    fn every_writer_of_slots_goes_behind_a_late_entry() {
        let Some(h) = MetalHeap::new(false, 1 << 11) else {
            println!("SKIPPED every_writer_of_slots_goes_behind_a_late_entry: no Metal bridge");
            return;
        };
        let alone = crate::metal::queue::hold_late_alone();
        // SAFETY: inside the entries.
        let read = |i: usize| unsafe { h.entries.add(i).read_volatile() };
        // SAFETY: a fresh allocation of ours.
        let data = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        crate::metal::memory::wrap(data as usize, 1 << 16);
        let place = crate::metal::memory::translate(data, 64).expect("wrapped");
        let first = [read(1), read(2), read(3)];
        for i in 1..4 {
            h.set(i, numbered(100), true, None);
        }
        // 1: the title clears it. 2: it is made from a view. 3: its wrap goes.
        h.clear_in_stripe(&mut h.slot_locks[0].lock().unwrap(), 1);
        let view = View::Constant(data, 256);
        let [i, generation] = super::super::inline::words(&view, false).expect("a constant buffer view named whole");
        let records = [[0u32; 4], [0; 4], [VIEW_TAG, i, generation, 0]];
        h.mirror(2, records[2].as_ptr() as u64);
        h.keys[3].store(7, Ordering::Release);
        h.slot_wraps[3].store(place.wrap_id, Ordering::Relaxed);
        h.slot_nulls[3].store(9, Ordering::Relaxed);
        h.note_use_chunk(place.wrap_id, 0);
        // The wrap's end (slot 2's too, so made again after).
        crate::metal::memory::unwrap(data as usize, 0);
        assert_eq!([read(1), read(2), read(3)], first, "nothing is written before the GPU writes it");
        drop(alone);
        submit_late();
        assert!((1..4).all(|i| settled(&h, i)));
        assert_eq!(read(1), unwritten(false), "cleared");
        assert_eq!(read(3), Entry { gpu: pages::null_gpu(false), view: 9, metadata: 0 }, "its wrap gone");
        assert_eq!((read(2).gpu, read(2).metadata), (pages::null_gpu(false), 0), "made, and its wrap gone");
        assert_eq!(h.keys[2].load(Ordering::Acquire), FORGOTTEN_KEY);
        assert_eq!(h.late_missed.load(Ordering::Relaxed), 0);
        // SAFETY: ours, no longer used.
        unsafe { VirtualFree(data as *mut _, 0, MEM_RELEASE) };
    }

    /// [`repoint`] (a promoted texture's old id) finds an entry wherever it
    /// waits: before a stream takes it, and in the staging memory of a stream
    /// not submitted yet; and [`sweep_shadows`]' look counts what waits.
    #[test]
    fn a_promoted_id_is_changed_where_it_waits() {
        let (Some(m), Some(h)) = (crate::metal::metal(), MetalHeap::new(false, 8)) else {
            println!("SKIPPED a_promoted_id_is_changed_where_it_waits: no Metal bridge");
            return;
        };
        let alone = crate::metal::queue::hold_late_alone();
        // SAFETY: inside the entries.
        let read = |i: usize| unsafe { h.entries.add(i).read_volatile() };
        // Ids no texture has.
        let (old, new, other) = (0xdead_0000_0001u64, 0xdead_0000_0002u64, 0xdead_0000_0003u64);
        let entry = |view: u64| Entry { gpu: 0, view, metadata: 0 };
        h.set(1, entry(old), true, None); // waits
        h.set(2, entry(old), true, None); // behind it another
        h.set(2, entry(other), false, None);
        let waits = |i: usize| {
            let mut views = Vec::new();
            h.waiting(i, |w| views.extend(w.waiting.iter().map(|w| w.entry.view)));
            views
        };
        assert_eq!((waits(1), waits(2), waits(3)), (vec![old], vec![old, other], vec![]));
        let ids = HashMap::from([(old, new)]);
        assert_eq!(repoint(&ids), 2);
        assert_eq!((waits(1), waits(2)), (vec![new], vec![new, other]), "changed before a stream has them, none added");
        // In a stream, not submitted yet.
        h.set(3, entry(old), true, None);
        let mut stream = crate::metal::Stream::default();
        let (staging, taken) = take_late(&mut stream);
        let staging = staging.expect("staging memory");
        assert!(repoint(&ids) >= 1);
        assert_eq!(waits(3), [new, new], "and one more entry, as the GPU may have read the first");
        let serial = m.submit(&mut stream).expect("submitted");
        late_queued(taken);
        assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "the GPU did not finish");
        assert_eq!((read(1), read(2), read(3)), (entry(new), entry(other), entry(new)), "the stream's copy was changed too");
        drop(staging);
        assert_eq!(waits(3), [new]);
        drop(alone);
        submit_late();
        assert!((1..4).all(|i| settled(&h, i)));
        assert_eq!(read(3), entry(new));
        assert_eq!(h.late_missed.load(Ordering::Relaxed), 0);
    }

    /// Submissions settled out of their order, or never sent: a slot ends with
    /// the last entry made, not with that of the last submission settled
    /// (found by review: the CPU wrote that one back).
    #[test]
    fn a_slot_keeps_its_last_entry_however_submissions_are_settled() {
        let (Some(m), Some(h)) = (crate::metal::metal(), MetalHeap::new(false, 8)) else {
            println!("SKIPPED a_slot_keeps_its_last_entry_however_submissions_are_settled: no Metal bridge");
            return;
        };
        let _alone = crate::metal::queue::hold_late_alone();
        // SAFETY: inside the entries.
        let read = |i: usize| unsafe { h.entries.add(i).read_volatile() };
        let missed = || h.late_missed.load(Ordering::Relaxed);
        // `entry` in a submission of its own, run if `sent`; what keeps its staging memory.
        let submitted = |i: u32, entry: Entry, sent: bool| {
            h.set(i, entry, true, None);
            let mut stream = crate::metal::Stream::default();
            let (staging, taken) = take_late(&mut stream);
            if sent {
                let serial = m.submit(&mut stream).expect("submitted");
                assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "the GPU did not finish");
            }
            late_queued(taken);
            staging.expect("staging memory")
        };
        let clear = |i: usize| h.late_bits[0].load(Ordering::Acquire) & 1 << i == 0;

        // Both run; the second's is settled first.
        let (first, second) = (submitted(1, numbered(10), true), submitted(1, numbered(20), true));
        drop(second);
        assert!(!clear(1), "the first is still to be settled");
        drop(first);
        assert!(clear(1));
        assert_eq!((read(1), missed()), (numbered(20), 0), "the last entry stays, and none was missed");

        // The second never runs, and goes before the first is settled; then after.
        let (first, second) = (submitted(2, numbered(10), true), submitted(2, numbered(20), false));
        drop(second);
        assert_eq!(read(2), numbered(10));
        drop(first);
        assert_eq!((read(2), missed()), (numbered(20), 1), "the CPU wrote what the GPU did not");
        let (first, second) = (submitted(3, numbered(10), true), submitted(3, numbered(20), false));
        drop(first);
        drop(second);
        assert_eq!((read(3), missed()), (numbered(20), 2));

        // As the first, its texture promoted between the two.
        let (old, new) = (0xdead_0000_0011u64, 0xdead_0000_0012u64);
        let view = |view: u64| Entry { gpu: 0, view, metadata: 0 };
        let (first, second) = (submitted(4, numbered(10), true), submitted(4, view(old), true));
        drop(second);
        repoint(&HashMap::from([(old, new)]));
        assert_eq!(read(4), view(new), "changed in the slot");
        let mut waits = 0;
        h.waiting(4, |w| waits = w.waiting.len());
        assert_eq!(waits, 1, "no copy of the first made to run after the second");
        drop(first);
        assert!(clear(4));
        assert_eq!((read(4), missed()), (view(new), 2), "the new id stays");
    }

    /// The order on the GPU: work submitted before a slot's late entry reads
    /// the old view, though it still runs when the entry is made, and work
    /// after reads the new one.
    #[test]
    fn work_submitted_before_a_late_entry_reads_the_old_one() {
        let name = "work_submitted_before_a_late_entry_reads_the_old_one";
        let (Some(m), Some(h)) = (crate::metal::metal().filter(|_| std::env::var_os("VICTORY_MSC_LIB").is_some()), MetalHeap::new(false, 8)) else {
            println!("SKIPPED {name}: no Metal bridge or converter");
            return;
        };
        let views = PastViews::new(m);
        let (.., pipeline, _) = past_views_program(m, true);
        let (data, out) = (views.memory[0], views.memory[1]);
        // Slots 1 and 3: typed views of 16 elements of `out`, from 0 and from 32. Slot 2: 16 dwords of `data`
        // from 0 (100 and on), and late from dword 16 (116 and on). (The strides are PastViews's: slot 3's too.)
        let typed = |first: u32| {
            let mut d = [0u32; 10];
            (d[0], d[1], d[2], d[4]) = (2, 1, first, 16);
            buffer_view(out, 1 << 16, Some(&d), true, &mut SlotMeta::default())
        };
        let raw = |first: u32| {
            let mut d = [0u32; 10];
            (d[0], d[1], d[4], d[6], d[8]) = (39, 1, first, 16, 1);
            buffer_view(data, 1 << 16, Some(&d), false, &mut SlotMeta::default())
        };
        // SAFETY: the strides table's fourth dword; the GPU is idle.
        unsafe { (views.memory[2] as *mut u32).add(3).write(16) };
        h.set(1, typed(0), false, None);
        h.set(3, typed(32), false, None);
        for round in 0..8 {
            let alone = crate::metal::queue::hold_late_alone();
            h.set(2, raw(0), false, None);
            // SAFETY: the GPU is idle; `out`'s 64 KiB.
            unsafe { std::slice::from_raw_parts_mut(out as *mut f32, 1 << 14) }.fill(-1.0);
            let dispatch = |s: &mut crate::metal::Stream, uav: u32| {
                s.dispatch(pipeline.handle, pipeline.threads, (h.handle(), 0), &views.arguments(uav, 2, 0, 0), [1, 1, 1]);
            };
            // Long: thousands of dispatches one after another, the last one's stores stay.
            let mut before = crate::metal::Stream::default();
            for _ in 0..4000 {
                dispatch(&mut before, 1);
                before.barrier();
            }
            let first = m.submit(&mut before).expect("submitted");
            h.set(2, raw(16), true, None);
            let running = m.completed() < first;
            let mut after = crate::metal::Stream::default();
            let (staging, taken) = take_late(&mut after);
            dispatch(&mut after, 3);
            let serial = m.submit(&mut after).expect("submitted");
            late_queued(taken);
            drop(alone);
            assert!(m.wait(serial, std::time::Duration::from_secs(20)) >= serial, "the GPU did not finish");
            assert_eq!(m.errors(), 0);
            drop(staging);
            // SAFETY: the GPU is done; inside `out`.
            let all = unsafe { std::slice::from_raw_parts(out as *const [f32; 4], 48) };
            for k in 0..16 {
                assert_eq!(all[k], [100.0 + k as f32; 4], "round {round}: before, element {k}");
                assert_eq!(all[32 + k], [116.0 + k as f32; 4], "round {round}: after, element {k}");
            }
            if round == 0 {
                println!("{name}: the first still ran when the entry was made: {running}");
            }
            assert!(settled(&h, 2));
        }
        assert_eq!(h.late_missed.load(Ordering::Relaxed), 0);
        m.release(pipeline.handle);
    }

    /// Submissions of several threads at once (`execute`): a slot's late
    /// entries are written in the order they were made, whoever takes them.
    #[test]
    fn threads_submitting_at_once_keep_a_slots_order() {
        let Some(h) = MetalHeap::new(false, 64) else {
            println!("SKIPPED threads_submitting_at_once_keep_a_slots_order: no Metal bridge");
            return;
        };
        let next = Mutex::new(1u64);
        let done = std::sync::atomic::AtomicBool::new(false);
        // SAFETY: inside the entries.
        let read = |i: usize| unsafe { h.entries.add(i).read_volatile() };
        h.set(9, numbered(0), false, None);
        std::thread::scope(|s| {
            let workers: Vec<_> = (0..4)
                .map(|t| {
                    let (h, next) = (&h, &next);
                    s.spawn(move || {
                        for k in 0..400u64 {
                            {
                                let mut n = next.lock().unwrap();
                                h.set(9, numbered(*n), (k + t) % 3 != 0, None);
                                *n += 1;
                            }
                            submit_late();
                        }
                    })
                })
                .collect();
            s.spawn(|| {
                let (mut seen, mut changes) = (0, 0);
                while !done.load(Ordering::Acquire) {
                    let now = read(9).gpu;
                    assert!(now >= seen, "entry {now} after {seen}");
                    changes += u32::from(now != seen);
                    seen = now;
                }
                println!("threads_submitting_at_once_keep_a_slots_order: {changes} changes seen");
            });
            for w in workers {
                w.join().unwrap();
            }
            let ended = settled(&h, 9);
            done.store(true, Ordering::Release);
            assert!(ended);
        });
        assert_eq!(read(9), numbered(1600), "the last one stays");
        assert_eq!(h.late_missed.load(Ordering::Relaxed), 0);
    }

    /// What the tests of `VICTORY_METAL_NOBOUNDS` run: programs of
    /// `test_programs::read_and_store` over a raw view of 16 dwords (100 and
    /// on, as floats; as many again and more lie past it) and a typed view
    /// of 16 elements, the fifth to the twentieth of `out`.
    struct PastViews {
        m: &'static crate::metal::Metal,
        memory: [u64; 4],
        heap: crate::metal::Wrapped,
        strides: crate::metal::Wrapped,
        layout: crate::pipeline::layout::Layout,
        user: Vec<victory_shader::emit::UserData>,
        threads: [u64; 3],
    }

    /// A pipeline of [`PastViews`]'s program, and the container it is of.
    fn past_views_program(m: &crate::metal::Metal, store_guard: bool) -> (victory_shader::emit::HostShader, crate::pipeline::layout::Layout, crate::metal::ComputePipeline, Vec<u8>) {
        use victory_shader::emit::root::{Visibility, with_root_signature};
        use victory_shader::emit::{Options, test_programs};
        let host = test_programs::read_and_store(Options { store_guard, ..Options::default() }).expect("translated");
        let layout = crate::pipeline::layout::layout(&[(&host, Visibility::All)], true, true);
        let container = with_root_signature(&host.dxil, &layout.root.for_stage(Visibility::All).serialize()).expect("root signature");
        let pipeline = m.compute_pipeline(&container).expect("pipeline");
        (host, layout, pipeline, container)
    }

    impl PastViews {
        fn new(m: &'static crate::metal::Metal) -> PastViews {
            // SAFETY: fresh allocations of ours.
            let alloc = || unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
            let memory @ [data, out, strides, heap] = [alloc(), alloc(), alloc(), alloc()];
            for at in [data, out] {
                crate::metal::memory::wrap(at as usize, 1 << 16);
                pages::name_buffer(at, 1 << 16);
            }
            for k in 0..64u64 {
                // SAFETY: inside `data`.
                unsafe { ((data + 4 * k) as *mut f32).write(100.0 + k as f32) };
            }
            // R32_TYPELESS, raw; R32G32B32A32_FLOAT.
            let (mut srv, mut uav) = ([0u32; 10], [0u32; 10]);
            (srv[0], srv[1], srv[6], srv[8]) = (39, 1, 16, 1);
            (uav[0], uav[1], uav[2], uav[4]) = (2, 1, 4, 16);
            let entries = [
                Entry::default(),
                buffer_view(out, 1 << 16, Some(&uav), true, &mut SlotMeta::default()),
                buffer_view(data, 1 << 16, Some(&srv), false, &mut SlotMeta::default()),
            ];
            assert_eq!((entries[1].metadata, entries[2].metadata), (256, 64));
            // SAFETY: the heap's first entries, and the view-stride table's.
            unsafe {
                std::ptr::copy_nonoverlapping(entries.as_ptr(), heap as *mut Entry, entries.len());
                (strides as *mut [u32; 3]).write([0, 16, 4]);
            }
            let (host, layout, pipeline, _) = past_views_program(m, true);
            m.release(pipeline.handle);
            PastViews {
                m,
                memory,
                heap: m.wrap(heap as *const u8, 1 << 16).expect("wrap the heap"),
                strides: m.wrap(strides as *const u8, 1 << 16).expect("wrap the strides"),
                layout,
                user: host.user_data,
                threads: pipeline.threads,
            }
        }

        /// The program's root arguments: its typed view at heap slot `uav`, its
        /// raw one at `srv`, read from byte `at` and stored from element `to`.
        fn arguments(&self, uav: u32, srv: u32, at: u32, to: u32) -> Vec<u8> {
            use victory_shader::emit::root::ParamKind;
            use victory_shader::native::RootType;
            let mut arguments = Vec::new();
            for param in &self.layout.root.params {
                match param.kind {
                    ParamKind::Constants { dwords } => {
                        let mut user = vec![0u32; dwords as usize];
                        for u in &self.user {
                            // (A table is its place in the title's heap: 32 bytes a slot.)
                            user[u.index as usize] = match (u.root, u.slot) {
                                (RootType::Table, 0) => uav * 32,
                                (RootType::Table, 1) => srv * 32,
                                (RootType::Constants, 2) => at,
                                (RootType::Constants, 3) => to,
                                other => panic!("{other:?}"),
                            };
                        }
                        arguments.extend(user.iter().flat_map(|v| v.to_le_bytes()));
                    }
                    _ => {
                        arguments.resize(arguments.len().next_multiple_of(8), 0);
                        arguments.extend(self.strides.gpu.to_le_bytes());
                    }
                }
            }
            arguments
        }

        /// The 48 elements of `out` from the typed view's first (its 16, then
        /// 32 past its end; -1 where nothing was stored), after a dispatch
        /// that reads from byte `at` and stores from element `to`.
        fn run(&self, pipeline: Handle, at: u32, to: u32) -> Vec<[f32; 4]> {
            let arguments = self.arguments(1, 2, at, to);
            let out = self.memory[1];
            // SAFETY: the GPU is idle; `out`'s 64 KiB.
            unsafe { std::slice::from_raw_parts_mut(out as *mut f32, 1 << 14) }.fill(-1.0);
            let mut s = crate::metal::Stream::default();
            s.dispatch(pipeline, self.threads, (self.heap.handle, 0), &arguments, [1, 1, 1]);
            let serial = self.m.submit(&mut s).expect("submit");
            assert!(self.m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "the GPU did not finish");
            assert_eq!(self.m.errors(), 0);
            // SAFETY: the GPU is done; inside `out`.
            let all = unsafe { std::slice::from_raw_parts(out as *const [f32; 4], 1 << 12) };
            assert!(all[..4].iter().chain(&all[52..]).all(|e| *e == [-1.0; 4]), "stored before the view or far past it");
            all[4..52].to_vec()
        }

        /// What [`PastViews::run`] is to give with its stores kept inside the
        /// view: 16 elements counted up from `from`, or of 0.
        fn want(from: Option<f32>) -> Vec<[f32; 4]> {
            (0..48).map(|k| if k < 16 { [from.map_or(0.0, |f| f + k as f32); 4] } else { [-1.0; 4] }).collect()
        }
    }

    impl Drop for PastViews {
        fn drop(&mut self) {
            for at in &self.memory[..2] {
                pages::buffer_released(*at, 1 << 16);
                crate::metal::memory::unwrap(*at as usize, 0);
            }
            self.m.release(self.heap.handle);
            self.m.release(self.strides.handle);
            for at in self.memory {
                // SAFETY: ours, no longer used.
                unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
            }
        }
    }

    /// `VICTORY_METAL_NOBOUNDS`: a pipeline's second one, of the same container
    /// without bounds checks, is another program (it reads past a view's end
    /// where the first reads 0), runs in the first one's place, and leaves
    /// other pipelines of that container as they are; and with
    /// `Options::store_guard` neither stores past a typed view's end, and both
    /// store all of it. (With `VICTORY_METAL_AB=bounds` in the shell: the
    /// first half, where the first runs.)
    #[test]
    fn a_pipeline_without_bounds_checks_reads_past_a_view_and_stores_inside_it() {
        let name = "a_pipeline_without_bounds_checks_reads_past_a_view_and_stores_inside_it";
        let Some(m) = crate::metal::metal().filter(|_| std::env::var_os("VICTORY_MSC_LIB").is_some()) else {
            println!("SKIPPED {name}: no Metal bridge or converter");
            return;
        };
        let views = PastViews::new(m);
        // Two pipelines of one container; the first gets one without checks.
        let (guarded, _, swapped, container) = past_views_program(m, true);
        let (.., checked, again) = past_views_program(m, true);
        assert!(container == again && swapped.handle != checked.handle);
        match m.without_bounds(&container, swapped.handle, 2, 0xA) {
            Ok(()) => {}
            // VICTORY_METAL_MSC_FLAGS without bit 1: both would be built alike, so there is no second one.
            Err(e) if e.contains("no bounds checks to leave out") => {
                assert_eq!(views.run(swapped.handle, 64, 0), views.run(checked.handle, 64, 0));
                println!("{name}: refused: {e}");
                return;
            }
            Err(e) => panic!("a pipeline without bounds checks: {e}"),
        }
        let (open, layout, bare, container) = past_views_program(m, false);
        assert!(guarded.dxil != open.dxil && layout == views.layout);
        m.without_bounds(&container, bare.handle, 2, 0xB).expect("a pipeline without bounds checks");
        for (label, pipeline) in [("with checks", checked.handle), ("without checks", swapped.handle)] {
            assert_eq!(views.run(pipeline, 0, 0), PastViews::want(Some(100.0)), "{label}: the whole view, and 16 stores past its end dropped");
            for far in [16, 1 << 20, u32::MAX - 31] {
                assert!(views.run(pipeline, 0, far).iter().all(|e| *e == [-1.0; 4]), "{label}: stores from element {far}");
            }
        }
        assert_eq!(views.run(checked.handle, 64, 0), PastViews::want(None), "with checks, reads past the end are 0");
        let half_a = std::env::var("VICTORY_METAL_AB").is_ok_and(|v| v == "bounds");
        assert_eq!(views.run(swapped.handle, 64, 0), PastViews::want((!half_a).then_some(116.0)), "without, what lies there");
        let past = views.run(bare.handle, 0, 0)[16..].iter().filter(|e| **e != [-1.0; 4]).count();
        println!("{name}: with neither checks nor the guard, {past} of 16 stores past the typed view's end were made");
        for p in [swapped.handle, checked.handle, bare.handle] {
            m.release(p);
        }
    }

    /// `VICTORY_METAL_NOBOUNDS_ALL` (`Options::store_guard_all`): atomics and
    /// byte and half stores through a raw view of 80 dwords change nothing
    /// past its end, with the converter's bounds checks and without, and all
    /// that lies inside; an atomic past it gives 0. Without the checks and
    /// the guard they do write past it.
    #[test]
    fn narrow_writes_and_atomics_without_bounds_checks_stay_inside_their_view() {
        use victory_shader::emit::root::{Visibility, with_root_signature};
        use victory_shader::emit::{Options, test_programs, test_programs::Narrow};
        let name = "narrow_writes_and_atomics_without_bounds_checks_stay_inside_their_view";
        let Some(m) = crate::metal::metal().filter(|_| std::env::var_os("VICTORY_MSC_LIB").is_some()) else {
            println!("SKIPPED {name}: no Metal bridge or converter");
            return;
        };
        if std::env::var("VICTORY_METAL_MSC_FLAGS").is_ok_and(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).is_ok_and(|f| f & 1 == 0)) {
            println!("SKIPPED {name}: the converter's mask leaves every bounds check out");
            return;
        }
        let mut views = PastViews::new(m);
        // (R32_TYPELESS, raw, at slot 3 of the heap.)
        let mut uav = [0u32; 10];
        (uav[0], uav[1], uav[4], uav[8]) = (39, 1, 80, 1);
        let entry = buffer_view(views.memory[1], 1 << 16, Some(&uav), true, &mut SlotMeta::default());
        // SAFETY: the heap's fourth entry, and the view-stride table's.
        unsafe {
            (views.memory[3] as *mut Entry).add(3).write(entry);
            (views.memory[2] as *mut u32).add(3).write(4);
        }
        // SAFETY: the GPU is idle when they are looked at; 128 dwords of 64 KiB, and the read view's 16.
        let (out, xs) = unsafe { (std::slice::from_raw_parts_mut(views.memory[1] as *mut u32, 128), std::slice::from_raw_parts_mut(views.memory[0] as *mut u32, 32)) };
        for (k, x) in xs.iter_mut().enumerate() {
            *x = 0x0A0B_0C01 + k as u32;
        }
        // (Threads 16 to 31 read past the read view: 0 with the checks, so only the first 16 count there.)
        let was = |k: usize| 0x1111_1111u32.wrapping_mul(k as u32 % 13 + 1);
        for which in [Narrow::Add, Narrow::Byte, Narrow::Half] {
            let mut escaped = 0;
            for (guard, checked) in [(true, true), (true, false), (false, false)] {
                let options = Options { store_guard: true, store_guard_all: guard, ..Options::default() };
                let host = test_programs::narrow_writes(which, options).expect("translated");
                let layout = crate::pipeline::layout::layout(&[(&host, Visibility::All)], true, true);
                let container = with_root_signature(&host.dxil, &layout.root.for_stage(Visibility::All).serialize()).expect("root signature");
                let made = if checked { m.compute_pipeline(&container) } else { m.compute_pipeline_unchecked(&container) };
                let pipeline = made.expect("pipeline").handle;
                (views.layout, views.user) = (layout, host.user_data);
                // Wholly inside, and from dword 72: threads 8 and on past the end.
                for first in [40usize, 72] {
                    for (k, v) in out.iter_mut().enumerate() {
                        *v = was(k);
                    }
                    let mut s = crate::metal::Stream::default();
                    let arguments = views.arguments(3, 2, 0, 4 * first as u32);
                    s.dispatch(pipeline, views.threads, (views.heap.handle, 0), &arguments, [1, 1, 1]);
                    let serial = m.submit(&mut s).expect("submit");
                    assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "the GPU did not finish");
                    assert_eq!(m.errors(), 0);
                    let label = format!("{which:?}, guard {guard}, checks {checked}, from dword {first}");
                    for t in 0..32usize {
                        let (at, x) = (first + t, if t < 16 || !checked { 0x0A0B_0C01 + t as u32 } else { 0 });
                        let written = match which {
                            Narrow::Add => was(at).wrapping_add(x),
                            Narrow::Byte => was(at) & !0xFF | x & 0xFF,
                            Narrow::Half => was(at) & !0xFFFF | x & 0xFFFF,
                        };
                        if at < 80 {
                            assert_eq!(out[at], written, "{label}: thread {t}");
                        } else if guard {
                            assert_eq!(out[at], was(at), "{label}: thread {t} wrote past the view");
                        } else {
                            escaped += u32::from(out[at] != was(at));
                        }
                        if which == Narrow::Add && (guard || at < 80) {
                            assert_eq!(out[t], if at < 80 { was(at) } else { 0 }, "{label}: what thread {t}'s atomic gave");
                        }
                    }
                }
                m.release(pipeline);
            }
            println!("{name}: {which:?}: with neither checks nor the guard {escaped} of 24 writes past the view were made");
            assert!(escaped > 0, "{which:?}: nothing to guard against");
        }
    }

    /// `VICTORY_LOOP_CONSTANTS` (`Options::loop_constants`): a program whose
    /// loop reads constants gives the same with them read once a group: from
    /// the view, from an address read from it, and past its end in a branch
    /// taken once (0, and no fault, also where the branch is never taken and
    /// for a null view).
    #[test]
    fn constants_shared_by_a_group_are_those_the_loop_read() {
        use victory_shader::emit::root::{Visibility, with_root_signature};
        use victory_shader::emit::{Options, test_programs};
        let name = "constants_shared_by_a_group_are_those_the_loop_read";
        let Some(m) = crate::metal::metal().filter(|_| std::env::var_os("VICTORY_MSC_LIB").is_some()) else {
            println!("SKIPPED {name}: no Metal bridge or converter");
            return;
        };
        let views = PastViews::new(m);
        let made = [false, true].map(|loop_constants| {
            let host = test_programs::loop_constants(Options { loop_constants, store_guard: true, ..Options::default() }).expect("translated");
            let layout = crate::pipeline::layout::layout(&[(&host, Visibility::All)], true, true);
            assert!(layout == views.layout);
            let container = with_root_signature(&host.dxil, &layout.root.for_stage(Visibility::All).serialize()).expect("root signature");
            (host.dxil, m.compute_pipeline(&container).expect("pipeline").handle)
        });
        let shares = |dxil: &[u8]| dxil.windows(8).any(|w| w == b"loop_con") || made[0].0.len() < dxil.len();
        assert!(made[0].0 != made[1].0 && shares(&made[1].0), "nothing was shared");
        let mut random = 0x1234_5679u32;
        for round in 0..64 {
            for k in 0..64u64 {
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                let value = if k == 15 { (random >> 8) % 20 * 4 } else { (random as i32 as f32 / 65536.0).to_bits() };
                // SAFETY: the GPU is idle; inside `data`.
                unsafe { ((views.memory[0] + 4 * k) as *mut u32).write(value) };
            }
            let [plain, shared] = [0, 1].map(|k: usize| views.run(made[k].1, 0, 0));
            // On the CPU, as the program does it.
            // SAFETY: as above.
            let data = |byte: u32| if byte < 64 { unsafe { ((views.memory[0] + u64::from(byte)) as *const f32).read() } } else { 0.0 };
            // SAFETY: as above.
            let far = unsafe { ((views.memory[0] + 60) as *const u32).read() } + 4;
            for (t, (p, s)) in plain.iter().zip(&shared).enumerate().take(16) {
                let mut want = t as f32;
                for pass in 0..5 {
                    (0..24u32).for_each(|k| want = 0.5 * want + data(4 * (k % 15)));
                    want += data(far);
                    if pass == 3 {
                        want = 0.5 * want + 0.0;
                    }
                }
                assert_eq!(p, s, "round {round}, thread {t}");
                assert!((p[0] - want).abs() <= want.abs() * 1e-5 + 1e-2, "round {round}, thread {t}: {} and not {want}", p[0]);
            }
        }
        // A null view: zeros throughout, and the GPU goes on.
        // SAFETY: the GPU is idle; the heap's third entry, put back below.
        let entry = unsafe { (views.memory[3] as *mut Entry).add(2).replace(Entry { gpu: pages::null_gpu(false), ..Entry::default() }) };
        assert_eq!(views.run(made[0].1, 0, 0), views.run(made[1].1, 0, 0), "a null view");
        // SAFETY: as above.
        unsafe { (views.memory[3] as *mut Entry).add(2).write(entry) };
        let arguments = views.arguments(1, 2, 0, 0);
        let mut took = [Vec::new(), Vec::new()];
        for k in 0..24 {
            let which = (k + k / 2) % 2;
            let mut s = crate::metal::Stream::default();
            s.dispatch(made[which].1, views.threads, (views.heap.handle, 0), &arguments, [4096, 16, 1]);
            let start = std::time::Instant::now();
            let serial = m.submit(&mut s).expect("submit");
            assert!(m.wait(serial, std::time::Duration::from_secs(20)) >= serial);
            took[which].push(start.elapsed().as_secs_f64() * 1e3);
        }
        assert_eq!(m.errors(), 0);
        let [plain, shared] = took.map(|mut v| {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        });
        println!("{name}: 65,536 groups of 32 threads: read in the loop {plain:.2} ms, shared {shared:.2} ms");
        for (_, p) in made {
            m.release(p);
        }
    }

    /// `VICTORY_NOFENCE` (`Options::own_reads`): a program that reads a texture
    /// it writes gives the same texels with its first read through a
    /// read-only view of the same descriptor, and its read after the write
    /// still sees that write.
    #[test]
    fn a_texture_read_before_it_is_written_reads_the_same_without_a_fence() {
        use victory_shader::emit::root::{Param, ParamKind, RootLayout, Visibility, with_root_signature};
        use victory_shader::emit::test_programs;
        let name = "a_texture_read_before_it_is_written_reads_the_same_without_a_fence";
        let Some(m) = crate::metal::metal().filter(|_| std::env::var_os("VICTORY_MSC_LIB").is_some()) else {
            println!("SKIPPED {name}: no Metal bridge or converter");
            return;
        };
        let layout = RootLayout {
            params: vec![Param { kind: ParamKind::Constants { dwords: 4 }, register: 0, space: 0, visibility: Visibility::All }],
            samplers: Vec::new(),
            flags: RootLayout::flags_for(true),
        };
        let programs = [false, true].map(|own| test_programs::reads_its_own_texture(own));
        assert!(programs[0] != programs[1], "the read went nowhere else");
        let pipelines = programs.map(|p| m.compute_pipeline(&with_root_signature(&p, &layout.serialize()).expect("root signature")).expect("pipeline"));
        const N: usize = 64;
        // SAFETY: a fresh allocation of ours, of a heap's first entries.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        let heap = m.wrap(at as *const u8, 1 << 16).expect("wrap the heap");
        let (from, out) = (m.new_buffer(1 << 20).expect("buffer"), m.new_buffer(1 << 20).expect("buffer"));
        // SAFETY: both hold 64 x 64 texels of 16 bytes three times; the GPU is idle when they are looked at.
        let (given, got) = unsafe { (std::slice::from_raw_parts_mut(from.cpu as *mut f32, N * N * 4), std::slice::from_raw_parts(out.cpu as *const f32, 3 * N * N * 4)) };
        let textures = [(); 3].map(|_| crate::metal::texture::texture(crate::resource::test_texture_written(N as u64, N as u32, 2)).expect("a texture"));
        // (The bridge's own converter flags have every 2D texture read as an
        // array, 0x200; those the title runs with, 0x487, do not.)
        let flags = std::env::var("VICTORY_METAL_MSC_FLAGS").ok().and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok());
        let kind = if flags.is_none_or(|f| f & 0x200 != 0) { crate::metal::texture::kind::TWO_ARRAY } else { crate::metal::texture::kind::TWO };
        for (k, t) in textures.iter().enumerate() {
            let view = t.view((t.format, kind, 0, 1, 0, 1, 0)).expect("a view");
            let entry = Entry { gpu: 0, view: view.resource_id, metadata: 0 };
            // SAFETY: entries 1 to 3 of the heap.
            unsafe { (at as *mut Entry).add(k + 1).write(entry) };
        }
        let mut random = 0x1357_2468u32;
        for round in 0..20 {
            for v in given.iter_mut() {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *v = (random >> 12) as f32 / 64.0;
            }
            let results = [0, 1].map(|k: usize| {
                let mut s = crate::metal::Stream::default();
                let (row, image, size) = (16 * N as u64, (16 * N * N) as u64, [N as u32, N as u32, 1]);
                s.upload(from.handle, 0, row, image, textures[1].handle, 0, 0, [0; 3], size);
                s.dispatch(pipelines[k].handle, pipelines[k].threads, (heap.handle, 0), &[0; 16], [N as u32 / 8, N as u32 / 8, 1]);
                s.barrier();
                for (i, t) in textures.iter().enumerate() {
                    s.download(t.handle, 0, 0, [0; 3], size, out.handle, i as u64 * image, row, image);
                }
                let serial = m.submit(&mut s).expect("submit");
                assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "{name}: the GPU did not finish");
                assert_eq!(m.errors(), 0, "{name}: GPU errors");
                got.to_vec()
            });
            for (i, old) in given.iter().enumerate() {
                let place = [i / 4 % N, i / 4 / N, i / 4 % N, i / 4 / N][i % 4] as f32;
                let new = 0.5 * old + place;
                for (k, r) in results.iter().enumerate() {
                    let of = |t: usize| r[t * N * N * 4 + i];
                    assert_eq!([of(0), of(1), of(2)], [place, new, old + new], "round {round}, program {k}, value {i}");
                }
            }
        }
        for p in pipelines {
            m.release(p.handle);
        }
        for h in [from.handle, out.handle, heap.handle] {
            m.release(h);
        }
    }

    /// What a compute program writes to an R8G8B8A8_UNORM texture is D3D12's:
    /// a NaN 0, past 1 the most, below 0 nothing. With
    /// `VICTORY_MSC_STAGE_FLAGS=1` only `VICTORY_MSC_COMPUTE_UNORM=1` asks the
    /// converter for it; without, this says what the GPU makes of them.
    #[test]
    fn what_compute_writes_to_a_normalized_texture_is_held_to_it() {
        use victory_shader::emit::root::{Param, ParamKind, RootLayout, Visibility, with_root_signature};
        let name = "what_compute_writes_to_a_normalized_texture_is_held_to_it";
        let Some(m) = crate::metal::metal().filter(|_| std::env::var_os("VICTORY_MSC_LIB").is_some()) else {
            println!("SKIPPED {name}: no Metal bridge or converter");
            return;
        };
        let on = |name: &str| std::env::var(name).is_ok_and(|v| v == "1");
        let asked = !on("VICTORY_MSC_STAGE_FLAGS") || on("VICTORY_MSC_COMPUTE_UNORM");
        let layout = RootLayout {
            params: vec![Param { kind: ParamKind::Constants { dwords: 4 }, register: 0, space: 0, visibility: Visibility::All }],
            samplers: Vec::new(),
            flags: RootLayout::flags_for(true),
        };
        let program = victory_shader::emit::test_programs::reads_its_own_texture(false);
        let pipeline = m.compute_pipeline(&with_root_signature(&program, &layout.serialize()).expect("root signature")).expect("pipeline");
        // SAFETY: a fresh allocation of ours, of a heap's first entries.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        let heap = m.wrap(at as *const u8, 1 << 16).expect("wrap the heap");
        let (from, out) = (m.new_buffer(1 << 16).expect("buffer"), m.new_buffer(1 << 16).expect("buffer"));
        const N: u32 = 64;
        // The third texture, normalized, takes 1.5 of what the second held and
        // the place (its `old` plus half of it plus (x, y, x, y)).
        let textures = [2, 2, 28].map(|format| crate::metal::texture::texture(crate::resource::test_texture_written(N.into(), N, format)).expect("a texture"));
        let flags = std::env::var("VICTORY_METAL_MSC_FLAGS").ok().and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok());
        let kind = if flags.is_none_or(|f| f & 0x200 != 0) { crate::metal::texture::kind::TWO_ARRAY } else { crate::metal::texture::kind::TWO };
        for (k, t) in textures.iter().enumerate() {
            let view = t.view((t.format, kind, 0, 1, 0, 1, 0)).expect("a view");
            // SAFETY: entries 1 to 3 of the heap.
            unsafe { (at as *mut Entry).add(k + 1).write(Entry { gpu: 0, view: view.resource_id, metadata: 0 }) };
        }
        let cases = [(f32::NAN, 0u8), (-f32::NAN, 0), (4.0 / 3.0, 255), (2.0, 255), (f32::INFINITY, 255), (-1.0, 0), (f32::NEG_INFINITY, 0), (0.0, 0)];
        // The first row's texels alone: the place is (x, 0).
        // SAFETY: the GPU is idle; the first row's 64 texels of 16 bytes.
        let given = unsafe { std::slice::from_raw_parts_mut(from.cpu as *mut [f32; 4], N as usize) };
        for (x, v) in given.iter_mut().enumerate() {
            *v = [0.0, cases[x % cases.len()].0, 0.0, cases[x % cases.len()].0];
        }
        let (row, size) = (16 * u64::from(N), [N, 1, 1]);
        let mut s = crate::metal::Stream::default();
        s.upload(from.handle, 0, row, row, textures[1].handle, 0, 0, [0; 3], size);
        s.dispatch(pipeline.handle, pipeline.threads, (heap.handle, 0), &[0; 16], [N / 8, 1, 1]);
        s.barrier();
        s.download(textures[2].handle, 0, 0, [0; 3], size, out.handle, 0, 256, 256);
        let serial = m.submit(&mut s).expect("submit");
        assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "{name}: the GPU did not finish");
        assert_eq!(m.errors(), 0, "{name}: GPU errors");
        // SAFETY: the GPU is done; 64 texels of 4 bytes.
        let got = unsafe { std::slice::from_raw_parts(out.cpu as *const [u8; 4], N as usize) };
        let wrong: Vec<_> = got.iter().enumerate().filter(|(x, t)| [t[1], t[3]] != [cases[x % cases.len()].1; 2]).map(|(x, t)| (cases[x % cases.len()].0, [t[1], t[3]])).collect();
        println!("{name}: asked of the converter: {asked}; other than D3D12's: {wrong:?}");
        assert!(wrong.is_empty() || !asked, "{wrong:?}");
        m.release(pipeline.handle);
        for h in [from.handle, out.handle, heap.handle] {
            m.release(h);
        }
    }

    /// `VICTORY_METAL_NOBOUNDS_ALL`: writes to textures are not guarded as
    /// those to buffers are. A program built without the converter's bounds
    /// checks, run over more threads than its textures have texels, writes
    /// through views of a second level: past the level's edge, and past the
    /// whole texture's. What is asked of Metal: the level is written as far as
    /// it goes, the level above it and a texture beside it stay as they were,
    /// and no command buffer fails. (Not promised by a document: this says
    /// what the GPU here does. Review of 17 December.)
    #[test]
    fn texture_writes_past_a_level_without_bounds_checks_change_nothing_else() {
        use victory_shader::emit::root::{Param, ParamKind, RootLayout, Visibility, with_root_signature};
        let name = "texture_writes_past_a_level_without_bounds_checks_change_nothing_else";
        let Some(m) = crate::metal::metal().filter(|_| std::env::var_os("VICTORY_MSC_LIB").is_some()) else {
            println!("SKIPPED {name}: no Metal bridge or converter");
            return;
        };
        let flags = std::env::var("VICTORY_METAL_MSC_FLAGS").ok().and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok());
        if flags.is_some_and(|f| f & 1 == 0) {
            println!("SKIPPED {name}: the converter's mask leaves every bounds check out");
            return;
        }
        let layout = RootLayout {
            params: vec![Param { kind: ParamKind::Constants { dwords: 4 }, register: 0, space: 0, visibility: Visibility::All }],
            samplers: Vec::new(),
            flags: RootLayout::flags_for(true),
        };
        let program = victory_shader::emit::test_programs::reads_its_own_texture(false);
        let container = with_root_signature(&program, &layout.serialize()).expect("root signature");
        // SAFETY: a fresh allocation of ours, of a heap's first entries.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        let heap = m.wrap(at as *const u8, 1 << 16).expect("wrap the heap");
        // 64 x 64 and 32 x 32, of RGBA32F: the program's three through their second levels, and one beside them.
        const N: usize = 64;
        let (from, out) = (m.new_buffer(1 << 20).expect("buffer"), m.new_buffer(8 << 20).expect("buffer"));
        let textures = [(); 4].map(|_| crate::metal::texture::texture(crate::resource::test_texture_written_mips(N as u64, N as u32, 2, 2)).expect("a texture"));
        let kind = if flags.is_none_or(|f| f & 0x200 != 0) { crate::metal::texture::kind::TWO_ARRAY } else { crate::metal::texture::kind::TWO };
        for (k, t) in textures[..3].iter().enumerate() {
            let view = t.view((t.format, kind, 1, 1, 0, 1, 0)).expect("a view of the second level");
            // SAFETY: entries 1 to 3 of the heap.
            unsafe { (at as *mut Entry).add(k + 1).write(Entry { gpu: 0, view: view.resource_id, metadata: 0 }) };
        }
        // What every level holds before: 7 and its place in the buffer.
        // SAFETY: the GPU is idle when they are looked at; 64 x 64 texels of 16 bytes, and five such images.
        let (given, got) = unsafe { (std::slice::from_raw_parts_mut(from.cpu as *mut f32, N * N * 4), std::slice::from_raw_parts(out.cpu as *const f32, 8 * N * N * 4)) };
        for (i, v) in given.iter_mut().enumerate() {
            *v = 7.0 + (i % 4096) as f32;
        }
        let image = |level: u32| (16 * (N as u64 >> level), 16 * ((N * N) as u64 >> (2 * level)), [N as u32 >> level, N as u32 >> level, 1]);
        for (checked, pipeline) in [(true, m.compute_pipeline(&container)), (false, m.compute_pipeline_unchecked(&container))] {
            let pipeline = pipeline.expect("pipeline");
            let mut s = crate::metal::Stream::default();
            for t in &textures {
                for level in 0..2 {
                    let (row, bytes, size) = image(level);
                    s.upload(from.handle, 0, row, bytes, t.handle, level, 0, [0; 3], size);
                }
            }
            s.barrier();
            // 80 x 80 threads over levels of 32 x 32, in textures of 64 x 64.
            s.dispatch(pipeline.handle, pipeline.threads, (heap.handle, 0), &[0; 16], [10, 10, 1]);
            s.barrier();
            for (i, t) in textures.iter().enumerate() {
                for level in 0..2 {
                    let (row, bytes, size) = image(level);
                    s.download(t.handle, level, 0, [0; 3], size, out.handle, (2 * i as u64 + u64::from(level)) * image(0).1, row, bytes);
                }
            }
            let serial = m.submit(&mut s).expect("submit");
            assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "{name}: the GPU did not finish");
            let errors = m.errors();
            let texel = |texture: usize, level: usize, x: usize, y: usize| -> [f32; 4] {
                let at = (2 * texture + level) * N * N * 4 + (y * (N >> level) + x) * 4;
                [got[at], got[at + 1], got[at + 2], got[at + 3]]
            };
            let before = |level: usize, x: usize, y: usize| -> [f32; 4] { std::array::from_fn(|c| given[(y * (N >> level) + x) * 4 + c]) };
            // The levels above the written ones, and the texture beside them.
            let mut changed = 0;
            for texture in 0..4 {
                for level in 0..2 {
                    if texture < 3 && level == 1 {
                        continue;
                    }
                    for y in 0..N >> level {
                        for x in 0..N >> level {
                            changed += usize::from(texel(texture, level, x, y) != before(level, x, y));
                        }
                    }
                }
            }
            // The written levels, all of them.
            let mut wrong = 0;
            for y in 0..N / 2 {
                for x in 0..N / 2 {
                    let place = [x as f32, y as f32, x as f32, y as f32];
                    let old = before(1, x, y);
                    let new: [f32; 4] = std::array::from_fn(|c| 0.5 * old[c] + place[c]);
                    let sum: [f32; 4] = std::array::from_fn(|c| old[c] + new[c]);
                    wrong += usize::from([texel(0, 1, x, y), texel(1, 1, x, y), texel(2, 1, x, y)] != [place, new, sum]);
                }
            }
            println!("{name}: bounds checks {checked}: {changed} texels changed outside the levels written, {wrong} wrong inside them, GPU errors {errors}");
            assert_eq!((changed, wrong, errors), (0, 0, 0), "bounds checks {checked}");
            m.release(pipeline.handle);
        }
        for h in [from.handle, out.handle, heap.handle] {
            m.release(h);
        }
    }

    /// A view the program reads in a branch alone, which no run takes: its
    /// slot is as the title left it, here a texture's, with a least level
    /// above 0, which as a buffer's words are some bytes at address 0. The
    /// reads stay in the branch (`bitcode::loop_constants`' own tests see to
    /// where); here the rest is shared, gives the same, and the GPU goes on.
    /// (An M1 Max gives zeros for a read through such a slot, at any address
    /// tried up to 256 MiB, and no error, 17 Dec 2026; that is not promised.)
    #[test]
    fn a_stale_texture_behind_a_branch_is_not_read_for_the_group() {
        use victory_shader::emit::root::{Visibility, with_root_signature};
        use victory_shader::emit::{Options, test_programs};
        let name = "a_stale_texture_behind_a_branch_is_not_read_for_the_group";
        let Some(m) = crate::metal::metal().filter(|_| std::env::var_os("VICTORY_MSC_LIB").is_some()) else {
            println!("SKIPPED {name}: no Metal bridge or converter");
            return;
        };
        let views = PastViews::new(m);
        let args = crate::metal::TextureArgs { kind: 2, format: 70, width: 64, height: 64, depth: 1, layers: 1, levels: 7, samples: 1, usage: 1, storage: 2, ..Default::default() };
        let texture = m.texture(args).expect("a texture");
        // SAFETY: the GPU is idle; the heap's fourth entry, after the raw view's.
        unsafe { (views.memory[3] as *mut Entry).add(3).write(Entry { gpu: 0, view: texture.resource_id, metadata: u64::from(2.5f32.to_bits()) }) };
        for k in 0..16u64 {
            // SAFETY: inside `data`.
            unsafe { ((views.memory[0] + 4 * k) as *mut u32).write(if k == 15 { 8 } else { (k as f32 * 1.25).to_bits() }) };
        }
        let made = [false, true].map(|loop_constants| {
            let host = test_programs::loop_constants_and_a_stale_view(Options { loop_constants, store_guard: true, ..Options::default() }).expect("translated");
            let layout = crate::pipeline::layout::layout(&[(&host, Visibility::All)], true, true);
            assert!(layout == views.layout);
            let container = with_root_signature(&host.dxil, &layout.root.for_stage(Visibility::All).serialize()).expect("root signature");
            (host.dxil, m.compute_pipeline(&container).expect("pipeline").handle)
        });
        assert!(made[0].0 != made[1].0, "nothing was shared");
        let errors = m.errors();
        let [plain, shared] = [0, 1].map(|k: usize| views.run(made[k].1, 0, 0));
        assert_eq!(plain, shared);
        assert!(plain[0][0] != 0.0 && plain[0] != [-1.0; 4]);
        assert_eq!(m.errors(), errors);
        for (_, p) in made {
            m.release(p);
        }
        m.release(texture.handle);
    }

    /// `VICTORY_METAL_AB=rcp` and `=loops` over its windows: a program with a
    /// second pipeline of another container runs as the first in one half and
    /// as the second in the other, in turn; released, it leaves the others'.
    #[test]
    #[ignore = "22 seconds; needs VICTORY_METAL_AB=loops or rcp, VICTORY_METAL_GPU_TIMES=1"]
    fn the_halves_of_a_run_of_two_translations_take_turns() {
        use victory_shader::emit::root::{Visibility, with_root_signature};
        use victory_shader::emit::{Options, test_programs};
        let which = match std::env::var("VICTORY_METAL_AB").as_deref() {
            Ok("rcp") => crate::mac_switches::Second::Rcp,
            Ok("loops") => crate::mac_switches::Second::Loops,
            _ => panic!("VICTORY_METAL_AB"),
        };
        let m = crate::metal::metal().expect("the bridge");
        let views = PastViews::new(m);
        let host = test_programs::reciprocals(0, Options { store_guard: true, ..Options::default() }).expect("translated");
        let second = with_root_signature(&host.dxil, &views.layout.root.for_stage(Visibility::All).serialize()).expect("root signature");
        // (Many others in the table, one of them gone.)
        let others: Vec<Handle> = (0..40).map(|_| past_views_program(m, true).2.handle).collect();
        others.iter().for_each(|&p| m.second_pipeline(&second, p, which, 0xB, false).expect("a second pipeline"));
        let (.., first, _) = past_views_program(m, true);
        m.time_chain(first.handle, 1);
        m.second_pipeline(&second, first.handle, which, 0xA, false).expect("a second pipeline");
        m.release(others[7]);
        let alone = past_views_program(m, true).2.handle;
        let mut pulled = crate::metal::pull_merge_tests::Pulled::new(m);
        let (mut halves, mut steps) = (Vec::new(), 0u32);
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(22) {
            pulled.step();
            let got = views.run(first.handle, 0, 0);
            let half = match got[2] {
                [102.0, 102.0, 102.0, 102.0] => 'A',
                [102.0, r, _, 102.0] if (r - 1.0 / 102.0).abs() < 1e-6 => 'B',
                other => panic!("step {steps}: {other:?}"),
            };
            assert_eq!(views.run(alone, 0, 0)[2], [102.0; 4], "a program with no second one");
            if steps % 50 == 0 {
                views.run(others[20], 0, 0);
            }
            if halves.last().is_none_or(|&(h, _)| h != half) {
                halves.push((half, start.elapsed().as_millis()));
            }
            steps += 1;
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        println!("{steps} steps; halves from (ms): {halves:?}");
        assert!(halves.len() >= 3 && halves[0].0 == 'A', "both changes came");
    }

    /// `VICTORY_MED3_NAN=1` (`Options::med3_nan`) with the host's own
    /// medians, as Metal compiles them: of a NaN the least of the others in
    /// every order, of numbers the median; and 1 over the greater of +0 and
    /// -0 is +inf, over the lesser -inf.
    #[test]
    fn a_median_of_a_nan_is_the_least_and_a_zero_keeps_its_sign() {
        use victory_shader::emit::root::{Visibility, with_root_signature};
        use victory_shader::emit::{Options, test_programs, test_programs::Medians};
        let name = "a_median_of_a_nan_is_the_least_and_a_zero_keeps_its_sign";
        let Some(m) = crate::metal::metal().filter(|_| std::env::var_os("VICTORY_MSC_LIB").is_some()) else {
            println!("SKIPPED {name}: no Metal bridge or converter");
            return;
        };
        let views = PastViews::new(m);
        let xs: [f32; 16] = [
            f32::NAN, -f32::NAN, 0.0, -0.0, 1.0, -1.0, 65504.0, 1.0e9, -1.0e9, f32::INFINITY, f32::NEG_INFINITY, 12.5, 39.0, 41.0, 100.0, f32::NAN,
        ];
        // SAFETY: the GPU is idle; the raw view's 16 dwords.
        unsafe { std::ptr::copy_nonoverlapping(xs.as_ptr(), views.memory[0] as *mut f32, 16) };
        let of = |x: f32, a: f32, b: f32| if x.is_nan() { a.min(b) } else { x.clamp(a.min(b), a.max(b)) };
        for which in [Medians::Between, Medians::BetweenTurned, Medians::Unknown, Medians::Zeros] {
            let options = Options { host_daz: true, fast_minmax: true, med3_nan: true, store_guard: true, ..Options::default() };
            let host = test_programs::medians(which, options).expect("translated");
            let layout = crate::pipeline::layout::layout(&[(&host, Visibility::All)], true, true);
            assert!(layout == views.layout);
            let container = with_root_signature(&host.dxil, &layout.root.for_stage(Visibility::All).serialize()).expect("root signature");
            let pipeline = m.compute_pipeline(&container).expect("pipeline").handle;
            for (t, (&x, [_, got @ ..])) in xs.iter().zip(&views.run(pipeline, 0, 0)).enumerate() {
                match which {
                    Medians::Zeros if x == 0.0 => {
                        let least = if x.is_sign_negative() { f32::NEG_INFINITY } else { f32::INFINITY };
                        assert_eq!(got[..2], [f32::INFINITY, least], "{x:?}");
                    }
                    Medians::Zeros => {}
                    Medians::Unknown => assert_eq!(*got, [of(x, t as f32, 40.0); 3], "{x:?}, {t} and 40"),
                    _ => assert_eq!(*got, [of(x, 0.0, 65504.0); 3], "{which:?} of {x:?}"),
                }
            }
            m.release(pipeline);
        }
    }

    /// `VICTORY_RCP_FAST=1` (`Options::rcp_fast`): the reciprocals of a
    /// translated program, as Metal compiles it, beside the exact ones and
    /// beside the console's bound (one unit in the last place of the exact
    /// result): infinities for zeros with their sign, zeros for infinities
    /// with theirs, NaN for NaN; and what a chain of them costs.
    #[test]
    fn fast_reciprocals_keep_zeros_infinities_and_signs() {
        use victory_shader::emit::root::{Visibility, with_root_signature};
        use victory_shader::emit::{Options, test_programs};
        let name = "fast_reciprocals_keep_zeros_infinities_and_signs";
        let Some(m) = crate::metal::metal().filter(|_| std::env::var_os("VICTORY_MSC_LIB").is_some()) else {
            println!("SKIPPED {name}: no Metal bridge or converter");
            return;
        };
        let views = PastViews::new(m);
        let make = |fast: bool, chain: usize| {
            let host = test_programs::reciprocals(chain, Options { rcp_fast: fast, store_guard: true, ..Options::default() }).expect("translated");
            let layout = crate::pipeline::layout::layout(&[(&host, Visibility::All)], true, true);
            assert!(layout == views.layout);
            let container = with_root_signature(&host.dxil, &layout.root.for_stage(Visibility::All).serialize()).expect("root signature");
            (host.dxil, m.compute_pipeline(&container).expect("pipeline").handle)
        };
        let ((exact_dxil, exact), (fast_dxil, fast)) = (make(false, 1), make(true, 1));
        assert!(exact_dxil != fast_dxil);
        let ulps = |a: f32, b: f32| (a.to_bits() as i32).abs_diff(b.to_bits() as i32);
        let (mut worst, mut count) = ([0u32; 2], 0u32);
        let mut random = 0x9E37_79B9u32;
        for round in 0..256 {
            let xs: [f32; 16] = std::array::from_fn(|k| match (round, k) {
                (0, 0..16) => [
                    0.0, -0.0, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, 1.0, -1.0, 2.0, 3.0, -3.0, 1.0e-30, -1.0e30, f32::MIN_POSITIVE, -f32::MIN_POSITIVE, 8.0e37, 0.1,
                ][k],
                _ => {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    // Any sign and bits, the exponents whose reciprocal is no denormal.
                    f32::from_bits(random & 0x807F_FFFF | (2 + (random >> 23) % 250) << 23)
                }
            });
            // SAFETY: the GPU is idle; the raw view's 16 dwords.
            unsafe { std::ptr::copy_nonoverlapping(xs.as_ptr(), views.memory[0] as *mut f32, 16) };
            for (which, pipeline) in [exact, fast].into_iter().enumerate() {
                let got = views.run(pipeline, 0, 0);
                for (x, [read, rcp, iflag, _]) in xs.iter().zip(&got) {
                    let want = 1.0 / x;
                    for r in [rcp, iflag] {
                        if x.is_nan() {
                            assert!(read.is_nan() && r.is_nan(), "{x}: {r}");
                        } else if *x == 0.0 || x.is_infinite() {
                            assert_eq!(r.to_bits(), want.to_bits(), "1 / {x:?} is {r:?}");
                        } else {
                            assert_eq!(r.is_sign_negative(), x.is_sign_negative(), "1 / {x:?} is {r:?}");
                            worst[which] = worst[which].max(ulps(*r, want));
                            count += 1;
                        }
                    }
                }
            }
        }
        // Denormal operands, and operands whose reciprocal is one: what the
        // exact division gives on this GPU, the fast one gives.
        let edges: [f32; 16] = [
            1.0e-40, -1.0e-40, 1.0e-45, -1.0e-45, 1.1e-38, -1.1e-38, 2.0e-39, -2.0e-39, 1.0e38, -1.0e38, 2.0e38, -2.0e38, f32::MAX, f32::MIN, 8.6e37, 1.7e38,
        ];
        // SAFETY: as above.
        unsafe { std::ptr::copy_nonoverlapping(edges.as_ptr(), views.memory[0] as *mut f32, 16) };
        let [of_exact, of_fast] = [exact, fast].map(|p| views.run(p, 0, 0));
        for ((x, e), f) in edges.iter().zip(&of_exact).zip(&of_fast) {
            println!("{name}: 1 / {x:e}: exact {:e}, fast {:e}", e[1], f[1]);
            assert_eq!((e[1].to_bits(), e[2].to_bits()), (f[1].to_bits(), f[2].to_bits()), "1 / {x:e}");
        }
        println!("{name}: of {count}, the farthest from 1 / x in units of the last place: exact {}, fast {}", worst[0], worst[1]);
        assert!(worst[0] <= 1 && worst[1] <= 2, "{worst:?}");
        for p in [exact, fast] {
            m.release(p);
        }
        // What they cost: 512 in a row a thread.
        let chains = [make(false, 512).1, make(true, 512).1];
        let arguments = views.arguments(1, 2, 0, 0);
        let mut took = [Vec::new(), Vec::new()];
        for k in 0..24 {
            let which = (k + k / 2) % 2;
            let mut s = crate::metal::Stream::default();
            s.dispatch(chains[which], views.threads, (views.heap.handle, 0), &arguments, [4096, 16, 1]);
            let start = std::time::Instant::now();
            let serial = m.submit(&mut s).expect("submit");
            assert!(m.wait(serial, std::time::Duration::from_secs(20)) >= serial);
            took[which].push(start.elapsed().as_secs_f64() * 1e3);
        }
        assert_eq!(m.errors(), 0);
        let [exact, fast] = took.map(|mut v| {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        });
        println!("{name}: 65,536 groups of 32 threads, 512 reciprocals and sums each: exact {exact:.2} ms, fast {fast:.2} ms");
        for p in chains {
            m.release(p);
        }
    }

    /// `VICTORY_METAL_AB=bounds` over its windows (`pull_say`'s, five seconds
    /// each, which want a pulled draw now and then): a listed program's
    /// dispatch runs with bounds checks or without, the halves in turn, and
    /// the bridge says both halves' times ("ab bounds").
    #[test]
    #[ignore = "22 seconds; needs VICTORY_METAL_AB=bounds VICTORY_METAL_GPU_TIMES=1"]
    fn the_halves_of_a_bounds_run_take_turns() {
        let m = crate::metal::metal().expect("the bridge");
        let views = PastViews::new(m);
        let (.., swapped, container) = past_views_program(m, true);
        m.time_chain(swapped.handle, 0);
        m.without_bounds(&container, swapped.handle, 1, 0xA).expect("a pipeline without bounds checks");
        let mut pulled = crate::metal::pull_merge_tests::Pulled::new(m);
        let (mut halves, mut steps) = (Vec::new(), 0u32);
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(22) {
            pulled.step();
            let got = views.run(swapped.handle, 64, 0);
            let half = if got == PastViews::want(None) {
                'A'
            } else {
                assert_eq!(got, PastViews::want(Some(116.0)), "step {steps}: neither half's");
                'B'
            };
            if halves.last().is_none_or(|&(h, _)| h != half) {
                halves.push((half, start.elapsed().as_millis()));
            }
            steps += 1;
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        println!("{steps} steps; halves from (ms): {halves:?}");
        assert!(halves.len() >= 3 && halves[0].0 == 'A', "both changes came");
        m.release(swapped.handle);
    }

    /// mac (`VICTORY_HEAP_SYNC_CACHE=1`): a heap sync writes a slot from what
    /// its view record was made before (told apart here by a mark put on
    /// what is kept), with the slot's key, wrap, address words and stride as
    /// a slot made from the view has them; and once the wrap is released
    /// nothing kept of it is written again: the slots are made anew from the
    /// wrap that came.
    #[test]
    fn a_slot_is_written_from_what_its_view_record_was_made_until_its_wrap_is_released() {
        let name = "a_slot_is_written_from_what_its_view_record_was_made_until_its_wrap_is_released";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        }
        // (Its records kept are looked for: not while a test of `made` releases wraps by the hundred.)
        let _alone = made::RING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        // (With the check on for the process no slot is written from what was kept: what this tells apart
        // by a mark on what is kept cannot be seen. The check has its part at the end.)
        if made::checking() {
            println!("SKIPPED {name}: VICTORY_HEAP_SYNC_CACHE_CHECK=1 makes every slot the usual way");
            return;
        }
        // (And with the threads' tables on for the process its first parts, which are the shared table's.)
        if made::by_threads() {
            println!("SKIPPED {name}: VICTORY_HEAP_SYNC_CACHE=thread keeps the records by thread");
            return;
        }
        // (And with the direct way on for the process its slots are not kept by their records at all.)
        if direct::mode() != direct::Mode::Off {
            println!("SKIPPED {name}: VICTORY_SLOT_DIRECT makes such slots from their records' words");
            return;
        }
        made::TEST_ON.store(true, Ordering::Relaxed);
        // SAFETY: fresh allocations of ours.
        let alloc = || unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        let (data, records) = (alloc(), alloc());
        crate::metal::memory::wrap(data as usize, 1 << 16);
        let heap = MetalHeap::new(false, 8).expect("a view heap");
        assert!(heap.keeps_made(), "a view heap with its tables");
        // A constant buffer view of 256 bytes, named whole in its record (no table entry).
        let view = View::Constant(data + 0x100, 256);
        let [i, generation] = super::super::inline::words(&view, false).expect("a constant buffer view named whole");
        let key = u64::from(generation) << 32 | u64::from(i);
        // SAFETY: inside `records`, 16 bytes a record.
        let record = |slot: u64| unsafe { ((records + slot * 16) as *mut [u32; 3]).write([VIEW_TAG, i, generation]) };
        let sync = || heap.sync_ranges(&[(0, 8)], records, 16);
        // SAFETY: inside the heap's entries and tables, a slot of the eight.
        let entry_at = |slot: usize| unsafe { heap.entries.add(slot).read() };
        let words_at = |slot: usize| unsafe { heap.memory.as_ref().expect("tables").1.at.cast::<[u32; 4]>().add(slot).read() };
        let stride_at = |slot: usize| unsafe { heap.strides.as_ref().expect("strides").at.cast::<u32>().add(slot).read() };
        let gpu_now = || crate::metal::memory::translate(data + 0x100, 1).expect("wrapped").gpu;

        // Slot 0 is made from the view, and what it was made is kept.
        record(0);
        sync();
        let first = entry_at(0);
        assert_eq!((first.gpu, first.metadata), (gpu_now(), 256));
        let mut stale = 0;
        let kept = made::get(key, &mut stale).expect("kept by its view record");
        assert_eq!((kept.entry, kept.words, kept.stride), (first, words_at(0), stride_at(0)));
        assert_eq!(kept.wrap_id, heap.slot_wraps[0].load(Ordering::Relaxed));
        assert_ne!(kept.wrap_id, 0);

        // Slot 1 names the same record: written from what is kept, which carries a mark here.
        let marked = Entry { metadata: 128, ..kept.entry };
        made::put(made::Made { entry: marked, ..kept });
        record(1);
        // (As a list's recording has it: what its lookups pin is collected. The slot written from what
        // was kept asks no lookup, and pins the wrap all the same.)
        let wrap = crate::metal::memory::translate(data + 0x100, 1).expect("wrapped").handle;
        assert_eq!(kept.wrap_handle, wrap);
        let ((), pins) = crate::metal::memory::collecting(|| {
            sync();
        });
        assert!(pins.holds(wrap), "the wrap of a slot written from what was kept is not pinned");
        drop(pins);
        assert_eq!(entry_at(1), marked, "not written from what was kept");
        assert_eq!(entry_at(0), first, "an unchanged slot is left alone");
        assert_eq!((words_at(1), stride_at(1)), (words_at(0), stride_at(0)));
        assert_eq!(heap.keys[1].load(Ordering::Acquire), key);
        assert_eq!(heap.slot_wraps[1].load(Ordering::Relaxed), kept.wrap_id);
        assert_eq!(heap.slot_nulls[1].load(Ordering::Relaxed), heap.slot_nulls[0].load(Ordering::Relaxed));

        // The wrap is released: its slots are null, and the marked entry is never written again.
        crate::metal::memory::unwrap(data as usize, 0);
        assert_eq!(heap.keys[1].load(Ordering::Acquire), FORGOTTEN_KEY, "the slot still names the wrap released");
        assert_ne!(entry_at(1), marked);
        crate::metal::memory::wrap(data as usize, 1 << 16);
        record(2);
        sync();
        let again = entry_at(2);
        assert_eq!((again.gpu, again.metadata), (gpu_now(), 256), "written from what was kept of a wrap released");
        assert_eq!((entry_at(0), entry_at(1)), (again, again), "the slots of the wrap released are made anew");
        let kept = made::get(key, &mut stale).expect("kept anew");
        assert_eq!(kept.entry, again);
        assert_eq!(kept.wrap_id, heap.slot_wraps[2].load(Ordering::Relaxed));

        // A record whose resource is released is taken out by its table entry and generation.
        let (index, spent) = (0x7fff_fff0u32, 5u32);
        let of_resource = u64::from(spent) << 32 | u64::from(index);
        made::put(made::Made { key: of_resource, ..kept });
        forget_made(index, spent + 1);
        assert!(made::get(of_resource, &mut stale).is_some(), "another generation's record");
        forget_made(index, spent);
        assert_eq!(made::get(of_resource, &mut stale), None);
        assert!(made::get(key, &mut stale).is_some());

        // `VICTORY_HEAP_SYNC_CACHE_CHECK=1`: a slot found kept is made the usual way and compared with
        // what was kept. What is kept right: no difference. What is kept wrong (the mark): the slot is
        // right all the same, one difference is counted, and the record is kept anew as made.
        made::TEST_CHECK.store(true, Ordering::Relaxed);
        let [.., before] = made::take_checked();
        record(3);
        sync();
        assert_eq!(entry_at(3), again);
        let [.., same] = made::take_checked();
        assert_eq!(same, before, "what was kept right differed");
        made::put(made::Made { entry: Entry { metadata: 64, ..kept.entry }, ..kept });
        record(4);
        sync();
        assert_eq!(entry_at(4), again, "written from what was kept, with the check on");
        let [.., after] = made::take_checked();
        assert_eq!(after, before + 1, "the wrong record kept was not counted");
        assert_eq!(made::get(key, &mut stale).expect("kept anew by the usual way").entry, again);
        made::TEST_CHECK.store(false, Ordering::Relaxed);
        let line = made::line(10.0, 25, [30, 640], Some([400, 1, 3]));
        assert_eq!(
            line,
            "heap sync cache (VICTORY_HEAP_SYNC_CACHE=1): slots written from what was kept pinned 2.5 wraps a frame that their segment had \
             not pinned; places may have moved 3.0 times a frame, wraps or spans went 64.0 times a frame; check \
             (VICTORY_HEAP_SYNC_CACHE_CHECK=1): 40 slots a frame found kept and made the usual way, 1 of them not as kept (3 since the start)"
        );
        assert!(made::line(10.0, 0, [0, 0], None).ends_with("wraps or spans went 0.0 times a frame"));

        // `VICTORY_HEAP_SYNC_CACHE=thread`: the record is kept by this thread when its slot is made, a
        // slot that names it again is written from that (the mark), and once a wrap has gone nothing
        // the thread kept is written: the slot is made from the wrap that came.
        /// The threads' tables off again for the process, whatever the test's end.
        struct Off;
        impl Drop for Off {
            fn drop(&mut self) {
                made::TEST_THREAD.store(false, Ordering::Relaxed);
                made::TEST_THREAD2.store(false, Ordering::Relaxed);
            }
        }
        let _off = Off;
        made::TEST_THREAD.store(true, Ordering::Relaxed);
        record(5);
        sync();
        assert_eq!(entry_at(5), again);
        let by_thread = made::get(key, &mut stale).expect("kept by the thread that made the slot");
        // (The wrap that came after the first was released.)
        let wrap_now = crate::metal::memory::translate(data + 0x100, 1).expect("wrapped").handle;
        assert_eq!((by_thread.entry, by_thread.wrap_handle), (again, wrap_now));
        // (Another test's wrap released or resource freed between the keeping and the sync lets go
        // all this thread keeps, by the switch's own rule: tried again then, in a heap of its own.)
        let made_in_a_new_heap = || {
            let heap = MetalHeap::new(false, 8).expect("a view heap");
            heap.sync_ranges(&[(0, 8)], records, 16);
            // SAFETY: inside the heap's entries, its first slot.
            unsafe { heap.entries.read() }
        };
        let written_marked = |mark: u64| {
            // (For up to ten seconds: a test that releases resources by the thousand may run meanwhile.)
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            (0..).take_while(|_| std::time::Instant::now() < until).any(|_| {
                let mut stale = 0;
                let Some(kept) = made::get(key, &mut stale) else {
                    made_in_a_new_heap();
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    return false;
                };
                let marked = Entry { metadata: mark, ..kept.entry };
                made::put(made::Made { entry: marked, ..kept });
                made_in_a_new_heap() == marked
            })
        };
        assert!(written_marked(32), "not written from what the thread kept");
        crate::metal::memory::unwrap(data as usize, 0);
        crate::metal::memory::wrap(data as usize, 1 << 16);
        record(7);
        sync();
        assert_eq!((entry_at(7).gpu, entry_at(7).metadata), (gpu_now(), 256), "written from what the thread kept of a wrap released");
        made::TEST_THREAD.store(false, Ordering::Relaxed);

        // `VICTORY_HEAP_SYNC_CACHE=thread2`: the same by the ring of wraps released: kept when the slot
        // is made, written from what is kept (the mark), and made anew once its own wrap has gone.
        made::TEST_THREAD2.store(true, Ordering::Relaxed);
        let usual = made_in_a_new_heap();
        assert_eq!((usual.gpu, usual.metadata), (gpu_now(), 256));
        assert!(written_marked(48), "not written from what the thread kept");
        crate::metal::memory::unwrap(data as usize, 0);
        crate::metal::memory::wrap(data as usize, 1 << 16);
        assert_eq!(made::get(key, &mut stale), None, "kept after its wrap was released");
        let anew = made_in_a_new_heap();
        assert_eq!((anew.gpu, anew.metadata), (gpu_now(), 256), "written from what the thread kept of a wrap released");
        made::TEST_THREAD2.store(false, Ordering::Relaxed);

        drop(heap);
        crate::metal::memory::unwrap(data as usize, 0);
        for at in [data, records] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
    }

    /// The tests of `VICTORY_HEAP_SYNC_TYPED=1`: the records kept by thread by
    /// the ring of wraps released, typed views too, for the process while
    /// this lives (and `made::RING_TESTS` held); then as it was. A wrap of
    /// ours over the first half of `data`'s 128 KiB; `bare` has none.
    struct TypedRig {
        _alone: std::sync::MutexGuard<'static, ()>,
        was_on: bool,
        data: u64,
        records: u64,
        bare: u64,
    }

    impl TypedRig {
        fn new(name: &str) -> Option<Self> {
            if crate::metal::metal().is_none() {
                println!("SKIPPED {name}: no Metal bridge");
                return None;
            }
            let alone = made::RING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
            if made::checking() || made::by_thread() {
                println!("SKIPPED {name}: another mode of VICTORY_HEAP_SYNC_CACHE is on for the process");
                return None;
            }
            // SAFETY: fresh allocations of ours.
            let alloc = || unsafe { VirtualAlloc(std::ptr::null(), 2 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
            let (data, records, bare) = (alloc(), alloc(), alloc());
            crate::metal::memory::wrap(data as usize, 1 << 16);
            let was_on = made::TEST_ON.swap(true, Ordering::Relaxed);
            made::TEST_THREAD2.store(true, Ordering::Relaxed);
            made::TEST_TYPED.store(2, Ordering::Relaxed);
            Some(Self { _alone: alone, was_on, data, records, bare })
        }

        /// The record of a typed view of `count` texels of `format` from the
        /// `first` one, of a placed buffer at `at`, written for slot `slot`:
        /// its key.
        fn record(&self, slot: u64, at: u64, unordered: bool, format: u32, first: u32, count: u32) -> u64 {
            let mut resource = [0u32; 14];
            (resource[0], resource[4]) = (1, 0x8000);
            let mut desc = [0u32; 16];
            (desc[0], desc[1]) = (format, 1);
            if unordered {
                (desc[2], desc[4]) = (first, count);
            } else {
                (desc[2], desc[4], desc[6]) = (0x1688, first, count);
            }
            (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
            let [i, generation] = super::super::inline::words(&View::Placed(unordered, resource, desc), true).expect("named whole in its record");
            // SAFETY: inside `records`, 16 bytes a record.
            unsafe { ((self.records + slot * 16) as *mut [u32; 3]).write([VIEW_TAG, i, generation]) };
            u64::from(generation) << 32 | u64::from(i)
        }

        /// A new heap whose eight slots are made from the records.
        fn heap(&self) -> Arc<MetalHeap> {
            let heap = MetalHeap::new(false, 8).expect("a view heap");
            heap.sync_ranges(&[(0, 8)], self.records, 16);
            heap
        }
    }

    impl Drop for TypedRig {
        fn drop(&mut self) {
            made::TEST_TYPED.store(0, Ordering::Relaxed);
            made::TEST_THREAD2.store(false, Ordering::Relaxed);
            made::TEST_CHECK.store(false, Ordering::Relaxed);
            made::TEST_ON.store(self.was_on, Ordering::Relaxed);
            crate::metal::memory::unwrap(self.data as usize, 0);
            for at in [self.data, self.records, self.bare] {
                // SAFETY: ours, no longer used.
                unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
            }
        }
    }

    /// What is written of slot `slot`: its entry, address words, stride,
    /// key, wrap and stand-in.
    fn slot_written(heap: &MetalHeap, slot: usize) -> (Entry, [u32; 4], u32, u64, u64, u64) {
        // SAFETY: inside the heap's entries and tables, a slot of the eight.
        unsafe {
            (
                heap.entries.add(slot).read(),
                heap.memory.as_ref().expect("tables").1.at.cast::<[u32; 4]>().add(slot).read(),
                heap.strides.as_ref().expect("strides").at.cast::<u32>().add(slot).read(),
                heap.keys[slot].load(Ordering::Acquire),
                heap.slot_wraps[slot].load(Ordering::Relaxed),
                heap.slot_nulls[slot].load(Ordering::Relaxed),
            )
        }
    }

    /// `step` until it answers, for up to ten seconds: another test's
    /// resource released meanwhile lets go all a thread keeps, by the
    /// switch's own rule.
    fn until_kept<T>(mut step: impl FnMut() -> Option<T>) -> Option<T> {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(done) = step() {
                return Some(done);
            }
            if std::time::Instant::now() >= until {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    const RGBA32_FLOAT: u32 = 2;
    const RGBA32_UINT: u32 = 3;
    const RGB32_FLOAT: u32 = 6;
    const R32_FLOAT: u32 = 41;

    /// mac (`VICTORY_HEAP_SYNC_TYPED=1`): a typed view all of which one wrap
    /// holds is kept by its record, and a slot of the same record is written
    /// from that (told by a mark on what is kept), its wrap pinned and all
    /// else as the usual way writes it; one address in two formats is two
    /// records. Once the wrap is released what was kept is found no more,
    /// and the slot is made from the wrap that came to the same address.
    #[test]
    fn a_typed_view_is_written_from_what_its_record_was_made_until_its_wrap_goes() {
        let name = "a_typed_view_is_written_from_what_its_record_was_made_until_its_wrap_goes";
        let Some(rig) = TypedRig::new(name) else { return };
        let keys = [
            rig.record(0, rig.data + 0x1000, false, RGBA32_FLOAT, 4, 32),
            rig.record(1, rig.data + 0x1000, false, RGBA32_UINT, 4, 32),
            rig.record(2, rig.data + 0x2000, true, RGBA32_UINT, 2, 16),
        ];
        assert!(keys[0] != keys[1] && keys[1] != keys[2], "{name}: one record for two views");
        let place = |at: u64| crate::metal::memory::translate(at, 1).expect("wrapped");
        let mut stale = 0;
        for (slot, (key, at, bytes)) in keys.into_iter().zip([(0x1040u64, 512u64), (0x1040, 512), (0x2020, 256)]).map(|(k, (a, b))| (k, a, b)).enumerate() {
            let stand = stand_in(if slot == 0 { RGBA32_FLOAT } else { RGBA32_UINT }).expect("a stand-in");
            let written = until_kept(|| {
                let usual = slot_written(&rig.heap(), slot);
                let kept = made::get(key, &mut stale)?;
                assert_eq!((usual.0.gpu, usual.0.metadata), (place(rig.data + at).gpu, bytes), "{name}: slot {slot}");
                assert!(usual.0.view != 0 && usual.0.view != stand, "{name}: slot {slot} has no texture buffer of its own");
                assert_eq!((kept.entry, kept.words, kept.stride, kept.key, kept.wrap_id, kept.null_view), usual, "{name}: slot {slot}");
                assert!(kept.typed && kept.wrap_id != 0);
                assert_eq!((kept.named, kept.wrap_handle), ((rig.data + at, bytes), place(rig.data + at).handle));
                assert_eq!(kept.null_view, stand, "{name}: slot {slot}: the stand-in of its format's kind");
                made::put(made::Made { entry: Entry { metadata: 48, ..kept.entry }, ..kept });
                let (heap, pins) = crate::metal::memory::collecting(|| rig.heap());
                let marked = slot_written(&heap, slot);
                if marked.0.metadata != 48 {
                    return None;
                }
                assert!(pins.holds(kept.wrap_handle), "{name}: slot {slot}: the wrap is not pinned");
                assert_eq!((marked.0.gpu, marked.0.view), (usual.0.gpu, usual.0.view));
                assert_eq!((marked.1, marked.2, marked.3, marked.4, marked.5), (usual.1, usual.2, usual.3, usual.4, usual.5), "{name}: slot {slot}");
                Some(usual)
            });
            assert!(written.is_some(), "{name}: slot {slot} is not written from what was kept");
        }
        // Two formats at one address: two texture buffers.
        let both = rig.heap();
        assert_ne!(slot_written(&both, 0).0.view, slot_written(&both, 1).0.view, "{name}: one texture buffer for two formats");

        // The wrap goes, and another comes to the same address: the marked records are found no more.
        let old = until_kept(|| {
            rig.heap();
            let kept = made::get(keys[0], &mut stale)?;
            made::put(made::Made { entry: Entry { metadata: 48, ..kept.entry }, ..kept });
            made::get(keys[0], &mut stale)
        })
        .expect("kept");
        crate::metal::memory::unwrap(rig.data as usize, 0);
        assert_eq!(slot_written(&both, 0).3, FORGOTTEN_KEY, "{name}: a slot still names the wrap released");
        assert_ne!(slot_written(&both, 0).0.view, old.entry.view, "{name}: a slot names a texture buffer given back");
        assert!(!wrap_has_views(old.wrap_id), "{name}: the wrap's texture buffers are not given back with it");
        for key in keys {
            assert_eq!(made::get(key, &mut stale), None, "{name}: kept after its wrap was released");
        }
        // No wrap there: the stand-in, not kept.
        let none = slot_written(&rig.heap(), 0);
        assert_eq!((none.0.view, none.4), (stand_in(RGBA32_FLOAT).expect("a stand-in"), 0));
        assert_eq!(made::get(keys[0], &mut stale), None);
        crate::metal::memory::wrap(rig.data as usize, 1 << 16);
        let anew = slot_written(&rig.heap(), 0);
        assert_eq!((anew.0.gpu, anew.0.metadata), (place(rig.data + 0x1040).gpu, 512), "{name}: written from what was kept of a wrap released");
        assert_ne!(anew.4, old.wrap_id);
        assert_ne!(anew.4, 0);
    }

    /// mac (`VICTORY_HEAP_SYNC_TYPED=1`): a typed view read through a shadow
    /// copy (three channels, or an offset Metal does not take), one its wrap
    /// ends inside, one with no wrap and one no texture buffer is made for
    /// are not kept, and counted by why. A shadow's slot made again copies
    /// the title's memory again (`VICTORY_SHADOW_TYPED_REFILL=1`).
    #[test]
    fn a_typed_view_of_a_shadow_or_part_of_a_wrap_is_not_kept() {
        let name = "a_typed_view_of_a_shadow_or_part_of_a_wrap_is_not_kept";
        let Some(rig) = TypedRig::new(name) else { return };
        let floats = (rig.data + 0x3000) as *mut f32;
        // SAFETY: inside `data`, twelve floats of ours.
        let fill = |from: f32| (0..12).for_each(|i| unsafe { floats.add(i).write_volatile(from + i as f32) });
        fill(100.0);
        let keys = [
            rig.record(0, rig.data + 0x3000, false, RGB32_FLOAT, 0, 4),
            rig.record(1, rig.data + 0x3000, false, R32_FLOAT, 1, 8),
            rig.record(2, rig.data + 0xff00, false, RGBA32_FLOAT, 0, 32),
            rig.record(3, rig.bare + 0x1000, false, RGBA32_FLOAT, 0, 32),
            // (A three-channel format is not taken for a view that is written.)
            rig.record(4, rig.data + 0x3000, true, RGB32_FLOAT, 0, 4),
        ];
        let _ = made::take_typed();
        let heap = rig.heap();
        let counts = made::take_typed()[0].1;
        for (n, least) in [(made::typed::SHADOW, 2), (made::typed::CUT, 1), (made::typed::NO_WRAP, 1), (made::typed::REFUSED, 1)] {
            // (Other tests' heaps may make slots meanwhile: at least these.)
            assert!(counts[made::TYPED_LEFT + usize::from(n - made::typed::WHOLE)] >= least, "{name}: why {n}: {counts:?}");
        }
        let mut stale = 0;
        for (slot, key) in keys.into_iter().enumerate() {
            assert_eq!(slot_written(&heap, slot).3, key, "{name}: slot {slot} is not written");
            assert_eq!(made::get(key, &mut stale), None, "{name}: slot {slot} is kept");
        }
        // What the shaders read of the two shadows: their buffers' memory.
        let shadow = |slot: usize| {
            let (view, wrap) = (slot_written(&heap, slot).0.view, slot_written(&heap, slot).4);
            let guard = SHADOW_TYPED.read().unwrap_or_else(|e| e.into_inner());
            let cpu = guard.as_ref().and_then(|m| m.get(&wrap)).and_then(|w| w.values().find(|s| s.resource_id == view)).expect("a shadow").buf_cpu;
            // SAFETY: a live shared buffer of at least 64 KiB.
            unsafe { (cpu as *const [f32; 8]).read_volatile() }
        };
        assert_eq!(shadow(0), [100.0, 101.0, 102.0, 1.0, 103.0, 104.0, 105.0, 1.0]);
        assert_eq!(shadow(1), std::array::from_fn(|i| 101.0 + i as f32));
        if !shadow_refill() {
            println!("{name}: VICTORY_SHADOW_TYPED_REFILL is off: the second copy is not looked at");
            return;
        }
        fill(500.0);
        rig.heap();
        assert_eq!(shadow(0), [500.0, 501.0, 502.0, 1.0, 503.0, 504.0, 505.0, 1.0], "{name}: old data in a slot made again");
        assert_eq!(shadow(1), std::array::from_fn(|i| 501.0 + i as f32), "{name}: old data in a slot made again");
    }

    /// mac (`VICTORY_HEAP_SYNC_TYPED=1` with
    /// `VICTORY_HEAP_SYNC_CACHE_CHECK=1`): a typed record kept right differs
    /// in nothing; one kept wrong is told, and the slot is right all the same.
    #[test]
    fn the_check_tells_a_typed_view_kept_wrong() {
        let name = "the_check_tells_a_typed_view_kept_wrong";
        let Some(rig) = TypedRig::new(name) else { return };
        let key = rig.record(0, rig.data + 0x1000, false, RGBA32_FLOAT, 4, 32);
        let mut stale = 0;
        let told = until_kept(|| {
            made::TEST_CHECK.store(false, Ordering::Relaxed);
            let usual = slot_written(&rig.heap(), 0);
            let kept = made::get(key, &mut stale)?;
            made::TEST_CHECK.store(true, Ordering::Relaxed);
            let [.., before] = made::take_checked();
            assert_eq!(slot_written(&rig.heap(), 0), usual);
            let [checked, _, same] = made::take_checked();
            assert_eq!(same, before, "{name}: what was kept right differed");
            // (Another texture buffer's number, as a record kept past its wrap would have.)
            made::put(made::Made { entry: Entry { view: kept.null_view, ..kept.entry }, ..kept });
            assert_eq!(slot_written(&rig.heap(), 0), usual, "{name}: written from what was kept, with the check on");
            let [.., after] = made::take_checked();
            (checked >= 1 && after == before + 1).then_some(())
        });
        assert!(told.is_some(), "{name}: the wrong record kept was not counted");
    }

    /// mac: without `VICTORY_HEAP_SYNC_TYPED=1` (and in half A of
    /// `VICTORY_METAL_AB=typed`) a typed view is not kept, one kept before is
    /// not taken, and the slot is the same.
    #[test]
    fn without_the_switch_no_typed_view_is_kept_or_taken() {
        let name = "without_the_switch_no_typed_view_is_kept_or_taken";
        let Some(rig) = TypedRig::new(name) else { return };
        let key = rig.record(0, rig.data + 0x1000, false, RGBA32_FLOAT, 4, 32);
        let mut stale = 0;
        let (usual, kept) = until_kept(|| Some((slot_written(&rig.heap(), 0), made::get(key, &mut stale)?))).expect("kept with the switch");
        made::put(made::Made { entry: Entry { metadata: 48, ..kept.entry }, ..kept });
        made::TEST_TYPED.store(1, Ordering::Relaxed);
        assert_eq!(made::get(key, &mut stale), None, "{name}: a record kept before is taken");
        // (A sync first: what this thread counted for the findings above is poured out at its end.)
        rig.heap();
        let _ = made::take_typed();
        assert_eq!(slot_written(&rig.heap(), 0), usual);
        let counts = made::take_typed()[0].1;
        assert_eq!((counts[made::TYPED_FOUND], counts[made::TYPED_KEPT]), (0, 0), "{name}: {counts:?}");
        assert!(counts[made::TYPED_LEFT] >= 1, "{name}: {counts:?}");
        // Nothing was kept in the place of the marked one: with the switch again it is still that, or let go.
        made::TEST_TYPED.store(2, Ordering::Relaxed);
        assert!(made::get(key, &mut stale).is_none_or(|m| m.entry.metadata == 48), "{name}: kept without the switch");
    }

    /// mac (`VICTORY_SLOT_MOVES_LEAN=1`): a slot whose view's pin holds the
    /// last reference to the title's resource (the title let go of it while
    /// the slot was being made) is written, and the pin is dropped, which
    /// frees the resource and makes its views stale, once the sync is over:
    /// with the pin lent as with the pin moved, for a slot synced alone and
    /// for one of a batch, whose other slots are written as ever.
    #[test]
    fn a_pin_that_holds_the_last_reference_frees_it_after_the_slot_is_written() {
        let name = "a_pin_that_holds_the_last_reference_frees_it_after_the_slot_is_written";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        }
        // (The hook and the switch are the process's while this runs.)
        let _alone = made::RING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        struct Off;
        impl Drop for Off {
            fn drop(&mut self) {
                TEST_MOVES_LEAN.store(false, Ordering::Relaxed);
                *AT_ENTRY.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
        }
        let _off = Off;
        // SAFETY: a fresh allocation of ours.
        let records = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        let constants = records + 0x8000;
        for lean in [false, true] {
            TEST_MOVES_LEAN.store(lean, Ordering::Relaxed);
            let heap = MetalHeap::new(false, 8).expect("a view heap");
            // Slot 0 alone, then slots 1 to 3 together (the first and last of them views of resources,
            // the middle one a constant buffer view).
            for range in [(0u32, 1u32), (1, 4)] {
                let resources: Vec<usize> = (range.0..range.1).filter(|slot| *slot != 2).map(|_| crate::resource::test_buffer(1 << 12) as usize).collect();
                let mut of_resources = resources.iter();
                let mut keys = Vec::new();
                for slot in range.0..range.1 {
                    let at = records + u64::from(slot) * 16;
                    if slot == 2 {
                        let [i, generation] = super::super::inline::words(&View::Constant(constants, 256), true).expect("named whole");
                        // SAFETY: inside `records`, 16 bytes a record.
                        unsafe { (at as *mut [u32; 3]).write([VIEW_TAG, i, generation]) };
                    } else {
                        super::super::create_srv(std::ptr::null(), *of_resources.next().unwrap() as This, std::ptr::null(), at);
                    }
                    // SAFETY: the record just written.
                    let [tag, i, generation] = unsafe { (at as *const [u32; 3]).read() };
                    assert_eq!(tag, VIEW_TAG);
                    keys.push((i, generation));
                }
                // The title lets go of every one of the resources while the first slot is being made:
                // from then on the pins hold the last references.
                let let_go = resources.clone();
                *AT_ENTRY.lock().unwrap() = Some((
                    std::thread::current().id(),
                    Box::new(move || {
                        for r in let_go {
                            crate::object::release_ref(r as This);
                        }
                    }),
                ));
                heap.sync_ranges(&[(range.0, range.1)], records, 16);
                assert!(AT_ENTRY.lock().unwrap().is_none(), "{name}: lean {lean}, slots {range:?}: no slot was made from its view on this thread");
                for (slot, (i, generation)) in (range.0..range.1).zip(keys) {
                    let key = u64::from(generation) << 32 | u64::from(i);
                    assert_eq!(heap.keys[slot as usize].load(Ordering::Acquire), key, "{name}: lean {lean}: slot {slot} is not written");
                    if slot != 2 {
                        assert!(super::super::view_at(i, generation).is_none(), "{name}: lean {lean}: slot {slot}'s resource is not freed by its pin");
                    }
                }
            }
            drop(heap);
        }
        // SAFETY: ours, no longer used.
        unsafe { VirtualFree(records as *mut _, 0, MEM_RELEASE) };
    }

    /// mac ([`MetalHeap::slot_now`]): a slot whose record changed since it was
    /// made is read by the record (what it was made from is another's), and
    /// named as it is once it is made; reading it makes nothing.
    #[test]
    fn a_changed_slot_is_read_by_its_record_as_it_will_be_made() {
        let name = "a_changed_slot_is_read_by_its_record_as_it_will_be_made";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        }
        // SAFETY: fresh allocations of ours.
        let alloc = || unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        let (data, records, bare) = (alloc(), alloc(), alloc());
        crate::metal::memory::wrap(data as usize, 1 << 16);
        let gpu = crate::metal::memory::peek(data).expect("wrapped").0;
        let buffer = crate::resource::test_buffer(1 << 16);
        let (at, len) = crate::resource::buffer_bytes(buffer).expect("buffer memory");
        crate::metal::memory::wrap(at as usize, len as usize);
        let texture = crate::resource::test_texture(64, 64, 28, 1);
        // (As in the test of the direct way below: 32 records of 16 bytes from the fourth; 100 dwords from the second.)
        let placed = |at: u64, unordered: bool| {
            let mut resource = [0u32; 14];
            (resource[0], resource[4]) = (1, 0x8000);
            let mut desc = [0u32; 16];
            desc[1] = 1;
            if unordered {
                (desc[0], desc[2], desc[4], desc[8]) = (39, 2, 100, 1);
            } else {
                (desc[2], desc[4], desc[6], desc[7]) = (0x1688, 4, 32, 16);
            }
            (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
            View::Placed(unordered, resource, desc)
        };
        let words = |view: &View| {
            let [i, generation] = super::super::inline::words(view, true).expect("named whole in its record");
            [VIEW_TAG, i, generation]
        };
        // The record a view of a resource is written as.
        let of = |write: &dyn Fn(u64)| {
            write(records + 0x8000);
            // SAFETY: inside `records`, just written.
            unsafe { ((records + 0x8000) as *const [u32; 3]).read() }
        };
        let null = std::ptr::null();
        let cases = [
            (words(&View::Constant(data + 0x100, 256)), SlotResource::Buffer(gpu + 0x100, 256)),
            (words(&placed(data + 0x1000, false)), SlotResource::Buffer(gpu + 0x1040, 512)),
            (words(&placed(data + 0x2000, true)), SlotResource::Buffer(gpu + 0x2008, 400)),
            (of(&|to| super::super::create_srv(null, buffer, null.cast(), to)), SlotResource::Buffer(crate::metal::memory::peek(at as u64).expect("wrapped").0, len)),
            (of(&|to| super::super::create_srv(null, texture, null.cast(), to)), SlotResource::Texture(texture as u64)),
            ([0; 3], SlotResource::Null),
        ];
        let heap = MetalHeap::new(false, 4).expect("a view heap");
        let mut before = SlotResource::Null;
        for (k, (record, want)) in cases.into_iter().enumerate() {
            // SAFETY: slot 1's record, inside `records`.
            unsafe { ((records + 32) as *mut [u32; 3]).write(record) };
            assert!(heap.needs_mirror(1, records + 32), "{name}: {k}");
            assert_eq!(heap.slot_resource(1), before, "{name}: {k}: what the slot was made from");
            let now = heap.slot_now(1, Some(record));
            assert_eq!((now.resource, now.unmade), (want, true), "{name}: {k}");
            assert!(heap.needs_mirror(1, records + 32), "{name}: {k}: reading it made it");
            heap.sync_ranges(&[(1, 2)], records, 32);
            let now = heap.slot_now(1, Some(record));
            assert_eq!((now.resource, now.unmade), (want, false), "{name}: {k}: once made");
            before = want;
        }
        // Memory no wrap holds: not known, where the slot is made a null one.
        let missing = words(&View::Constant(bare + 0x100, 256));
        assert_eq!(heap.slot_now(1, Some(missing)).resource, SlotResource::Unknown);
        // Past the heap, and with no record: as the slot itself.
        assert_eq!(heap.slot_now(4, Some(missing)).resource, SlotResource::Unknown);
        assert!(!heap.slot_now(1, None).unmade);
        for wrapped in [data, at as u64] {
            crate::metal::memory::unwrap(wrapped as usize, 0);
        }
    }

    /// mac (`VICTORY_SLOT_DIRECT`): a slot made from its record's words is
    /// the slot the usual way makes, in all that is written and kept of it
    /// (the entry, the address words, the stride, the key, the wrap and the
    /// stand-in), for a constant buffer view, a structured buffer view and
    /// a raw unordered one of placed memory; a typed view, a view a wrap
    /// holds part of and one no wrap holds are given to the usual way, and
    /// are as it makes them. The wrap a slot made direct lies in is pinned
    /// and, once released, takes the slot with it as it does a slot made
    /// the usual way. `=check` compares every slot that would go direct and
    /// finds none that differs, and tells one that does.
    #[test]
    fn a_slot_made_direct_is_the_slot_the_usual_way_makes() {
        let name = "a_slot_made_direct_is_the_slot_the_usual_way_makes";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        }
        // (The switch is the process's while this runs: not beside the tests that look for records kept.)
        let _alone = made::RING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        if direct::mode() != direct::Mode::Off || made::on() {
            println!("SKIPPED {name}: VICTORY_SLOT_DIRECT or VICTORY_HEAP_SYNC_CACHE is on for the process");
            return;
        }
        /// The switch off again for the process, whatever the test's end.
        struct Off;
        impl Drop for Off {
            fn drop(&mut self) {
                direct::TEST_MODE.store(0, Ordering::Relaxed);
            }
        }
        let _off = Off;
        // SAFETY: fresh allocations of ours.
        let alloc = || unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        let (data, records, bare, shared, lazy) = (alloc(), alloc(), alloc(), alloc(), alloc());
        crate::metal::memory::wrap(data as usize, 1 << 16);
        // The same buffer under a second address (as a section's views share it, `VICTORY_METAL_ALIAS_SHARE`),
        // and a wrap made without residency (`VICTORY_METAL_LAZY_WRAPS`), resident once looked up.
        let whole = crate::metal::memory::translate(data, 1).expect("wrapped");
        crate::metal::memory::wrap_slice(shared as usize, 1 << 16, whole.handle, 0, whole.gpu);
        crate::metal::memory::wrap_committed_as(lazy as usize, 1 << 16, true, (true, false));
        let lazy_state = || crate::metal::memory::tests_wrap(lazy as usize).expect("wrapped").2;
        assert_eq!(lazy_state(), Some((true, 0)), "{name}: the lazy wrap is not out of the set");
        // A placed buffer of `len` bytes at `at`: a shader view (structured: 32 records of 16 bytes from
        // the fourth; typed: 32 texels of a four-float format) or a raw unordered one (100 dwords from the second).
        let placed = |at: u64, unordered: bool, format: u32, stride: u32, flags: u32| {
            let mut resource = [0u32; 14];
            (resource[0], resource[4]) = (1, 0x8000);
            let mut desc = [0u32; 16];
            (desc[0], desc[1]) = (format, 1);
            if unordered {
                (desc[2], desc[4], desc[5], desc[8]) = (2, 100, stride, flags);
            } else {
                (desc[2], desc[4], desc[6], desc[7], desc[8]) = (0x1688, 4, 32, stride, flags);
            }
            (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
            View::Placed(unordered, resource, desc)
        };
        let views = [
            View::Constant(data + 0x100, 256),
            placed(data + 0x1000, false, 0, 16, 0),
            placed(data + 0x2000, true, 39, 0, 1),
            // Typed: given to the usual way for its shape.
            placed(data + 0x3000, false, 2, 0, 0),
            // The wrap ends inside it, and no wrap holds it: given to the usual way.
            placed(data + 0xff00, false, 0, 16, 0),
            placed(bare + 0x1000, false, 0, 16, 0),
            View::Constant(bare + 0x100, 256),
            // Under the buffer's second address, and in the lazy wrap.
            View::Constant(shared + 0x200, 256),
            placed(shared + 0x4000, false, 0, 16, 0),
            View::Constant(lazy + 0x300, 256),
        ];
        for (slot, view) in views.iter().enumerate() {
            let [i, generation] = super::super::inline::words(view, true).expect("named whole in its record");
            // SAFETY: inside `records`, 16 bytes a record.
            unsafe { ((records + slot as u64 * 16) as *mut [u32; 3]).write([VIEW_TAG, i, generation]) };
        }
        // What is written and kept of each slot of a heap made in this mode.
        let made_in = |mode: u8| {
            direct::TEST_MODE.store(mode, Ordering::Relaxed);
            let heap = MetalHeap::new(false, 16).expect("a view heap");
            let wrap = crate::metal::memory::translate(data + 0x100, 1).expect("wrapped").handle;
            let ((), pins) = crate::metal::memory::collecting(|| heap.sync_ranges(&[(0, 16)], records, 16));
            assert!(pins.holds(wrap), "{name}: mode {mode}: the wrap of the slots is not pinned");
            drop(pins);
            direct::TEST_MODE.store(0, Ordering::Relaxed);
            let slots: Vec<_> = (0..views.len())
                .map(|slot| {
                    // SAFETY: inside the heap's entries and tables, a slot of the eight.
                    unsafe {
                        (
                            heap.entries.add(slot).read(),
                            heap.memory.as_ref().expect("tables").1.at.cast::<[u32; 4]>().add(slot).read(),
                            heap.strides.as_ref().expect("strides").at.cast::<u32>().add(slot).read(),
                            heap.keys[slot].load(Ordering::Acquire),
                            heap.slot_wraps[slot].load(Ordering::Relaxed),
                            heap.slot_nulls[slot].load(Ordering::Relaxed),
                        )
                    }
                })
                .collect();
            (heap, slots)
        };
        // The direct way first: it is what makes the lazy wrap resident here.
        let _ = direct::take();
        let (direct_heap, direct_slots) = made_in(1);
        assert_eq!(lazy_state(), Some((false, 1)), "{name}: the lazy wrap of a slot made direct is not resident");
        // (Other tests' heaps make slots meanwhile, direct while the switch is on: at least this heap's.)
        let (made_direct, given, _) = direct::take();
        assert!(made_direct[0] >= 3 && made_direct[1] >= 3, "{name}: made direct {made_direct:?}");
        assert!(given[direct::SHAPE] >= 1 && given[direct::PART] >= 1 && given[direct::NO_WRAP] >= 2, "{name}: given {given:?}");
        let (usual_heap, usual) = made_in(0);
        assert_eq!(direct::take().0, [0, 0], "{name}: made direct without the switch");
        let gpu = whole.gpu;
        assert_eq!((usual[0].0.gpu, usual[0].0.metadata), (gpu + 0x100, 256));
        assert_eq!((usual[1].0.gpu, usual[1].0.metadata), (gpu + 0x1000 + 64, 512), "a structured view's range");
        assert_eq!((usual[2].0.gpu, usual[2].0.metadata), (gpu + 0x2000 + 8, 400), "a raw view's range");
        assert_eq!((usual[7].0.gpu, usual[8].0.gpu), (gpu + 0x200, gpu + 0x4000 + 64), "the buffer under its second address");
        assert_ne!(usual[1].4, 0);
        for slot in 0..views.len() {
            assert_eq!(direct_slots[slot], usual[slot], "{name}: slot {slot} ({:?})", views[slot]);
        }
        // The slots given over for a wrap that holds part of the view, or none, were looked up once each
        // by the direct way and not again by the usual one: nothing found is left over.
        direct::all_made();
        // What the direct way found for a slot it gave over is the usual way's only while no wrap has
        // entered since (one can, under a shared hold of BUILDING: `VICTORY_MIRROR_VIEW_NOLOCK=1`): "no
        // wrap" found before the wrap came is looked up again, and finds it.
        let late = alloc();
        let [i, generation] = super::super::inline::words(&View::Constant(late + 0x100, 256), true).expect("named whole");
        direct::TEST_MODE.store(1, Ordering::Relaxed);
        assert_eq!(direct::slot(i, generation, true, true).err(), Some(direct::NO_WRAP));
        crate::metal::memory::wrap(late as usize, 1 << 16);
        let found = direct::translate(late + 0x100, 256);
        assert!(found.is_some(), "{name}: the wrap that entered after the direct way's lookup is not found");
        // And "part of a wrap" found before the wrap beside it came.
        let [pair, beside] = {
            // SAFETY: a fresh allocation of ours, two 64 KiB halves.
            let at = unsafe { VirtualAlloc(std::ptr::null(), 2 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
            [at, at + (1 << 16)]
        };
        crate::metal::memory::wrap(pair as usize, 1 << 16);
        let [i, generation] = super::super::inline::words(&View::Constant(pair + 0xff00, 512), true).expect("named whole");
        assert_eq!(direct::slot(i, generation, true, true).err(), Some(direct::PART));
        crate::metal::memory::wrap(beside as usize, 1 << 16);
        let across = direct::translate(pair + 0xff00, 512).expect("wrapped");
        assert!(across.left as u64 >= 512, "{name}: the view is cut short beside the wrap that came: {across:?}");
        direct::all_made();
        direct::TEST_MODE.store(0, Ordering::Relaxed);
        for at in [late, pair, beside] {
            crate::metal::memory::unwrap(at as usize, 0);
        }
        // SAFETY: ours, no longer used.
        unsafe {
            VirtualFree(late as *mut _, 0, MEM_RELEASE);
            VirtualFree(pair as *mut _, 0, MEM_RELEASE);
        }
        // The check: the same slots worked out, made the usual way and compared.
        let (check_heap, checked_slots) = made_in(2);
        assert_eq!(checked_slots, usual, "{name}: with the check the slots are the usual way's");
        let (made_direct, given, checked) = direct::take();
        assert_eq!(made_direct, [0, 0], "{name}: the check writes no slot direct");
        assert!(checked[0] >= 6 && given[direct::SHAPE] >= 1, "{name}: checked {checked:?}, given {given:?}");
        assert_eq!((checked[1], checked[2]), (0, 0), "{name}: the check found slots that differ");
        // A slot that does differ is told: in its entry, its words, its stride, what it is counted as, why it is not kept.
        let [i, generation] = super::super::inline::words(&views[0], true).expect("named whole");
        let worked = || direct::slot(i, generation, true, true).ok().expect("goes direct");
        assert!(direct::same(&worked(), &worked()));
        let differ: [fn(&mut MadeSlot); 6] = [
            |s| s.entry.metadata += 1,
            |s| s.words[2] += 1,
            |s| s.stride += 1,
            |s| s.meta.kind = crate::metal::upload_stats::kind::BUFFER,
            |s| s.meta.unkept = unkept::PART,
            |s| s.meta.null_view += 1,
        ];
        for (n, change) in differ.iter().enumerate() {
            let mut other = worked();
            change(&mut other);
            assert!(!direct::same(&worked(), &other), "{name}: difference {n} is not told");
            direct::expect(0x5107 + n as u64, worked());
            direct::check(0x5107 + n as u64, &other);
        }
        let (_, _, checked) = direct::take();
        assert!(checked[1] >= 6, "{name}: the differences were not counted: {checked:?}");

        // The wrap is released: the slots made direct from it are null, as those made the usual way.
        let before = unsafe { direct_heap.entries.read() };
        crate::metal::memory::unwrap(data as usize, 0);
        for slot in 0..3 {
            // SAFETY: inside the heaps' entries.
            let (d, u) = unsafe { (direct_heap.entries.add(slot).read(), usual_heap.entries.add(slot).read()) };
            assert_eq!(d, u, "{name}: slot {slot} after its wrap's release");
            assert_eq!(direct_heap.keys[slot].load(Ordering::Acquire), FORGOTTEN_KEY, "{name}: slot {slot} still names the wrap released");
        }
        // SAFETY: as above.
        assert_ne!(unsafe { direct_heap.entries.read() }, before);
        drop((usual_heap, direct_heap, check_heap));
        for at in [shared, lazy] {
            crate::metal::memory::unwrap(at as usize, 0);
        }
        for at in [data, records, bare, shared, lazy] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
    }

    /// mac (`VICTORY_MIRROR_VIEW_NOLOCK=1`): a mapped view that takes no
    /// wrap's place enters while `BUILDING` is held shared (as a heap sync
    /// holds it for a batch), and a slot that had found no wrap there is
    /// woken and made from it; a view that overlaps one mapped before still
    /// waits for the shared holder, and so does every view without the
    /// switch.
    #[test]
    fn a_mapped_view_enters_past_a_shared_holder_and_wakes_the_slot_that_missed_it() {
        use crate::metal::memory::{BUILDING, VIEW_NOLOCK_TEST, translate, unwrap_deferred, wrap_slice};
        use std::sync::atomic::AtomicBool;
        let name = "a_mapped_view_enters_past_a_shared_holder_and_wakes_the_slot_that_missed_it";
        let _alone = BUILDING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        // (Its second half is "without the switch", which the test turns on
        // and off itself: with the switch in the environment there is none.)
        if crate::switch::on("VICTORY_MIRROR_VIEW_NOLOCK") {
            println!("SKIPPED {name}: VICTORY_MIRROR_VIEW_NOLOCK=1 is set for the whole run");
            return;
        }
        // SAFETY: fresh allocations of ours; the view's addresses are reserved only (nothing reads them here).
        let alloc = |kind| unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, kind, PAGE_READWRITE) } as u64;
        let (backing, records, view) = (alloc(MEM_RESERVE | MEM_COMMIT), alloc(MEM_RESERVE | MEM_COMMIT), alloc(MEM_RESERVE));
        assert!(backing != 0 && records != 0 && view != 0);
        // The physical pages' buffer, and a view heap whose slot 0 names a constant buffer view inside the view to come.
        let section = m.wrap(backing as *const u8, 1 << 16).expect("a buffer over the pages");
        let heap = MetalHeap::new(false, 8).expect("a view heap");
        let [i, generation] = super::super::inline::words(&View::Constant(view + 0x100, 256), false).expect("named whole");
        let key = u64::from(generation) << 32 | u64::from(i);
        // SAFETY: inside `records` and the heap's entries.
        unsafe { (records as *mut [u32; 3]).write([VIEW_TAG, i, generation]) };
        let entry_at = |slot: usize| unsafe { heap.entries.add(slot).read() };
        heap.sync_ranges(&[(0, 8)], records, 16);
        assert!(translate(view + 0x100, 1).is_none());
        assert_eq!((entry_at(0).gpu, entry_at(0).metadata), (pages::null_gpu(false), 0), "no wrap holds it yet");
        assert_eq!(heap.keys[0].load(Ordering::Acquire), key);
        // Whether a view entered within `wait` while this thread held BUILDING shared; it has entered on return.
        let enters_while_held = |base_offset: usize, len: usize, wait: std::time::Duration| -> bool {
            let entered = AtomicBool::new(false);
            let held = BUILDING.read().unwrap_or_else(|e| e.into_inner());
            std::thread::scope(|s| {
                s.spawn(|| {
                    wrap_slice(view as usize, len, section.handle, base_offset, section.gpu + base_offset as u64);
                    entered.store(true, Ordering::Release);
                });
                let began = std::time::Instant::now();
                while !entered.load(Ordering::Acquire) && began.elapsed() < wait {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                let while_held = entered.load(Ordering::Acquire);
                drop(held);
                while_held
            })
        };
        let (long, short) = (std::time::Duration::from_secs(5), std::time::Duration::from_millis(60));

        VIEW_NOLOCK_TEST.store(true, Ordering::Relaxed);
        assert!(enters_while_held(0, 1 << 16, long), "a view that takes no wrap's place waited for the shared holder");
        assert_eq!(translate(view + 0x100, 1).expect("the view is in").gpu, section.gpu + 0x100);
        assert_eq!(heap.keys[0].load(Ordering::Acquire), FORGOTTEN_KEY, "the slot that missed the view was not woken");
        heap.sync_forgotten(records, 16);
        assert_eq!((entry_at(0).gpu, entry_at(0).metadata), (section.gpu + 0x100, 256), "made from the view that entered");

        // The same addresses mapped anew, elsewhere in the pages: the view there is taken out first, under BUILDING alone.
        assert!(!enters_while_held(0x1000, 0x8000, short), "a view over one mapped before entered past the shared holder");
        assert_eq!(translate(view + 0x100, 1).expect("the new view is in").gpu, section.gpu + 0x1100);
        heap.sync_forgotten(records, 16);
        assert_eq!(entry_at(0).gpu, section.gpu + 0x1100, "the slot of the view taken out is made from the new one");

        // Without the switch every view waits for the shared holder, as before.
        VIEW_NOLOCK_TEST.store(false, Ordering::Relaxed);
        let _ = unwrap_deferred(view as usize, 0x8000);
        assert!(translate(view + 0x100, 1).is_none());
        assert!(!enters_while_held(0, 1 << 16, short), "without the switch a view entered past the shared holder");
        assert_eq!(translate(view + 0x100, 1).expect("the view is in").gpu, section.gpu + 0x100);

        let _ = unwrap_deferred(view as usize, 1 << 16);
        drop(heap);
        m.release(section.handle);
        for at in [backing, records, view] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
    }

    /// mac (`VICTORY_UNWRAP_BATCH=1`): a mapped view goes in two steps. The first does not wait for a
    /// shared holder of `BUILDING` (a heap sync making slots): the view is out of the wraps at once, and a
    /// slot made from it keeps naming it. The second waits for the holder and empties the slot; the check
    /// on itself finds the slot before it and none after. A view that enters over the same addresses
    /// before the second step has it run first, so the slot is made again from the new view. And when
    /// 256 views are leaving, the second step runs by itself.
    #[test]
    fn a_mapped_view_goes_in_two_steps_and_its_slots_are_emptied_in_the_second() {
        use crate::metal::memory::{BUILDING, UNWRAP_BATCH_TEST, leave, leave_now, leaving_now, translate, unwrap_deferred, wrap_slice};
        use std::sync::atomic::AtomicBool;
        let name = "a_mapped_view_goes_in_two_steps_and_its_slots_are_emptied_in_the_second";
        let _alone = BUILDING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        // SAFETY: fresh allocations of ours; the views' addresses are reserved only (nothing reads them here).
        let alloc = |kind, len: usize| unsafe { VirtualAlloc(std::ptr::null(), len, kind, PAGE_READWRITE) } as u64;
        let (backing, records, view) = (alloc(MEM_RESERVE | MEM_COMMIT, 1 << 16), alloc(MEM_RESERVE | MEM_COMMIT, 1 << 16), alloc(MEM_RESERVE, 1 << 16));
        let many = alloc(MEM_RESERVE, 256 << 16);
        assert!(backing != 0 && records != 0 && view != 0 && many != 0);
        let section = m.wrap(backing as *const u8, 1 << 16).expect("a buffer over the pages");
        let heap = MetalHeap::new(false, 8).expect("a view heap");
        let [i, generation] = super::super::inline::words(&View::Constant(view + 0x100, 256), false).expect("named whole");
        let key = u64::from(generation) << 32 | u64::from(i);
        // SAFETY: inside `records` and the heap's entries.
        unsafe { (records as *mut [u32; 3]).write([VIEW_TAG, i, generation]) };
        let entry_at = |slot: usize| unsafe { heap.entries.add(slot).read() };
        wrap_slice(view as usize, 1 << 16, section.handle, 0, section.gpu);
        heap.sync_ranges(&[(0, 8)], records, 16);
        heap.sync_forgotten(records, 16);
        assert_eq!((entry_at(0).gpu, entry_at(0).metadata), (section.gpu + 0x100, 256), "made from the view");
        let wrap_id = translate(view + 0x100, 1).expect("the view is in").wrap_id;
        assert_eq!(slots_naming(&[wrap_id], false), 1);

        UNWRAP_BATCH_TEST.store(true, Ordering::Relaxed);
        // Step 1 while this thread holds BUILDING shared, as a slot's maker does from its lookup to its note.
        {
            let gone = AtomicBool::new(false);
            let held = BUILDING.read().unwrap_or_else(|e| e.into_inner());
            std::thread::scope(|s| {
                s.spawn(|| {
                    let _ = unwrap_deferred(view as usize, 1 << 16);
                    gone.store(true, Ordering::Release);
                });
                let began = std::time::Instant::now();
                while !gone.load(Ordering::Acquire) && began.elapsed() < std::time::Duration::from_secs(5) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                assert!(gone.load(Ordering::Acquire), "the view's first step waited for the shared holder");
                // (Nothing can run the second step while BUILDING is held shared here.)
                assert!(translate(view + 0x100, 1).is_none(), "the view is still found after its first step");
                assert_eq!(heap.keys[0].load(Ordering::Acquire), key, "the slot was emptied before the second step");
                assert_eq!(entry_at(0).gpu, section.gpu + 0x100);
                assert_eq!(slots_naming(&[wrap_id], false), 1, "the check on itself does not see the slot that still names the view");
                assert!(leaving_now().0 >= 1);
                drop(held);
            });
        }
        leave_now(leave::SUBMISSION);
        // (Another test's thread may have taken the list and be emptying the slots, `BUILDING` held alone:
        // `leave_now` has nothing to do then. A submission takes `BUILDING` shared next, and so waits for it.)
        drop(BUILDING.read().unwrap_or_else(|e| e.into_inner()));
        assert_eq!(heap.keys[0].load(Ordering::Acquire), FORGOTTEN_KEY, "the second step left the slot naming the view that went");
        assert_eq!(entry_at(0).gpu, pages::null_gpu(false));
        assert_eq!(slots_naming(&[wrap_id], false), 0);

        // The same addresses mapped anew before the second step: it runs first, and the slot is made from the new view.
        wrap_slice(view as usize, 1 << 16, section.handle, 0, section.gpu);
        heap.sync_forgotten(records, 16);
        assert_eq!(entry_at(0).gpu, section.gpu + 0x100, "made again from the view that came back");
        {
            let held = BUILDING.read().unwrap_or_else(|e| e.into_inner());
            std::thread::scope(|s| {
                let going = s.spawn(|| {
                    let _ = unwrap_deferred(view as usize, 1 << 16);
                    wrap_slice(view as usize, 0x8000, section.handle, 0x1000, section.gpu + 0x1000);
                });
                // (The new view's entering needs the second step, which waits for this holder.)
                std::thread::sleep(std::time::Duration::from_millis(60));
                assert!(!going.is_finished(), "a view entered over one still leaving, before its second step");
                assert_eq!(heap.keys[0].load(Ordering::Acquire), key);
                drop(held);
            });
        }
        assert_eq!(translate(view + 0x100, 1).expect("the new view is in").gpu, section.gpu + 0x1100);
        heap.sync_forgotten(records, 16);
        assert_eq!(entry_at(0).gpu, section.gpu + 0x1100, "the slot of the view that went is made from the new one");
        let _ = unwrap_deferred(view as usize, 0x8000);
        leave_now(leave::SUBMISSION);

        // 256 views leaving: the second step runs by itself (it waits for the shared holder here, so the list is seen full).
        for k in 0..256usize {
            wrap_slice(many as usize + (k << 16), 1 << 16, section.handle, 0, section.gpu);
        }
        let full_before = leaving_now().1;
        {
            let held = BUILDING.read().unwrap_or_else(|e| e.into_inner());
            std::thread::scope(|s| {
                let going = s.spawn(|| {
                    for k in 0..256usize {
                        let _ = unwrap_deferred(many as usize + (k << 16), 1 << 16);
                    }
                });
                let began = std::time::Instant::now();
                while leaving_now().0 < 256 && began.elapsed() < std::time::Duration::from_secs(10) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                assert!(leaving_now().0 >= 256, "the views did not leave while BUILDING was held shared: {}", leaving_now().0);
                std::thread::sleep(std::time::Duration::from_millis(20));
                assert!(!going.is_finished(), "the full list's second step did not wait for the shared holder");
                drop(held);
            });
        }
        assert!(leaving_now().1 > full_before, "the second step did not run for the full list");
        leave_now(leave::SUBMISSION);
        UNWRAP_BATCH_TEST.store(false, Ordering::Relaxed);

        drop(heap);
        m.release(section.handle);
        for at in [backing, records, view, many] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
    }

    /// mac (`VICTORY_XMEM_WRAPS`, `metal::memory::many`): the views of a
    /// portion enter the wraps together and leave them together, and what
    /// stands after is what one view at a time leaves: a view entered is
    /// found with its own slice; one that is there already is left; one
    /// over whose addresses a wrap lies takes its place the exclusive way;
    /// the views that went are found no more while one beside them stays;
    /// other pages enter at their addresses at once (their second step run
    /// first); and a slot made from a view that went is made again from the
    /// one that came.
    #[test]
    fn a_portions_views_go_and_enter_together_as_one_at_a_time_would() {
        use crate::metal::memory::many::{unwrap_many, wrap_holding, wrap_many};
        use crate::metal::memory::{UNWRAP_BATCH_TEST, VIEW_NOLOCK_TEST, leave, leave_now, translate, wrap_slice};
        let name = "a_portions_views_go_and_enter_together_as_one_at_a_time_would";
        let _alone = BUILDING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        const PAGE: usize = 1 << 16;
        // SAFETY: fresh allocations of ours; the views' addresses are reserved only (nothing reads them here).
        let alloc = |kind, len: usize| unsafe { VirtualAlloc(std::ptr::null(), len, kind, PAGE_READWRITE) } as u64;
        let (backing, records, views) = (alloc(MEM_RESERVE | MEM_COMMIT, 8 * PAGE), alloc(MEM_RESERVE | MEM_COMMIT, PAGE), alloc(MEM_RESERVE, 8 * PAGE));
        assert!(backing != 0 && records != 0 && views != 0);
        let section = m.wrap(backing as *const u8, 8 * PAGE).expect("a buffer over the pages");
        let (handle, gpu) = (section.handle, section.gpu);
        // (The view at address page `a` of the section's page `p`.)
        let at = |a: usize| views as usize + a * PAGE;
        let view = |a: usize, p: usize| (at(a), PAGE, handle, p * PAGE, gpu + (p * PAGE) as u64);
        let holds = |a: usize| wrap_holding(at(a) + 0x100).map(|(start, len, h, offset, g)| (start, len, h == handle, offset, g));
        let page = |a: usize, p: usize| Some((at(a), PAGE, true, p * PAGE, gpu + (p * PAGE) as u64));
        UNWRAP_BATCH_TEST.store(true, Ordering::Relaxed);
        VIEW_NOLOCK_TEST.store(true, Ordering::Relaxed);

        // Four views enter together.
        wrap_many(&[view(0, 0), view(1, 1), view(2, 2), view(3, 3)]);
        for a in 0..4 {
            assert_eq!(holds(a), page(a, a), "view {a} entered");
            assert_eq!(translate(at(a) as u64 + 0x100, 1).map(|place| place.gpu), Some(gpu + (a * PAGE) as u64 + 0x100));
        }
        // One that is there already is left as it is; one of no length or no buffer is not entered.
        let id = translate(at(1) as u64, 1).expect("in").wrap_id;
        wrap_many(&[view(1, 1), (at(5), 0, handle, 0, gpu), (at(6), PAGE, 0, 0, gpu)]);
        assert_eq!(translate(at(1) as u64, 1).expect("still in").wrap_id, id, "the same view was entered anew");
        assert_eq!((holds(5), holds(6)), (None, None));

        // A slot made from view 2.
        let heap = MetalHeap::new(false, 8).expect("a view heap");
        let [i, generation] = super::super::inline::words(&View::Constant(at(2) as u64 + 0x100, 256), false).expect("named whole");
        // SAFETY: inside `records` and the heap's entries.
        unsafe { (records as *mut [u32; 3]).write([VIEW_TAG, i, generation]) };
        let entry_at = |slot: usize| unsafe { heap.entries.add(slot).read() };
        heap.sync_ranges(&[(0, 8)], records, 16);
        heap.sync_forgotten(records, 16);
        assert_eq!(entry_at(0).gpu, gpu + (2 * PAGE) as u64 + 0x100, "made from view 2");

        // Three go together; the one beside them stays.
        let waits = unwrap_many(&[(at(0), PAGE), (at(1), PAGE), (at(2), PAGE)]);
        assert_eq!(waits.len(), 3);
        for a in 0..3 {
            assert_eq!(holds(a), None, "view {a} went");
            assert!(translate(at(a) as u64 + 0x100, 1).is_none());
        }
        assert_eq!(holds(3), page(3, 3));
        // Nothing where nothing is: no number, and nothing changed.
        assert_eq!(unwrap_many(&[(at(0), PAGE), (at(7), PAGE)]), vec![None, None]);

        // Other pages at the same addresses, together: the views still leaving are let go first, and the
        // slot is made again from the page that came.
        wrap_many(&[view(0, 4), view(1, 5), view(2, 6)]);
        for a in 0..3 {
            assert_eq!(holds(a), page(a, a + 4), "address {a} has its new page");
        }
        heap.sync_forgotten(records, 16);
        assert_eq!(entry_at(0).gpu, gpu + (6 * PAGE) as u64 + 0x100, "the slot is made from the page that came");

        // A view over whose addresses a wrap lies (two pages at 3, where one page stands) takes its place.
        wrap_many(&[(at(3), 2 * PAGE, handle, 0, gpu), view(5, 7)]);
        assert_eq!(wrap_holding(at(4)).map(|(start, len, _, offset, _)| (start, len, offset)), Some((at(3), 2 * PAGE, 0)));
        assert_eq!(holds(5), page(5, 7));

        // As one at a time leaves the same: the table of a second set of addresses entered by `wrap_slice`.
        let _ = unwrap_many(&[(at(0), PAGE), (at(1), PAGE), (at(2), PAGE), (at(3), 2 * PAGE), (at(5), PAGE)]);
        leave_now(leave::SUBMISSION);
        for a in 0..8 {
            assert_eq!(holds(a), None, "address {a} is free at the end");
        }
        wrap_slice(at(0), PAGE, handle, 0, gpu);
        let one = wrap_holding(at(0));
        let _ = unwrap_many(&[(at(0), PAGE)]);
        leave_now(leave::SUBMISSION);
        wrap_many(&[view(0, 0)]);
        assert_eq!(wrap_holding(at(0)), one, "entered together, a view is the wrap it is entered alone");
        let _ = unwrap_many(&[(at(0), PAGE)]);
        leave_now(leave::SUBMISSION);

        UNWRAP_BATCH_TEST.store(false, Ordering::Relaxed);
        VIEW_NOLOCK_TEST.store(false, Ordering::Relaxed);
        drop(heap);
        m.release(handle);
        for at in [backing, records, views] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
    }

    /// mac (`VICTORY_MIRROR_VIEW_NOLOCK=1`): a view may enter at any step of
    /// a slot that found no wrap for its memory, since nothing keeps the
    /// two apart any more; whichever step it is, the slot is made from the
    /// view by the next sync of the forgotten slots. (The step between the
    /// look at the wraps' count and the slot's key lost the slot when the
    /// key was stored after the look: characters drew without faces, run
    /// bd_w of 14 Dec 2026.)
    #[test]
    fn a_view_entering_at_any_step_of_a_slot_that_missed_it_has_the_slot_made_again() {
        use crate::metal::memory::{VIEW_NOLOCK_TEST, translate, unwrap_deferred, wrap_slice};
        let name = "a_view_entering_at_any_step_of_a_slot_that_missed_it_has_the_slot_made_again";
        let _alone = BUILDING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        // SAFETY: fresh allocations of ours; the view's addresses are reserved only.
        let alloc = |kind| unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, kind, PAGE_READWRITE) } as u64;
        let (backing, records, view) = (alloc(MEM_RESERVE | MEM_COMMIT), alloc(MEM_RESERVE | MEM_COMMIT), alloc(MEM_RESERVE));
        assert!(backing != 0 && records != 0 && view != 0);
        let section = m.wrap(backing as *const u8, 1 << 16).expect("a buffer over the pages");
        let (handle, gpu) = (section.handle, section.gpu);
        let [i, generation] = super::super::inline::words(&View::Constant(view + 0x100, 256), false).expect("named whole");
        // SAFETY: inside `records`.
        unsafe { (records as *mut [u32; 3]).write([VIEW_TAG, i, generation]) };
        VIEW_NOLOCK_TEST.store(true, Ordering::Relaxed);
        let mut lost = Vec::new();
        for step in 0..4u8 {
            let heap = MetalHeap::new(false, 8).expect("a view heap");
            assert!(translate(view + 0x100, 1).is_none(), "step {step}: the view is out");
            let entered = std::rc::Rc::new(std::cell::Cell::new(false));
            let seen = entered.clone();
            MISSED_STOP.with(|s| {
                *s.borrow_mut() = Some(Box::new(move |at| {
                    if at == step && !seen.replace(true) {
                        wrap_slice(view as usize, 1 << 16, handle, 0, gpu);
                    }
                }))
            });
            heap.sync_ranges(&[(0, 8)], records, 16);
            MISSED_STOP.with(|s| *s.borrow_mut() = None);
            assert!(entered.get(), "step {step}: the slot never reached it");
            assert!(translate(view + 0x100, 1).is_some(), "step {step}: the view is in");
            heap.sync_forgotten(records, 16);
            // SAFETY: inside the heap's entries.
            let made = unsafe { heap.entries.read() };
            if (made.gpu, made.metadata) != (gpu + 0x100, 256) {
                lost.push((step, made.gpu == pages::null_gpu(false), heap.keys[0].load(Ordering::Acquire) == FORGOTTEN_KEY));
            }
            drop(heap);
            let _ = unwrap_deferred(view as usize, 1 << 16);
            // (With `VICTORY_UNWRAP_BATCH=1` set for the run: the view goes whole before the next step, whose
            // slot must miss it; a kept record of a view still leaving would be found.)
            crate::metal::memory::leave_now(crate::metal::memory::leave::SUBMISSION);
        }
        VIEW_NOLOCK_TEST.store(false, Ordering::Relaxed);
        m.release(handle);
        for at in [backing, records, view] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
        assert!(lost.is_empty(), "the slot stayed as it was made without the view at steps (step, null, still marked): {lost:?}");
    }

    /// mac (`VICTORY_BUILDING_SHORT=1`): a heap sync that lets `BUILDING` go
    /// between pieces of a batch makes every slot of the batch as one that
    /// holds it throughout does.
    #[test]
    fn with_building_short_a_batch_is_made_in_pieces_and_its_slots_are_the_same() {
        let name = "with_building_short_a_batch_is_made_in_pieces_and_its_slots_are_the_same";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        }
        const SLOTS: u32 = 700;
        // SAFETY: fresh allocations of ours.
        let alloc = || unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        let (data, records) = (alloc(), alloc());
        crate::metal::memory::wrap(data as usize, 1 << 16);
        // Constant buffer views, one a slot, each 64 bytes further in.
        for slot in 0..u64::from(SLOTS) {
            let [i, generation] = super::super::inline::words(&View::Constant(data + slot * 64, 64), false).expect("named whole");
            // SAFETY: inside `records`, 16 bytes a record.
            unsafe { ((records + slot * 16) as *mut [u32; 3]).write([VIEW_TAG, i, generation]) };
        }
        // What a heap's slots are once the batch is made, and how many times the lock was let go in it.
        let made = |short: bool| {
            let heap = MetalHeap::new(false, 1024).expect("a view heap");
            BUILDING_SHORT_TEST.store(short, Ordering::Relaxed);
            let before = crate::mirror_cover::let_go_count();
            heap.sync_ranges(&[(0, SLOTS)], records, 16);
            let let_go = crate::mirror_cover::let_go_count() - before;
            BUILDING_SHORT_TEST.store(false, Ordering::Relaxed);
            // SAFETY: inside the heap's entries.
            let slots: Vec<(Entry, u64, u64)> = (0..SLOTS as usize)
                .map(|s| (unsafe { heap.entries.add(s).read() }, heap.keys[s].load(Ordering::Acquire), heap.slot_wraps[s].load(Ordering::Relaxed)))
                .collect();
            (slots, let_go)
        };
        let (whole, let_go_whole) = made(false);
        let (pieces, let_go_pieces) = made(true);
        assert_eq!(let_go_whole, 0, "one hold without the switch");
        assert_eq!(let_go_pieces, 2, "700 slots of three stripes: three pieces");
        assert_eq!(pieces, whole);
        let base = crate::metal::memory::translate(data, 1).expect("wrapped").gpu;
        assert_eq!((whole[3].0.gpu, whole[3].0.metadata), (base + 3 * 64, 64));
        assert_eq!((whole[699].0.gpu, whole[699].0.metadata), (base + 699 * 64, 64), "the last piece's last slot");
        assert!(whole.iter().all(|s| s.1 != 0 && s.2 != 0), "every slot has its key and its wrap");
        crate::metal::memory::unwrap(data as usize, 0);
        for at in [data, records] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
    }

    /// What a slot written again costs the CPU, with the process's switches:
    /// 4,096 buffer views of one wrap, their records changed whole between
    /// two sets, 40 syncs a sample. Nothing is submitted. Prints the
    /// samples' least and median, to compare builds of one source; the slots
    /// are checked against what the records say.
    /// `cargo test --release -p victory-gpu --lib recording_cost -- --ignored --nocapture --test-threads=1`
    #[test]
    #[ignore = "a measurement: run by name"]
    fn recording_cost_of_slots() {
        let name = "recording_cost_of_slots";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        }
        const SLOTS: u32 = 4096;
        const SYNCS: u32 = 40;
        const LEN: usize = 1 << 20;
        // SAFETY: fresh allocations of ours.
        let alloc = || unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        let (data, first, second) = (alloc(), alloc(), alloc());
        crate::metal::memory::wrap(data as usize, LEN);
        // (The second set: the same views from the other end, so every slot changes.)
        let offset = |set: u64, slot: u64| 64 * if set == 0 { slot } else { 2 * u64::from(SLOTS) - 1 - slot };
        for (set, records) in [(0, first), (1, second)] {
            for slot in 0..u64::from(SLOTS) {
                let [i, generation] = super::super::inline::words(&View::Constant(data + offset(set, slot), 64), false).expect("named whole");
                // SAFETY: inside `records`, 16 bytes a record.
                unsafe { ((records + slot * 16) as *mut [u32; 3]).write([VIEW_TAG, i, generation]) };
            }
        }
        let heap = MetalHeap::new(false, SLOTS).expect("a view heap");
        let gpu = crate::metal::memory::translate(data, 1).expect("wrapped").gpu;
        let mut samples = Vec::new();
        for sample in 0..25 {
            let began = std::time::Instant::now();
            for k in 0..SYNCS {
                heap.sync_ranges(&[(0, SLOTS)], if k % 2 == 0 { first } else { second }, 16);
            }
            // (The first few warm it up.)
            if sample >= 5 {
                samples.push(began.elapsed().as_nanos() as f64 / f64::from(SYNCS * SLOTS));
            }
        }
        samples.sort_by(f64::total_cmp);
        for slot in 0..u64::from(SLOTS) {
            // SAFETY: inside the heap's entries.
            let entry = unsafe { heap.entries.add(slot as usize).read() };
            assert_eq!((entry.gpu, entry.metadata), (gpu + offset(1, slot), 64), "{name}: slot {slot}");
        }
        println!("{name}: least {:.2} median {:.2} ns a slot", samples[0], samples[samples.len() / 2]);
        drop(heap);
        crate::metal::memory::unwrap(data as usize, 0);
        for at in [data, first, second] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
    }

    /// What the shape of a placed view costs the threads that record, with the
    /// process's switches (`VICTORY_SHAPES_SHARED` and without): one thread
    /// and six at once, over 64 shapes and over 90,000 in no order. `made`: a
    /// changed slot of a buffer view, five a batch through
    /// [`MetalHeap::sync_indices`]; `short`: its short form looked up alone;
    /// `view`: a view given back from its record (what the usual way does).
    /// The threads live through all samples and have met every shape before
    /// the first, as the title's have, and each has gone through 24 MiB of its
    /// own before a sample where it says cold. A sample is the slowest
    /// thread's time by the clock; nothing is submitted.
    /// `cargo test --release -p victory-gpu --lib recording_cost_of_placed -- --ignored --nocapture --test-threads=1`
    #[test]
    #[ignore = "a measurement: run by name"]
    fn recording_cost_of_placed_views_by_shapes() {
        let name = "recording_cost_of_placed_views_by_shapes";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        }
        if direct::mode() != direct::Mode::On {
            println!("SKIPPED {name}: needs VICTORY_SLOT_DIRECT=1 and VICTORY_VIEW_SHAPE_PADDING=2");
            return;
        }
        const EACH: usize = 4096;
        const THREADS: usize = 6;
        const BATCH: usize = 5;
        const WRAPS: usize = 8;
        const LEN: usize = 1 << 20;
        const SHAPES: usize = 90_000;
        const SAMPLES: usize = 45;
        const ROUNDS: usize = 8;
        // SAFETY: fresh allocations of ours.
        let alloc = || unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        let data: Vec<u64> = (0..WRAPS).map(|_| alloc()).collect();
        for &at in &data {
            crate::metal::memory::wrap(at as usize, LEN);
        }
        let slots = EACH * THREADS;
        // A structured view of 32 records of 16 bytes in a buffer whose width tells the shape.
        let view = |shape: usize, at: u64| {
            let mut resource = [0u32; 14];
            (resource[0], resource[4]) = (1, 0x8000 + 4 * shape as u32);
            let mut desc = [0u32; 16];
            (desc[0], desc[1], desc[2], desc[4], desc[6], desc[7]) = (0, 1, 0x1688, 4, 32, 16);
            (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
            View::Placed(false, resource, desc)
        };
        let words = |shape: usize, at: u64| super::super::inline::words(&view(shape, at), true).expect("named whole");
        let all: Vec<[u32; 2]> = (0..SHAPES).map(|shape| words(shape, data[0])).collect();
        let address = |set: usize, slot: usize| data[slot / 16 % WRAPS] + 256 * ((slot + set * 2048) % 4080) as u64;
        // The slots' records twice (the second names other addresses, so every slot changes), over `many` shapes.
        let records_of = |many: usize| -> [u64; 2] {
            std::array::from_fn(|set| {
                let records = alloc();
                for slot in 0..slots {
                    let [i, generation] = words((slot * 7919 + set * 31) % many, address(set, slot));
                    // SAFETY: inside `records`, 16 bytes a record.
                    unsafe { ((records + slot as u64 * 16) as *mut [u32; 3]).write([VIEW_TAG, i, generation]) };
                }
                records
            })
        };
        let sets = [records_of(64), records_of(SHAPES)];
        let heap = MetalHeap::new(false, slots as u32).expect("a view heap");
        let as_data = crate::shader_cache::descriptor_as_data();
        let shared = super::super::inline::shapes_shared();
        const WAYS: [&str; 3] = ["made", "short", "view"];
        for (threads, cold) in [(1, false), (THREADS, false), (1, true), (THREADS, true)] {
            for (sets, many) in sets.iter().zip([64, SHAPES]) {
                for (way, said) in WAYS.iter().enumerate() {
                    let start = std::sync::Barrier::new(threads);
                    let took: Vec<Vec<f64>> = std::thread::scope(|scope| {
                        let running: Vec<_> = (0..threads)
                            .map(|thread| {
                                let (start, heap, all) = (&start, &heap, &all);
                                scope.spawn(move || {
                                    for &[i, generation] in all {
                                        let (_, number) = super::super::inline::placed(i, generation).expect("placed");
                                        assert!(direct::short(number, as_data).is_some() && view_at(i, generation).is_some());
                                    }
                                    let first = thread * EACH;
                                    let mut batch = Vec::with_capacity(BATCH);
                                    let mut other = vec![0u64; if cold { 24 << 17 } else { 0 }];
                                    let mut samples = Vec::with_capacity(SAMPLES);
                                    for _ in 0..SAMPLES {
                                        start.wait();
                                        let mut spent = std::time::Duration::ZERO;
                                        for round in 0..ROUNDS {
                                            for word in other.iter_mut().step_by(8) {
                                                *word = word.wrapping_add(1);
                                            }
                                            std::hint::black_box(&other);
                                            let records = sets[round % 2];
                                            let began = std::time::Instant::now();
                                            for at in (first..first + EACH).step_by(BATCH) {
                                                let until = (at + BATCH).min(first + EACH);
                                                if way == 0 {
                                                    batch.clear();
                                                    batch.extend((at..until).map(|slot| (slot as u32, records + slot as u64 * 16)));
                                                    std::hint::black_box(heap.sync_indices(&mut batch));
                                                    continue;
                                                }
                                                for slot in at..until {
                                                    // SAFETY: a record of `sets`.
                                                    let [_, i, generation] = unsafe { ((records + slot as u64 * 16) as *const [u32; 3]).read_volatile() };
                                                    if way == 1 {
                                                        let (_, number) = super::super::inline::placed(i, generation).expect("placed");
                                                        std::hint::black_box(direct::short(number, as_data));
                                                    } else {
                                                        std::hint::black_box(super::super::inline::view_of(i, generation));
                                                    }
                                                }
                                            }
                                            spent += began.elapsed();
                                        }
                                        samples.push(spent.as_nanos() as f64 / (ROUNDS * EACH) as f64);
                                    }
                                    samples
                                })
                            })
                            .collect();
                        running.into_iter().map(|t| t.join().expect("a thread of the measurement")).collect()
                    });
                    // (The first few warm it up.)
                    let mut slowest: Vec<f64> = (5..SAMPLES).map(|k| took.iter().map(|t| t[k]).fold(0.0, f64::max)).collect();
                    slowest.sort_by(f64::total_cmp);
                    let caches = if cold { "cold" } else { "warm" };
                    println!(
                        "{name}: shared {shared}, {threads} threads, {caches}, {many} shapes, {said}: least {:.1} median {:.1} ns",
                        slowest[0],
                        slowest[slowest.len() / 2]
                    );
                }
            }
        }
        for slot in (0..slots).step_by(97) {
            // SAFETY: inside the heap's entries.
            let entry = unsafe { heap.entries.add(slot).read() };
            let gpu = crate::metal::memory::translate(address(1, slot) + 64, 512).expect("wrapped").gpu;
            assert_eq!((entry.gpu, entry.metadata), (gpu, 512), "{name}: slot {slot}");
        }
        drop(heap);
        for &at in &data {
            crate::metal::memory::unwrap(at as usize, 0);
        }
        for at in data.into_iter().chain(sets.into_iter().flatten()) {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
    }

    /// mac (`VICTORY_HEAP_SYNC_STATS=1`): a heap sync makes the same slots with
    /// its counts of view records made lately and its timings of every 64th
    /// slot as without; with it it has counted and timed, without it not.
    #[test]
    fn a_heap_sync_makes_the_same_slots_with_its_detail_counted_and_without() {
        use crate::metal::upload_stats::{DETAIL_TEST, kind_timer};
        let name = "a_heap_sync_makes_the_same_slots_with_its_detail_counted_and_without";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        }
        const SLOTS: u32 = 700;
        // SAFETY: fresh allocations of ours.
        let alloc = || unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        let (data, records) = (alloc(), alloc());
        crate::metal::memory::wrap(data as usize, 1 << 16);
        // Constant buffer views, each 64 bytes further in; every seventh slot cleared, every eleventh no view.
        for slot in 0..u64::from(SLOTS) {
            let [i, generation] = super::super::inline::words(&View::Constant(data + slot * 64, 64), false).expect("named whole");
            let record = if slot % 7 == 3 { [VIEW_TAG, 0, 0] } else if slot % 11 == 5 { [0, i, generation] } else { [VIEW_TAG, i, generation] };
            // SAFETY: inside `records`, 16 bytes a record.
            unsafe { ((records + slot * 16) as *mut [u32; 3]).write(record) };
        }
        // (On a thread of its own: the switch and the count of makings are a thread's.)
        let made = |detail: bool| {
            std::thread::scope(|s| {
                s.spawn(move || {
                    DETAIL_TEST.set(Some(detail));
                    let heap = MetalHeap::new(false, 1024).expect("a view heap");
                    // Twice: the second finds every slot as it is.
                    heap.sync_ranges(&[(0, SLOTS)], records, 16);
                    heap.sync_ranges(&[(0, SLOTS)], records, 16);
                    // SAFETY: inside the heap's entries.
                    let slots: Vec<(Entry, u64, u64)> = (0..SLOTS as usize)
                        .map(|s| (unsafe { heap.entries.add(s).read() }, heap.keys[s].load(Ordering::Acquire), heap.slot_wraps[s].load(Ordering::Relaxed)))
                        .collect();
                    // Whether this thread's makings were counted for the timing: the next 64 have one timed.
                    (slots, (0..64).any(|_| kind_timer().is_some()))
                })
                .join()
                .unwrap()
            })
        };
        let (with, timed) = made(true);
        let (without, untimed) = made(false);
        assert!(timed && !untimed);
        assert_eq!(with, without);
        let views = with.iter().filter(|s| s.1 != 0).count();
        assert!(views > 500 && views < SLOTS as usize, "{views} views, the rest cleared");
        crate::metal::memory::unwrap(data as usize, 0);
        for at in [data, records] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
    }

    #[test]
    fn a_placed_buffer_view_is_the_range_of_its_memory() {
        if crate::metal::metal().is_none() {
            println!("SKIPPED a_placed_buffer_view_is_the_range_of_its_memory: no Metal bridge");
            return;
        }
        // SAFETY: a fresh allocation of ours.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        crate::metal::memory::wrap(at as usize, 1 << 16);
        // A buffer of 64 KiB; a raw SRV of 0x20 elements from element 0x10.
        let mut resource = [0u32; 14];
        resource[0] = 1;
        resource[4] = 1 << 16;
        let mut desc = [0u32; 16];
        desc[0] = 39;
        desc[1] = 1;
        desc[4] = 0x10;
        desc[6] = 0x20;
        desc[8] = 1;
        desc[10] = at as u32;
        desc[11] = (at >> 32) as u32;
        let e = entry(&View::Placed(false, resource, desc), false, &mut SlotMeta::default());
        let base = crate::metal::memory::translate(at, 1).expect("wrapped").gpu;
        assert_eq!((e.gpu, e.metadata), (base + 0x40, 0x80));
        crate::metal::memory::unwrap(at as usize, 0);
        // SAFETY: ours, no longer used.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }

    #[cfg(victory_dxc_metal)]
    const BOUNDS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/metal-bounds.dxil"));

    /// D3D12 reads 0 past a view's end and drops writes there, and titles
    /// count on it; through Metal, where the entry's length is all that
    /// bounds a raw view, such accesses must not fault the GPU either:
    /// bounds-test.hlsl, reading and writing 16 MiB past 256-byte views.
    #[cfg(victory_dxc_metal)]
    #[test]
    fn accesses_past_a_views_end_read_zero_and_do_not_fault() {
        use victory_shader::emit::root::{Param, ParamKind, RootLayout, Visibility, with_root_signature};
        let name = "accesses_past_a_views_end_read_zero_and_do_not_fault";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        let layout = RootLayout {
            params: vec![Param { kind: ParamKind::Constants { dwords: 4 }, register: 0, space: 0, visibility: Visibility::All }],
            samplers: Vec::new(),
            flags: RootLayout::flags_for(true),
        };
        let container = with_root_signature(BOUNDS, &layout.serialize()).expect("container");
        let pipeline = match m.compute_pipeline(&container) {
            Ok(p) => p,
            Err(e) if e.contains("VICTORY_MSC_LIB") => {
                println!("SKIPPED {name}: {e}");
                return;
            }
            Err(e) => panic!("pipeline: {e}"),
        };
        // SAFETY: fresh allocations of ours.
        let alloc = || unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        let (data, out, heap) = (alloc(), alloc(), alloc());
        for at in [data, out] {
            crate::metal::memory::wrap(at as usize, 1 << 16);
            // As title buffers (see the typed test).
            pages::name_buffer(at, 1 << 16);
        }
        // SAFETY: inside `data`.
        unsafe { std::slice::from_raw_parts_mut(data as *mut u32, 1 << 14) }.fill(0x1234_5678);
        // An R32_UINT typed SRV of 64 elements.
        let mut typed = [0u32; 10];
        (typed[0], typed[1], typed[6]) = (42, 1, 64);
        let entries = [
            Entry::default(),
            buffer(data, 256, &mut SlotMeta::default()),
            buffer_view(data, 256, Some(&typed), false, &mut SlotMeta::default()),
            buffer(out, 256, &mut SlotMeta::default()),
        ];
        assert!(entries[2].view != 0, "a texture buffer: {entries:?}");
        // SAFETY: the heap's first four entries.
        unsafe { std::ptr::copy_nonoverlapping(entries.as_ptr(), heap as *mut Entry, 4) };
        let heap_wrap = m.wrap(heap as *const u8, 1 << 16).expect("wrap the heap");
        let past = 16u32 << 20;
        let arguments: Vec<u8> = [1u32, 2, 3, past].iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut s = crate::metal::Stream::default();
        s.dispatch(pipeline.handle, pipeline.threads, (heap_wrap.handle, 0), &arguments, [1, 1, 1]);
        let serial = m.submit(&mut s).expect("submit");
        assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "the GPU did not finish");
        let errors = m.errors();
        // SAFETY: the output's first words; the GPU is done.
        let got = unsafe { std::slice::from_raw_parts(out as *const u32, 32) }.to_vec();
        for at in [data, out] {
            pages::buffer_released(at, 1 << 16);
            crate::metal::memory::unwrap(at as usize, 0);
        }
        m.release(heap_wrap.handle);
        m.release(pipeline.handle);
        for at in [data, out, heap] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
        assert_eq!(errors, 0, "an access past a view's end faulted the GPU");
        assert!(got.iter().all(|&w| w == 0), "reads past the end give 0: {got:x?}");
    }

    #[cfg(victory_dxc_metal)]
    const BOUNDS_PS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/metal-bounds-ps.dxil"));
    #[cfg(victory_dxc_metal)]
    const DRAW_VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/metal-draw-vs.dxil"));

    /// `VICTORY_METAL_NOBOUNDS_PS` (series 6, C2): a render pipeline given its
    /// second without the pixel program's bounds checks is drawn with the
    /// second in its place. bounds-test.hlsl's pixel form reads a raw view of
    /// 256 bytes at a byte offset, over a buffer of 64 KiB whose word i holds
    /// 0x5000_0000 + i: inside the view both pipelines read the word; past its
    /// end the first reads 0 and the second the buffer's word (what the
    /// bounds checks were). Not with `VICTORY_METAL_AB=bounds_ps` (the second
    /// would be set in half B alone).
    #[cfg(victory_dxc_metal)]
    #[test]
    fn a_pixel_programs_second_without_bounds_checks_is_drawn_in_the_firsts_place() {
        use crate::metal::{Program, RenderTargets, TextureArgs, blend_word, stream};
        use victory_shader::emit::root::{Param, ParamKind, RootLayout, Visibility, with_root_signature};
        let name = "a_pixel_programs_second_without_bounds_checks_is_drawn_in_the_firsts_place";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        if std::env::var("VICTORY_METAL_AB").is_ok_and(|ab| ab.trim() == "bounds_ps") {
            println!("SKIPPED {name}: VICTORY_METAL_AB=bounds_ps sets the second in half B alone");
            return;
        }
        let layout = RootLayout {
            params: vec![Param { kind: ParamKind::Constants { dwords: 4 }, register: 0, space: 0, visibility: Visibility::Pixel }],
            samplers: Vec::new(),
            flags: RootLayout::flags_for(false),
        };
        let vertex = with_root_signature(DRAW_VS, &layout.for_stage(Visibility::Vertex).serialize()).unwrap();
        let pixel = with_root_signature(BOUNDS_PS, &layout.for_stage(Visibility::Pixel).serialize()).unwrap();
        const R32_UINT: u64 = 53;
        let mut targets = RenderTargets { samples: 1, topology: 3, ..Default::default() };
        targets.colors[0] = R32_UINT;
        targets.blend[0] = blend_word(false, [1, 0, 0], [1, 0, 0], 15);
        let plain = match m.render_pipeline(Program::Vertex(&vertex), Some(&pixel), &targets, &[]) {
            Ok(p) => p,
            Err(e) if e.contains("VICTORY_MSC_LIB") => {
                println!("SKIPPED {name}: {e}");
                return;
            }
            Err(e) => panic!("pipeline: {e}"),
        };
        // SAFETY: fresh allocations of ours.
        let alloc = || unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        let (data, heap) = (alloc(), alloc());
        crate::metal::memory::wrap(data as usize, 1 << 16);
        pages::name_buffer(data, 1 << 16);
        // SAFETY: inside `data`.
        for (i, w) in unsafe { std::slice::from_raw_parts_mut(data as *mut u32, 1 << 14) }.iter_mut().enumerate() {
            *w = 0x5000_0000 + i as u32;
        }
        let entries = [Entry::default(), buffer(data, 256, &mut SlotMeta::default())];
        // SAFETY: the heap's first two entries.
        unsafe { std::ptr::copy_nonoverlapping(entries.as_ptr(), heap as *mut Entry, 2) };
        let heap_wrap = m.wrap(heap as *const u8, 1 << 16).expect("wrap the heap");
        let target = m
            .texture(TextureArgs { kind: 2, format: R32_UINT, width: 8, height: 8, usage: 1 | 4, storage: 0, ..Default::default() })
            .expect("target");
        // The word every pixel of one draw read, at byte `at` (all pixels alike, or the first two that are not).
        let read = |at: u32| -> u32 {
            let arguments: Vec<u8> = [1u32, 0, 0, at].iter().flat_map(|v| v.to_le_bytes()).collect();
            let mut s = crate::metal::Stream::default();
            let attachment = stream::Attachment { texture: target.handle, load: 1, ..Default::default() };
            s.pass(&[(attachment, [0.0; 4])], None, None, (8, 8), 1, 1);
            s.render_pipeline(plain.handle, 0);
            s.raster(0, 0, 0, [0.0; 3], 0);
            s.viewports(&[[0.0, 0.0, 8.0, 8.0, 0.0, 1.0]]);
            s.scissors(&[[0, 0, 8, 8]]);
            s.args(stream::RenderStage::Fragment, (heap_wrap.handle, 0), &arguments);
            const TRIANGLE: u64 = 3;
            s.draw(TRIANGLE, 0, 3, 1, 0);
            s.end_pass();
            let serial = m.submit(&mut s).unwrap_or_else(|bad| panic!("the stream stopped at word {bad}"));
            assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "the GPU did not finish");
            assert_eq!(m.errors(), 0, "a command buffer ended in an error");
            let mut pixels = [0u32; 64];
            m.texture_region(target.handle, false, (8, 8), pixels.as_mut_ptr().cast(), 8 * 4);
            assert!(pixels.iter().all(|&p| p == pixels[0]), "the pixels differ: {pixels:x?}");
            pixels[0]
        };
        // Inside the view (its first and last word), just past its end, and 4 KiB on.
        const AT: [u32; 4] = [0, 252, 256, 4096];
        let word = |at: u32| 0x5000_0000 + at / 4;
        let first: Vec<u32> = AT.iter().map(|&at| read(at)).collect();
        println!("{name}: the first pipeline reads {first:x?}");
        assert_eq!(first, [word(0), word(252), 0, 0], "with bounds checks");
        match m.render_without_bounds(Program::Vertex(&vertex), &pixel, &targets, &[], plain.handle, 0xc2) {
            Ok(()) => {
                let second: Vec<u32> = AT.iter().map(|&at| read(at)).collect();
                println!("{name}: with its second made, the draws read {second:x?}");
                assert_eq!(second, [word(0), word(252), word(256), word(4096)], "the second, without bounds checks, in the first's place");
            }
            Err(e) if e.contains("no bounds checks to leave out") => println!("SKIPPED the second's half of {name}: {e}"),
            Err(e) => panic!("the second: {e}"),
        }
        pages::buffer_released(data, 1 << 16);
        crate::metal::memory::unwrap(data as usize, 0);
        for h in [heap_wrap.handle, target.handle, plain.handle] {
            m.release(h);
        }
        for at in [data, heap] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
    }

    #[test]
    fn null_views_name_a_texture_of_their_type_and_kind() {
        if crate::metal::metal().is_none() {
            println!("SKIPPED null_views_name_a_texture_of_their_type_and_kind: no Metal bridge");
            return;
        }
        // A null 2D R32_UINT SRV, a 3D RGBA16F one, a cube, a 2D array UAV.
        let srv = |dxgi: u32, dimension: u32| {
            let mut d = [0u32; 10];
            (d[0], d[1]) = (dxgi, dimension);
            d
        };
        let views = [srv(42, 4), srv(10, 8), srv(28, 9), srv(28, 5)];
        assert_eq!(null_view(Some(&srv(42, 2)), false).view, null_view(Some(&srv(42, 4)), false).view, "a null 1D view is a 2D one");
        let ids: Vec<u64> = views.iter().map(|d| null_view(Some(d), false).view).collect();
        assert!(ids.iter().all(|&id| id != 0), "every null view names a texture: {ids:x?}");
        let mut distinct = ids.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), ids.len(), "one per type and kind");
        assert_eq!(null_view(Some(&srv(42, 4)), true).view, ids[0], "made once");
        // A null typed buffer view: no range, a texture buffer.
        let b = null_view(Some(&srv(42, 1)), false);
        // (`null_gpu`: 0, or memory of ours with `VICTORY_METAL_NULL_GUARD=1`.)
        assert_eq!((b.gpu, b.metadata), (crate::metal::pages::null_gpu(false), 0));
        assert_ne!(b.view, 0);
    }

    #[cfg(victory_dxc_metal)]
    const OOB_WRITE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/metal-oob-write.dxil"));

    /// D3D12 drops writes past a view's end; through Metal they must not
    /// fault or hang the GPU either: oob-write-test.hlsl stores 64K
    /// elements past a typed buffer view of 64 and a null 3D texture.
    #[cfg(victory_dxc_metal)]
    #[test]
    fn writes_past_a_views_end_do_not_fault() {
        use victory_shader::emit::root::{Param, ParamKind, RootLayout, Visibility, with_root_signature};
        let name = "writes_past_a_views_end_do_not_fault";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        let layout = RootLayout {
            params: vec![Param { kind: ParamKind::Constants { dwords: 4 }, register: 0, space: 0, visibility: Visibility::All }],
            samplers: Vec::new(),
            flags: RootLayout::flags_for(true),
        };
        let container = with_root_signature(OOB_WRITE, &layout.serialize()).expect("container");
        let pipeline = match m.compute_pipeline(&container) {
            Ok(p) => p,
            Err(e) if e.contains("VICTORY_MSC_LIB") => {
                println!("SKIPPED {name}: {e}");
                return;
            }
            Err(e) => panic!("pipeline: {e}"),
        };
        // SAFETY: fresh allocations of ours.
        let alloc = || unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        let (data, out, heap) = (alloc(), alloc(), alloc());
        for at in [data, out] {
            crate::metal::memory::wrap(at as usize, 1 << 16);
            pages::name_buffer(at, 1 << 16);
        }
        // An R32_UINT typed UAV of 64 elements; a null 3D UAV.
        let mut typed = [0u32; 10];
        (typed[0], typed[1], typed[4]) = (42, 1, 64);
        let mut volume = [0u32; 10];
        (volume[0], volume[1]) = (2, 8);
        let entries = [
            Entry::default(),
            buffer_view(data, 256, Some(&typed), true, &mut SlotMeta::default()),
            null_view(Some(&volume), true),
            buffer(out, 256, &mut SlotMeta::default()),
        ];
        assert!(entries[1].view != 0 && entries[2].view != 0, "views made: {entries:?}");
        // SAFETY: the heap's first four entries.
        unsafe { std::ptr::copy_nonoverlapping(entries.as_ptr(), heap as *mut Entry, 4) };
        let heap_wrap = m.wrap(heap as *const u8, 1 << 16).expect("wrap the heap");
        let arguments: Vec<u8> = [1u32, 2, 3, 1 << 16].iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut s = crate::metal::Stream::default();
        s.dispatch(pipeline.handle, pipeline.threads, (heap_wrap.handle, 0), &arguments, [1, 1, 1]);
        let serial = m.submit(&mut s).expect("submit");
        let finished = m.wait(serial, std::time::Duration::from_secs(10)) >= serial;
        let errors = m.errors();
        // SAFETY: the output's first words, once the GPU is done.
        let done = unsafe { std::slice::from_raw_parts(out as *const u32, 16) }.to_vec();
        for at in [data, out] {
            pages::buffer_released(at, 1 << 16);
            crate::metal::memory::unwrap(at as usize, 0);
        }
        m.release(heap_wrap.handle);
        m.release(pipeline.handle);
        for at in [data, out, heap] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
        assert!(finished, "the GPU did not finish");
        assert_eq!(errors, 0, "writes past a view's end faulted the GPU");
        assert!(done.iter().all(|&w| w == 1), "the shader ran to its end: {done:?}");
    }

    #[cfg(victory_dxc_metal)]
    const KIND: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/metal-kind.dxil"));

    /// The title's shaders read integer-format typed views as floats (a
    /// typed multiply over R16G16B16A16_UINT views hung the GPU in the
    /// world): kind-test.hlsl must run to its end through Metal.
    #[cfg(victory_dxc_metal)]
    #[test]
    fn typed_views_read_in_another_kind_do_not_hang() {
        use victory_shader::emit::root::{Param, ParamKind, RootLayout, Visibility, with_root_signature};
        let name = "typed_views_read_in_another_kind_do_not_hang";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        let layout = RootLayout {
            params: vec![Param { kind: ParamKind::Constants { dwords: 4 }, register: 0, space: 0, visibility: Visibility::All }],
            samplers: Vec::new(),
            flags: RootLayout::flags_for(true),
        };
        let container = with_root_signature(KIND, &layout.serialize()).expect("container");
        let pipeline = match m.compute_pipeline(&container) {
            Ok(p) => p,
            Err(e) if e.contains("VICTORY_MSC_LIB") => {
                println!("SKIPPED {name}: {e}");
                return;
            }
            Err(e) => panic!("pipeline: {e}"),
        };
        // SAFETY: fresh allocations of ours.
        let alloc = || unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        let (a, b, out, heap) = (alloc(), alloc(), alloc(), alloc());
        for at in [a, b, out] {
            crate::metal::memory::wrap(at as usize, 1 << 16);
            pages::name_buffer(at, 1 << 16);
        }
        // R16G16B16A16_UINT UAVs of 64 elements.
        let mut d = [0u32; 10];
        (d[0], d[1], d[4]) = (12, 1, 64);
        let entries = [
            Entry::default(),
            buffer_view(a, 512, Some(&d), true, &mut SlotMeta::default()),
            buffer_view(b, 512, Some(&d), true, &mut SlotMeta::default()),
            buffer(out, 256, &mut SlotMeta::default()),
        ];
        assert!(entries[1].view != 0 && entries[2].view != 0, "views made: {entries:?}");
        // SAFETY: the heap's first four entries.
        unsafe { std::ptr::copy_nonoverlapping(entries.as_ptr(), heap as *mut Entry, 4) };
        let heap_wrap = m.wrap(heap as *const u8, 1 << 16).expect("wrap the heap");
        let arguments: Vec<u8> = [1u32, 2, 3, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut s = crate::metal::Stream::default();
        s.dispatch(pipeline.handle, pipeline.threads, (heap_wrap.handle, 0), &arguments, [1, 1, 1]);
        let serial = m.submit(&mut s).expect("submit");
        let finished = m.wait(serial, std::time::Duration::from_secs(10)) >= serial;
        let errors = m.errors();
        // SAFETY: the output's first words, once the GPU is done.
        let done = unsafe { std::slice::from_raw_parts(out as *const u32, 16) }.to_vec();
        for at in [a, b, out] {
            pages::buffer_released(at, 1 << 16);
            crate::metal::memory::unwrap(at as usize, 0);
        }
        m.release(heap_wrap.handle);
        m.release(pipeline.handle);
        for at in [a, b, out, heap] {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
        assert!(finished, "the GPU did not finish");
        assert_eq!(errors, 0, "a typed view read in another kind faulted the GPU");
        assert!(done.iter().all(|&w| w == 1), "the shader ran to its end: {done:?}");
    }

    /// mac (`crate::put_off`, P1a): while a writer holds `BUILDING`, a
    /// recording thread's changed slots are put off, not made and not waited
    /// for; the heap sync makes them; with the lock free they are made at once.
    #[test]
    fn slots_are_put_off_while_building_is_busy_and_made_by_the_heap_sync() {
        let Some(h) = MetalHeap::new(false, 8) else {
            println!("SKIPPED slots_are_put_off_while_building_is_busy_and_made_by_the_heap_sync: no Metal bridge");
            return;
        };
        let _alone = BUILDING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        // Two cleared records (no view tag) over slots that hold made views (keys 77, 78): both need mirroring.
        let records = [[0u32; 3]; 2];
        let at = |n: usize| records[n].as_ptr() as u64;
        h.keys[3].store(77, Ordering::Release);
        h.keys[5].store(78, Ordering::Release);
        assert!(h.needs_mirror(3, at(0)) && h.needs_mirror(5, at(1)));
        {
            let _writer = crate::metal::memory::BUILDING.write().unwrap_or_else(|e| e.into_inner());
            let mut slots = [(5, at(1)), (3, at(0)), (5, at(1))];
            let uses = h.sync_indices_with(&mut slots, true).expect("put off while a writer holds BUILDING");
            assert_eq!(uses.len(), 2, "one use per distinct slot");
            assert!(uses.iter().all(|(depth, texback)| depth.is_none() && texback.is_none()), "cleared slots need neither");
            assert_eq!(h.keys[3].load(Ordering::Acquire), 77, "not made while put off");
            assert_eq!(*h.put_off.lock().unwrap(), [(3, at(0)), (5, at(1))]);
        }
        h.sync_put_off();
        assert_eq!((h.keys[3].load(Ordering::Acquire), h.keys[5].load(Ordering::Acquire)), (0, 0), "made by the heap sync");
        assert!(h.put_off.lock().unwrap().is_empty());
        assert!(!h.needs_mirror(3, at(0)));
        // With the lock free: made at once, nothing put off.
        // (Another test may make or release a wrap just then: looked again.)
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            h.keys[3].store(79, Ordering::Release);
            if h.sync_indices_with(&mut [(3, at(0))], true).is_none() {
                break;
            }
            assert!(std::time::Instant::now() < until, "put off with the lock free");
            h.sync_put_off();
        }
        assert_eq!(h.keys[3].load(Ordering::Acquire), 0);
        assert!(h.put_off.lock().unwrap().is_empty());
    }

    /// mac (`crate::put_off`): a heap sync that finds another thread making
    /// the slots put off waits for it to finish before it goes on (to its
    /// submission), and makes what is left after.
    #[test]
    fn a_heap_sync_waits_for_another_threads_making_of_slots_put_off() {
        let Some(h) = MetalHeap::new(false, 8) else {
            println!("SKIPPED a_heap_sync_waits_for_another_threads_making_of_slots_put_off: no Metal bridge");
            return;
        };
        let record = [0u32; 3];
        let at = record.as_ptr() as u64;
        h.keys[2].store(77, Ordering::Release);
        h.put_off.lock().unwrap().push((2, at));
        let (held, waited) = (std::sync::Barrier::new(2), std::time::Duration::from_millis(100));
        let took = std::thread::scope(|s| {
            s.spawn(|| {
                let _making = h.draining.lock().unwrap();
                held.wait();
                std::thread::sleep(waited);
            });
            held.wait();
            let start = std::time::Instant::now();
            h.sync_put_off();
            start.elapsed()
        });
        assert!(took >= waited * 8 / 10, "waited for the other making: {took:?}");
        assert_eq!(h.keys[2].load(Ordering::Acquire), 0, "and made the slot after");
        assert!(h.put_off.lock().unwrap().is_empty());
    }

    /// mac (`VICTORY_PUT_OFF_SKIP_READY=1`): of the slots put off, one made
    /// since is left out; one changed since, one cleared since and one whose
    /// uses were forgotten are made, whatever the record says.
    #[test]
    fn only_slots_put_off_that_are_made_already_are_left_out() {
        let Some(h) = MetalHeap::new(false, 8) else {
            println!("SKIPPED only_slots_put_off_that_are_made_already_are_left_out: no Metal bridge");
            return;
        };
        // Slot 1 as made (key 5 << 32 | 9) and slot 2 empty and cleared: ready.
        // Slot 3 another view now, slot 4 cleared since, slots 5 (a view) and
        // 6 (cleared) forgotten.
        let records = [[0; 3], [VIEW_TAG, 9, 5], [0; 3], [VIEW_TAG, 9, 6], [0; 3], [VIEW_TAG, 9, 5], [0; 3]];
        let key = 5u64 << 32 | 9;
        for (slot, made) in [(1, key), (2, 0), (3, key), (4, key), (5, FORGOTTEN_KEY), (6, FORGOTTEN_KEY)] {
            h.keys[slot].store(made, Ordering::Release);
        }
        let at = |n: usize| records[n].as_ptr() as u64;
        let mut slots = vec![(6, at(6)), (1, at(1)), (3, at(3)), (2, at(2)), (1, at(1)), (5, at(5)), (4, at(4))];
        h.leave_out_ready(&mut slots);
        assert_eq!(slots, [(6, at(6)), (3, at(3)), (5, at(5)), (4, at(4))], "the order they were put off in stays");
        // Through the sync: the cleared ones are made, the ready ones as they were.
        h.put_off.lock().unwrap().extend([(1, at(1)), (2, at(2)), (4, at(4)), (6, at(6))]);
        h.sync_put_off();
        let keys = [1, 2, 4, 6].map(|slot: usize| h.keys[slot].load(Ordering::Acquire));
        assert_eq!(keys, [key, 0, 0, 0]);
        assert!(h.put_off.lock().unwrap().is_empty());
    }

    /// mac (`crate::put_off`): at Close, slots put off are made by the
    /// recording thread when `BUILDING` is free and no other thread makes
    /// them, and left to the heap sync, without waiting, when not.
    #[test]
    fn slots_put_off_are_made_at_close_only_when_nothing_holds_them_up() {
        let Some(h) = MetalHeap::new(false, 8) else {
            println!("SKIPPED slots_put_off_are_made_at_close_only_when_nothing_holds_them_up: no Metal bridge");
            return;
        };
        let _alone = BUILDING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let record = [0u32; 3];
        let at = record.as_ptr() as u64;
        h.keys[4].store(77, Ordering::Release);
        h.put_off.lock().unwrap().push((4, at));
        {
            let _writer = crate::metal::memory::BUILDING.write().unwrap_or_else(|e| e.into_inner());
            h.sync_put_off_now();
        }
        assert_eq!(h.keys[4].load(Ordering::Acquire), 77, "BUILDING held: left");
        assert_eq!(h.put_off.lock().unwrap().len(), 1);
        {
            let _making = h.draining.lock().unwrap();
            std::thread::scope(|s| {
                s.spawn(|| h.sync_put_off_now());
            });
        }
        assert_eq!(h.keys[4].load(Ordering::Acquire), 77, "another thread making them: left");
        assert_eq!(h.put_off.lock().unwrap().len(), 1);
        // (Another test may make or release a wrap just then: looked again.)
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while h.keys[4].load(Ordering::Acquire) != 0 && std::time::Instant::now() < until {
            h.sync_put_off_now();
        }
        assert_eq!(h.keys[4].load(Ordering::Acquire), 0, "nothing in the way: made at Close");
        assert!(h.put_off.lock().unwrap().is_empty());
    }

    #[test]
    fn a_typed_shadow_no_slot_names_is_swept() {
        let Some(h) = MetalHeap::new(false, 8) else {
            println!("SKIPPED a_typed_shadow_no_slot_names_is_swept: no Metal bridge");
            return;
        };
        let data = [7u32; 12];
        let at = data.as_ptr() as u64;
        let wrap_id = 0x5eed_0000_0001;
        let present = |id: u64| {
            SHADOW_TYPED
                .read()
                .unwrap()
                .as_ref()
                .and_then(|m| m.get(&wrap_id))
                .is_some_and(|w| w.values().any(|s| s.resource_id == id))
        };
        let id = shadow_typed_view(wrap_id, at, 48, 6, crate::metal::format::mtl::RGBA32_FLOAT, 4, 16, Some(1.0f32.to_bits()))
            .expect("a shadow");
        // SAFETY: inside the entries.
        unsafe { write_entry(h.entries.add(3), Entry { gpu: 0, view: id, metadata: 0 }) };
        sweep_shadows();
        assert!(present(id), "named by a slot: kept");
        // Named by an entry the GPU is yet to write alone, then by one before such a slot's last.
        {
            let _held = crate::metal::queue::hold_late_alone();
            h.set(3, Entry::default(), false, None);
            h.set(3, Entry { gpu: 0, view: id, metadata: 0 }, true, None);
            sweep_shadows();
            assert!(present(id), "named by a late entry: kept");
            h.set(3, Entry::default(), false, None);
            sweep_shadows();
            assert!(present(id), "by one work may read before the slot's last is written: kept");
        }
        submit_late();
        assert!(settled(&h, 3));
        sweep_shadows();
        assert!(!present(id), "named by none and not looked up since: gone");
        let again = shadow_typed_view(wrap_id, at, 48, 6, crate::metal::format::mtl::RGBA32_FLOAT, 4, 16, Some(1.0f32.to_bits()))
            .expect("made again");
        assert_ne!(again, 0);
        // Looked up by a thread that read the sweeps' number before another's lookup stamped it with a later one:
        // the later stays.
        let stamp = |set: Option<u64>| {
            let guard = SHADOW_TYPED.read().unwrap();
            let shadow = guard.as_ref().and_then(|m| m.get(&wrap_id)?.values().find(|s| s.resource_id == again)).expect("there");
            if let Some(later) = set {
                shadow.stamp.store(later, Ordering::Release);
            }
            shadow.stamp.load(Ordering::Acquire)
        };
        stamp(Some(u64::MAX));
        let found = shadow_typed_view(wrap_id, at, 48, 6, crate::metal::format::mtl::RGBA32_FLOAT, 4, 16, Some(1.0f32.to_bits()));
        assert_eq!((found.ok(), stamp(None)), (Some(again), u64::MAX), "the stamp was set back");
        crate::metal::memory::reap(crate::frame::current(), 0);
        let _ = wrap_gone(wrap_id);
    }

    /// The rig of the tests of `VICTORY_TYPED_VIEW_SWEEP`, and its wrap's
    /// number; none (said) where the switch itself is on for the process, for
    /// its sweeps would come between.
    fn sweep_rig(name: &str) -> Option<(TypedRig, u64)> {
        if typed_sweep::mode() != typed_sweep::Mode::Off {
            println!("SKIPPED {name}: VICTORY_TYPED_VIEW_SWEEP is on for the process");
            return None;
        }
        let rig = TypedRig::new(name)?;
        let wrap_id = crate::metal::memory::translate(rig.data, 1).expect("wrapped").wrap_id;
        Some((rig, wrap_id))
    }

    /// mac (`VICTORY_TYPED_VIEW_SWEEP`): a thread looks a typed view up and
    /// stands before it keeps the record; a sweep begins; the thread keeps
    /// the record and writes its slot; the slot is written again; the sweep
    /// goes over the slots and lets the view go; the thread makes another
    /// slot of the same record. That slot names a view that is there. With
    /// the comparison at the keeping left out it names the one let go: that
    /// is what the comparison is for, and that this test would tell.
    #[test]
    fn a_record_looked_up_before_a_sweep_and_kept_in_it_names_no_view_let_go() {
        let name = "a_record_looked_up_before_a_sweep_and_kept_in_it_names_no_view_let_go";
        let Some((rig, wrap_id)) = sweep_rig(name) else { return };
        // (The maker stands with `BUILDING` held shared.)
        let _building = BUILDING_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        // One record, for slots 0 and 1.
        let keys = [0, 1].map(|slot| rig.record(slot, rig.data + 0x1000, false, RGBA32_FLOAT, 4, 32));
        assert_eq!(keys[0], keys[1]);
        let records = rig.records;
        /// The comparison back in, whatever the test's end.
        struct Back;
        impl Drop for Back {
            fn drop(&mut self) {
                made::TEST_KEEP_STALE.store(false, Ordering::Relaxed);
            }
        }
        let _back = Back;
        const LONG: std::time::Duration = std::time::Duration::from_secs(20);
        // The views of the first and the second slot, and whether the second's is there.
        let run = |keep_stale: bool| -> (u64, u64, bool) {
            use std::sync::mpsc::channel;
            made::TEST_KEEP_STALE.store(keep_stale, Ordering::Relaxed);
            let heap = MetalHeap::new(false, 8).expect("a view heap");
            let (found, is_found) = channel::<()>();
            let (go, may_go) = channel::<()>();
            let (wrote, is_written) = channel::<()>();
            let (again, may_again) = channel::<()>();
            let (began, has_begun) = channel::<()>();
            let (walk, may_walk) = channel::<()>();
            let first = std::thread::scope(|scope| {
                let of_maker = heap.clone();
                let maker = scope.spawn(move || {
                    *AT_ENTRY.lock().unwrap_or_else(|e| e.into_inner()) = Some((
                        std::thread::current().id(),
                        Box::new(move || {
                            let _ = found.send(());
                            let _ = may_go.recv_timeout(LONG);
                        }),
                    ));
                    of_maker.sync_ranges(&[(0, 1)], records, 16);
                    let _ = wrote.send(());
                    may_again.recv_timeout(LONG).expect("the sweep is over");
                    of_maker.sync_ranges(&[(1, 2)], records, 16);
                });
                // 1. The view is found; the thread stands under its slot's lock.
                is_found.recv_timeout(LONG).expect("the slot is being made");
                // 2. The sweep's first two steps.
                *typed_sweep::AT_FORGOTTEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move || {
                    let _ = began.send(());
                    let _ = may_walk.recv_timeout(LONG);
                }));
                let sweeper = scope.spawn(move || typed_sweep::sweep(typed_sweep::Mode::Sweep(1), Some(wrap_id)));
                has_begun.recv_timeout(LONG).expect("the sweep has begun");
                // 3. The record is kept, or not, and the slot written; 4. the slot names it no more.
                go.send(()).expect("the maker");
                is_written.recv_timeout(LONG).expect("the slot is written");
                let first = heap.entry_at(0).view;
                assert!(typed_sweep::tests_state(wrap_id, first).0, "{name}: the first slot's view is not there before the walk");
                heap.set(0, Entry::default(), false, None);
                // 5. The walk, and what no slot names goes.
                walk.send(()).expect("the sweeper");
                let told = sweeper.join().expect("the sweep");
                assert!(told.gone >= 1, "{name}: {told:?}");
                assert!(!typed_sweep::tests_state(wrap_id, first).0, "{name}: the view no slot names is still there");
                // 6. Another slot of the same record, by the same thread.
                again.send(()).expect("the maker");
                maker.join().expect("the maker");
                first
            });
            let second = heap.entry_at(1).view;
            (first, second, typed_sweep::tests_state(wrap_id, second).0)
        };
        for _ in 0..20 {
            let (first, second, there) = run(false);
            assert!(there && second != first, "{name}: the second slot names a view let go");
        }
        // (Another test's resource released meanwhile lets the thread's record go too: asked again.)
        let named_gone = until_kept(|| {
            let (first, second, there) = run(true);
            (second == first && !there).then_some(())
        });
        assert!(named_gone.is_some(), "{name}: without the comparison nothing is told, so the test tells nothing");
    }

    /// mac (`VICTORY_TYPED_VIEW_SWEEP`): what a thread kept before a sweep is
    /// not taken after it; a view stays that is named by a slot, by what the
    /// GPU is yet to write alone, or looked up while the sweep runs; else it
    /// goes, once, and with its wrap if that goes first. `count` lets none go.
    #[test]
    fn a_typed_view_no_slot_names_is_swept_once() {
        let name = "a_typed_view_no_slot_names_is_swept_once";
        let Some((rig, wrap_id)) = sweep_rig(name) else { return };
        use typed_sweep::{Mode, sweep, tests_state};
        let records = rig.records;
        for slot in 0..8 {
            rig.record(slot, rig.data + 0x1000, false, RGBA32_FLOAT, 4, 32);
        }
        let h = MetalHeap::new(false, 8).expect("a view heap");
        let make = |slot: u32| {
            h.sync_ranges(&[(slot, slot + 1)], records, 16);
            h.entry_at(slot).view
        };
        let clear = |slot: u32| h.set(slot, Entry::default(), false, None);
        let gone = |mode: Mode| sweep(mode, Some(wrap_id)).gone;
        let id = make(0);
        assert!(tests_state(wrap_id, id).0, "{name}: not in the table");
        assert_eq!(gone(Mode::Sweep(1)), 0, "{name}: named by a slot");
        clear(0);
        assert_eq!((gone(Mode::Count), tests_state(wrap_id, id).0), (1, true), "{name}: counted, not let go");
        // Named by an entry the GPU is yet to write alone, then by one before such a slot's last.
        {
            let _held = crate::metal::queue::hold_late_alone();
            h.set(3, Entry { gpu: 0, view: id, metadata: 0 }, true, None);
            assert_eq!(gone(Mode::Sweep(1)), 0, "{name}: named by a late entry");
            clear(3);
            assert_eq!(gone(Mode::Sweep(1)), 0, "{name}: work may read it before the slot's last is written");
        }
        submit_late();
        assert!(settled(&h, 3));
        // Looked up while the sweep runs, by a slot it finds written with something else again.
        let of_hook = h.clone();
        *typed_sweep::AT_FORGOTTEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move || {
            of_hook.sync_ranges(&[(2, 3)], records, 16);
            of_hook.set(2, Entry::default(), false, None);
        }));
        assert_eq!((gone(Mode::Sweep(1)), tests_state(wrap_id, id).0), (0, true), "{name}: looked up since the sweep began");
        // Named by none: it goes, and waits to be buried. This thread kept its record; it does not take it.
        assert_eq!((gone(Mode::Sweep(1)), tests_state(wrap_id, id)), (1, (false, vec![id])));
        assert_eq!(gone(Mode::Sweep(1)), 0, "{name}: gone once");
        let anew = make(1);
        assert!(anew != id && tests_state(wrap_id, anew).0, "{name}: a slot is written from what was kept before the sweep");
        // The wrap goes before it is buried: given back with it, once.
        assert!(wrap_has_views(wrap_id));
        let mut views = Vec::new();
        typed_sweep::wrap_gone(wrap_id, &mut views);
        typed_sweep::wrap_gone(wrap_id, &mut views);
        assert_eq!((views.len(), tests_state(wrap_id, id).1), (1, vec![]));
        views.into_iter().for_each(crate::metal::memory::bury_view);
        // And buried a few at a time, no more than asked.
        let ids: Vec<u64> = (0..5)
            .map(|k| {
                rig.record(4, rig.data + 0x2000 + 0x100 * k, false, RGBA32_FLOAT, 4, 32);
                make(4)
            })
            .collect();
        clear(1);
        clear(4);
        assert!(gone(Mode::Sweep(1)) >= ids.len());
        let waiting = tests_state(wrap_id, id).1.len();
        assert!(ids.iter().all(|id| tests_state(wrap_id, *id).1.contains(id)));
        // (Not before the next sweep has looked for them once more; one that a slot names then stays, and is told of.)
        typed_sweep::bury_some(1000);
        assert_eq!(tests_state(wrap_id, id).1.len(), waiting, "{name}: buried with no second look");
        // SAFETY: inside the heap's entries; no other thread writes them.
        unsafe { write_entry(h.entries.add(6), Entry { gpu: 0, view: ids[0], metadata: 0 }) };
        let told = sweep(Mode::Sweep(1), Some(wrap_id));
        assert_eq!((told.gone, told.still, told.kept), (0, 1, 1), "{name}: a slot that names one is not told of");
        typed_sweep::bury_some(1000);
        assert_eq!(tests_state(wrap_id, id).1, vec![ids[0]], "{name}: buried though a slot names it, or the others not");
        clear(6);
        for k in 0..4 {
            rig.record(4, rig.data + 0x3000 + 0x100 * k, false, RGBA32_FLOAT, 4, 32);
            make(4);
        }
        clear(4);
        assert_eq!(gone(Mode::Sweep(1)), 4);
        assert_eq!(gone(Mode::Sweep(1)), 0);
        let waiting = tests_state(wrap_id, id).1.len();
        assert_eq!(waiting, 5);
        typed_sweep::bury_some(2);
        assert_eq!(tests_state(wrap_id, id).1.len(), waiting - 2);
        typed_sweep::bury_some(1000);
        assert_eq!(tests_state(wrap_id, id).1.len(), 0);
    }

    /// mac (`VICTORY_TYPED_VIEW_SWEEP=hold`): six threads write their slots
    /// from 2,000 records while sweeps run one after another: no slot takes a
    /// view kept aside, and at the end each names a view of the table.
    #[test]
    fn no_slot_takes_a_view_kept_aside_while_sweeps_run() {
        let name = "no_slot_takes_a_view_kept_aside_while_sweeps_run";
        let Some((rig, wrap_id)) = sweep_rig(name) else { return };
        const THREADS: u32 = 6;
        const SLOTS: u32 = 32;
        const RECORDS: u64 = 2000;
        for k in 0..RECORDS {
            rig.record(k, rig.data, false, RGBA32_FLOAT, k as u32, 4);
        }
        // (Each thread's slots are of a stripe of their own, 256 slots each.)
        let heap = MetalHeap::new(false, 256 * THREADS).expect("a view heap");
        let met = typed_sweep::tests_met();
        let done = std::sync::atomic::AtomicBool::new(false);
        let gone = std::thread::scope(|scope| {
            for t in 0..THREADS {
                let (heap, done, records) = (&heap, &done, rig.records);
                scope.spawn(move || {
                    let mut seed = 0x2545_F491_4F6C_DD1Du64 ^ (u64::from(t) + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    while !done.load(Ordering::Acquire) {
                        let mut changed: Vec<(u32, u64)> = (0..SLOTS)
                            .map(|s| {
                                seed ^= seed << 13;
                                seed ^= seed >> 7;
                                seed ^= seed << 17;
                                (256 * t + s, records + seed % RECORDS * 16)
                            })
                            .collect();
                        // (None put off, whatever the process's switch says: each is written here.)
                        heap.sync_indices_with(&mut changed, false);
                    }
                });
            }
            let (mut gone, mut still) = (0, 0);
            for _ in 0..20 {
                std::thread::sleep(std::time::Duration::from_millis(20));
                let told = typed_sweep::sweep(typed_sweep::Mode::Hold, Some(wrap_id));
                gone += told.gone;
                still += told.still;
            }
            done.store(true, Ordering::Release);
            assert_eq!(still, 0, "{name}: slots still name views kept aside");
            gone
        });
        assert!(gone > 0, "{name}: nothing went, so nothing is told");
        // And a sweep tells of a slot that does name one: written past the look at it, as no code does.
        let aside = typed_sweep::tests_state(wrap_id, 0).1[0];
        // SAFETY: inside the heap's entries; no thread writes them now.
        unsafe { write_entry(heap.entries.add(200), Entry { gpu: 0, view: aside, metadata: 0 }) };
        assert_eq!(typed_sweep::sweep(typed_sweep::Mode::Hold, Some(wrap_id)).still, 1, "{name}: a slot that names one is not told of");
        assert_eq!(typed_sweep::tests_met(), met, "{name}: slots took views kept aside ({gone} went)");
        for slot in (0..THREADS).flat_map(|t| 256 * t..256 * t + SLOTS) {
            let id = heap.entry_at(slot).view;
            assert!(typed_sweep::tests_state(wrap_id, id).0, "{name}: slot {slot} names a view that is not there");
        }
    }

    /// Reads typed views through a heap's slots on the GPU (typed-test.hlsl).
    #[cfg(victory_dxc_metal)]
    struct TexelReader {
        pipeline: crate::metal::ComputePipeline,
        data: u64,
        uav: u64,
        out: u64,
        slots: u32,
    }

    #[cfg(victory_dxc_metal)]
    impl TexelReader {
        /// For views of `data`; slots `slots` and the next of `heap` are the shader's own. None (said) without the
        /// shader converter.
        fn new(name: &str, data: u64, heap: &MetalHeap, slots: u32) -> Option<Self> {
            use victory_shader::emit::root::{Param, ParamKind, RootLayout, Visibility, with_root_signature};
            let layout = RootLayout {
                params: vec![Param { kind: ParamKind::Constants { dwords: 4 }, register: 0, space: 0, visibility: Visibility::All }],
                samplers: Vec::new(),
                flags: RootLayout::flags_for(true),
            };
            let container = with_root_signature(TYPED, &layout.serialize()).expect("container");
            let m = crate::metal::metal()?;
            let pipeline = match m.compute_pipeline(&container) {
                Ok(p) => p,
                Err(e) if e.contains("VICTORY_MSC_LIB") => {
                    println!("SKIPPED {name}: {e}");
                    return None;
                }
                Err(e) => panic!("pipeline: {e}"),
            };
            // SAFETY: fresh allocations of ours.
            let alloc = || unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
            let (uav, out) = (alloc(), alloc());
            for at in [uav, out] {
                crate::metal::memory::wrap(at as usize, 1 << 16);
            }
            for at in [data, uav, out] {
                pages::name_buffer(at, 1 << 16);
            }
            let mut uav_desc = [0u32; 10];
            (uav_desc[0], uav_desc[1], uav_desc[4]) = (42, 1, 64);
            heap.set(slots, buffer_view(uav, 1 << 16, Some(&uav_desc), true, &mut SlotMeta::default()), false, None);
            heap.set(slots + 1, buffer(out, 1 << 16, &mut SlotMeta::default()), false, None);
            Some(Self { pipeline, data, uav, out, slots })
        }

        /// The first 16 texels, four floats each, of the view slot `slot` names.
        fn read(&self, heap: &MetalHeap, slot: u32) -> &[f32] {
            let m = crate::metal::metal().expect("asked");
            let arguments: Vec<u8> = [slot, self.slots, self.slots + 1, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
            // SAFETY: the output's first words; no work of ours is at the GPU.
            unsafe { std::ptr::write_bytes(self.out as *mut u8, 0xff, 256) };
            let mut s = crate::metal::Stream::default();
            s.dispatch(self.pipeline.handle, self.pipeline.threads, (heap.handle(), 0), &arguments, [1, 1, 1]);
            let serial = m.submit(&mut s).expect("submit");
            assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "the GPU did not finish");
            // SAFETY: the same words; the GPU is done.
            unsafe { std::slice::from_raw_parts(self.out as *const f32, 64) }
        }

        fn end(self) {
            for at in [self.data, self.uav, self.out] {
                pages::buffer_released(at, 1 << 16);
            }
            for at in [self.uav, self.out] {
                crate::metal::memory::unwrap(at as usize, 0);
                // SAFETY: ours, no longer used.
                unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
            }
            crate::metal::metal().expect("asked").release(self.pipeline.handle);
        }
    }

    /// mac (`VICTORY_TYPED_VIEW_SWEEP=1`), with real releases: six threads
    /// write their slots again and again from 1,900 records, while on this
    /// one a sweep, burials of 64 and the releases go round. Eight slots of
    /// each thread are written once and stay. All the time each slot names a
    /// view of the table, that of the record it was written from; what is
    /// buried is named by no slot and is not in the table. At the end: as many
    /// buried as went, in the table what the slots name and no more, and the
    /// GPU reads through every slot the bytes of its own record.
    #[test]
    fn typed_views_are_released_beside_threads_that_write_slots() {
        use std::collections::{HashMap, HashSet};
        use typed_sweep::{Mode, sweep, tests_ready, tests_table};
        let name = "typed_views_are_released_beside_threads_that_write_slots";
        let Some((rig, wrap_id)) = sweep_rig(name) else { return };
        const THREADS: u32 = 6;
        const SLOTS: u32 = 32;
        const STEADY: u32 = 8;
        const RECORDS: u64 = 1900;
        const RGBA8: u32 = 28;
        // Texel i: bytes (i, i / 256, 7, 255). Record k: 64 texels from 4k on.
        for i in 0..8192u64 {
            // SAFETY: inside `data`'s first half.
            unsafe { ((rig.data + i * 4) as *mut [u8; 4]).write([i as u8, (i >> 8) as u8, 7, 255]) };
        }
        let start = crate::metal::memory::translate(rig.data, 1).expect("wrapped").offset;
        for k in 0..RECORDS {
            rig.record(k, rig.data, false, RGBA8, 4 * k as u32, 64);
        }
        // (Each thread's slots are of a stripe of their own, 256 slots each; the last 256 are the shader's.)
        let heap = MetalHeap::new(false, 256 * (THREADS + 1)).expect("a view heap");
        // What each of `slots` was written from against the table; `said` tells when.
        let look = |slots: &HashMap<u32, u64>, said: &str| {
            let table: HashMap<u64, usize> = tests_table(wrap_id).into_iter().map(|(id, key, _)| (id, key.1 as usize)).collect();
            for (slot, record) in slots {
                let id = heap.entry_at(*slot).view;
                assert_eq!(table.get(&id).copied(), Some(start as usize + 16 * *record as usize), "{name}: {said}: slot {slot}, record {record}");
            }
        };
        let done = std::sync::atomic::AtomicBool::new(false);
        let (mut gone, mut buried, mut released, mut most) = (0usize, 0usize, 0usize, 0usize);
        let mut beside = 0;
        let began = std::time::Instant::now();
        // One sweep, then up to `frames` frames' burials, each released at once: no work at the GPU reads them.
        let mut round = |frames: usize| {
            let told = sweep(Mode::Sweep(1), Some(wrap_id));
            assert_eq!(told.still, 0, "{name}: slots name views that left the table");
            (gone, most) = (gone + told.gone, most.max(told.views));
            for _ in 0..frames {
                let before = tests_ready(wrap_id);
                typed_sweep::bury_some(64);
                let after: HashSet<u64> = tests_ready(wrap_id).into_iter().map(|(_, id)| id).collect();
                let went: Vec<_> = before.into_iter().filter(|(_, id)| !after.contains(id)).collect();
                let handles: HashSet<_> = went.iter().map(|(view, _)| *view).collect();
                assert!(tests_table(wrap_id).iter().all(|(_, _, view)| !handles.contains(view)), "{name}: buried and in the table");
                let named: HashSet<u64> = (0..256 * THREADS).map(|slot| heap.entry_at(slot).view).collect();
                assert!(went.iter().all(|(_, id)| !named.contains(id)), "{name}: buried and named by a slot");
                buried += went.len();
                released += crate::metal::memory::tests_release_buried(&handles);
            }
            told.gone
        };
        let written: HashMap<u32, u64> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..THREADS)
                .map(|t| {
                    let (heap, done, look, records) = (&heap, &done, &look, rig.records);
                    scope.spawn(move || {
                        let mut seed = 0x2545_F491_4F6C_DD1Du64 ^ (u64::from(t) + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                        let write = |slots: &[(u32, u64)]| {
                            let mut changed: Vec<(u32, u64)> = slots.iter().map(|(slot, k)| (*slot, records + k * 16)).collect();
                            // (None put off, whatever the process's switch says: each is written here.)
                            heap.sync_indices_with(&mut changed, false);
                        };
                        let steady: Vec<(u32, u64)> = (0..STEADY).map(|s| (256 * t + SLOTS + s, u64::from(40 * t + s))).collect();
                        write(&steady);
                        let mut written: HashMap<u32, u64> = steady.into_iter().collect();
                        while !done.load(Ordering::Acquire) {
                            let slots: Vec<(u32, u64)> = (0..SLOTS)
                                .map(|s| {
                                    seed ^= seed << 13;
                                    seed ^= seed >> 7;
                                    seed ^= seed << 17;
                                    (256 * t + s, seed % RECORDS)
                                })
                                .collect();
                            write(&slots);
                            written.extend(slots);
                            look(&written, "beside the sweeps");
                        }
                        written
                    })
                })
                .collect();
            // (A thread that fails leaves the rest to end: it is told at the join.)
            for n in 0..120 {
                std::thread::sleep(std::time::Duration::from_millis(3));
                round(if n % 3 == 0 { 0 } else { 40 });
                beside = n + 1;
                if began.elapsed() > std::time::Duration::from_secs(20) || threads.iter().any(|t| t.is_finished()) {
                    break;
                }
            }
            done.store(true, Ordering::Release);
            threads.into_iter().flat_map(|t| t.join().expect("a thread that writes slots")).collect()
        });
        // The threads are done: all that no slot names goes, is looked for once more and buried.
        let ended = std::time::Instant::now();
        while round(64) != 0 || !typed_sweep::tests_state(wrap_id, 0).1.is_empty() {
            assert!(ended.elapsed() < std::time::Duration::from_secs(20), "{name}: views wait still");
        }
        look(&written, "at the end");
        let named: HashSet<u64> = written.keys().map(|slot| heap.entry_at(*slot).view).collect();
        let there: HashSet<u64> = tests_table(wrap_id).into_iter().map(|(id, _, _)| id).collect();
        assert!(named == there, "{name}: {} views are named, {} are in the table", named.len(), there.len());
        assert!(gone > 1000, "{name}: only {gone} went in {beside} sweeps: that tells little");
        assert_eq!(buried, gone, "{name}: buried another number than went");
        assert!(released <= buried);
        println!("{name}: {gone} views went in {beside} sweeps beside the threads and after them, {buried} buried, {released} released here; {most} in the table at the most, {} at the end", there.len());
        #[cfg(victory_dxc_metal)]
        if let Some(reader) = TexelReader::new(name, rig.data, &heap, 256 * THREADS) {
            let errors = crate::metal::metal().expect("asked").errors();
            for (slot, record) in &written {
                let floats = reader.read(&heap, *slot);
                for k in 0..16 {
                    let i = 4 * *record as usize + k;
                    let want = [(i & 255) as f32 / 255.0, (i >> 8) as f32 / 255.0, 7.0 / 255.0, 1.0];
                    for (j, w) in want.iter().enumerate() {
                        assert!((floats[k * 4 + j] - w).abs() < 1e-3, "{name}: slot {slot}, record {record}, texel {k}, channel {j}: {} for {w}", floats[k * 4 + j]);
                    }
                }
            }
            assert_eq!(crate::metal::metal().expect("asked").errors(), errors);
            println!("{name}: the GPU read its own record's bytes through each of {} slots", written.len());
            drop(heap);
            reader.end();
        }
    }

    /// mac: with `VICTORY_TYPED_VIEW_SWEEP=<frames>` on for the process, and
    /// then alone: the sweeps the switch itself begins, by the frame's own
    /// call, over every wrap there is, so the other tests' too. Slots are
    /// written frame after frame; each names a view that is there, and in the
    /// end those that no slot names have gone and been buried.
    #[test]
    fn typed_views_go_frame_by_frame_with_the_switch_on() {
        let name = "typed_views_go_frame_by_frame_with_the_switch_on";
        let typed_sweep::Mode::Sweep(every) = typed_sweep::mode() else {
            println!("SKIPPED {name}: VICTORY_TYPED_VIEW_SWEEP is no number of frames for the process");
            return;
        };
        let Some(rig) = TypedRig::new(name) else { return };
        let wrap_id = crate::metal::memory::translate(rig.data, 1).expect("wrapped").wrap_id;
        const RECORDS: u64 = 1000;
        for k in 0..RECORDS {
            rig.record(k, rig.data, false, 28, 4 * k as u32, 64);
        }
        let heap = MetalHeap::new(false, 8).expect("a view heap");
        // (A slot never written names a stand-in.)
        heap.sync_ranges(&[(0, 8)], rig.records, 16);
        let there = |said: &str| {
            let table: std::collections::HashSet<u64> = typed_sweep::tests_table(wrap_id).into_iter().map(|(id, _, _)| id).collect();
            let named: std::collections::HashSet<u64> = (0..8).map(|slot| heap.entry_at(slot).view).collect();
            assert!(named.is_subset(&table), "{name}: {said}: a slot names a view that is not there");
            (named.len(), table.len())
        };
        let mut frame = 0;
        let mut a_frame = || {
            frame += every;
            typed_sweep::tick(frame);
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        for k in 0..2 * RECORDS {
            heap.sync_indices_with(&mut vec![((k % 8) as u32, rig.records + k % RECORDS * 16)], false);
            a_frame();
            there("beside the sweeps");
        }
        let began = std::time::Instant::now();
        loop {
            let (named, table) = there("at the end");
            if named == table && typed_sweep::tests_state(wrap_id, 0).1.is_empty() {
                break;
            }
            assert!(began.elapsed() < std::time::Duration::from_secs(20), "{name}: {named} views are named, {table} are in the table");
            a_frame();
        }
    }

    /// mac (`VICTORY_TYPED_VIEW_SWEEP`), on the GPU: typed-test.hlsl reads
    /// through slot 1, made in turn from the records of two places; after each
    /// run the slot is cleared, a sweep lets the view go and it is released,
    /// so that Metal gives its number to a later one. Every run reads its own
    /// place's bytes. Says so if no number came twice: then it told nothing.
    #[cfg(victory_dxc_metal)]
    #[test]
    fn views_made_after_a_sweep_read_their_own_bytes_under_numbers_used_before() {
        let name = "views_made_after_a_sweep_read_their_own_bytes_under_numbers_used_before";
        let Some((rig, wrap_id)) = sweep_rig(name) else { return };
        let m = crate::metal::metal().expect("the rig asked");
        // Texel k of place p: bytes (k, p + 1, 7, 255), from element 16 of the place on.
        let place = |p: u64| rig.data + 0x1000 * (p + 1);
        for (p, k) in (0..2u64).flat_map(|p| (0..64u64).map(move |k| (p, k))) {
            // SAFETY: inside `data`'s first half.
            unsafe { ((place(p) + (16 + k) * 4) as *mut [u8; 4]).write([k as u8, p as u8 + 1, 7, 255]) };
        }
        let heap = MetalHeap::new(false, 8).expect("a view heap");
        let Some(reader) = TexelReader::new(name, rig.data, &heap, 2) else { return };
        let errors = m.errors();
        let mut numbers = std::collections::HashSet::new();
        let mut twice = 0;
        for run in 0..60u64 {
            let p = run % 2;
            rig.record(1, place(p), false, 28, 16, 64);
            heap.sync_ranges(&[(1, 2)], rig.records, 16);
            let id = heap.entry_at(1).view;
            assert!(typed_sweep::tests_state(wrap_id, id).0, "{name}: run {run}: the slot names a view that is not there");
            twice += usize::from(!numbers.insert(id));
            let floats = reader.read(&heap, 1);
            for k in 0..16 {
                let want = [k as f32 / 255.0, (p + 1) as f32 / 255.0, 7.0 / 255.0, 1.0];
                for (j, w) in want.iter().enumerate() {
                    assert!((floats[k * 4 + j] - w).abs() < 1e-3, "{name}: run {run}, texel {k}, channel {j}: {} for {w}", floats[k * 4 + j]);
                }
            }
            // The slot's record is another's, no slot names the view: it goes, and as the GPU is done it is released.
            // SAFETY: inside `records`, 16 bytes a record.
            unsafe { ((rig.records + 16) as *mut [u32; 3]).write([0; 3]) };
            heap.sync_ranges(&[(1, 2)], rig.records, 16);
            assert!(typed_sweep::sweep(typed_sweep::Mode::Sweep(1), Some(wrap_id)).gone >= 1, "{name}: run {run}: the view did not go");
            let mut views = Vec::new();
            typed_sweep::wrap_gone(wrap_id, &mut views);
            views.into_iter().for_each(|view| m.release(view));
        }
        assert_eq!(m.errors(), errors);
        if twice == 0 {
            println!("{name}: no number came twice in 60 runs: nothing is told of numbers used before");
        } else {
            println!("{name}: a number came again {twice} times in 60 runs");
        }
        drop(heap);
        reader.end();
    }

    #[test]
    fn slots_made_from_a_wrap_are_null_once_it_goes() {
        let Some(h) = MetalHeap::new(false, 8) else {
            println!("SKIPPED slots_made_from_a_wrap_are_null_once_it_goes: no Metal bridge");
            return;
        };
        // SAFETY: a fresh allocation of ours.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        crate::metal::memory::wrap(at as usize, 1 << 16);
        let mut meta = SlotMeta::default();
        let e = buffer(at + 256, 4096, &mut meta);
        assert_ne!(e.gpu, 0, "a buffer entry");
        assert_ne!(meta.wrap_id, 0, "the wrap it came from");
        // SAFETY: inside the entries.
        unsafe { h.entries.add(3).write(e) };
        h.keys[3].store(77, Ordering::Release);
        h.slot_nulls[3].store(5, Ordering::Relaxed);
        h.slot_wraps[3].store(meta.wrap_id, Ordering::Relaxed);
        h.note_use_chunk(meta.wrap_id, 3 >> WRAP_CHUNK_SHIFT);
        let before = forgotten();
        // (As a sync of the forgotten slots leaves it that found none.)
        h.forgotten_epoch.store(crate::metal::memory::wrap_epoch(), Ordering::Release);
        crate::metal::memory::unwrap(at as usize, 0);
        // SAFETY: inside the entries.
        let after = unsafe { h.entries.add(3).read() };
        assert_eq!((after.gpu, after.view, after.metadata), (crate::metal::pages::null_gpu(false), 5, 0), "the slot is null, with its stand-in");
        assert_eq!(h.keys[3].load(Ordering::Acquire), FORGOTTEN_KEY, "marked forgotten and made again when next named");
        assert!(forgotten() > before);
        assert_eq!(h.forgotten_epoch.load(Ordering::Acquire), u64::MAX, "the slot waits for another wrap to enter");
        // The same of a slot the second step's check on itself empties.
        h.forgotten_epoch.store(crate::metal::memory::wrap_epoch(), Ordering::Release);
        h.slot_wraps[3].store(meta.wrap_id, Ordering::Relaxed);
        {
            let _building = crate::metal::memory::BUILDING.write().unwrap_or_else(|e| e.into_inner());
            assert_eq!(slots_naming(&[meta.wrap_id], true), 1);
        }
        assert_eq!(h.forgotten_epoch.load(Ordering::Acquire), u64::MAX, "the slot the check emptied waits for another wrap to enter");
        // SAFETY: ours, no longer used.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }

    #[test]
    fn slots_noted_before_moving_a_twin_are_still_forgotten_when_its_wrap_goes() {
        // Simulates `Heap::metal()` calling `scan()` on a freshly created twin
        // before moving it into a `OnceLock`.
        if crate::metal::metal().is_none() {
            println!("SKIPPED slots_noted_before_moving_a_twin_are_still_forgotten_when_its_wrap_goes: no Metal bridge");
            return;
        }
        let cell: std::sync::OnceLock<Arc<MetalHeap>> = std::sync::OnceLock::new();
        // SAFETY: a fresh allocation of ours.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        crate::metal::memory::wrap(at as usize, 1 << 16);
        let placed = cell.get_or_init(|| {
            let Some(h) = MetalHeap::new(false, 8) else {
                panic!("Metal bridge required");
            };
            let mut meta = SlotMeta::default();
            let e = buffer(at + 128, 1024, &mut meta);
            assert_ne!(e.gpu, 0);
            assert_ne!(meta.wrap_id, 0);
            // SAFETY: inside the entries.
            unsafe { h.entries.add(2).write(e) };
            h.keys[2].store(99, Ordering::Release);
            h.slot_nulls[2].store(7, Ordering::Relaxed);
            h.slot_wraps[2].store(meta.wrap_id, Ordering::Relaxed);
            h.note_use_chunk(meta.wrap_id, 2 >> WRAP_CHUNK_SHIFT);
            h
        });
        let before = unsafe { placed.entries.add(2).read() };
        assert_ne!(before.gpu, 0, "live entry found before unwrap");
        crate::metal::memory::unwrap(at as usize, 0);
        let after = unsafe { placed.entries.add(2).read() };
        assert_eq!((after.gpu, after.view, after.metadata), (crate::metal::pages::null_gpu(false), 7, 0), "slot forgotten after moving twin");
        // SAFETY: ours, no longer used.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }

    /// `VICTORY_SAMPLER_SECOND_BIAS=1` with `VICTORY_METAL_AB=bias2`: at a
    /// turn of the halves the slots that hold a console sampler with a
    /// second bias are made again, with it or without as the half is (the
    /// bias is a slot's third word), and no other slot is.
    #[test]
    fn at_a_turn_of_the_halves_only_the_samplers_with_a_second_bias_are_made_again() {
        use crate::sampler::SECOND_BIAS_TEST;
        let name = "at_a_turn_of_the_halves_only_the_samplers_with_a_second_bias_are_made_again";
        let Some(heap) = MetalHeap::new(true, 4) else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        // The title's four slots, 16 bytes each: a sampler with a second
        // bias, one with a first alone, one with both, and an empty slot.
        let slots = Box::leak(Box::new([[0u32; 4]; 4]));
        let start = slots.as_ptr() as u64;
        let sampler = |bias: f32, second: f32| {
            let mut words = [0u32; 27];
            (words[1], words[2], words[3]) = (1, 1, 2);
            (words[11], words[12]) = (bias.to_bits(), second.to_bits());
            words[10] = 12.0f32.to_bits();
            View::ConsoleSampler(words)
        };
        let made = [sampler(0.0, -1.585), sampler(0.5, 0.0), sampler(0.25, -1.0)];
        let bias = |i: usize| {
            // SAFETY: inside the entries.
            f32::from_bits(unsafe { heap.entries.add(i).read() }.metadata as u32)
        };
        SECOND_BIAS_TEST.store(1, Ordering::Relaxed);
        for (i, view) in made.iter().enumerate() {
            let handle = start + 16 * i as u64;
            crate::descriptor::record_for_test(handle, view.clone());
            heap.mirror(i as u32, handle);
        }
        assert_eq!([bias(0), bias(1), bias(2)], [0.0, 0.5, 0.25], "{name}: without the second bias");
        let empty = unsafe { heap.entries.add(3).read() };
        // The half with it.
        SECOND_BIAS_TEST.store(2, Ordering::Relaxed);
        assert_eq!(heap.remake_biased_samplers(start, 16), 2, "{name}: the two with a second bias");
        assert_eq!([bias(0), bias(1), bias(2)], [-1.585, 0.5, 0.25 - 1.0], "{name}: with it");
        // And back.
        SECOND_BIAS_TEST.store(1, Ordering::Relaxed);
        assert_eq!(heap.remake_biased_samplers(start, 16), 2);
        assert_eq!([bias(0), bias(1), bias(2)], [0.0, 0.5, 0.25]);
        assert_eq!(unsafe { heap.entries.add(3).read() }, empty, "{name}: an empty slot is left alone");
        SECOND_BIAS_TEST.store(0, Ordering::Relaxed);
    }

    #[test]
    fn unwritten_slots_name_a_null_texture_or_sampler_not_id_0() {
        let Some(views) = MetalHeap::new(false, 16) else {
            println!("SKIPPED unwritten_slots_name_a_null_texture_or_sampler_not_id_0: no Metal bridge");
            return;
        };
        let samplers = MetalHeap::new(true, 16).expect("a sampler heap twin");
        // A title slot never written, and an index past the title's slots.
        for i in [3usize, 100_000] {
            // SAFETY: inside the entries.
            let (v, s) = unsafe { (views.entries.add(i).read(), samplers.entries.add(i.min(1000)).read()) };
            assert_ne!(v.view, 0, "view slot {i}: a null texture");
            assert_ne!(s.gpu, 0, "sampler slot {i}: a sampler");
        }
    }

    #[test]
    fn a_view_heap_twin_covers_every_index_shaders_may_take() {
        use victory_shader::emit::{HEAP_SAMPLERS, HEAP_VIEWS, NULL_BUFFER_VIEW};
        let Some(h) = MetalHeap::new(false, 8) else {
            println!("SKIPPED a_view_heap_twin_covers_every_index_shaders_may_take: no Metal bridge");
            return;
        };
        assert!(h.bytes >= HEAP_VIEWS as usize * size_of::<Entry>(), "{} bytes", h.bytes);
        let strides = h.strides.as_ref().expect("the view-stride table");
        // SAFETY: inside the table, a dword per entry.
        let stride = |i: usize| unsafe { strides.at.cast::<u32>().add(i).read() };
        assert_eq!(stride(0), 0, "an empty title slot");
        assert_eq!(stride(8), 4, "the first pair: a raw view");
        assert_eq!(stride(NULL_BUFFER_VIEW as usize), 0);
        for (i, unordered) in [(NULL_BUFFER_VIEW - 1, true), (NULL_BUFFER_VIEW, false)] {
            // SAFETY: inside the entries.
            let e = unsafe { h.entries.add(i as usize).read() };
            assert_eq!((e.gpu, e.metadata), (crate::metal::pages::null_gpu(unordered), 0), "the null raw views");
            assert_ne!(e.view, 0, "a stand-in texture buffer for typed accesses");
        }
        let samplers = MetalHeap::new(true, 4).expect("a sampler heap twin");
        assert!(samplers.bytes >= HEAP_SAMPLERS as usize * size_of::<Entry>());
    }

    #[test]
    fn buffer_views_take_their_ranges_from_their_descriptions() {
        // A raw SRV: R32_TYPELESS, buffer, mapping, pad, first 16, 64 elements, stride 0, flags RAW.
        let raw = [39, 1, 0x1688, 0, 16, 0, 64, 0, 1, 0];
        assert_eq!(buffer_range(&raw, false, 4096), (64, 256));
        // A structured UAV: unknown format, buffer, first 2, 10 elements of 48 bytes.
        let structured = [0, 1, 2, 0, 10, 48, 0, 0, 0, 0];
        assert_eq!(buffer_range(&structured, true, 4096), (96, 480));
        // A typed SRV of RGBA32F: 16 bytes an element; clipped to the buffer.
        let typed = [2, 1, 0x1688, 0, 4, 0, 1000, 0, 0, 0];
        assert_eq!(buffer_range(&typed, false, 1024), (64, 960));
    }

    #[test]
    fn d3d12_samplers_become_metal_samplers() {
        // Linear everything, wrap, LOD 0..13.
        let s = sampler_args(&[0x15, 1, 1, 1, 0, 1, 0, 0, 0, 0, 0, 0, 13.0f32.to_bits()]);
        assert_eq!((s.min, s.mag, s.mip, s.u), (1, 1, 2, 2));
        // Point, clamp; comparison less-equal; opaque white border.
        let c = sampler_args(&[0x80, 3, 4, 3, 0, 1, 4, 1.0f32.to_bits(), 1.0f32.to_bits(), 1.0f32.to_bits(), 1.0f32.to_bits(), 0, 0]);
        assert_eq!((c.min, c.mag, c.mip, c.u, c.v, c.compare, c.border), (0, 0, 1, 0, 5, 3, 2));
        // Anisotropic.
        let a = sampler_args(&[0x55, 1, 1, 1, 0, 8, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!((a.min, a.mag, a.anisotropy), (1, 1, 8));
    }
}
