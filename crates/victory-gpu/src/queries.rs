//! Log only: the title's visibility queries (occlusion and binary
//! occlusion), a line every 5 s in which it used one. They are all answered
//! "visible" when resolved (`list.rs`, `query_value`); whether that matters
//! hangs on whether the title asks at all (WinMac #313). Whether it then
//! looks at an answer is not seen here: "resolved" is what it asked to have
//! written to memory.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What happened to a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Begun = 0,
    Ended = 1,
    Resolved = 2,
}

#[derive(Default)]
struct Seen {
    counts: [u64; 3],
    since: Option<Instant>,
}

impl Seen {
    /// Adds `n` queries; the counts of the window if it is over.
    fn add(&mut self, step: Step, n: u64, now: Instant) -> Option<[u64; 3]> {
        let since = *self.since.get_or_insert(now);
        self.counts[step as usize] += n;
        (now.duration_since(since) >= Duration::from_secs(5)).then(|| {
            self.since = None;
            std::mem::take(&mut self.counts)
        })
    }
}

/// `n` queries of D3D12 type `kind` took `step`.
pub(crate) fn note(kind: u32, step: Step, n: u64) {
    // Occlusion and binary occlusion; timestamps and statistics are not asked about.
    if kind > 1 || n == 0 {
        return;
    }
    static SEEN: Mutex<Seen> = Mutex::new(Seen { counts: [0; 3], since: None });
    let over = SEEN.lock().unwrap_or_else(|e| e.into_inner()).add(step, n, Instant::now());
    if let Some([begun, ended, resolved]) = over {
        tracing::info!(begun, ended, resolved, "visibility queries (all answered visible), 5 s or more");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_gives_its_counts_once_it_is_over() {
        let start = Instant::now();
        let mut seen = Seen::default();
        assert_eq!(seen.add(Step::Begun, 1, start), None);
        assert_eq!(seen.add(Step::Ended, 1, start + Duration::from_secs(4)), None);
        assert_eq!(seen.add(Step::Resolved, 7, start + Duration::from_secs(5)), Some([1, 1, 7]));
        assert_eq!(seen.add(Step::Begun, 2, start + Duration::from_secs(60)), None, "the next begins with its first");
        assert_eq!(seen.add(Step::Begun, 1, start + Duration::from_secs(66)), Some([3, 0, 0]));
    }
}
