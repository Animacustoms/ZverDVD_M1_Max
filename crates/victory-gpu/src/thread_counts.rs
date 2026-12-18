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
//! A thread that ends leaves its cells to [`REST`] when the next one comes.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// The cells, by what is counted in them.
pub(crate) mod cell {
    /// `list::count_draw`: the draws since the frame line took them, and
    /// the draws since the start (never taken).
    pub(crate) const DRAWS: usize = 0;
    pub(crate) const TITLE_DRAWS: usize = 1;
    /// `put_off`: a batch's try, the batches and slots put off, the batches
    /// made the blocking way after all (two reasons).
    pub(crate) const PUT_OFF_TRIES: usize = 2;
    pub(crate) const PUT_OFF_BATCHES: usize = 3;
    pub(crate) const PUT_OFF_SLOTS: usize = 4;
    pub(crate) const PUT_OFF_AFTER: usize = 5;
    /// `put_off::made`: slots and time, and the longest making (kept by
    /// `max`) with its slots.
    pub(crate) const MADE_SLOTS: usize = 7;
    pub(crate) const MADE_NS: usize = 8;
    pub(crate) const MADE_WORST_NS: usize = 9;
    pub(crate) const MADE_WORST_SLOTS: usize = 10;
    /// `put_off::made_at_close`.
    pub(crate) const CLOSE_MADE: usize = 11;
    pub(crate) const CLOSE_SLOTS: usize = 12;
    pub(crate) const CLOSE_NS: usize = 13;
    /// `metal::barrier_stats::call`: the calls by what they recorded
    /// (three), the reasons (six), and the thread's calls since its start
    /// (never taken: every 64th looks whether the line is due).
    pub(crate) const BARRIER_CALLS: usize = 14;
    pub(crate) const BARRIER_REASONS: usize = 17;
    pub(crate) const BARRIER_TICKS: usize = 23;
    /// `slow_frame::recorded`: the thread's lists of the frame (the count
    /// above [`RECORDED_SHIFT`], their time in ns below, in one word so the
    /// two are taken together) and the longest (kept by `max`).
    pub(crate) const RECORDED: usize = 24;
    pub(crate) const RECORDED_WORST_NS: usize = 25;
    /// `metal::upload_stats`' counters, in its order.
    pub(crate) const UPLOAD: usize = 26;
    /// `metal::streaming`'s counters, in its order.
    pub(crate) const STREAMING: usize = UPLOAD + crate::metal::upload_stats::COUNTERS;
}

/// A list's time by the clock has this many bits in [`cell::RECORDED`]
/// (nearly five hours); the lists are counted above them.
pub(crate) const RECORDED_SHIFT: u32 = 44;

/// The last three cells are the tests' own: a sum, one taken thread by
/// thread, and the largest value with it.
const CELLS: usize = cell::STREAMING + crate::metal::streaming::COUNTERS + 3;
const TEST_SUM: usize = CELLS - 3;
const TEST_BY_THREAD: usize = CELLS - 2;
const TEST_MAX: usize = CELLS - 1;

/// The cells that keep the largest value given, not a sum.
const fn keeps_max(i: usize) -> bool {
    matches!(i, cell::MADE_WORST_NS | cell::MADE_WORST_SLOTS | cell::RECORDED_WORST_NS | TEST_MAX)
}

/// A thread's cells. Written by the thread alone (atomically, as a reader
/// takes them from another thread), and apart from other threads' cells in
/// memory, so the writes stay in the thread's own cache.
#[repr(align(128))]
pub(crate) struct Cells {
    thread: u32,
    n: [AtomicU64; CELLS],
}

impl Cells {
    /// Adds `n` to cell `i`; the cell after it.
    #[inline]
    pub(crate) fn add(&self, i: usize, n: u64) -> u64 {
        self.n[i].fetch_add(n, Relaxed) + n
    }

    /// Keeps `v` in cell `i` if it is the largest (a cell of [`keeps_max`]).
    #[inline]
    pub(crate) fn max(&self, i: usize, v: u64) {
        debug_assert!(keeps_max(i));
        self.n[i].fetch_max(v, Relaxed);
    }
}

/// Every living thread's cells (and those of threads that ended since the
/// last one came).
static ALL: Mutex<Vec<Arc<Cells>>> = Mutex::new(Vec::new());
/// What threads that ended left in their cells.
static REST: [AtomicU64; CELLS] = [const { AtomicU64::new(0) }; CELLS];

thread_local! {
    static MINE: Arc<Cells> = register();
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

/// This thread's cells, new and listed. The cells of threads that ended
/// (nothing but the list holds them) go to [`REST`] here, so the list is as
/// long as the threads that live.
fn register() -> Arc<Cells> {
    let mine = Arc::new(Cells { thread: thread_id(), n: [const { AtomicU64::new(0) }; CELLS] });
    let mut all = ALL.lock().unwrap_or_else(|e| e.into_inner());
    all.retain(|cells| {
        if Arc::strong_count(cells) > 1 {
            return true;
        }
        for (i, n) in cells.n.iter().enumerate() {
            let left = n.swap(0, Relaxed);
            if keeps_max(i) {
                REST[i].fetch_max(left, Relaxed);
            } else {
                REST[i].fetch_add(left, Relaxed);
            }
        }
        false
    });
    all.push(mine.clone());
    mine
}

/// Whether the switch has this thread count in its own cells now.
#[cfg(windows)]
#[inline]
fn switched() -> bool {
    crate::mac_switches::recording_cheap().counts
}

#[cfg(not(windows))]
fn switched() -> bool {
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

/// Whether this thread counts in its own cells now.
#[inline]
fn on() -> bool {
    forced_now() || switched()
}

/// `f` with this thread's cells, if it counts in them now; `None` (and `f`
/// not called) if the count belongs in the shared word: the switch is off,
/// or the thread is ending.
#[inline]
pub(crate) fn mine<R>(f: impl FnOnce(&Cells) -> R) -> Option<R> {
    if !on() {
        return None;
    }
    MINE.try_with(|cells| f(&**cells)).ok()
}

/// Adds `n` to this thread's cell `i`; `false` if the count belongs in the
/// shared word ([`mine`]).
#[inline]
pub(crate) fn add(i: usize, n: u64) -> bool {
    mine(|cells| {
        cells.add(i, n);
    })
    .is_some()
}

fn all() -> std::sync::MutexGuard<'static, Vec<Arc<Cells>>> {
    ALL.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the threads counted in cell `i` since it was last taken: for the
/// reader to add to what it takes from the shared word.
pub(crate) fn take(i: usize) -> u64 {
    debug_assert!(!keeps_max(i));
    let all = all();
    all.iter().map(|cells| cells.n[i].swap(0, Relaxed)).sum::<u64>() + REST[i].swap(0, Relaxed)
}

/// [`take`] for the `K` cells from `from` on, with the list locked once.
pub(crate) fn take_run<const K: usize>(from: usize) -> [u64; K] {
    let all = all();
    std::array::from_fn(|k| {
        let i = from + k;
        if keeps_max(i) {
            return 0;
        }
        all.iter().map(|cells| cells.n[i].swap(0, Relaxed)).sum::<u64>() + REST[i].swap(0, Relaxed)
    })
}

/// The largest value the threads kept in cell `i` since it was last taken.
pub(crate) fn take_max(i: usize) -> u64 {
    debug_assert!(keeps_max(i));
    let all = all();
    all.iter().map(|cells| cells.n[i].swap(0, Relaxed)).max().unwrap_or(0).max(REST[i].swap(0, Relaxed))
}

/// What the threads counted in cell `i` in all, for a cell never taken.
pub(crate) fn sum(i: usize) -> u64 {
    let all = all();
    all.iter().map(|cells| cells.n[i].load(Relaxed)).sum::<u64>() + REST[i].load(Relaxed)
}

/// Cell `i` and its `max` cell `worst`, taken thread by thread: the
/// threads that hold anything there, by their id, with what each holds.
/// (What a thread that ended left is not among them.)
pub(crate) fn take_by_thread(i: usize, worst: usize) -> Vec<(u32, u64, u64)> {
    let all = all();
    all.iter()
        .filter_map(|cells| {
            let (n, longest) = (cells.n[i].swap(0, Relaxed), cells.n[worst].swap(0, Relaxed));
            (n != 0 || longest != 0).then_some((cells.thread, n, longest))
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        /// Tests: this thread counts in its own cells whatever the switch says.
        pub(crate) static FORCED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// `f` with this thread counting in its own cells.
    pub(crate) fn forced<R>(f: impl FnOnce() -> R) -> R {
        let was = FORCED.replace(true);
        let r = f();
        FORCED.set(was);
        r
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
        forced(|| {
            count(4);
            count(5);
        });
        assert_eq!(SHARED.load(Relaxed), 0, "with it the thread's own cell");
        assert_eq!(sum(I), 9);
        count(1);
        assert_eq!(read(), 10, "the two are added");
        assert_eq!(read(), 0, "and taken");
        // Other threads, some ended by the time it is read; one more thread
        // comes after them, and the cells of the ended go to the rest.
        let threads: Vec<_> = (0..4u64).map(|t| std::thread::spawn(move || forced(|| (0..1000).for_each(|_| count(t + 1))))).collect();
        for t in threads {
            t.join().unwrap();
        }
        std::thread::spawn(|| forced(|| count(7))).join().unwrap();
        assert_eq!(read(), 1000 * (1 + 2 + 3 + 4) + 7);
    }

    /// The cells that keep the largest value, and the thread by thread take.
    #[test]
    fn the_largest_and_the_threads_own_values_are_taken() {
        let (thread, n) = std::thread::spawn(|| {
            forced(|| {
                mine(|c| {
                    c.add(TEST_BY_THREAD, 1 << RECORDED_SHIFT | 700);
                    c.add(TEST_BY_THREAD, 1 << RECORDED_SHIFT | 300);
                    c.max(TEST_MAX, 700);
                    c.max(TEST_MAX, 300);
                })
                .expect("the thread counts in its cells");
                // Taken while the thread lives; no other thread holds anything in these cells.
                let taken = take_by_thread(TEST_BY_THREAD, TEST_MAX);
                assert_eq!(taken.len(), 1);
                (thread_id(), taken.first().copied())
            })
        })
        .join()
        .unwrap();
        assert_eq!(n, Some((thread, 2 << RECORDED_SHIFT | 1000, 700)));
        assert!(take_by_thread(TEST_BY_THREAD, TEST_MAX).is_empty(), "taken, and nothing of a thread that ended");
    }
}
