//! mac: heap slots a recording thread finds changed are put off to the heap
//! sync before the submission when `BUILDING` is busy
//! (`VICTORY_MIRROR_PUT_OFF=1`, off by default; P1a of the 12 December
//! review of the Close path, `close_path_review_2026-12-12.md`).
//!
//! Without the switch a recording thread that finds changed slots in the
//! tables a draw reads takes `BUILDING` for reading and makes them
//! (`MetalHeap::sync_indices`); while a writer holds or waits for the lock
//! (an unmapping, `metal::memory`), it waits. With the switch it tries once
//! (`try_read`):
//!
//! - got it: the slots are made as before;
//! - not: the batch goes to its heap's list of slots put off, and the
//!   recording goes on. The heap sync before the next submission
//!   (`descriptor::sync`, on the submitting thread alone) makes them first
//!   among its work, before `upload_viewed`. A slot
//!   put off is still "needs mirror", so the next draw that reads it tries
//!   again.
//!
//! What a draw needs of its slots at once, the depth twins it reads
//! (`pending_twin_uses`) and the copy-back textures it writes
//! (`note_texback`), comes from each slot's view record, as making it would
//! give them (`MetalHeap::put_off_uses`), not from the slot's last state.
//! A view of memory the title placed itself is looked up as making it
//! would (`resource::texture_found_at`). Where that would need a texture
//! made or promoted, or a title resource made at placed memory, the batch is
//! made the blocking way, as without the switch (counted: "made after all").
//!
//! At the Close of a list that put slots off, the recording thread makes
//! the slots put off itself where nothing holds them up (`BUILDING` free, no
//! other thread making them), so the heap sync on the submitting thread is
//! left only what was still held up (`descriptor::sync_put_off_at_close`).
//!
//! `ExecuteCommandLists` may come from several threads at once: a heap sync
//! that finds another thread still making the slots put off it took waits
//! for it (`MetalHeap::sync_put_off`), so no submission goes ahead of slots
//! its lists read.
//!
//! With `VICTORY_PUT_OFF_SKIP_READY=1` (off by default) the heap sync passes
//! over the slots made meanwhile before it sorts them and takes a lock
//! ([`skip_ready`]).
//!
//! A line every 5 s (`VICTORY_MIRROR_PUT_OFF=1`): batches and slots put off,
//! made after all by reason, and the slots the heap sync made of them with
//! its time, per frame; submissions begun while another ran, and heap syncs
//! that waited for another's making.

#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::thread_counts::{self, cell};

/// Whether `VICTORY_MIRROR_PUT_OFF=1` (read once; said once).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::switch::on("VICTORY_MIRROR_PUT_OFF");
        if on {
            tracing::info!(
                "VICTORY_MIRROR_PUT_OFF=1: slots a recording thread finds changed while BUILDING is busy are put off \
                 to the heap sync before the submission (P1a), a line every 5 s"
            );
        }
        on
    })
}

/// Whether a list's Close leaves the slots put off to the heap sync, and in
/// which frames.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseLeaves {
    Off,
    On,
    /// On in every other 64 frames (`VICTORY_METAL_AB=close_slots`).
    Halves,
}

fn close_leaves_set() -> CloseLeaves {
    static SET: OnceLock<CloseLeaves> = OnceLock::new();
    *SET.get_or_init(|| {
        let asked = std::env::var("VICTORY_METAL_AB").is_ok_and(|ab| ab.trim() == "close_slots");
        if !crate::switch::on("VICTORY_PUT_OFF_CLOSE_LEAVES") || !on() {
            if asked {
                tracing::warn!("VICTORY_METAL_AB=close_slots does nothing: its switches (VICTORY_PUT_OFF_CLOSE_LEAVES=1, VICTORY_MIRROR_PUT_OFF=1) are off");
            }
            return CloseLeaves::Off;
        }
        tracing::info!(halves = asked, "VICTORY_PUT_OFF_CLOSE_LEAVES=1: a list's Close makes none of the slots put off; the heap sync before the submission makes them");
        if asked { CloseLeaves::Halves } else { CloseLeaves::On }
    })
}

/// mac: `VICTORY_PUT_OFF_CLOSE_LEAVES=1` (off by default; series 5,
/// report_eva_cpu2.md P1), with `VICTORY_MIRROR_PUT_OFF=1`: at a list's
/// Close the recording thread makes none of the slots put off
/// (`descriptor::sync_put_off_at_close`): they are left to the heap sync
/// before the submission, which makes every slot Close left as it is
/// (`MetalHeap::sync_put_off`), on the submitting thread. The recording
/// threads made 13,799 slots a frame there in 5.49 ms, 2.2 ms the longest
/// Close (the base of series 3); the submitting thread has that much to
/// spare by the probe of series 2, as long as what it does under its hold
/// of `BUILDING` does not hold the frame (the probe of series 4). The
/// slots are the same and are made before anything reads them either way.
/// With `VICTORY_METAL_AB=close_slots` in every other 64 frames.
pub(crate) fn close_leaves() -> bool {
    match close_leaves_set() {
        CloseLeaves::Off => false,
        CloseLeaves::On => true,
        CloseLeaves::Halves => half_b(crate::frame::current()),
    }
}

/// Whether the heap sync leaves out the slots put off that are made already,
/// and in which frames.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SkipReady {
    Off,
    On,
    /// On in every other 64 frames (`VICTORY_METAL_AB=skip_ready`).
    Halves,
}

fn skip_ready_set() -> SkipReady {
    static SET: OnceLock<SkipReady> = OnceLock::new();
    *SET.get_or_init(|| {
        let asked = std::env::var("VICTORY_METAL_AB").is_ok_and(|ab| ab.trim() == "skip_ready");
        if !crate::switch::on("VICTORY_PUT_OFF_SKIP_READY") || !on() {
            if asked {
                tracing::warn!("VICTORY_METAL_AB=skip_ready does nothing: its switches (VICTORY_PUT_OFF_SKIP_READY=1, VICTORY_MIRROR_PUT_OFF=1) are off");
            }
            return SkipReady::Off;
        }
        tracing::info!(halves = asked, "VICTORY_PUT_OFF_SKIP_READY=1: the heap sync passes over slots put off that are made already, before any lock");
        if crate::switch::on("VICTORY_MIRROR_VIEW_NOLOCK") {
            tracing::warn!("VICTORY_PUT_OFF_SKIP_READY=1 together with VICTORY_MIRROR_VIEW_NOLOCK=1: not to be run together (a view may enter between this look and the locks)");
        }
        if asked { SkipReady::Halves } else { SkipReady::On }
    })
}

/// mac: `VICTORY_PUT_OFF_SKIP_READY=1` (off by default; K5 of the 17 December
/// bundle), with `VICTORY_MIRROR_PUT_OFF=1`: of the slots put off it takes,
/// the heap sync leaves out those that hold the title's record as it is now
/// (a later draw or a Close made them) before it sorts them and takes
/// `BUILDING` and the slots' locks: the look `MetalHeap::sync_ranges` has
/// always begun with. Taken with the making held (`draining`), from title
/// memory as it is then; a slot whose uses were forgotten is never left out.
/// **Not in one run with `VICTORY_MIRROR_VIEW_NOLOCK=1`** (its views enter
/// without `BUILDING`: a window between this look and the locks).
/// `VICTORY_METAL_AB=skip_ready`: in every other 64 presents, with a line.
pub(crate) fn skip_ready() -> bool {
    match skip_ready_set() {
        SkipReady::Off => false,
        SkipReady::On => true,
        SkipReady::Halves => half_b(crate::frame::current()),
    }
}

#[cfg(windows)]
use crate::list::metal::{frames_by_half, half_b};
#[cfg(not(windows))]
fn half_b(_frame: u64) -> bool {
    false
}
#[cfg(not(windows))]
fn frames_by_half(from: u64, to: u64) -> [u64; 2] {
    [to - from, 0]
}

/// Heap syncs before a submission by the half they fell in (A, B), and their
/// time (`VICTORY_METAL_AB=skip_ready` and `=close_slots`).
static SYNCS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static SYNC_NS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Slots put off the heap sync took, by half, and those made already.
static TAKEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static READY: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The heap sync before a submission took `time`.
pub(crate) fn synced(time: Duration) {
    if on() {
        let half = usize::from(half_b(crate::frame::current()));
        SYNCS[half].fetch_add(1, Relaxed);
        SYNC_NS[half].fetch_add(time.as_nanos() as u64, Relaxed);
    }
}

/// The heap sync took `slots` slots put off, of which `ready` were made
/// already and left out.
pub(crate) fn taken(slots: usize, ready: usize) {
    let half = usize::from(half_b(crate::frame::current()));
    TAKEN[half].fetch_add(slots as u64, Relaxed);
    READY[half].fetch_add(ready as u64, Relaxed);
}

/// Why a batch that could not take `BUILDING` was made the blocking way after all.
#[derive(Clone, Copy)]
pub(crate) enum After {
    /// A slot's texture is not made yet, lacks a usage, or would be promoted.
    Texture = 0,
    /// A view of memory the title placed itself with no title resource made there yet.
    Placed = 1,
}

static PUT_OFF_BATCHES: AtomicU64 = AtomicU64::new(0);
static PUT_OFF_SLOTS: AtomicU64 = AtomicU64::new(0);
static AFTER: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static TRIES: AtomicU64 = AtomicU64::new(0);
static MADE_SLOTS: AtomicU64 = AtomicU64::new(0);
static MADE_NS: AtomicU64 = AtomicU64::new(0);
static MADE_WORST_NS: AtomicU64 = AtomicU64::new(0);
static MADE_WORST_SLOTS: AtomicU64 = AtomicU64::new(0);
static EXECUTING: AtomicU64 = AtomicU64::new(0);
static OVERLAPS: AtomicU64 = AtomicU64::new(0);
static MET_DRAINS: AtomicU64 = AtomicU64::new(0);

/// An `ExecuteCommandLists` in progress (`metal::queue::execute`), so that
/// one that begins while another runs is counted.
pub(crate) struct Executing(bool);

impl Executing {
    pub(crate) fn enter() -> Self {
        if !on() {
            return Self(false);
        }
        if EXECUTING.fetch_add(1, Relaxed) > 0 {
            OVERLAPS.fetch_add(1, Relaxed);
        }
        Self(true)
    }
}

impl Drop for Executing {
    fn drop(&mut self) {
        if self.0 {
            EXECUTING.fetch_sub(1, Relaxed);
        }
    }
}

/// Why a Close left the slots put off of a heap to the heap sync.
#[derive(Clone, Copy)]
pub(crate) enum Left {
    /// A writer held or waited for `BUILDING`.
    Building = 0,
    /// Another thread was making them.
    Making = 1,
    /// `VICTORY_PUT_OFF_CLOSE_LEAVES=1`: the Close makes none (counted once
    /// a Close with slots put off, not once a heap).
    Switch = 2,
}

static CLOSE_SLOTS: AtomicU64 = AtomicU64::new(0);
static CLOSE_NS: AtomicU64 = AtomicU64::new(0);
static CLOSE_MADE: AtomicU64 = AtomicU64::new(0);
static LEFT: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// A Close made `slots` slots put off, from `since`.
pub(crate) fn made_at_close(slots: usize, since: Instant) {
    let ns = since.elapsed().as_nanos() as u64;
    // mac (`VICTORY_RECORDING_CHEAP=counts`, here and below): in the thread's own cells.
    let mine = thread_counts::mine(|c| {
        c.add(cell::CLOSE_MADE, 1);
        c.add(cell::CLOSE_SLOTS, slots as u64);
        c.add(cell::CLOSE_NS, ns);
    });
    if mine.is_some() {
        return;
    }
    CLOSE_MADE.fetch_add(1, Relaxed);
    CLOSE_SLOTS.fetch_add(slots as u64, Relaxed);
    CLOSE_NS.fetch_add(ns, Relaxed);
}

/// A Close left a heap's slots put off to the heap sync, for `why`.
pub(crate) fn left_at_close(why: Left) {
    LEFT[why as usize].fetch_add(1, Relaxed);
}

/// A heap sync found another thread making the slots put off it took, and
/// waited for it (`MetalHeap::sync_put_off`).
pub(crate) fn met_drain() {
    MET_DRAINS.fetch_add(1, Relaxed);
}

/// A recording thread tried `BUILDING` for a batch.
pub(crate) fn tried() {
    if !thread_counts::add(cell::PUT_OFF_TRIES, 1) {
        TRIES.fetch_add(1, Relaxed);
    }
}

/// A batch of `slots` slots was put off.
pub(crate) fn put(slots: usize) {
    let mine = thread_counts::mine(|c| {
        c.add(cell::PUT_OFF_BATCHES, 1);
        c.add(cell::PUT_OFF_SLOTS, slots as u64);
    });
    if mine.is_some() {
        return;
    }
    PUT_OFF_BATCHES.fetch_add(1, Relaxed);
    PUT_OFF_SLOTS.fetch_add(slots as u64, Relaxed);
}

/// A batch was made the blocking way after all, for `why`.
pub(crate) fn after(why: After) {
    debug_assert!((why as usize) < cell::AFTERS);
    if !thread_counts::add(cell::PUT_OFF_AFTER + why as usize, 1) {
        AFTER[why as usize].fetch_add(1, Relaxed);
    }
}

/// The heap sync made `slots` slots put off, from `since`.
pub(crate) fn made(slots: usize, since: Instant) {
    let ns = since.elapsed().as_nanos() as u64;
    let mine = thread_counts::mine(|c| {
        c.add(cell::MADE_SLOTS, slots as u64);
        c.add(cell::MADE_NS, ns);
        c.max(cell::MADE_WORST_NS, ns);
        c.max(cell::MADE_WORST_SLOTS, slots as u64);
    });
    if mine.is_some() {
        return;
    }
    MADE_SLOTS.fetch_add(slots as u64, Relaxed);
    MADE_NS.fetch_add(ns, Relaxed);
    MADE_WORST_NS.fetch_max(ns, Relaxed);
    MADE_WORST_SLOTS.fetch_max(slots as u64, Relaxed);
}

/// The line every 5 s; from the submitting thread (`metal::queue::execute`).
pub(crate) fn report() {
    if !on() {
        return;
    }
    static LAST: Mutex<Option<(Instant, u64)>> = Mutex::new(None);
    let frame = crate::frame::current();
    let (frames, halves) = {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let (since, from) = *last.get_or_insert((Instant::now(), frame));
        if since.elapsed() < Duration::from_secs(5) {
            return;
        }
        *last = Some((Instant::now(), frame));
        (frame.saturating_sub(from).max(1), frames_by_half(from, frame.max(from)))
    };
    let of = |all: &[AtomicU64; 2]| [all[0].swap(0, Relaxed), all[1].swap(0, Relaxed)];
    let (syncs, ns, taken, ready) = (of(&SYNCS), of(&SYNC_NS), of(&TAKEN), of(&READY));
    tracing::info!("{}; made already when the heap sync came {:.1} slots", line(frames, window()), (ready[0] + ready[1]) as f64 / frames as f64);
    // By half, with the switch the run's halves differ by (`skip_ready`, or
    // `close_slots`: what P1 moves to this thread, the submitting one).
    let named = if skip_ready_set() == SkipReady::Halves {
        Some("skip_ready")
    } else if close_leaves_set() == CloseLeaves::Halves {
        Some("close_slots")
    } else {
        None
    };
    if let Some(name) = named {
        let half = |h: usize| {
            let per = |n: u64| n as f64 / halves[h].max(1) as f64;
            format!(
                "{} frames, heap_sync {:.3} ms ({:.1} times), slots put off taken {:.1}, made already {:.1}",
                halves[h],
                per(ns[h]) / 1e6,
                per(syncs[h]),
                per(taken[h]),
                per(ready[h])
            )
        };
        tracing::info!("ab {name} (5 s; per frame): A {}; B {}", half(0), half(1));
    }
}

struct Window {
    tries: u64,
    batches: u64,
    slots: u64,
    after: [u64; 2],
    made_slots: u64,
    made_ns: u64,
    worst_ns: u64,
    worst_slots: u64,
    overlaps: u64,
    met_drains: u64,
    close_made: u64,
    close_slots: u64,
    close_ns: u64,
    left: [u64; 3],
}

fn window() -> Window {
    Window {
        // With what the threads counted in their own cells (`VICTORY_RECORDING_CHEAP=counts`).
        tries: TRIES.swap(0, Relaxed) + thread_counts::take(cell::PUT_OFF_TRIES),
        batches: PUT_OFF_BATCHES.swap(0, Relaxed) + thread_counts::take(cell::PUT_OFF_BATCHES),
        slots: PUT_OFF_SLOTS.swap(0, Relaxed) + thread_counts::take(cell::PUT_OFF_SLOTS),
        after: [
            AFTER[0].swap(0, Relaxed) + thread_counts::take(cell::PUT_OFF_AFTER),
            AFTER[1].swap(0, Relaxed) + thread_counts::take(cell::PUT_OFF_AFTER + 1),
        ],
        made_slots: MADE_SLOTS.swap(0, Relaxed) + thread_counts::take(cell::MADE_SLOTS),
        made_ns: MADE_NS.swap(0, Relaxed) + thread_counts::take(cell::MADE_NS),
        worst_ns: MADE_WORST_NS.swap(0, Relaxed).max(thread_counts::take_max(cell::MADE_WORST_NS)),
        worst_slots: MADE_WORST_SLOTS.swap(0, Relaxed).max(thread_counts::take_max(cell::MADE_WORST_SLOTS)),
        overlaps: OVERLAPS.swap(0, Relaxed),
        met_drains: MET_DRAINS.swap(0, Relaxed),
        close_made: CLOSE_MADE.swap(0, Relaxed) + thread_counts::take(cell::CLOSE_MADE),
        close_slots: CLOSE_SLOTS.swap(0, Relaxed) + thread_counts::take(cell::CLOSE_SLOTS),
        close_ns: CLOSE_NS.swap(0, Relaxed) + thread_counts::take(cell::CLOSE_NS),
        left: [LEFT[0].swap(0, Relaxed), LEFT[1].swap(0, Relaxed), LEFT[2].swap(0, Relaxed)],
    }
}

fn line(frames: u64, w: Window) -> String {
    let per = |n: u64| n as f64 / frames as f64;
    // Named only where there was one, so the line without the switch is what it was.
    let by_switch = if w.left[2] == 0 { String::new() } else { format!(", VICTORY_PUT_OFF_CLOSE_LEAVES {:.2} Closes", per(w.left[2])) };
    format!(
        "mirror put off (5 s, {frames} frames; per frame): tries {:.1}, put off {:.1} batches, {:.1} slots; made after all \
         {:.2} batches (a texture to make or promote {:.2}, a placed resource to make {:.2}); made at Close {:.1} slots in {:.3} ms \
         ({:.2} times; left to the heap sync: BUILDING busy {:.2}, another thread making them {:.2}{by_switch}); made by the heap sync {:.1} slots in {:.3} ms \
         (the longest {:.3} ms, {} slots); in 5 s: submissions begun while another ran {}, heap syncs that waited for another's \
         making of slots put off {}",
        per(w.tries),
        per(w.batches),
        per(w.slots),
        per(w.after[0] + w.after[1]),
        per(w.after[0]),
        per(w.after[1]),
        per(w.close_slots),
        w.close_ns as f64 / 1e6 / frames as f64,
        per(w.close_made),
        per(w.left[0]),
        per(w.left[1]),
        per(w.made_slots),
        w.made_ns as f64 / 1e6 / frames as f64,
        w.worst_ns as f64 / 1e6,
        w.worst_slots,
        w.overlaps,
        w.met_drains,
    )
}

/// The ranges `[first, end)` of sorted, distinct `slots`, adjacent ones joined.
pub(crate) fn ranges(slots: &[(u32, u64)]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for &(i, _) in slots {
        match out.last_mut() {
            Some(last) if last.1 == i => last.1 = i + 1,
            _ => out.push((i, i + 1)),
        }
    }
    out
}

/// `slots` sorted by slot, one each (the last one put off kept: a slot's
/// record is at one address, so any will do).
pub(crate) fn distinct(slots: &mut Vec<(u32, u64)>) {
    slots.sort_by_key(|&(i, _)| i);
    slots.dedup_by_key(|s| s.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_put_off_are_made_once_each_in_order() {
        let mut slots = vec![(7, 70), (3, 30), (7, 70), (4, 40), (5, 50), (3, 30), (9, 90)];
        distinct(&mut slots);
        assert_eq!(slots, [(3, 30), (4, 40), (5, 50), (7, 70), (9, 90)]);
        assert_eq!(ranges(&slots), [(3, 6), (7, 8), (9, 10)]);
        assert!(ranges(&[]).is_empty());
    }

    #[test]
    fn the_line_is_per_frame() {
        let w = Window {
            tries: 200,
            batches: 20,
            slots: 3000,
            after: [2, 0],
            made_slots: 3000,
            made_ns: 10_000_000,
            worst_ns: 1_500_000,
            worst_slots: 900,
            overlaps: 3,
            met_drains: 1,
            close_made: 50,
            close_slots: 2500,
            close_ns: 20_000_000,
            left: [10, 5, 0],
        };
        // With the switch (`VICTORY_PUT_OFF_CLOSE_LEAVES=1`) the Closes it left whole are named.
        let by_switch = line(100, Window { close_made: 0, close_slots: 0, close_ns: 0, left: [0, 0, 150], ..w });
        assert!(
            by_switch.contains("made at Close 0.0 slots in 0.000 ms (0.00 times; left to the heap sync: BUILDING busy 0.00, another thread making them 0.00, VICTORY_PUT_OFF_CLOSE_LEAVES 1.50 Closes)"),
            "{by_switch}"
        );
        let l = line(100, w);
        assert!(l.starts_with("mirror put off (5 s, 100 frames; per frame): tries 2.0, put off 0.2 batches, 30.0 slots"), "{l}");
        assert!(l.contains("made after all 0.02 batches (a texture to make or promote 0.02, a placed resource to make 0.00)"), "{l}");
        assert!(l.contains("made at Close 25.0 slots in 0.200 ms (0.50 times; left to the heap sync: BUILDING busy 0.10, another thread making them 0.05)"), "{l}");
        assert!(l.contains("made by the heap sync 30.0 slots in 0.100 ms (the longest 1.500 ms, 900 slots)"), "{l}");
        assert!(l.ends_with("submissions begun while another ran 3, heap syncs that waited for another's making of slots put off 1"), "{l}");
    }
}
