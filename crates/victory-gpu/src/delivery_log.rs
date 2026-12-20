//! mac: `VICTORY_METAL_DELIVERY_LOG=1` (off by default, log only): what a
//! texture's bytes cost on their way to Metal, and who waits for the guard
//! lock while DirectStorage delivers them. One line beside "metal streaming
//! split", "metal delivery split (per frame)".
//!
//! - The second phase of a look at textures (`crate::metal::texture`'s
//!   `detile_dirty_inner`), by step, thread time summed over the threads that
//!   run it and the bytes each step went over: hashing the written pages
//!   (where they are or from a kernel copy), copying the bytes to detile into
//!   our own buffer, hashing subresources (with their pages in the same pass,
//!   or the pages after), detiling into staging; and all of it, so that what
//!   the steps leave out shows. With `VICTORY_METAL_DIRTY_WHY=1` the written
//!   pages hashed are split by what marked them: only writes said beforehand
//!   (`crate::watch::writing`: DirectStorage, the kernel's file reads), the
//!   title's own stores, other, unknown.
//! - The guard lock (`crate::watch`), by the thread that takes it: a title
//!   write fault, a take of written pages (a look's first phase, and the
//!   other copies' takes), a write said beforehand (`writing`, as it begins
//!   and as it ends), a texture worker (rayon), other. For each: takes, the
//!   time waited for the lock when it was held, the time it was held, the
//!   longest hold. The write faults' waits again by the thread they stop:
//!   the one that presents (the title's frame thread: `PresentX`), one that
//!   submits command lists and never presented, the others (the title's
//!   workers). A thread is known by what it called last on the queue
//!   ([`role`], set in `crate::queue`): whether the frame's own thread waits
//!   for the lock, or only those around it. Of the others, the threads that
//!   closed a command list in this frame or the one before (the title's
//!   recording threads: [`closed_list`]) are counted apart (series 5,
//!   report_eva_delivery.md, instruments 1 and 3), and so are the takes that
//!   were "other": a view's memory mapped anew (with how many found nothing
//!   of the guards' in its range, looked at for every 8th), a tracker made,
//!   a tracker gone, two addresses linked.
//!
//!   The line's numbers against builds before series 5: the guard lock's
//!   "other" is less by "view remaps", "new trackers", "trackers gone" and
//!   "address links", which were in it; the faults' "other threads" is less
//!   by "threads closing lists". Add them up to compare.
//! - With the switch on, the "metal guards per frame" line too
//!   (`crate::watch::frame_line`: faults on blocks found open and the like).
//!
//! The cost when on: two clock reads per hold of the guard lock and per step
//! of a texture's second phase, a few atomic adds. Nothing acts on it.

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

/// Whether the switch is on (read once, said once).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::switch::on("VICTORY_METAL_DELIVERY_LOG");
        if on {
            tracing::info!(
                "VICTORY_METAL_DELIVERY_LOG=1: the second phase of the texture look by step (thread ms and MB per \
                 frame) and the guard lock by who takes it (takes, waits, holds), \"metal delivery split\" lines"
            );
        }
        on
    })
}

/// A step of a texture's second phase.
#[derive(Clone, Copy)]
pub(crate) enum Step {
    /// Hashing the written pages of a texture uploaded before.
    PageHash,
    /// Copying the bytes to detile into our buffer.
    Copy,
    /// Hashing a subresource (and its pages in the same pass), or its pages after.
    SubHash,
    /// Detiling into staging.
    Detile,
    /// The whole of `detile_dirty_inner`.
    All,
}
const STEPS: usize = 5;
const STEP_NAMES: [&str; STEPS] = ["page hashes", "copies", "subresource hashes", "detiles", "all"];

/// The written pages hashed, by what marked them (`VICTORY_METAL_DIRTY_WHY=1`).
#[derive(Clone, Copy)]
pub(crate) enum Marked {
    /// Only writes said beforehand (`crate::watch::writing`).
    Said,
    /// A title store (a fault) among the marks.
    Title,
    Other,
    Unknown,
}
const MARKS: usize = 4;
const MARK_NAMES: [&str; MARKS] = ["only writes said before", "title stores", "other", "unknown"];

/// Who holds the guard lock.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Who {
    Fault,
    Take,
    Writing,
    Worker,
    /// `watch::title_memory_remapped`: a view's memory mapped anew or unmapped.
    Remap,
    /// `watch::track_as`: a tracker made.
    NewTracker,
    /// A tracker dropped.
    TrackerGone,
    /// `watch::title_memory_aliased`: two addresses of one memory linked.
    Link,
    Other,
}
const WHOS: usize = 9;
const WHO_NAMES: [&str; WHOS] = [
    "write faults",
    "takes",
    "writes said before",
    "texture workers",
    "view remaps",
    "new trackers",
    "trackers gone",
    "address links",
    "other",
];

static STEP_NS: [AtomicU64; STEPS] = [const { AtomicU64::new(0) }; STEPS];
static STEP_BYTES: [AtomicU64; STEPS] = [const { AtomicU64::new(0) }; STEPS];
static MARK_PAGES: [AtomicU64; MARKS] = [const { AtomicU64::new(0) }; MARKS];
static MARK_BYTES: [AtomicU64; MARKS] = [const { AtomicU64::new(0) }; MARKS];
/// Per who: takes, ns waited, ns held, longest hold (ns).
static GUARD: [[AtomicU64; 4]; WHOS] = [const { [const { AtomicU64::new(0) }; 4] }; WHOS];

thread_local! {
    /// What this thread takes the guard lock for now ([`As`]).
    static WHO: Cell<Option<Who>> = const { Cell::new(None) };
}

/// This thread takes the guard lock as `who` while this lives.
pub(crate) struct As(Option<Who>);

pub(crate) fn taking_as(who: Who) -> As {
    As(WHO.with(|w| w.replace(Some(who))))
}

impl Drop for As {
    fn drop(&mut self) {
        WHO.with(|w| w.set(self.0));
    }
}

/// What a title thread did on the queue, for the write faults' waits.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(crate) enum Role {
    Other,
    Submits,
    Presents,
}
const ROLES: usize = 3;
/// The rows of [`FAULT_BY`]: the roles, then the threads of no role that
/// closed a command list lately ([`closing`]).
const FAULT_ROWS: usize = ROLES + 1;
const CLOSING: usize = ROLES;
const ROW_NAMES: [&str; FAULT_ROWS] = ["other threads", "submitting", "presenting", "threads closing lists"];
/// The rows in the line's order: the frame's own thread first, the rest last.
const ROW_ORDER: [usize; FAULT_ROWS] = [Role::Presents as usize, Role::Submits as usize, CLOSING, Role::Other as usize];
/// Per row: write faults that took the lock, ns waited, longest wait (ns).
static FAULT_BY: [[AtomicU64; 3]; FAULT_ROWS] = [const { [const { AtomicU64::new(0) }; 3] }; FAULT_ROWS];
/// The same for the holds of writes said beforehand (`watch::writing`; Lada's
/// ask of 19 December, report_lada_qos.md section 4: whose are their 11.5 ms
/// a frame).
static WRITING_BY: [[AtomicU64; 3]; FAULT_ROWS] = [const { [const { AtomicU64::new(0) }; 3] }; FAULT_ROWS];
/// Remaps of a view's memory looked at ([`remap_looked`]: every
/// [`REMAP_LOOK_EVERY`]th), and those of them that found nothing of the
/// guards' in their range.
static REMAPS_LOOKED: AtomicU64 = AtomicU64::new(0);
static REMAPS_EMPTY: AtomicU64 = AtomicU64::new(0);
static REMAPS: AtomicU64 = AtomicU64::new(0);
/// A remap in this many is looked at.
const REMAP_LOOK_EVERY: u64 = 8;

thread_local! {
    static ROLE: Cell<Role> = const { Cell::new(Role::Other) };
    /// The frame (plus one) this thread last closed a command list in; 0: never.
    static CLOSED_IN: Cell<u64> = const { Cell::new(0) };
}

/// This thread closed a command list (`crate::list::metal`'s Close).
#[inline]
pub(crate) fn closed_list() {
    if on() {
        CLOSED_IN.with(|c| c.set(crate::frame::current() + 1));
    }
}

/// Whether this thread closed a command list in frame `now` or the one
/// before: one of the title's threads that record the frame.
fn closing(now: u64) -> bool {
    let closed = CLOSED_IN.with(Cell::get);
    closed != 0 && now + 1 - closed.min(now + 1) <= 1
}

/// Whether this thread is one that closes command lists now (known only
/// with the switch on: [`closed_list`]).
pub(crate) fn closing_now() -> bool {
    on() && closing(crate::frame::current())
}

/// The row of [`FAULT_BY`] for this thread in frame `now`.
fn fault_row(now: u64) -> usize {
    match ROLE.with(Cell::get) {
        Role::Other if closing(now) => CLOSING,
        role => role as usize,
    }
}

/// Whether this remap of a view's memory is one to look at: every
/// [`REMAP_LOOK_EVERY`]th with the switch on. The look is some lookups made
/// while the guard lock is held exclusively, the very lock this line
/// measures, up to 160 times a frame in a dip (Timur's review of 18
/// December): at every 8th it adds well under a microsecond to 20 holds a
/// frame. Called under that lock, so the count is not contended.
pub(crate) fn remap_looked() -> bool {
    on() && REMAPS.fetch_add(1, Relaxed).is_multiple_of(REMAP_LOOK_EVERY)
}

/// A remap looked at found `empty`: nothing of the guards' in its range
/// (no page guarded, held by a tracker, open, vetted, linked or being
/// written): it took the lock for nothing.
pub(crate) fn remap_found(empty: bool) {
    REMAPS_LOOKED.fetch_add(1, Relaxed);
    if empty {
        REMAPS_EMPTY.fetch_add(1, Relaxed);
    }
}

/// This thread did `role` on the queue (presenting outranks submitting).
#[inline]
pub(crate) fn role(role: Role) {
    if on() {
        ROLE.with(|r| r.set(r.get().max(role)));
    }
}

/// Who this thread is for the guard lock; `in_fault`: in the title's write fault.
pub(crate) fn who(in_fault: bool) -> Who {
    if in_fault {
        return Who::Fault;
    }
    let worker = || rayon::current_thread_index().is_some();
    match WHO.with(Cell::get) {
        // The kinds taken out of "other" stay a texture worker's on its threads, as they were.
        Some(Who::Remap | Who::NewTracker | Who::TrackerGone | Who::Link) if worker() => Who::Worker,
        Some(who) => who,
        None if worker() => Who::Worker,
        None => Who::Other,
    }
}

/// A hold of the guard lock by `who`: waited `waited_ns` for it, held it `held_ns`.
pub(crate) fn guard_held(who: Who, waited_ns: u64, held_ns: u64) {
    let g = &GUARD[who as usize];
    g[0].fetch_add(1, Relaxed);
    g[1].fetch_add(waited_ns, Relaxed);
    g[2].fetch_add(held_ns, Relaxed);
    g[3].fetch_max(held_ns, Relaxed);
    let by = match who {
        Who::Fault => Some(&FAULT_BY),
        Who::Writing => Some(&WRITING_BY),
        _ => None,
    };
    if let Some(by) = by {
        let f = &by[fault_row(crate::frame::current())];
        f[0].fetch_add(1, Relaxed);
        f[1].fetch_add(waited_ns, Relaxed);
        f[2].fetch_max(waited_ns, Relaxed);
    }
}

/// A step timed from `started`, over `bytes`.
#[inline]
pub(crate) fn step(step: Step, started: Option<Instant>, bytes: usize) {
    if let Some(t) = started {
        STEP_NS[step as usize].fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        STEP_BYTES[step as usize].fetch_add(bytes as u64, Relaxed);
    }
}

/// A clock for a step, when the switch is on.
#[inline]
pub(crate) fn clock() -> Option<Instant> {
    on().then(Instant::now)
}

/// A written page of `bytes` hashed, marked as `marked`.
pub(crate) fn page_marked(marked: Marked, bytes: usize) {
    MARK_PAGES[marked as usize].fetch_add(1, Relaxed);
    MARK_BYTES[marked as usize].fetch_add(bytes as u64, Relaxed);
}

/// Logs the line for the `frames` frames since the last call; nothing without the switch.
pub(crate) fn log(frames: f64) {
    if !on() {
        return;
    }
    let f = frames.max(1.0);
    let ms = |ns: u64| ns as f64 / 1e6 / f;
    let mb = |b: u64| b as f64 / 1e6 / f;
    let steps: Vec<String> = (0..STEPS)
        .map(|i| {
            let (ns, b) = (STEP_NS[i].swap(0, Relaxed), STEP_BYTES[i].swap(0, Relaxed));
            format!("{} {:.2} ms {:.2} MB", STEP_NAMES[i], ms(ns), mb(b))
        })
        .collect();
    let marks: Vec<String> = (0..MARKS)
        .map(|i| {
            let (n, b) = (MARK_PAGES[i].swap(0, Relaxed), MARK_BYTES[i].swap(0, Relaxed));
            format!("{} {:.1} ({:.2} MB)", MARK_NAMES[i], n as f64 / f, mb(b))
        })
        .collect();
    let guards: Vec<String> = (0..WHOS)
        .map(|i| {
            let g = &GUARD[i];
            let (n, w, h, m) = (g[0].swap(0, Relaxed), g[1].swap(0, Relaxed), g[2].swap(0, Relaxed), g[3].swap(0, Relaxed));
            format!("{} {:.1} takes, waited {:.2} ms, held {:.2} ms, longest {:.2} ms", WHO_NAMES[i], n as f64 / f, ms(w), ms(h), m as f64 / 1e6)
        })
        .collect();
    let by_row = |by: &[[AtomicU64; 3]; FAULT_ROWS], what: &str| -> Vec<String> {
        ROW_ORDER
            .into_iter()
            .map(|i| {
                let g = &by[i];
                let (n, w, m) = (g[0].swap(0, Relaxed), g[1].swap(0, Relaxed), g[2].swap(0, Relaxed));
                format!("{} {:.1} {what}, waited {:.2} ms, longest wait {:.2} ms", ROW_NAMES[i], n as f64 / f, ms(w), m as f64 / 1e6)
            })
            .collect()
    };
    let faults = by_row(&FAULT_BY, "faults");
    let writings = by_row(&WRITING_BY, "takes");
    tracing::info!(
        "metal delivery split (per frame): second phase, thread time: {}; written pages hashed by what marked them \
         (VICTORY_METAL_DIRTY_WHY=1): {}; guard lock: {}; of the view remaps looked at (every 8th) {} found nothing of the guards' in their range {}; \
         write faults' waits by thread: {}; writes said before, waits by thread: {}",
        steps.join(", "),
        marks.join(", "),
        guards.join("; "),
        REMAPS_LOOKED.swap(0, Relaxed),
        REMAPS_EMPTY.swap(0, Relaxed),
        faults.join("; "),
        writings.join("; ")
    );
    // mac (`VICTORY_STREAMED_FINAL=log|check`; L7-0): the final chunks' counts.
    #[cfg(windows)]
    if let Some(line) = crate::streamed::frame_line(frames) {
        tracing::info!("metal delivery split: streamed final: {line}");
    }
}

/// The whole of a texture's second phase, timed while this lives.
pub(crate) struct Timed(Option<Instant>);

pub(crate) fn timed_all() -> Timed {
    Timed(clock())
}

impl Drop for Timed {
    fn drop(&mut self) {
        step(Step::All, self.0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_takes_the_guard_lock_as_it_says_and_as_before_after() {
        assert!(who(false) == Who::Other && who(true) == Who::Fault);
        {
            let _a = taking_as(Who::Writing);
            assert!(who(false) == Who::Writing);
            {
                let _b = taking_as(Who::Take);
                assert!(who(false) == Who::Take && who(true) == Who::Fault);
            }
            assert!(who(false) == Who::Writing);
        }
        assert!(who(false) == Who::Other);
        // A kind taken out of "other" (this is no texture worker's thread).
        let _c = taking_as(Who::Remap);
        assert!(who(false) == Who::Remap && who(true) == Who::Fault);
    }

    #[test]
    fn a_fault_waits_by_the_thread_role_and_presenting_outranks_submitting() {
        let n = |r: Role| FAULT_BY[r as usize][0].load(Relaxed);
        let before = [n(Role::Other), n(Role::Submits), n(Role::Presents)];
        ROLE.with(|r| r.set(Role::Other));
        guard_held(Who::Fault, 5, 1);
        ROLE.with(|r| r.set(Role::Submits));
        guard_held(Who::Fault, 7, 1);
        guard_held(Who::Take, 7, 1);
        ROLE.with(|r| r.set(r.get().max(Role::Presents)));
        ROLE.with(|r| r.set(r.get().max(Role::Submits)));
        assert!(ROLE.with(Cell::get) == Role::Presents, "a presenting thread stays one");
        guard_held(Who::Fault, 9, 1);
        assert_eq!([n(Role::Other), n(Role::Submits), n(Role::Presents)], [before[0] + 1, before[1] + 1, before[2] + 1]);
        assert!(FAULT_BY[Role::Presents as usize][2].load(Relaxed) >= 9);
        ROLE.with(|r| r.set(Role::Other));
    }

    /// A thread of no role that closed a list in this frame or the one
    /// before has a row of its own; a submitting or presenting one keeps its.
    #[test]
    fn a_thread_that_closed_a_list_lately_has_its_own_row() {
        std::thread::spawn(|| {
            assert_eq!(fault_row(100), Role::Other as usize, "it never closed one");
            // Closed in frame 100 (kept as the frame plus one).
            CLOSED_IN.with(|c| c.set(101));
            assert_eq!([fault_row(100), fault_row(101), fault_row(102)], [CLOSING, CLOSING, Role::Other as usize]);
            assert_eq!(fault_row(99), CLOSING, "a frame number read a moment before the Close");
            ROLE.with(|r| r.set(Role::Submits));
            assert_eq!(fault_row(100), Role::Submits as usize);
        })
        .join()
        .unwrap();
        assert_eq!(ROW_ORDER.map(|i| ROW_NAMES[i]), ["presenting", "submitting", "threads closing lists", "other threads"]);
    }

    #[test]
    fn a_step_counts_only_with_a_clock() {
        let before = STEP_BYTES[Step::Copy as usize].load(Relaxed);
        step(Step::Copy, None, 1000);
        assert_eq!(STEP_BYTES[Step::Copy as usize].load(Relaxed), before);
        step(Step::Copy, Some(Instant::now()), 1000);
        assert_eq!(STEP_BYTES[Step::Copy as usize].load(Relaxed), before + 1000);
    }
}
