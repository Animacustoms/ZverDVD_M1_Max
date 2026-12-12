//! mac: what a move of slot mirroring off the recording path would meet
//! (`VICTORY_MIRROR_COVER=1`, off by default; the counts asked before P1
//! and P1a in the 12 December review of the Close path). It changes no
//! behaviour: it counts.
//!
//! Two counts:
//!
//! - **Cover (P1).** A recording thread mirrors the heap slots a draw reads
//!   that differ from their mirrored key (`MetalHeap::sync_indices`, called
//!   only from recording). Each such slot is noted here; the next heap sync
//!   before a submission (`descriptor::sync`) says which slots it visits
//!   (`MetalHeap::sync_ranges`: the told slots, the written pages, the
//!   forgotten slots; a whole scan). A noted slot outside them is one the
//!   submission's sync would not have mirrored had the recording thread not
//!   done it: P1 would have to pass it on itself. Slots noted after that
//!   sync began wait for the next one.
//! - **Waits (P1a).** Every shared take of `BUILDING` in `sync_changed`
//!   tries first (`try_read`); when that fails, the take that follows (as
//!   now, blocking) is timed, by the taking thread's kind: a recording
//!   thread, a rayon worker of the heap sync, or another (the submitting
//!   thread). On a recording thread the failed try is a batch P1a would put
//!   off to the submission's sync, with its slots.
//!
//! A line every 5 s (from the submitting thread) gives both, per frame:
//! slots mirrored on recording threads (what P1 moves), put off (what P1a
//! moves) and the waits, as mean, median and the worst frame.

#![cfg_attr(not(windows), allow(dead_code))]

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, RwLock, RwLockReadGuard, TryLockError};
use std::time::{Duration, Instant};

/// Whether `VICTORY_MIRROR_COVER=1` (read once; said once).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::switch::on("VICTORY_MIRROR_COVER");
        if on {
            tracing::info!(
                "VICTORY_MIRROR_COVER=1: slots mirrored while recording, whether the next heap sync covers them, \
                 and the waits for BUILDING by thread, a line every 5 s (counts only)"
            );
        }
        on
    })
}

thread_local! {
    /// Set while a recording thread mirrors (`MetalHeap::sync_indices`).
    static RECORDING: Cell<bool> = const { Cell::new(false) };
}

/// Marks the thread as recording until dropped.
pub(crate) struct Recording(bool);

impl Recording {
    pub(crate) fn enter() -> Self {
        Recording(on() && !RECORDING.with(|r| r.replace(true)))
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        if self.0 {
            RECORDING.with(|r| r.set(false));
        }
    }
}

/// The kind of thread that takes `BUILDING`.
#[derive(Clone, Copy)]
enum Kind {
    Recording = 0,
    Rayon = 1,
    Other = 2,
}

fn kind() -> Kind {
    if RECORDING.with(|r| r.get()) {
        Kind::Recording
    } else if rayon::current_thread_index().is_some() {
        Kind::Rayon
    } else {
        Kind::Other
    }
}

// This frame's counts (folded into the window when the frame changes).
static FRAME_AT: AtomicU64 = AtomicU64::new(u64::MAX);
static F_FOUND: AtomicU64 = AtomicU64::new(0);
static F_PUT_OFF_SLOTS: AtomicU64 = AtomicU64::new(0);
static F_PUT_OFF_BATCHES: AtomicU64 = AtomicU64::new(0);
static F_WAIT_NS: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
// The window's counts that need no frame.
static W_TAKES: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
static W_FAILS: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
static W_LONGEST_NS: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// A shared take of `lock` (`BUILDING`) for `slots` slots: tried first, and
/// when that fails, the blocking take timed by thread kind. Without the
/// switch, the plain blocking take.
pub(crate) fn read<'a>(lock: &'a RwLock<()>, slots: usize) -> RwLockReadGuard<'a, ()> {
    if !on() {
        return lock.read().unwrap_or_else(|e| e.into_inner());
    }
    let k = kind() as usize;
    W_TAKES[k].fetch_add(1, Relaxed);
    match lock.try_read() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            let waiting = Instant::now();
            let guard = lock.read().unwrap_or_else(|e| e.into_inner());
            let ns = waiting.elapsed().as_nanos() as u64;
            W_FAILS[k].fetch_add(1, Relaxed);
            W_LONGEST_NS[k].fetch_max(ns, Relaxed);
            F_WAIT_NS[k].fetch_add(ns, Relaxed);
            if k == Kind::Recording as usize {
                F_PUT_OFF_BATCHES.fetch_add(1, Relaxed);
                F_PUT_OFF_SLOTS.fetch_add(slots as u64, Relaxed);
            }
            guard
        }
    }
}

/// A recording thread's own try of `BUILDING` for `slots` slots under
/// `VICTORY_MIRROR_PUT_OFF=1` (`crate::put_off`): a take when it got the
/// lock, else a failed try whose slots were `put_off` (no wait follows) or
/// taken the blocking way after all (that take is then timed by [`read`]).
pub(crate) fn tried(got: bool, slots: usize, put_off: bool) {
    if !on() {
        return;
    }
    let k = Kind::Recording as usize;
    W_TAKES[k].fetch_add(1, Relaxed);
    if got {
        return;
    }
    W_FAILS[k].fetch_add(1, Relaxed);
    if put_off {
        F_PUT_OFF_BATCHES.fetch_add(1, Relaxed);
        F_PUT_OFF_SLOTS.fetch_add(slots as u64, Relaxed);
    }
}

/// Noted slots by heap (its address): (slot, order noted).
static NOTED: Mutex<Option<HashMap<usize, Vec<(u32, u64)>>>> = Mutex::new(None);
static ORDER: AtomicU64 = AtomicU64::new(0);
/// What the running heap sync visits, by heap: slot ranges.
static VISITED: Mutex<Option<HashMap<usize, Vec<(u32, u32)>>>> = Mutex::new(None);

/// A recording thread mirrors `slots` of heap `heap`.
pub(crate) fn found(heap: usize, slots: &[(u32, u64)]) {
    if !on() || slots.is_empty() {
        return;
    }
    F_FOUND.fetch_add(slots.len() as u64, Relaxed);
    let order = ORDER.fetch_add(1, Relaxed) + 1;
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let list = noted.get_or_insert_with(HashMap::new).entry(heap).or_default();
    // A heap no sync looks at would grow without end: past a bound its noted slots are dropped (and counted).
    if list.len() > 1 << 22 {
        W_DROPPED.fetch_add(list.len() as u64, Relaxed);
        list.clear();
    }
    list.extend(slots.iter().map(|&(i, _)| (i, order)));
}

/// The heap sync visits `ranges` (`[first, end)` slots) of heap `heap`.
pub(crate) fn visited(heap: usize, ranges: &[(u32, u32)]) {
    if !on() || ranges.is_empty() {
        return;
    }
    let mut v = VISITED.lock().unwrap_or_else(|e| e.into_inner());
    v.get_or_insert_with(HashMap::new).entry(heap).or_default().extend_from_slice(ranges);
}

/// Where a heap sync begins: slots noted up to here are its to cover.
pub(crate) fn sync_begins() -> u64 {
    if on() { ORDER.load(Relaxed) } else { 0 }
}

static W_NOTED: AtomicU64 = AtomicU64::new(0);
static W_COVERED: AtomicU64 = AtomicU64::new(0);
static W_UNCOVERED: AtomicU64 = AtomicU64::new(0);
static W_UNCOVERED_NOTHING: AtomicU64 = AtomicU64::new(0);
static W_DROPPED: AtomicU64 = AtomicU64::new(0);

/// The heap sync of heap `heap` (begun at `begun`) is done: its noted slots
/// against what it visited.
pub(crate) fn sync_done(heap: usize, begun: u64) {
    if !on() {
        return;
    }
    let ranges = VISITED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|v| v.remove(&heap))
        .unwrap_or_default();
    let mine: Vec<(u32, u64)> = {
        let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
        let Some(list) = noted.as_mut().and_then(|n| n.get_mut(&heap)) else { return };
        let (mine, later): (Vec<_>, Vec<_>) = list.drain(..).partition(|&(_, order)| order <= begun);
        *list = later;
        mine
    };
    if mine.is_empty() {
        return;
    }
    let ranges = merged(ranges);
    let covered = mine.iter().filter(|&&(i, _)| inside(&ranges, i)).count() as u64;
    let n = mine.len() as u64;
    W_NOTED.fetch_add(n, Relaxed);
    W_COVERED.fetch_add(covered, Relaxed);
    W_UNCOVERED.fetch_add(n - covered, Relaxed);
    if ranges.is_empty() {
        W_UNCOVERED_NOTHING.fetch_add(n, Relaxed);
    }
}

/// `ranges` as sorted ranges that neither overlap nor touch.
fn merged(mut ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    ranges.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    for (first, end) in ranges {
        match out.last_mut() {
            Some(last) if first <= last.1 => last.1 = last.1.max(end),
            _ => out.push((first, end)),
        }
    }
    out
}

/// Whether slot `i` lies in one of the `merged` ranges.
fn inside(merged: &[(u32, u32)], i: u32) -> bool {
    let at = merged.partition_point(|&(first, _)| first <= i);
    at > 0 && i < merged[at - 1].1
}

/// Per frame: (found, put-off slots, put-off batches, waits by kind in ns).
type Frame = (u64, u64, u64, [u64; 3]);
static FRAMES: Mutex<Vec<Frame>> = Mutex::new(Vec::new());

/// Folds the last frame's counts when the frame has changed; the line every
/// 5 s. From the submitting thread (`metal::queue::execute`).
pub(crate) fn report() {
    if !on() {
        return;
    }
    let frame = crate::frame::current();
    let was = FRAME_AT.swap(frame, Relaxed);
    if was != frame && was != u64::MAX {
        let f = (
            F_FOUND.swap(0, Relaxed),
            F_PUT_OFF_SLOTS.swap(0, Relaxed),
            F_PUT_OFF_BATCHES.swap(0, Relaxed),
            [F_WAIT_NS[0].swap(0, Relaxed), F_WAIT_NS[1].swap(0, Relaxed), F_WAIT_NS[2].swap(0, Relaxed)],
        );
        FRAMES.lock().unwrap_or_else(|e| e.into_inner()).push(f);
    }
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let since = *last.get_or_insert_with(Instant::now);
        if since.elapsed() < Duration::from_secs(5) {
            return;
        }
        *last = Some(Instant::now());
    }
    let frames = std::mem::take(&mut *FRAMES.lock().unwrap_or_else(|e| e.into_inner()));
    tracing::info!("{}", line(&frames, window()));
}

/// The window's counts (taken).
struct Window {
    takes: [u64; 3],
    fails: [u64; 3],
    longest_ns: [u64; 3],
    noted: u64,
    covered: u64,
    uncovered: u64,
    uncovered_nothing: u64,
    left: u64,
    dropped: u64,
}

fn window() -> Window {
    let three = |a: &[AtomicU64; 3]| [a[0].swap(0, Relaxed), a[1].swap(0, Relaxed), a[2].swap(0, Relaxed)];
    let left = NOTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or(0, |n| n.values().map(|v| v.len() as u64).sum());
    Window {
        takes: three(&W_TAKES),
        fails: three(&W_FAILS),
        longest_ns: three(&W_LONGEST_NS),
        noted: W_NOTED.swap(0, Relaxed),
        covered: W_COVERED.swap(0, Relaxed),
        uncovered: W_UNCOVERED.swap(0, Relaxed),
        uncovered_nothing: W_UNCOVERED_NOTHING.swap(0, Relaxed),
        left,
        dropped: W_DROPPED.swap(0, Relaxed),
    }
}

/// "mean / median / worst" of `values` per frame.
fn spread(mut values: Vec<f64>) -> String {
    if values.is_empty() {
        return "-".into();
    }
    values.sort_by(f64::total_cmp);
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    format!("{mean:.1}/{:.1}/{:.1}", values[values.len() / 2], values[values.len() - 1])
}

fn line(frames: &[Frame], w: Window) -> String {
    let col = |f: fn(&Frame) -> f64| spread(frames.iter().map(f).collect());
    fn ms(ns: u64) -> f64 {
        ns as f64 / 1e6
    }
    format!(
        "mirror cover (5 s, {} frames; per frame mean/median/worst): mirrored while recording {} slots (P1 moves); \
         put off {} slots in {} batches (P1a moves); waits for BUILDING ms: recording {}, rayon {}, other {}; \
         takes/failed tries: recording {}/{}, rayon {}/{}, other {}/{}; longest wait ms: {:.2}, {:.2}, {:.2} | \
         cover: noted {}, covered by the next heap sync {}, not covered {} (of them, heap visited nothing {}), \
         waiting for a sync {}, dropped {}",
        frames.len(),
        col(|f| f.0 as f64),
        col(|f| f.1 as f64),
        col(|f| f.2 as f64),
        col(|f| ms(f.3[0])),
        col(|f| ms(f.3[1])),
        col(|f| ms(f.3[2])),
        w.takes[0],
        w.fails[0],
        w.takes[1],
        w.fails[1],
        w.takes[2],
        w.fails[2],
        ms(w.longest_ns[0]),
        ms(w.longest_ns[1]),
        ms(w.longest_ns[2]),
        w.noted,
        w.covered,
        w.uncovered,
        w.uncovered_nothing,
        w.left,
        w.dropped,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_is_inside_a_range_that_holds_it() {
        let ranges = merged(vec![(40, 41), (11, 30), (0, 4), (10, 12)]);
        assert_eq!(ranges, [(0, 4), (10, 30), (40, 41)]);
        for i in [0, 3, 10, 11, 29, 40] {
            assert!(inside(&ranges, i), "{i}");
        }
        for i in [4, 9, 30, 39, 41, 1000] {
            assert!(!inside(&ranges, i), "{i}");
        }
        assert!(!inside(&[], 0));
    }

    #[test]
    fn spread_gives_mean_median_and_worst() {
        assert_eq!(spread(vec![]), "-");
        assert_eq!(spread(vec![3.0, 1.0, 2.0]), "2.0/2.0/3.0");
    }
}
