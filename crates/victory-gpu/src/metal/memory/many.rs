//! mac (`VICTORY_XMEM_WRAPS=1|check`, off by default): the views of a
//! portion of page mappings (`VICTORY_XMEM_BATCH`, XMem's `by_portions`)
//! leave the wraps under one hold of their lock for writing, and enter
//! under one, in place of a hold for every view.
//!
//! Why (a review of the runs u6 to u8, 22 December): with the portions on,
//! the readers of the wraps' lock waited 9 to 11 ms a frame, summed over
//! the threads, against 5 to 8 without them, and its writers about 1.0 to
//! 1.2 ms against 0.2 to 0.45.
//!
//! Only with `VICTORY_UNWRAP_BATCH=1` and `VICTORY_MIRROR_VIEW_NOLOCK=1`
//! (the two steps of a view that goes, and a view that enters without
//! `BUILDING` taken alone): what is done under the one hold is what
//! [`unwrap_deferred_in_two`] and [`wrap_slice`] do for one view. Without
//! this switch neither function here is called.
//!
//! The order inside the hold of [`unwrap_many`] is the one the two steps
//! depend on: every view out of the map, then the epochs' step (once for
//! all), then the views into the list of those leaving, and only then the
//! submissions' count is read and the unpaid writes and the number waited
//! for are taken: a submission that begins after that sees the step. The
//! wait for a submission under way and for the unpaid writes is made with
//! the lock let go.
use super::*;
use std::sync::atomic::AtomicBool;

/// A view that enters: address, length, the buffer, the slice's offset in
/// it, the slice's GPU address (as [`wrap_slice`] takes them).
pub(crate) type View = (usize, usize, Handle, usize, u64);

/// The self-check failed: off from then on.
static BROKEN: AtomicBool = AtomicBool::new(false);

/// What the switch asks for: 0 nothing, 1 on, 2 on with the check.
pub(crate) fn asked() -> u8 {
    static ASKED: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ASKED.get_or_init(|| {
        let asked = match std::env::var("VICTORY_XMEM_WRAPS").ok().as_deref().map(str::trim) {
            Some("1") => 1,
            Some("check") => 2,
            _ => 0,
        };
        if asked != 0 {
            tracing::info!(
                check = asked == 2,
                "VICTORY_XMEM_WRAPS: the views of a portion of page mappings leave the wraps under one hold of their lock and enter \
                 under one (only with VICTORY_XMEM_BATCH, VICTORY_UNWRAP_BATCH=1 and VICTORY_MIRROR_VIEW_NOLOCK=1; the \"xmem time\" \
                 line of VICTORY_XMEM_STATS=1 counts it)"
            );
        }
        asked
    })
}

/// Whether a portion goes this way now: asked for, not broken, and both
/// switches it stands on in effect.
pub(crate) fn on() -> bool {
    if asked() == 0 || BROKEN.load(Ordering::Relaxed) {
        return false;
    }
    let stands = unwrap_batch() && view_nolock();
    if !stands {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "VICTORY_XMEM_WRAPS does nothing now: it needs VICTORY_UNWRAP_BATCH=1 and VICTORY_MIRROR_VIEW_NOLOCK=1 in effect \
                 (said once)"
            );
        }
    }
    stands
}

/// Whether the check on itself is asked for.
pub(crate) fn checking() -> bool {
    asked() == 2
}

/// The check failed (said by the caller, which knows what it found): the
/// switch is off from here on.
pub(crate) fn broken() {
    BROKEN.store(true, Ordering::Relaxed);
}

/// Since the line before: holds for views that go, the views in them;
/// holds for views that enter, the views in them, of them the ones put off
/// to the exclusive way (a wrap or span lay there); the longest hold, ns;
/// the longest time addresses showed their new pages with no wrap yet, ns
/// ([`window`]).
static SAID: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
mod said {
    pub(super) const GO_HOLDS: usize = 0;
    pub(super) const GO_VIEWS: usize = 1;
    pub(super) const ENTER_HOLDS: usize = 2;
    pub(super) const ENTER_VIEWS: usize = 3;
    pub(super) const PUT_OFF: usize = 4;
    pub(super) const LONGEST_NS: usize = 5;
    pub(super) const WINDOW_NS: usize = 6;
}

/// A portion's second half took `ns` from its first address shown its new
/// page to its views entered: the time a lookup there found no wrap.
pub(crate) fn window(ns: u64) {
    SAID[said::WINDOW_NS].fetch_max(ns, Ordering::Relaxed);
}
/// The lookups outside every wrap ([`MISSES`]) at the line before.
static MISSES_SAID: AtomicU64 = AtomicU64::new(0);

/// The words for the "xmem time" line; empty where the switch is not asked for.
pub(crate) fn words() -> String {
    if asked() == 0 {
        return String::new();
    }
    let c: [u64; 7] = std::array::from_fn(|i| SAID[i].swap(0, Ordering::Relaxed));
    let misses = MISSES.load(Ordering::Relaxed);
    let more = misses.saturating_sub(MISSES_SAID.swap(misses, Ordering::Relaxed));
    format!(
        " wraps by portions (VICTORY_XMEM_WRAPS{}): the wraps' lock held {} times for {} views that went and {} times for {} that \
         entered, of them {} put off to the exclusive way; the longest hold {:.3} ms; the longest time new pages stood with no \
         wrap yet {:.3} ms; lookups outside every wrap {} more;",
        if BROKEN.load(Ordering::Relaxed) { ", OFF since its check failed" } else { "" },
        c[said::GO_HOLDS],
        c[said::GO_VIEWS],
        c[said::ENTER_HOLDS],
        c[said::ENTER_VIEWS],
        c[said::PUT_OFF],
        c[said::LONGEST_NS] as f64 / 1e6,
        c[said::WINDOW_NS] as f64 / 1e6,
        more
    )
}

fn held(since: std::time::Instant) {
    SAID[said::LONGEST_NS].fetch_max(since.elapsed().as_nanos() as u64, Ordering::Relaxed);
}

/// The unpaid writes over each range, and the number to wait for.
fn owed(ranges: &[((usize, usize), Removed)]) -> (Vec<Option<crate::metal::queue::Unpaid>>, u64) {
    let unpaid = ranges.iter().map(|((lo, hi), _)| crate::metal::queue::unpaid_to(*lo, *hi)).collect();
    (unpaid, crate::metal::queue::pending_token())
}

/// [`unwrap_deferred`] for every range of `ranges` (`(at, len)`: mapped
/// views, each whole) under one hold of the wraps' lock: for each the
/// number its pages' reuse waits for, as that gives it.
pub(crate) fn unwrap_many(ranges: &[(usize, usize)]) -> Vec<Option<u64>> {
    if crate::metal::metal().is_none() {
        return vec![None; ranges.len()];
    }
    SAID[said::GO_HOLDS].fetch_add(1, Ordering::Relaxed);
    SAID[said::GO_VIEWS].fetch_add(ranges.len() as u64, Ordering::Relaxed);
    let (removed, full, taken) = {
        let mut map = wraps_write();
        let since = std::time::Instant::now();
        // 1. Every view out of the map (the epochs not stepped yet).
        let mut removed: Vec<((usize, usize), Removed)> = Vec::with_capacity(ranges.len());
        let mut ids_of: Vec<Vec<u64>> = Vec::with_capacity(ranges.len());
        for &(at, len) in ranges {
            let len = if len == 0 { split_len(at, map.get(&at).map(|w| w.len)).unwrap_or(1) } else { len };
            split_gone(at, len);
            PUT_OFF.with(|p| *p.borrow_mut() = Some(Vec::new()));
            let gone = remove_in_unstepped(&mut map, at, len);
            ids_of.push(PUT_OFF.with(|p| p.borrow_mut().take()).unwrap_or_default());
            removed.push(((at, at.saturating_add(len)), gone));
        }
        // 2. The epochs step, once for all of them.
        step_for_removed(removed.iter().any(|(_, r)| r.needs_wait), removed.iter().any(|(_, r)| r.any_unmapped));
        // 3. Step 2 is owed from here on: into the list under this lock (the list's lock is a leaf).
        let mut full = false;
        if ids_of.iter().any(|ids| !ids.is_empty()) {
            let mut list = LEAVING.lock().unwrap_or_else(|e| e.into_inner());
            for (((at, end), gone), ids) in removed.iter_mut().zip(ids_of) {
                if !ids.is_empty() {
                    BATCH_SAID[batch_said::VIEWS].fetch_add(1, Ordering::Relaxed);
                    list.push(Leaving { ids, at: *at, end: *end, wraps: std::mem::take(&mut gone.wraps) });
                }
            }
            LEAVING_N.store(list.len(), Ordering::Release);
            full = list.len() >= LEAVING_MOST;
        }
        // 4. And only now the submissions' count: with none under way, one that begins from here on sees
        // the epochs stepped, and the unpaid writes and the number are taken under this lock.
        let taken = (crate::metal::queue::submitting() == 0).then(|| owed(&removed));
        held(since);
        (removed, full, taken)
    };
    let (unpaid, token) = match taken {
        Some(taken) => taken,
        None => {
            // One is under way and may have looked at the epoch before the step: waited for with the
            // wraps' lock let go (it may ask for that lock).
            BATCH_SAID[batch_said::WAITED].fetch_add(1, Ordering::Relaxed);
            let waiting = std::time::Instant::now();
            while crate::metal::queue::submitting() != 0 {
                crate::pause::sleep(std::time::Duration::from_micros(50));
            }
            BATCH_SUBMIT_WAIT_NS.fetch_add(waiting.elapsed().as_nanos() as u64, Ordering::Relaxed);
            owed(&removed)
        }
    };
    // Our writes by these addresses, still to come, before another page is there or the address is
    // detached (the caller does neither before this returns).
    for unpaid in unpaid.into_iter().flatten() {
        unpaid.wait();
    }
    if full {
        FULL_STEPS.fetch_add(1, Ordering::Relaxed);
        leave_now(leave::FULL);
    }
    let finished = crate::metal::queue::token_finished(token);
    removed
        .into_iter()
        .map(|(_, gone)| {
            if gone.is_empty() {
                return None;
            }
            let Removed { needs_wait, ids: pairs, views, .. } = gone;
            debug_assert!(views.is_empty(), "the views are taken in step 2");
            if needs_wait && !finished {
                if !pairs.is_empty() {
                    DEFERRED_IDS.lock().unwrap_or_else(|e| e.into_inner()).push_back((token, pairs));
                }
                Some(token)
            } else {
                crate::metal::pages::free_ids(&pairs);
                None
            }
        })
        .collect()
}

/// [`wrap_slice`] for every view of `views` under one hold of the wraps'
/// lock. A view over whose addresses a wrap or a span lies is not entered
/// here: it goes the exclusive way of [`wrap_slice`] after the hold, as it
/// would have, and is counted.
pub(crate) fn wrap_many(views: &[View]) {
    if crate::metal::metal().is_none() {
        return;
    }
    let views: Vec<View> = views.iter().copied().filter(|v| v.1 != 0 && v.2 != 0).collect();
    if views.is_empty() {
        return;
    }
    for v in &views {
        crate::metal::lazy_sections::resident_by_handle(v.2);
    }
    // A view that left these addresses and is not let go whole yet is, before another enters there:
    // once for all of them.
    if views.iter().any(|v| leaving_over(v.0, v.1)) {
        leave_now(leave::ENTERING);
    }
    SAID[said::ENTER_HOLDS].fetch_add(1, Ordering::Relaxed);
    SAID[said::ENTER_VIEWS].fetch_add(views.len() as u64, Ordering::Relaxed);
    let (mut entered, mut put_off) = (Vec::with_capacity(views.len()), Vec::new());
    {
        let mut map = wraps_write();
        let since = std::time::Instant::now();
        for &(at, len, handle, base_offset, gpu) in &views {
            if map.get(&at).is_some_and(|w| w.len == len && w.handle == handle && w.base_offset == base_offset && w.gpu == gpu) {
                continue;
            }
            if overlapped(&map, at, len) {
                put_off.push((at, len, handle, base_offset, gpu));
                continue;
            }
            insert_slice(&mut map, at, len, handle, base_offset, gpu);
            entered.push((at, len));
        }
        held(since);
    }
    for (at, len) in entered {
        crate::mirror_cover::entered_shared();
        crate::descriptor::metal::wraps_arrived(at as u64, len as u64);
    }
    SAID[said::PUT_OFF].fetch_add(put_off.len() as u64, Ordering::Relaxed);
    for (at, len, handle, base_offset, gpu) in put_off {
        wrap_slice(at, len, handle, base_offset, gpu);
    }
}

/// The check's look: the wrap that holds `at`, as (its start, its length,
/// its buffer, the offset in it, its GPU address); `None` where none does.
pub(crate) fn wrap_holding(at: usize) -> Option<(usize, usize, Handle, usize, u64)> {
    let map = WRAPS.read().unwrap_or_else(|e| e.into_inner());
    map.range(..=at).next_back().filter(|&(&start, w)| start + w.len > at).map(|(&start, w)| (start, w.len, w.handle, w.base_offset, w.gpu))
}

/// The check's look: how many views are leaving (between their two steps).
pub(crate) fn leaving() -> usize {
    LEAVING_N.load(Ordering::Acquire)
}
