//! mac: `VICTORY_TYPED_VIEW_SWEEP=count|hold|<frames>` (off by default): the
//! texture buffers of typed views ([`super::TYPED`]) that no slot names any
//! more. Each place the title views gets one, and it lives as long as the
//! wrap it lies in: the large wraps live as long as the game, so there are
//! ever more of them, some 1.3 KB each in macOS's malloc (Lada's finding and
//! plan, 25 December).
//!
//! - `count`: once a minute, how many there are, how many no slot names, and
//!   how many of those would go. Nothing is given back or forgotten.
//! - `<frames>`: every that many frames those that no slot names go.
//! - `hold`: every [`HOLD_EVERY`] frames as that, but what would be given
//!   back is kept aside, and every slot written is looked over against it: a
//!   slot that takes one of these would have read released memory. Each sweep
//!   also looks for slots that name what earlier ones kept aside. For telling
//!   that there is none, not for memory.
//!
//! A view's number is in three places: the table, the slots (with what the
//! GPU is yet to write to them), and the records each thread keeps of what
//! it made ([`super::made`], `VICTORY_HEAP_SYNC_CACHE=thread2`). Hence:
//!
//! 1. The sweep's number goes up by one ([`EPOCH`]). A view looked up from
//!    then on is stamped with it.
//! 2. Every thread is told to let its kept records go
//!    ([`super::made::forget_all`]). A thread that sees this step sees the
//!    first, and stamps what it looks up with the new number.
//! 3. The numbers of all views there are now are collected.
//! 4. Every slot of every live heap is looked at under its stripe's lock,
//!    first what the GPU is yet to write there, then the slot: what is named
//!    is struck off.
//! 5. What is left and has no stamp of this sweep leaves the table, under
//!    its shard's lock.
//!
//! A thread holds the stripe's lock from before it looks a view up, or takes
//! a kept record, until the slot is written. So of one that did it before
//! step 2 the slot is written by the time step 4 comes to it; one that does
//! it after finds no kept record and stamps the view. And a record made from
//! a lookup before step 2 but kept after it is not kept: the count of step 2
//! is read before the lookup and compared at the keeping
//! ([`super::made::put_since`]).
//!
//! Work the GPU still has reads a slot as it was: what leaves the table is
//! buried ([`crate::metal::memory::bury_view`]), and released when the frames
//! up to four after that are done. At most [`BURIED_A_FRAME`] are buried a
//! frame, since they are released on the frame's own thread; the rest waits
//! in [`LEFT`]. If the wrap goes meanwhile, its views go with it from there.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use super::{Handle, LIVE, MetalHeap, SLOT_LOCKS, TYPED, TypedKey};

/// `hold` sweeps every this many frames.
const HOLD_EVERY: u64 = 240;
/// `count` counts once in this time.
const COUNT_EVERY: Duration = Duration::from_secs(60);
/// The most views buried in one frame.
const BURIED_A_FRAME: usize = 64;
/// The most views that leave the table under one hold of a shard's lock: a
/// recording thread that looks a view up waits for it.
const A_HOLD: usize = 64;
/// What one view takes in macOS's malloc, for the lines (measured 25 December: 1.29 to 1.38 KB).
const VIEW_BYTES: f64 = 1340.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Off,
    Count,
    Hold,
    /// Every so many frames.
    Sweep(u64),
}

/// The switch's value; none where it says nothing known.
fn mode_of(value: Option<&str>) -> Option<Mode> {
    match value.map(str::trim) {
        None | Some("" | "0") => Some(Mode::Off),
        Some("count") => Some(Mode::Count),
        Some("hold") => Some(Mode::Hold),
        Some(n) => n.parse().ok().map(Mode::Sweep),
    }
}

/// The mode for a process that keeps slots' records: by thread and by the
/// ring of wraps released (`thread2`), or not at all. The other ways of
/// keeping them do not all look at the count of step 2.
fn allowed(mode: Mode, keeps: bool, by_thread2: bool) -> bool {
    matches!(mode, Mode::Off | Mode::Count) || !keeps || by_thread2
}

/// `VICTORY_TYPED_VIEW_SWEEP`, read once.
pub(super) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let value = std::env::var("VICTORY_TYPED_VIEW_SWEEP").ok();
        let Some(mode) = mode_of(value.as_deref()) else {
            tracing::warn!(?value, "VICTORY_TYPED_VIEW_SWEEP is count, hold or a number of frames: nothing is swept");
            return Mode::Off;
        };
        if !allowed(mode, super::made::on(), super::made::by_thread2()) {
            tracing::warn!("VICTORY_TYPED_VIEW_SWEEP={mode:?} does nothing without VICTORY_HEAP_SYNC_CACHE=thread2 (or none): kept records would outlive the views they name");
            return Mode::Off;
        }
        match mode {
            Mode::Off => {}
            Mode::Count => tracing::info!("VICTORY_TYPED_VIEW_SWEEP=count: once a minute the typed views that no slot names are counted; none goes"),
            Mode::Hold => tracing::info!("VICTORY_TYPED_VIEW_SWEEP=hold: every {HOLD_EVERY} frames the typed views that no slot names are kept aside, and every slot written is looked over for them"),
            Mode::Sweep(n) => tracing::info!("VICTORY_TYPED_VIEW_SWEEP={n}: every {n} frames the typed views that no slot names go"),
        }
        mode
    })
}

/// Whether views leave the table (`count` lets none go): then a record is
/// kept only if none were let go since its lookup. In tests always.
#[inline]
pub(super) fn gives_back() -> bool {
    cfg!(test) || matches!(mode(), Mode::Hold | Mode::Sweep(_))
}

/// The sweeps begun, and one: a view looked up is stamped with it.
static EPOCH: AtomicU64 = AtomicU64::new(1);

/// A typed view's texture buffer.
pub(super) struct TypedBuffer {
    pub(super) view: Handle,
    pub(super) id: u64,
    /// [`EPOCH`] when last looked up.
    stamp: AtomicU64,
}

impl TypedBuffer {
    /// One just made, put into the table under its shard's lock.
    pub(super) fn new(view: Handle, id: u64) -> Self {
        Self { view, id, stamp: AtomicU64::new(EPOCH.load(Ordering::Acquire)) }
    }

    /// Looked up, under its shard's lock (shared or alone): its number.
    /// The stamp only grows: of two threads that look it up at once the one
    /// that read the number before a sweep began must not write it over the
    /// other's, whose slot the sweep may have passed already. Nothing is
    /// written between sweeps.
    #[inline]
    pub(super) fn found(&self) -> u64 {
        let now = EPOCH.load(Ordering::Acquire);
        if self.stamp.load(Ordering::Relaxed) < now {
            self.stamp.fetch_max(now, Ordering::AcqRel);
        }
        self.id
    }
}

/// What left the table and is not buried yet, by wrap.
struct Left {
    by_wrap: Option<HashMap<u64, Vec<(Handle, u64)>, crate::fast_keys::Keys>>,
    /// `hold`: their numbers.
    ids: Option<HashSet<u64, crate::fast_keys::Keys>>,
}

static LEFT: Mutex<Left> = Mutex::new(Left { by_wrap: None, ids: None });
/// How many are in [`LEFT`] (looked at without its lock).
static LEFT_N: AtomicUsize = AtomicUsize::new(0);
/// Slots written with a view that was kept aside (`hold`), and views gone, since the start.
static MET: AtomicU64 = AtomicU64::new(0);
static GONE: AtomicU64 = AtomicU64::new(0);

/// The wrap `wrap_id` goes, and its views in the table with it: also those
/// that left the table and are not buried yet. Called with no shard's lock,
/// after the wrap's views were taken from the table: a sweep puts a view here
/// before it lets go of the shard.
pub(super) fn wrap_gone(wrap_id: u64, views: &mut Vec<Handle>) {
    if LEFT_N.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut left = LEFT.lock().unwrap_or_else(|e| e.into_inner());
    let Some(gone) = left.by_wrap.as_mut().and_then(|m| m.remove(&wrap_id)) else { return };
    LEFT_N.fetch_sub(gone.len(), Ordering::AcqRel);
    if let Some(ids) = &mut left.ids {
        for (_, id) in &gone {
            ids.remove(id);
        }
    }
    views.extend(gone.into_iter().map(|(view, _)| view));
}

/// Whether wrap `wrap_id` has views in [`LEFT`].
pub(super) fn has_views(wrap_id: u64) -> bool {
    LEFT_N.load(Ordering::Acquire) != 0
        && LEFT.lock().unwrap_or_else(|e| e.into_inner()).by_wrap.as_ref().is_some_and(|m| m.contains_key(&wrap_id))
}

/// `hold`: a slot is being written with view `id`, under its stripe's lock.
#[inline]
pub(super) fn slot_takes(id: u64) {
    if cfg!(test) || mode() == Mode::Hold {
        look_over(id);
    }
}

/// Tests: the slots that took a view kept aside, so far.
#[cfg(test)]
pub(super) fn tests_met() -> u64 {
    MET.load(Ordering::Relaxed)
}

#[cold]
fn look_over(id: u64) {
    if LEFT_N.load(Ordering::Acquire) == 0 {
        return;
    }
    if LEFT.lock().unwrap_or_else(|e| e.into_inner()).ids.as_ref().is_some_and(|ids| ids.contains(&id)) {
        let n = MET.fetch_add(1, Ordering::Relaxed);
        if n < 20 {
            tracing::warn!(id = format_args!("{id:#x}"), "VICTORY_TYPED_VIEW_SWEEP=hold: a slot takes a typed view that would have been released");
        }
    }
}

/// Once a frame (`crate::metal::memory::reap`): buries some of what left the
/// table, and starts a sweep or a count on a thread of its own when it is time.
pub(crate) fn tick(frame: u64) {
    let mode = mode();
    if mode == Mode::Off {
        return;
    }
    if matches!(mode, Mode::Sweep(_)) {
        bury_some(BURIED_A_FRAME);
    }
    let due = match mode {
        Mode::Off => false,
        Mode::Count => {
            static LAST: Mutex<Option<Instant>> = Mutex::new(None);
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            let due = last.is_none_or(|at| at.elapsed() >= COUNT_EVERY);
            if due {
                *last = Some(Instant::now());
            }
            due
        }
        Mode::Hold => frame != 0 && frame.is_multiple_of(HOLD_EVERY),
        Mode::Sweep(n) => frame != 0 && frame.is_multiple_of(n),
    };
    static SWEEPING: AtomicBool = AtomicBool::new(false);
    if !due || SWEEPING.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new().name("typed-sweep".into()).spawn(move || {
        let told = sweep(mode, None);
        if mode == Mode::Count || told.gone != 0 || told.still != 0 {
            tracing::info!("{}", told.line(mode));
        }
        SWEEPING.store(false, Ordering::Release);
    });
    if spawned.is_err() {
        SWEEPING.store(false, Ordering::Release);
    }
}

/// Buries up to `most` of what left the table.
pub(super) fn bury_some(most: usize) {
    if LEFT_N.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut left = LEFT.lock().unwrap_or_else(|e| e.into_inner());
    let Some(by_wrap) = left.by_wrap.as_mut() else { return };
    let mut buried = 0;
    while buried < most {
        let Some(&wrap_id) = by_wrap.keys().next() else { break };
        let Some(views) = by_wrap.get_mut(&wrap_id) else { break };
        let from = views.len().saturating_sub(most - buried);
        for (view, _) in views.drain(from..) {
            crate::metal::memory::bury_view(view);
            buried += 1;
        }
        if views.is_empty() {
            by_wrap.remove(&wrap_id);
        }
    }
    LEFT_N.fetch_sub(buried, Ordering::AcqRel);
}

/// What a sweep or a count found.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(super) struct Told {
    /// Views in the table, those that no slot names, and those of them that went (`count`: would go).
    pub(super) views: usize,
    pub(super) unnamed: usize,
    pub(super) gone: usize,
    slots: usize,
    heaps: usize,
    ms: f64,
    /// `hold`: slots, and writes the GPU is yet to make to them, that name a view an earlier sweep kept aside.
    pub(super) still: usize,
    /// The longest hold of a shard's lock alone, and shared.
    hold_ms: f64,
    shared_ms: f64,
}

impl Told {
    fn line(&self, mode: Mode) -> String {
        let mib = |n: usize| n as f64 * VIEW_BYTES / 1048576.0;
        let what = match mode {
            Mode::Count => "would go",
            Mode::Hold => "kept aside",
            _ => "gone",
        };
        let mut line = format!(
            "typed views (VICTORY_TYPED_VIEW_SWEEP): {} in the table (about {:.1} MiB in macOS's malloc), {} named by no slot, {} {what} \
             (about {:.1} MiB); {} slots of {} heaps read in {:.1} ms on a thread of its own, a table's lock held {:.2} ms at the longest \
             (shared {:.2})",
            self.views,
            mib(self.views),
            self.unnamed,
            self.gone,
            mib(self.gone),
            self.slots,
            self.heaps,
            self.ms,
            self.hold_ms,
            self.shared_ms,
        );
        if mode != Mode::Count {
            line += &format!("; since the start {} {what}, {} wait", GONE.load(Ordering::Relaxed), LEFT_N.load(Ordering::Relaxed));
        }
        if mode == Mode::Hold {
            line += &format!(", {} slots took one of them, {} name one now (0 and 0 expected)", MET.load(Ordering::Relaxed), self.still);
        }
        line
    }
}

/// Tests: called once by the next sweep of one wrap, between its steps 2 and 3.
#[cfg(test)]
pub(super) static AT_FORGOTTEN: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

/// One sweep, by the steps above; with [`Mode::Count`] steps 2 and 5 only
/// count. `only`: of this wrap's views alone (tests, beside others' views).
pub(super) fn sweep(mode: Mode, only: Option<u64>) -> Told {
    let started = Instant::now();
    let mut told = Told::default();
    // 1 and 2, in this order.
    let epoch = EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
    if mode != Mode::Count {
        super::made::forget_all();
    }
    #[cfg(test)]
    if only.is_some() {
        let hook = AT_FORGOTTEN.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(call) = hook {
            call();
        }
    }
    // 3.
    let ours = |wrap_id: u64| only.is_none_or(|o| o == wrap_id);
    // (Under a shard's lock the numbers are only copied: a thread with a new view waits for the lock alone, and
    // behind it those that only look one up.)
    let mut numbers: Vec<u64> = Vec::new();
    let mut longest_shared = Duration::ZERO;
    for shard in &TYPED {
        let guard = shard.read().unwrap_or_else(|e| e.into_inner());
        let held = Instant::now();
        for (_, by_wrap) in guard.iter().flatten().filter(|(id, _)| ours(**id)) {
            numbers.extend(by_wrap.values().map(|t| t.id));
        }
        drop(guard);
        longest_shared = longest_shared.max(held.elapsed());
    }
    let mut unnamed: HashSet<u64, crate::fast_keys::Keys> = numbers.into_iter().collect();
    // `hold`: what earlier sweeps kept aside. A slot written just before its view was put there is told of by no
    // `slot_takes`; it is found here, by the next sweep.
    let aside: HashSet<u64, crate::fast_keys::Keys> =
        if mode == Mode::Hold { LEFT.lock().unwrap_or_else(|e| e.into_inner()).ids.clone().unwrap_or_default() } else { HashSet::default() };
    told.views = unnamed.len();
    if unnamed.is_empty() && aside.is_empty() {
        return told;
    }
    // 4.
    // (The samplers' heaps are left out after the lock: a heap whose last holder let go meanwhile is dropped by
    // us, and its drop takes the lock.)
    let mut heaps: Vec<Arc<MetalHeap>> = {
        let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        live.iter().flat_map(|m| m.values()).filter_map(Weak::upgrade).collect()
    };
    heaps.retain(|h| !h.sampler);
    for heap in &heaps {
        let count = heap.count as usize;
        for first in (0..count).step_by(256) {
            let end = (first + 256).min(count);
            let _stripe = heap.slot_locks[(first >> 8) & (SLOT_LOCKS - 1)].lock().unwrap_or_else(|e| e.into_inner());
            let mut named = |id: u64| {
                unnamed.remove(&id);
                told.still += usize::from(aside.contains(&id));
            };
            for idx in first..end {
                // (Before the slot's own entry: one the GPU wrote meanwhile is there.)
                heap.waiting(idx, |waits| {
                    named(waits.last.1.view);
                    for w in waits.waiting.iter() {
                        named(w.entry.view);
                    }
                });
                // SAFETY: inside the entries; `Entry` is three `u64`s, 8-byte aligned.
                let words = unsafe { &*(heap.entries.add(idx).cast::<[AtomicU64; 3]>()) };
                named(words[1].load(Ordering::Acquire));
            }
            told.slots += end - first;
        }
    }
    told.heaps = heaps.len();
    told.unnamed = unnamed.len();
    // 5. Those not looked up since are copied under the shared lock and compared after it, then taken out a few at a time.
    let old = |t: &TypedBuffer| t.stamp.load(Ordering::Acquire) < epoch;
    let mut longest = Duration::ZERO;
    for shard in &TYPED {
        let mut leaving: Vec<(u64, TypedKey, u64)> = Vec::new();
        {
            let guard = shard.read().unwrap_or_else(|e| e.into_inner());
            let held = Instant::now();
            for (wrap_id, by_wrap) in guard.iter().flatten().filter(|(id, _)| ours(**id)) {
                leaving.extend(by_wrap.iter().filter(|(_, t)| old(t)).map(|(key, t)| (*wrap_id, *key, t.id)));
            }
            drop(guard);
            longest_shared = longest_shared.max(held.elapsed());
        }
        leaving.retain(|(_, _, id)| unnamed.contains(id));
        if mode == Mode::Count {
            told.gone += leaving.len();
            continue;
        }
        for some in leaving.chunks(A_HOLD) {
            let mut guard = shard.write().unwrap_or_else(|e| e.into_inner());
            let held = Instant::now();
            let Some(map) = guard.as_mut() else { break };
            let mut out: Vec<(u64, Handle, u64)> = Vec::with_capacity(some.len());
            for (wrap_id, key, id) in some {
                // (Looked at again: it may have been looked up since, or have gone with its wrap.)
                let Some(by_wrap) = map.get_mut(wrap_id) else { continue };
                if by_wrap.get(key).is_some_and(|t| t.id == *id && old(t))
                    && let Some(t) = by_wrap.remove(key)
                {
                    out.push((*wrap_id, t.view, t.id));
                    if by_wrap.is_empty() {
                        map.remove(wrap_id);
                    }
                }
            }
            told.gone += out.len();
            leave(out, mode == Mode::Hold);
            longest = longest.max(held.elapsed());
        }
    }
    if mode != Mode::Count {
        GONE.fetch_add(told.gone as u64, Ordering::Relaxed);
    }
    told.shared_ms = longest_shared.as_secs_f64() * 1e3;
    told.hold_ms = longest.as_secs_f64() * 1e3;
    told.ms = started.elapsed().as_secs_f64() * 1e3;
    told
}

/// Puts what left the table into [`LEFT`], while its shard's lock is held.
fn leave(out: Vec<(u64, Handle, u64)>, numbers: bool) {
    let mut left = LEFT.lock().unwrap_or_else(|e| e.into_inner());
    LEFT_N.fetch_add(out.len(), Ordering::AcqRel);
    for (wrap_id, view, id) in out {
        if numbers {
            left.ids.get_or_insert_with(Default::default).insert(id);
        }
        left.by_wrap.get_or_insert_with(Default::default).entry(wrap_id).or_default().push((view, id));
    }
}

/// Tests: whether view `id` is in the table for wrap `wrap_id`, and the views of it that wait to be buried.
#[cfg(test)]
pub(super) fn tests_state(wrap_id: u64, id: u64) -> (bool, Vec<u64>) {
    let there = super::typed_shard(wrap_id)
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|m| m.get(&wrap_id))
        .is_some_and(|w| w.values().any(|t| t.id == id));
    let left = LEFT.lock().unwrap_or_else(|e| e.into_inner());
    let waits = left.by_wrap.as_ref().and_then(|m| m.get(&wrap_id)).map(|v| v.iter().map(|w| w.1).collect()).unwrap_or_default();
    (there, waits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_count_hold_or_frames() {
        let modes = [None, Some(""), Some("0"), Some("count"), Some(" hold "), Some("240"), Some("all"), Some("-1")].map(mode_of);
        assert_eq!(
            modes,
            [Some(Mode::Off), Some(Mode::Off), Some(Mode::Off), Some(Mode::Count), Some(Mode::Hold), Some(Mode::Sweep(240)), None, None]
        );
        // What gives views back only beside records that are kept by thread and let go by the count, or none kept.
        for mode in [Mode::Hold, Mode::Sweep(240)] {
            assert!(allowed(mode, true, true) && allowed(mode, false, false) && !allowed(mode, true, false));
        }
        assert!(allowed(Mode::Count, true, false) && allowed(Mode::Off, true, false));
    }

    /// The stamp of a view only grows, whatever a late thread read before.
    #[test]
    fn a_stamp_is_never_set_back() {
        let t = TypedBuffer::new(1, 2);
        t.stamp.store(u64::MAX, Ordering::Release);
        assert_eq!((t.found(), t.stamp.load(Ordering::Acquire)), (2, u64::MAX));
        t.stamp.store(0, Ordering::Release);
        assert_eq!(t.found(), 2);
        assert!(t.stamp.load(Ordering::Acquire) >= 1);
    }

    #[test]
    fn the_line_says_what_each_mode_did() {
        let told = Told { views: 100_000, unnamed: 60_000, gone: 50_000, slots: 1 << 20, heaps: 2, ms: 12.34, still: 0, hold_ms: 0.05, shared_ms: 0.4 };
        let line = told.line(Mode::Count);
        assert!(line.contains("100000 in the table (about 127.8 MiB") && line.contains("60000 named by no slot, 50000 would go (about 63.9 MiB)"), "{line}");
        assert!(!line.contains("since the start"), "{line}");
        assert!(told.line(Mode::Sweep(240)).contains("50000 gone"));
        assert!(told.line(Mode::Hold).ends_with("slots took one of them, 0 name one now (0 and 0 expected)"));
    }
}
