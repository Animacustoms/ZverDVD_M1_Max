//! mac (`VICTORY_XMEM_STATS=1`, off by default; log only): who holds the
//! lock of XMem's tables while another waits for it, a line every 5 s.
//!
//! Why (22 December): a page mapping waits 120 to 310 ms in 5 s for this
//! lock ("page table lock" in the "xmem time" line). Whether it waits
//! behind another mapping or behind the readers (DirectStorage's page
//! lookups, a query) decides whether the lock is worth dividing.
//!
//! Every take of the lock goes through `xmem::physical_as` with what takes
//! it ([`NAMES`]). With the switch: the take is tried first; where the
//! lock is held, the kind of its holder at that moment is read and the
//! whole wait is put down to it (the holder may change while one waits:
//! the line says so); and each kind's takes, the time it held the lock and
//! its longest hold are counted. The clock is read twice a take (taken,
//! let go) and once more at a wait. Without the switch a take is the plain
//! `lock()` after one load of the switch.
use std::cell::Cell;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, OnceLock, TryLockError};
use std::time::Instant;

/// What takes the lock.
pub(super) const SCATTER_PORTIONS: usize = 0;
pub(super) const SCATTER_RUNS: usize = 1;
pub(super) const COPY: usize = 2;
pub(super) const MAP: usize = 3;
pub(super) const READS: usize = 4;
pub(super) const QUERY: usize = 5;
pub(super) const PAGES: usize = 6;
pub(super) const OTHER: usize = 7;
const KINDS: usize = 8;
const NAMES: [&str; KINDS] = [
    "scatter by portions",
    "scatter by runs",
    "copy of mappings",
    "XMemMapPhysicalPages",
    "DirectStorage reads",
    "XMemVirtualQuery",
    "pages allocated or freed",
    "others",
];

/// The kind holding the lock now (written right after a take).
static HOLDER: AtomicU8 = AtomicU8::new(OTHER as u8);
/// By kind: takes; ns held, the longest hold; waits, ns waited, the longest wait.
static TAKES: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static HELD_NS: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static HELD_MOST: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static WAITS: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static WAIT_MOST: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
/// Ns waited, by the kind that waited and the kind that held when the wait began.
static BEHIND_NS: [[AtomicU64; KINDS]; KINDS] = [const { [const { AtomicU64::new(0) }; KINDS] }; KINDS];
/// When the last line was said, ns from [`START`].
static SAID_NS: AtomicU64 = AtomicU64::new(0);
static START: OnceLock<Instant> = OnceLock::new();

thread_local! {
    /// The portions on this thread are a copy of mappings', not a scatter's.
    static COPYING: Cell<bool> = const { Cell::new(false) };
}

/// While this lives, the portions' takes on this thread count as a copy's.
pub(super) struct Copying;

impl Drop for Copying {
    fn drop(&mut self) {
        COPYING.with(|copying| copying.set(false));
    }
}

/// A copy of mappings goes by portions on this thread from here on.
pub(super) fn copying() -> Copying {
    COPYING.with(|copying| copying.set(true));
    Copying
}

/// A take being counted: its kind and when the lock was taken.
pub(super) struct Mark {
    who: usize,
    since: Instant,
}

/// `lock` taken for `who`; with the switch, counted (`Some`).
pub(super) fn take<T>(lock: &'static Mutex<T>, who: usize) -> (MutexGuard<'static, T>, Option<Mark>) {
    if !victory_gpu::map_time::on() {
        return (lock.lock().unwrap_or_else(|e| e.into_inner()), None);
    }
    let who = if who == SCATTER_PORTIONS && COPYING.with(Cell::get) { COPY } else { who };
    let guard = match lock.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            let holder = usize::from(HOLDER.load(Relaxed)).min(KINDS - 1);
            let waiting = Instant::now();
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let ns = waiting.elapsed().as_nanos() as u64;
            WAITS[who].fetch_add(1, Relaxed);
            WAIT_MOST[who].fetch_max(ns, Relaxed);
            BEHIND_NS[who][holder].fetch_add(ns, Relaxed);
            guard
        }
    };
    HOLDER.store(who as u8, Relaxed);
    TAKES[who].fetch_add(1, Relaxed);
    (guard, Some(Mark { who, since: Instant::now() }))
}

/// The lock of `mark` is about to be let go: its hold is counted. Gives
/// the line if 5 s have passed since the last (said by the caller once the
/// lock is let go).
pub(super) fn let_go(mark: Mark) -> Option<String> {
    let ns = mark.since.elapsed().as_nanos() as u64;
    HELD_NS[mark.who].fetch_add(ns, Relaxed);
    HELD_MOST[mark.who].fetch_max(ns, Relaxed);
    let now = START.get_or_init(Instant::now).elapsed().as_nanos() as u64;
    let said = SAID_NS.load(Relaxed);
    if now.saturating_sub(said) < 5_000_000_000 || SAID_NS.compare_exchange(said, now, Relaxed, Relaxed).is_err() {
        return None;
    }
    let take = |a: &[AtomicU64; KINDS]| -> [u64; KINDS] { std::array::from_fn(|i| a[i].swap(0, Relaxed)) };
    let behind: [[u64; KINDS]; KINDS] = std::array::from_fn(|w| take(&BEHIND_NS[w]));
    words(take(&TAKES), take(&HELD_NS), take(&HELD_MOST), take(&WAITS), take(&WAIT_MOST), behind)
}

fn words(
    takes: [u64; KINDS],
    held: [u64; KINDS],
    held_most: [u64; KINDS],
    waits: [u64; KINDS],
    wait_most: [u64; KINDS],
    behind: [[u64; KINDS]; KINDS],
) -> Option<String> {
    let ms = |ns: u64| ns as f64 / 1e6;
    let holds: Vec<String> = (0..KINDS)
        .filter(|&k| takes[k] != 0)
        .map(|k| format!("{} {} takes, held {:.1} ms (the longest {:.2} ms)", NAMES[k], takes[k], ms(held[k]), ms(held_most[k])))
        .collect();
    if holds.is_empty() {
        return None;
    }
    let waited: Vec<String> = (0..KINDS)
        .filter(|&w| waits[w] != 0)
        .map(|w| {
            let of: Vec<String> =
                (0..KINDS).filter(|&h| behind[w][h] != 0).map(|h| format!("behind {} {:.1} ms", NAMES[h], ms(behind[w][h]))).collect();
            format!(
                "{} waited {:.1} ms in {} waits (the longest {:.2} ms): {}",
                NAMES[w],
                ms(behind[w].iter().sum()),
                waits[w],
                ms(wait_most[w]),
                of.join(", ")
            )
        })
        .collect();
    Some(format!(
        "xmem table lock (5 s): takes and holds by kind: {}; waits (a wait is put down whole to the kind that held the lock when it began; \
         the holder may have changed meanwhile): {}; the instrument reads the clock twice a take and once more at a wait",
        holds.join("; "),
        if waited.is_empty() { "none".to_owned() } else { waited.join("; ") }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The line names only the kinds that took the lock and the waits that
    /// were, each wait behind the kind that held.
    #[test]
    fn the_line_puts_a_wait_down_to_its_holder() {
        assert_eq!(words([0; KINDS], [0; KINDS], [0; KINDS], [0; KINDS], [0; KINDS], [[0; KINDS]; KINDS]), None);
        let (mut takes, mut held, mut most, mut waits, mut wait_most) = ([0; KINDS], [0; KINDS], [0; KINDS], [0; KINDS], [0; KINDS]);
        let mut behind = [[0; KINDS]; KINDS];
        (takes[SCATTER_PORTIONS], held[SCATTER_PORTIONS], most[SCATTER_PORTIONS]) = (40, 900_000_000, 31_000_000);
        (takes[READS], held[READS], most[READS]) = (2000, 50_000_000, 250_000);
        (waits[SCATTER_PORTIONS], wait_most[SCATTER_PORTIONS]) = (12, 4_000_000);
        behind[SCATTER_PORTIONS][READS] = 9_000_000;
        behind[SCATTER_PORTIONS][COPY] = 21_000_000;
        (waits[READS], wait_most[READS]) = (300, 30_000_000);
        behind[READS][SCATTER_PORTIONS] = 700_000_000;
        let line = words(takes, held, most, waits, wait_most, behind).expect("said");
        assert!(
            line.starts_with(
                "xmem table lock (5 s): takes and holds by kind: scatter by portions 40 takes, held 900.0 ms (the longest 31.00 ms); \
                 DirectStorage reads 2000 takes, held 50.0 ms (the longest 0.25 ms); waits"
            ),
            "{line}"
        );
        assert!(
            line.contains(
                "scatter by portions waited 30.0 ms in 12 waits (the longest 4.00 ms): behind copy of mappings 21.0 ms, behind DirectStorage \
                 reads 9.0 ms; DirectStorage reads waited 700.0 ms in 300 waits (the longest 30.00 ms): behind scatter by portions 700.0 ms"
            ),
            "{line}"
        );
    }
}
