//! mac: counts a thread keeps in cells of its own
//! (`VICTORY_RECORDING_CHEAP=counts`, off by default; series 5,
//! report_eva_cpu2.md P3). Log only: nothing recorded or drawn changes.
//!
//! Six threads record lists at once, and each counts what it does: two
//! counts a draw, four to six a batch of slots, one a barrier call — 70 to
//! 100 thousand a frame by the review's estimate. A count kept in a word
//! they all write moves that word's cache line from core to core each time.
//!
//! With the switch a thread adds to cells that are its own ([`mine`]), and
//! whatever reads a count adds the threads' cells to the shared word
//! ([`take`], [`sum`]). There is nothing to flush, so a count read at any
//! moment is what it would have been in the shared word; without the switch
//! (and in the halves of `VICTORY_METAL_AB=w_cheap` that do not have it) the
//! shared words are written as they always were, and the cells stay empty.
//!
//! The cells are a pool made with the program ([`POOL`]): a thread's first
//! count takes the next of them with one atomic step, with no lock and no
//! memory asked for, so a count may be made anywhere the shared word's could
//! (Timur's review of 18 December: a fault handler must not allocate). A
//! thread keeps its cells for good, and what an ended thread left in them is
//! read like any other; a thread that comes when all are taken counts in the
//! shared words.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};

/// The cells, by what is counted in them. Each run begins where the one
/// before it ends, so a run that grows cannot come to lie over the next.
pub(crate) mod cell {
    /// `list::count_draw`: the draws since the frame line took them, and
    /// the draws since the start (never taken).
    pub(crate) const DRAWS: usize = 0;
    pub(crate) const TITLE_DRAWS: usize = DRAWS + 1;
    /// `put_off`: a batch's try, the batches and slots put off, the batches
    /// made the blocking way after all (two reasons: [`AFTERS`]).
    pub(crate) const PUT_OFF_TRIES: usize = TITLE_DRAWS + 1;
    pub(crate) const PUT_OFF_BATCHES: usize = PUT_OFF_TRIES + 1;
    pub(crate) const PUT_OFF_SLOTS: usize = PUT_OFF_BATCHES + 1;
    pub(crate) const PUT_OFF_AFTER: usize = PUT_OFF_SLOTS + 1;
    pub(crate) const AFTERS: usize = 2;
    /// `put_off::made`: slots and time, and the longest making (kept by
    /// `max`) with its slots.
    pub(crate) const MADE_SLOTS: usize = PUT_OFF_AFTER + AFTERS;
    pub(crate) const MADE_NS: usize = MADE_SLOTS + 1;
    pub(crate) const MADE_WORST_NS: usize = MADE_NS + 1;
    pub(crate) const MADE_WORST_SLOTS: usize = MADE_WORST_NS + 1;
    /// `put_off::made_at_close`.
    pub(crate) const CLOSE_MADE: usize = MADE_WORST_SLOTS + 1;
    pub(crate) const CLOSE_SLOTS: usize = CLOSE_MADE + 1;
    pub(crate) const CLOSE_NS: usize = CLOSE_SLOTS + 1;
    /// `metal::barrier_stats::call`: the calls by what they recorded
    /// ([`BARRIER_KINDS`]), then the reasons (its `WHYS`).
    pub(crate) const BARRIER_CALLS: usize = CLOSE_NS + 1;
    pub(crate) const BARRIER_KINDS: usize = 3;
    pub(crate) const BARRIER_REASONS: usize = BARRIER_CALLS + BARRIER_KINDS;
    /// `slow_frame::recorded`: the thread's lists of the frame (the count
    /// above `RECORDED_SHIFT`, their time in ns below, in one word so the
    /// two are taken together) and the longest (kept by `max`).
    pub(crate) const RECORDED: usize = BARRIER_REASONS + crate::metal::barrier_stats::WHYS;
    pub(crate) const RECORDED_WORST_NS: usize = RECORDED + 1;
    /// `metal::upload_stats`' counters, in its order.
    pub(crate) const UPLOAD: usize = RECORDED_WORST_NS + 1;
    /// `metal::streaming`'s counters, in its order.
    pub(crate) const STREAMING: usize = UPLOAD + crate::metal::upload_stats::COUNTERS;
}

/// A list's time by the clock has this many bits in [`cell::RECORDED`]
/// (nearly five hours); the lists are counted above them.
pub(crate) const RECORDED_SHIFT: u32 = 44;

/// The last three cells are the tests' own: a sum, one taken thread by
/// thread, and the largest value with it.
const CELLS: usize = cell::STREAMING + crate::metal::streaming::COUNTERS + 3;
#[cfg(test)]
const TEST_SUM: usize = CELLS - 3;
#[cfg(test)]
const TEST_BY_THREAD: usize = CELLS - 2;
const TEST_MAX: usize = CELLS - 1;

/// The cells that keep the largest value given, not a sum.
const fn keeps_max(i: usize) -> bool {
    matches!(i, cell::MADE_WORST_NS | cell::MADE_WORST_SLOTS | cell::RECORDED_WORST_NS | TEST_MAX)
}

/// Whether the `len` cells from `from` are all sums (what [`take_run`] takes).
const fn sums(from: usize, len: usize) -> bool {
    let mut i = from;
    while i < from + len {
        if keeps_max(i) {
            return false;
        }
        i += 1;
    }
    true
}

// The runs taken with `take_run` hold no cell that keeps a maximum.
const _: () = assert!(sums(cell::BARRIER_CALLS, cell::BARRIER_KINDS));
const _: () = assert!(sums(cell::BARRIER_REASONS, crate::metal::barrier_stats::WHYS));
const _: () = assert!(sums(cell::UPLOAD, crate::metal::upload_stats::COUNTERS));
const _: () = assert!(sums(cell::STREAMING, crate::metal::streaming::COUNTERS));

/// A thread's cells. Written by the thread alone (atomically, as a reader
/// takes them from another thread), and apart from other threads' cells in
/// memory, so the writes stay in the thread's own cache.
#[repr(align(128))]
pub(crate) struct Cells {
    /// The id of the thread that took them.
    thread: AtomicU32,
    n: [AtomicU64; CELLS],
}

impl Cells {
    /// Adds `n` to cell `i`.
    #[inline]
    pub(crate) fn add(&self, i: usize, n: u64) {
        self.n[i].fetch_add(n, Relaxed);
    }

    /// Keeps `v` in cell `i` if it is the largest (a cell of [`keeps_max`]).
    #[inline]
    pub(crate) fn max(&self, i: usize, v: u64) {
        debug_assert!(keeps_max(i));
        self.n[i].fetch_max(v, Relaxed);
    }

    /// Cell `i`, emptied. Looked at first: an empty cell is not written, so
    /// a reader leaves the cache lines of threads that count nothing alone.
    fn take(&self, i: usize) -> u64 {
        if self.n[i].load(Relaxed) == 0 { 0 } else { self.n[i].swap(0, Relaxed) }
    }
}

/// The threads that can have cells of their own.
const THREADS: usize = 256;
/// Every thread's cells: zeroes until taken, in the order they are taken.
static POOL: [Cells; THREADS] = [const { Cells { thread: AtomicU32::new(0), n: [const { AtomicU64::new(0) }; CELLS] } }; THREADS];
/// How many of [`POOL`] are taken (never given back).
static TAKEN: AtomicUsize = AtomicUsize::new(0);

/// A thread that has not asked for its cells yet.
const UNASKED: usize = usize::MAX;
/// A thread that asked when none were left.
const NONE_LEFT: usize = usize::MAX - 1;

thread_local! {
    /// Which of [`POOL`] is this thread's. A plain word, with nothing to
    /// run when the thread ends.
    static MINE: Cell<usize> = const { Cell::new(UNASKED) };
}

#[cfg(windows)]
fn thread_id() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

#[cfg(not(windows))]
fn thread_id() -> u32 {
    0
}

/// The next of [`POOL`] for this thread, or [`NONE_LEFT`]. No lock and no
/// allocation.
fn claim() -> usize {
    match TAKEN.fetch_update(Relaxed, Relaxed, |taken| (taken < THREADS).then_some(taken + 1)) {
        Ok(at) => {
            POOL[at].thread.store(thread_id(), Relaxed);
            at
        }
        Err(_) => NONE_LEFT,
    }
}

/// The cells taken so far.
fn taken() -> &'static [Cells] {
    &POOL[..TAKEN.load(Relaxed).min(THREADS)]
}

/// Whether the switch has threads count in their own cells now (in this
/// half, with `VICTORY_METAL_AB=w_cheap`).
#[cfg(windows)]
#[inline]
pub(crate) fn switched() -> bool {
    crate::mac_switches::recording_cheap().counts
}

#[cfg(not(windows))]
pub(crate) fn switched() -> bool {
    false
}

/// Tests: whether the test has this thread count in its own cells.
#[cfg(test)]
fn forced_now() -> bool {
    tests::FORCED.with(|f| f.get())
}

#[cfg(not(test))]
#[inline]
fn forced_now() -> bool {
    false
}

/// `f` with this thread's cells, if it counts in them now; `None` (and `f`
/// not called) if the count belongs in the shared word: the switch is off,
/// or every thread's cells were taken before this thread came.
#[inline]
pub(crate) fn mine<R>(f: impl FnOnce(&Cells) -> R) -> Option<R> {
    if !forced_now() && !switched() {
        return None;
    }
    let at = MINE.with(|mine| {
        if mine.get() == UNASKED {
            mine.set(claim());
        }
        mine.get()
    });
    POOL.get(at).map(f)
}

/// Adds `n` to this thread's cell `i`; `false` if the count belongs in the
/// shared word ([`mine`]).
#[inline]
pub(crate) fn add(i: usize, n: u64) -> bool {
    mine(|cells| cells.add(i, n)).is_some()
}

/// What the threads counted in cell `i` since it was last taken: for the
/// reader to add to what it takes from the shared word.
pub(crate) fn take(i: usize) -> u64 {
    debug_assert!(!keeps_max(i));
    taken().iter().map(|cells| cells.take(i)).sum()
}

/// [`take`] for the `K` cells from `from` on (sums all: see the checks above).
pub(crate) fn take_run<const K: usize>(from: usize) -> [u64; K] {
    debug_assert!(sums(from, K));
    let taken = taken();
    std::array::from_fn(|k| taken.iter().map(|cells| cells.take(from + k)).sum())
}

/// The largest value the threads kept in cell `i` since it was last taken.
pub(crate) fn take_max(i: usize) -> u64 {
    debug_assert!(keeps_max(i));
    taken().iter().map(|cells| cells.take(i)).max().unwrap_or(0)
}

/// What the threads counted in cell `i` in all, for a cell never taken.
pub(crate) fn sum(i: usize) -> u64 {
    taken().iter().map(|cells| cells.n[i].load(Relaxed)).sum()
}

/// Cell `i` and its `max` cell `worst`, taken thread by thread: the
/// threads that hold anything there, by their id, with what each holds.
/// The two cells are written one after the other, so a take between the two
/// writes gets a value without its longest, which then comes with the next
/// take (it may be more than that take's sum): rare, and for a log's line.
///
/// Called once a frame, off any fault handler: also says, once, that the
/// threads' cells have run out.
pub(crate) fn take_by_thread(i: usize, worst: usize) -> Vec<(u32, u64, u64)> {
    static TOLD: AtomicBool = AtomicBool::new(false);
    if TAKEN.load(Relaxed) >= THREADS && !TOLD.swap(true, Relaxed) {
        tracing::warn!(threads = THREADS, "VICTORY_RECORDING_CHEAP=counts: every thread's cells are taken; a thread that comes now counts in the shared words (the counts stay right)");
    }
    taken()
        .iter()
        .filter_map(|cells| {
            let (n, longest) = (cells.take(i), cells.take(worst));
            (n != 0 || longest != 0).then(|| (cells.thread.load(Relaxed), n, longest))
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        /// Tests: this thread counts in its own cells whatever the switch says.
        pub(crate) static FORCED: Cell<bool> = const { Cell::new(false) };
    }

    /// `f` with this thread counting in its own cells.
    pub(crate) fn forced<R>(f: impl FnOnce() -> R) -> R {
        let was = FORCED.replace(true);
        let r = f();
        FORCED.set(was);
        r
    }

    /// Whether this thread got cells (a run of every test with the switch
    /// on may take them all before this test's threads come).
    fn has_cells() -> bool {
        forced(|| mine(|_| ()).is_some())
    }

    /// A count goes to the thread's cell with the switch and to the shared
    /// word without, and the reader's sum is the same either way; a thread
    /// that ended leaves what it counted.
    #[test]
    fn a_count_is_read_the_same_from_a_threads_cells_and_the_shared_word() {
        const I: usize = TEST_SUM;
        static SHARED: AtomicU64 = AtomicU64::new(0);
        let count = |n: u64| {
            if !add(I, n) {
                SHARED.fetch_add(n, Relaxed);
            }
        };
        let read = || SHARED.swap(0, Relaxed) + take(I);
        count(3);
        if !switched() {
            assert_eq!(SHARED.load(Relaxed), 3, "without the switch the shared word is written");
        }
        assert_eq!(read(), 3);
        let own = has_cells();
        forced(|| {
            count(4);
            count(5);
        });
        if own {
            assert_eq!(SHARED.load(Relaxed), 0, "with it the thread's own cell");
            assert_eq!(sum(I), 9);
        }
        count(1);
        assert_eq!(read(), 10, "the two are added");
        assert_eq!(read(), 0, "and taken");
        // Other threads, ended by the time it is read; with or without cells
        // of their own, what they counted is all there.
        let threads: Vec<_> = (0..4u64).map(|t| std::thread::spawn(move || forced(|| (0..1000).for_each(|_| count(t + 1))))).collect();
        for t in threads {
            t.join().unwrap();
        }
        std::thread::spawn(move || forced(|| count(7))).join().unwrap();
        assert_eq!(read(), 1000 * (1 + 2 + 3 + 4) + 7);
    }

    /// The cells that keep the largest value, and the thread by thread take.
    #[test]
    fn the_largest_and_the_threads_own_values_are_taken() {
        let taken = std::thread::spawn(|| {
            if !has_cells() {
                return None;
            }
            forced(|| {
                mine(|c| {
                    c.add(TEST_BY_THREAD, 1 << RECORDED_SHIFT | 700);
                    c.add(TEST_BY_THREAD, 1 << RECORDED_SHIFT | 300);
                    c.max(TEST_MAX, 700);
                    c.max(TEST_MAX, 300);
                })
            });
            // No other thread holds anything in these cells.
            Some((thread_id(), take_by_thread(TEST_BY_THREAD, TEST_MAX)))
        })
        .join()
        .unwrap();
        let Some((thread, taken)) = taken else {
            println!("SKIPPED the_largest_and_the_threads_own_values_are_taken: every thread's cells were taken before");
            return;
        };
        assert_eq!(taken, vec![(thread, 2 << RECORDED_SHIFT | 1000, 700)]);
        assert!(take_by_thread(TEST_BY_THREAD, TEST_MAX).is_empty(), "taken");
    }

    /// The runs of cells follow one another and stay inside a thread's cells.
    #[test]
    fn the_runs_of_cells_do_not_overlap() {
        assert_eq!(cell::MADE_SLOTS, cell::PUT_OFF_AFTER + cell::AFTERS);
        assert_eq!(cell::RECORDED, cell::BARRIER_REASONS + crate::metal::barrier_stats::WHYS);
        assert_eq!(TEST_SUM, cell::STREAMING + crate::metal::streaming::COUNTERS);
        assert!(keeps_max(TEST_MAX) && !keeps_max(TEST_SUM) && !keeps_max(TEST_BY_THREAD));
    }
}
