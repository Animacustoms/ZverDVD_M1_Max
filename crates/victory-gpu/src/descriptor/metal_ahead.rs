//! mac: `VICTORY_HEAP_SYNC_AHEAD=1` (off by default, not measured in the
//! game yet): a thread of its own makes told slots of the title's view heap
//! between the submissions, and the heap sync before a submission finds the
//! rest.
//!
//! Why (run pg3s of 24 December): the heap sync before a submission makes
//! some 16,000 changed slots a frame, and 0.42 ms a frame of it fall into
//! time in which the GPU has nothing to run. The title's own stores tell of
//! the slots (`super::reports`), so what is told can be made before the call.
//!
//! Every [`PAUSE`] the thread takes parts of about [`PART_SLOTS`] told slots
//! and makes them as the sync does (`MetalHeap::sync_ranges`), until a part
//! is not full. It guards no page and wakes nobody, and nobody wakes it: a
//! millisecond of a recording thread costs the frame up to one, so nothing is
//! asked of those (the old `super::ahead`, of the D3D12 path, guarded the
//! heap's pages anew each round).
//!
//! What keeps a submission from going ahead of a slot its lists read: a part
//! holds [`PART`] from taking the marks until its slots are written, and a
//! heap sync takes it before it takes marks itself ([`call`]) and holds it to
//! its end. So a mark the sync does not find is of a slot that is written.
//! The order of the locks is `SHADER_HEAPS`, [`PART`], `BUILDING`, as in the
//! sync; the thread never waits for [`PART`] and sleeps with none of them.
//!
//! What stays the call's alone: the slots put off, and the forgotten ones.
//! (Nothing else looks at the heap: with the reports deciding its pages have
//! no write watch on Metal, so a mark taken and not made good would leave its
//! slot wrong until the title writes it again.) A slot made here before
//! its memory was there is listed as forgotten when the memory comes, and the
//! next call makes it again, as for a slot a recording thread made.
//!
//! With `VICTORY_METAL_AB=sync_ahead` the thread works in every other 64
//! frames (half B); in the others all marks are left to the call. A line
//! every 5 s says what it did, and what the calls waited for it.

use std::cell::Cell;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, OnceLock, TryLockError};
use std::time::{Duration, Instant};

use super::{SHADER_HEAPS, increment, reports, slots};

/// The told slots of a part, about (a chunk of marks is taken whole).
const PART_SLOTS: usize = 512;
/// How long the thread sleeps once it has caught up.
const PAUSE: Duration = Duration::from_millis(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    Off,
    On,
    /// In half B of `VICTORY_METAL_AB=sync_ahead`.
    Halves,
}

fn how(on: bool, ab: Option<&str>) -> How {
    match (on, ab.map(str::trim)) {
        (false, _) => How::Off,
        (true, Some("sync_ahead")) => How::Halves,
        (true, _) => How::On,
    }
}

impl How {
    /// Whether the thread works in frame `frame`.
    fn works(self, frame: u64) -> bool {
        self == How::On || self == How::Halves && crate::frame::half_b(frame)
    }
}

/// The switch, read once and said once.
fn setting() -> How {
    static HOW: OnceLock<How> = OnceLock::new();
    #[cfg(test)]
    if tests::ON.load(Relaxed) {
        return How::On;
    }
    *HOW.get_or_init(|| {
        let ab = std::env::var("VICTORY_METAL_AB").ok();
        let how = how(crate::switch::on("VICTORY_HEAP_SYNC_AHEAD"), ab.as_deref());
        match how {
            How::Off if ab.is_some_and(|ab| ab.trim() == "sync_ahead") => {
                tracing::warn!("VICTORY_METAL_AB=sync_ahead does nothing: its switch (VICTORY_HEAP_SYNC_AHEAD=1) is off");
            }
            How::Off => {}
            _ => tracing::info!(halves = how == How::Halves, "VICTORY_HEAP_SYNC_AHEAD=1: told heap slots are made between the submissions, about {PART_SLOTS} at a time"),
        }
        how
    })
}

/// Held from taking marks until their slots are written, by a part and by a
/// heap sync (see the module's note).
static PART: Mutex<()> = Mutex::new(());
/// Heap syncs waiting for [`PART`]: the thread takes no part meanwhile (the
/// lock is not fair).
static WANTED: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// This is the thread that works ahead.
    static AHEAD: Cell<bool> = const { Cell::new(false) };
}

/// A heap sync before a submission begins (`SHADER_HEAPS` held): what it is
/// to hold to its end. `None` without the switch.
pub(super) fn call() -> Option<MutexGuard<'static, ()>> {
    if setting() == How::Off {
        return None;
    }
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        if !cfg!(test) && std::thread::Builder::new().name("victory heap sync ahead".into()).spawn(run).is_err() {
            tracing::warn!("VICTORY_HEAP_SYNC_AHEAD=1 does nothing: its thread did not start");
        }
    });
    say();
    count(C::Calls, 1);
    Some(match PART.try_lock() {
        Ok(held) => held,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            let from = Instant::now();
            WANTED.fetch_add(1, Relaxed);
            let held = PART.lock().unwrap_or_else(|e| e.into_inner());
            WANTED.fetch_sub(1, Relaxed);
            let waited = from.elapsed().as_nanos() as u64;
            count(C::Waits, 1);
            count(C::WaitNs, waited);
            COUNTS[half()][C::LongestNs as usize].fetch_max(waited, Relaxed);
            held
        }
    })
}

fn run() {
    AHEAD.set(true);
    loop {
        while setting().works(crate::frame::current()) && part() >= PART_SLOTS {}
        std::thread::sleep(PAUSE);
    }
}

/// Makes one part of the told slots, if no heap sync runs or waits: the slots
/// taken.
fn part() -> usize {
    // (Its slots are counted as the heap syncs', not as the title's threads'.)
    let _syncing = slots::Syncing::enter();
    let heaps = SHADER_HEAPS.read().unwrap_or_else(|e| e.into_inner());
    for &(start, _, at) in heaps.iter() {
        // SAFETY: registered heaps are live (removed when dropped).
        let heap = unsafe { &*(at as *const super::Heap) };
        let (Some(twin), Some(step)) = (heap.metal_made(), increment(heap.desc.kind)) else { continue };
        if reports::told(start, heap.desc.count) != reports::Told::Use {
            continue;
        }
        if WANTED.load(Relaxed) != 0 {
            return 0;
        }
        let Ok(_part) = PART.try_lock() else { return 0 };
        let told = reports::take_most(start, PART_SLOTS);
        let taken = told.iter().map(|&(_, n)| n as usize).sum();
        #[cfg(test)]
        tests::taken(taken);
        let (ranges, _) = super::mapped_ranges(told, start, u64::from(step), heap.desc.count);
        twin.sync_ranges(&ranges, start, u64::from(step));
        count(C::Parts, u64::from(taken != 0));
        return taken;
    }
    0
}

/// What the line counts, by half.
#[derive(Clone, Copy)]
enum C {
    /// Heap syncs before a submission.
    Calls,
    /// Parts of the thread's that had slots to take.
    Parts,
    /// Changed slots made by the thread, and by the calls.
    Ahead,
    InCall,
    /// Calls that waited for a part to end, their time, and the longest.
    Waits,
    WaitNs,
    LongestNs,
}
const COUNTERS: usize = 7;
static COUNTS: [[AtomicU64; COUNTERS]; 2] = [const { [const { AtomicU64::new(0) }; COUNTERS] }; 2];

/// The half now: 1 with the thread at work, 0 without.
fn half() -> usize {
    usize::from(setting().works(crate::frame::current()))
}

fn count(what: C, n: u64) {
    COUNTS[half()][what as usize].fetch_add(n, Relaxed);
}

/// A heap sync, or a part of one, found `n` slots changed and makes them.
pub(super) fn changed(n: usize) {
    if setting() != How::Off {
        count(if AHEAD.get() { C::Ahead } else { C::InCall }, n as u64);
    }
}

/// The line, every 5 s.
fn say() {
    static SAID: Mutex<Option<(Instant, u64)>> = Mutex::new(None);
    let (now, frame) = (Instant::now(), crate::frame::current());
    let Ok(mut said) = SAID.try_lock() else { return };
    let (since, from) = *said.get_or_insert((now, frame));
    if now.duration_since(since) < Duration::from_secs(5) {
        return;
    }
    *said = Some((now, frame));
    let halves = setting() == How::Halves;
    let frames = if halves { crate::list::metal::frames_by_half(from, frame) } else { [0, frame.saturating_sub(from)] };
    let counts = COUNTS.each_ref().map(|half| half.each_ref().map(|n| n.swap(0, Relaxed)));
    let parts: Vec<String> = (usize::from(!halves)..2)
        .map(|half| format!("{}{}", ["A (without) ", "B (with) "][half].repeat(usize::from(halves)), text(&counts[half], frames[half])))
        .collect();
    tracing::info!("metal sync ahead (5 s; a frame): {}", parts.join("; "));
}

fn text(counts: &[u64; COUNTERS], frames: u64) -> String {
    let a_frame = |what: C| counts[what as usize] as f64 / frames.max(1) as f64;
    format!(
        "{frames} frames, calls {:.1}, changed slots made before a call {:.0}, in the calls {:.0}, parts {:.1}; calls that waited for a part {:.2}, {:.3} ms, \
         the longest {:.2} ms",
        a_frame(C::Calls),
        a_frame(C::Ahead),
        a_frame(C::InCall),
        a_frame(C::Parts),
        a_frame(C::Waits),
        a_frame(C::WaitNs) / 1e6,
        counts[C::LongestNs as usize] as f64 / 1e6,
    )
}

#[cfg(test)]
pub(super) mod tests;
