//! Log only: the title's visibility queries (occlusion and binary
//! occlusion), a line every 5 s in which it used one. They are all answered
//! "visible" when resolved (`list.rs`, `query_value`); whether that matters
//! hangs on whether the title asks at all (WinMac #313). Whether it then
//! looks at an answer is not seen here: "resolved" is what it asked to have
//! written to memory.
//!
//! Counted by three atomics, which a recording thread only adds to; the line
//! is said from the present ([`presented`]). (A lock and a reading of the
//! clock for every query, as it first was, is what the review of 17 December
//! took out of the heap sync.)

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// What happened to a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Begun = 0,
    Ended = 1,
    Resolved = 2,
}

static COUNTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// `n` queries of D3D12 type `kind` took `step`.
pub(crate) fn note(kind: u32, step: Step, n: u64) {
    add(&COUNTS, kind, step, n);
}

fn add(counts: &[AtomicU64; 3], kind: u32, step: Step, n: u64) {
    // Occlusion and binary occlusion; timestamps and statistics are not asked about.
    if kind <= 1 && n != 0 {
        counts[step as usize].fetch_add(n, Relaxed);
    }
}

/// The window's counts if it is over at `now` (5 s from `since`, which then
/// moves on), and there were any.
fn window(counts: &[AtomicU64; 3], since: &mut Option<Instant>, now: Instant) -> Option<[u64; 3]> {
    if now.duration_since(*since.get_or_insert(now)) < Duration::from_secs(5) {
        return None;
    }
    *since = Some(now);
    let counts = [0, 1, 2].map(|step| counts[step].swap(0, Relaxed));
    (counts != [0; 3]).then_some(counts)
}

/// A frame was presented: the line, every 5 s in which the title used a query.
pub(crate) fn presented() {
    static SINCE: Mutex<Option<Instant>> = Mutex::new(None);
    let over = window(&COUNTS, &mut SINCE.lock().unwrap_or_else(|e| e.into_inner()), Instant::now());
    if let Some([begun, ended, resolved]) = over {
        tracing::info!(begun, ended, resolved, "visibility queries (all answered visible), 5 s");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (Counts of its own: the process's are added to by the tests that
    /// resolve queries.)
    #[test]
    fn a_window_gives_its_counts_once_it_is_over() {
        let counts = [const { AtomicU64::new(0) }; 3];
        let start = Instant::now();
        let mut since = None;
        add(&counts, 0, Step::Begun, 1);
        add(&counts, 1, Step::Ended, 1);
        add(&counts, 2, Step::Resolved, 9);
        add(&counts, 0, Step::Resolved, 0);
        assert_eq!(window(&counts, &mut since, start), None);
        assert_eq!(window(&counts, &mut since, start + Duration::from_secs(4)), None);
        add(&counts, 0, Step::Resolved, 7);
        assert_eq!(window(&counts, &mut since, start + Duration::from_secs(5)), Some([1, 1, 7]));
        assert_eq!(window(&counts, &mut since, start + Duration::from_secs(11)), None, "none used: no line");
        add(&counts, 1, Step::Begun, 3);
        assert_eq!(window(&counts, &mut since, start + Duration::from_secs(12)), None, "the next is 5 s from the last");
        assert_eq!(window(&counts, &mut since, start + Duration::from_secs(16)), Some([3, 0, 0]));
    }
}
