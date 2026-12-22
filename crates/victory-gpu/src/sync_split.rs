//! mac (`VICTORY_HEAP_SYNC_STATS=1`, off by default; log only): what the
//! sharing out of a heap sync among the pool's threads gives.
//!
//! Why (a review of the runs u7 and u8, 22 December): the heap sync took
//! 12.7 ms a frame on the submitting thread; the writing of the changed
//! slots was 9.7 to 10.2 ms summed over the threads, and by the clock the
//! look and the writing were 12.2 to 12.6 ms: shared among up to six pool
//! threads (`descriptor::sync_reported`, `sync_workers`), the work was no
//! faster than its sum. This says where a share's time goes: waiting for a
//! free pool thread, inside the share, and of that waiting for `BUILDING`
//! (to read) and for a stripe of the slots' locks; how many different
//! threads took part and whether the caller was one; and a taking's clock
//! time against the sum of its shares.
//!
//! The clock is read for a share, not for a slot: at its start and end,
//! and around the two locks where the share takes them. Without the switch
//! nothing here reads the clock ([`begin`] gives `None`, [`clock`] `None`).
use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

/// What a share waited for ([`waited`]).
pub(crate) const BUILDING: usize = 0;
pub(crate) const STRIPE: usize = 1;

thread_local! {
    /// This thread is inside a share, and what it has waited there so far (ns, by what).
    static IN_PART: Cell<bool> = const { Cell::new(false) };
    static WAITS: Cell<[u64; 2]> = const { Cell::new([0; 2]) };
}

mod n {
    /// Takings shared out; their shares; takings on one thread: below the least number of slots, one worker.
    pub(super) const SPLIT: usize = 0;
    pub(super) const PARTS: usize = 1;
    pub(super) const ALONE_SMALL: usize = 2;
    pub(super) const ALONE_ONE_WORKER: usize = 3;
    /// From the handing out to a share's start: ns in all, the longest.
    pub(super) const START_NS: usize = 4;
    pub(super) const START_MAX_NS: usize = 5;
    /// Inside the shares, ns; of it waiting for `BUILDING`, for a stripe.
    pub(super) const INSIDE_NS: usize = 6;
    pub(super) const BUILDING_NS: usize = 7;
    pub(super) const STRIPE_NS: usize = 8;
    /// Different threads over the takings (summed); takings the caller worked in.
    pub(super) const THREADS: usize = 9;
    pub(super) const WITH_CALLER: usize = 10;
    /// The takings' clock time, ns.
    pub(super) const WALL_NS: usize = 11;
    pub(super) const COUNT: usize = 12;
}
static N: [AtomicU64; n::COUNT] = [const { AtomicU64::new(0) }; n::COUNT];

fn thread() -> u32 {
    #[cfg(windows)]
    // SAFETY: no arguments.
    return unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    #[cfg(not(windows))]
    0
}

/// A taking of named slots being shared out.
pub(crate) struct Split {
    began: Instant,
    caller: u32,
    threads: Mutex<Vec<u32>>,
}

/// A taking is shared out in `parts` shares, now; `None` without the switch.
pub(crate) fn begin(parts: usize) -> Option<Split> {
    if !crate::metal::upload_stats::detail() {
        return None;
    }
    N[n::SPLIT].fetch_add(1, Relaxed);
    N[n::PARTS].fetch_add(parts as u64, Relaxed);
    Some(Split { began: Instant::now(), caller: thread(), threads: Mutex::new(Vec::with_capacity(8)) })
}

/// A taking went on one thread: `small`, below the least number of slots; else one worker only.
pub(crate) fn alone(small: bool) {
    if crate::metal::upload_stats::detail() {
        N[if small { n::ALONE_SMALL } else { n::ALONE_ONE_WORKER }].fetch_add(1, Relaxed);
    }
}

impl Split {
    /// A share begins on this thread; it ends when what this gives is dropped.
    pub(crate) fn part(&self) -> Part {
        let now = Instant::now();
        let waited = now.duration_since(self.began).as_nanos() as u64;
        N[n::START_NS].fetch_add(waited, Relaxed);
        N[n::START_MAX_NS].fetch_max(waited, Relaxed);
        let id = thread();
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        if !threads.contains(&id) {
            threads.push(id);
        }
        drop(threads);
        IN_PART.with(|in_part| in_part.set(true));
        WAITS.with(|waits| waits.set([0; 2]));
        Part { started: now }
    }

    /// Every share is done.
    pub(crate) fn end(self) {
        N[n::WALL_NS].fetch_add(self.began.elapsed().as_nanos() as u64, Relaxed);
        let threads = self.threads.into_inner().unwrap_or_else(|e| e.into_inner());
        N[n::THREADS].fetch_add(threads.len() as u64, Relaxed);
        N[n::WITH_CALLER].fetch_add(u64::from(threads.contains(&self.caller)), Relaxed);
    }
}

/// A share at work on this thread.
pub(crate) struct Part {
    started: Instant,
}

impl Drop for Part {
    fn drop(&mut self) {
        N[n::INSIDE_NS].fetch_add(self.started.elapsed().as_nanos() as u64, Relaxed);
        let waits = WAITS.with(Cell::get);
        N[n::BUILDING_NS].fetch_add(waits[BUILDING], Relaxed);
        N[n::STRIPE_NS].fetch_add(waits[STRIPE], Relaxed);
        IN_PART.with(|in_part| in_part.set(false));
    }
}

/// The clock now if this thread is inside a share (one thread-local load otherwise).
pub(crate) fn clock() -> Option<Instant> {
    IN_PART.with(Cell::get).then(Instant::now)
}

/// The share on this thread waited for `what` since `since` ([`clock`]).
pub(crate) fn waited(what: usize, since: Option<Instant>) {
    if let Some(since) = since {
        let ns = since.elapsed().as_nanos() as u64;
        WAITS.with(|waits| {
            let mut all = waits.get();
            all[what] += ns;
            waits.set(all);
        });
    }
}

/// `lock` taken, as `lock.lock()` does; inside a share the wait is counted
/// for a stripe of the slots' locks, and the clock read only where the
/// lock was not free at the first try.
pub(crate) fn stripe<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    if IN_PART.with(Cell::get) {
        match lock.try_lock() {
            Ok(guard) => return guard,
            Err(std::sync::TryLockError::Poisoned(e)) => return e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                let since = Some(Instant::now());
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                waited(STRIPE, since);
                return guard;
            }
        }
    }
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

/// The line after the frame summary over `frames` frames; `None` without
/// the switch or where no taking was shared out or could have been.
pub(crate) fn line(frames: f64) -> Option<String> {
    if !crate::metal::upload_stats::detail() {
        return None;
    }
    let c: [u64; n::COUNT] = std::array::from_fn(|i| N[i].swap(0, Relaxed));
    words(c, frames.max(1.0))
}

fn words(c: [u64; n::COUNT], frames: f64) -> Option<String> {
    if c[n::SPLIT] + c[n::ALONE_SMALL] + c[n::ALONE_ONE_WORKER] == 0 {
        return None;
    }
    let a = |i: usize| c[i] as f64 / frames;
    let ms = |i: usize| c[i] as f64 / 1e6 / frames;
    let per = |i: usize, of: usize| if c[of] == 0 { 0.0 } else { c[i] as f64 / c[of] as f64 };
    Some(format!(
        "heap sync shares (VICTORY_HEAP_SYNC_STATS=1): takings of named slots shared out {:.2} a frame, {:.1} shares each; on one thread \
         {:.2} a frame for too few slots and {:.2} for one worker; of the shared: by the clock {:.3} ms a frame, the shares' sum {:.3} \
         ms; a share waited {:.3} ms a frame for its thread (the longest {:.3} ms), and inside {:.3} ms waited for BUILDING and {:.3} \
         ms for a stripe of the slots' locks; {:.1} different threads a taking, the caller among them in {:.0}%",
        a(n::SPLIT),
        per(n::PARTS, n::SPLIT),
        a(n::ALONE_SMALL),
        a(n::ALONE_ONE_WORKER),
        ms(n::WALL_NS),
        ms(n::INSIDE_NS),
        ms(n::START_NS),
        c[n::START_MAX_NS] as f64 / 1e6,
        ms(n::BUILDING_NS),
        ms(n::STRIPE_NS),
        per(n::THREADS, n::SPLIT),
        100.0 * per(n::WITH_CALLER, n::SPLIT)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The line gives the takings a frame, the shares of one, the clock
    /// against the shares' sum, the waits, and the threads; nothing where
    /// no taking was counted.
    #[test]
    fn the_shares_line_sets_the_clock_against_the_sum() {
        assert_eq!(words([0; n::COUNT], 10.0), None);
        let mut c = [0u64; n::COUNT];
        c[n::SPLIT] = 20;
        c[n::PARTS] = 100;
        c[n::ALONE_SMALL] = 5;
        c[n::WALL_NS] = 120_000_000;
        c[n::INSIDE_NS] = 100_000_000;
        c[n::START_NS] = 30_000_000;
        c[n::START_MAX_NS] = 2_500_000;
        c[n::BUILDING_NS] = 10_000_000;
        c[n::STRIPE_NS] = 1_000_000;
        c[n::THREADS] = 60;
        c[n::WITH_CALLER] = 10;
        let line = words(c, 10.0).expect("said");
        assert!(line.contains("shared out 2.00 a frame, 5.0 shares each"), "{line}");
        assert!(line.contains("on one thread 0.50 a frame for too few slots and 0.00 for one worker"), "{line}");
        assert!(line.contains("by the clock 12.000 ms a frame, the shares' sum 10.000 ms"), "{line}");
        assert!(line.contains("waited 3.000 ms a frame for its thread (the longest 2.500 ms)"), "{line}");
        assert!(line.contains("1.000 ms waited for BUILDING and 0.100 ms for a stripe"), "{line}");
        assert!(line.ends_with("3.0 different threads a taking, the caller among them in 50%"), "{line}");
    }
}
