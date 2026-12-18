//! mac: how often the mip handles' two locks are taken and how long their
//! takers wait (series 5, report_eva_delivery.md, instrument 4), with
//! `VICTORY_METAL_DELIVERY_LOG=1`; log only. A line beside "mip handles":
//!
//! `mip locks (per frame): handles 412 takes, 37 waited 0.84 ms, longest 2.1 ms; registry 6130 takes, 290 waited 1.9 ms, longest 0.7 ms`
//!
//! "handles" is `crate::mips`' lock (the title's calls for its handles, a
//! read landing, the drain); "registry" is `crate::metal::mipcard`'s (which
//! texture a handle shows: every slot made at a handle asks it, on the
//! recording threads). The cost when on: a count in the thread's own memory
//! a take (added to the shared count every 64th), and the clock read twice
//! only where the lock was held by another. Without the switch the locks
//! are taken as they always were.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::Instant;

/// The locks counted.
#[derive(Clone, Copy)]
pub(crate) enum Lock {
    Handles = 0,
    Registry = 1,
}
const LOCKS: usize = 2;
const NAMES: [&str; LOCKS] = ["handles", "registry"];

/// Per lock: takes, takes that waited, ns waited, the longest wait (ns).
static COUNTS: [[AtomicU64; 4]; LOCKS] = [const { [const { AtomicU64::new(0) }; 4] }; LOCKS];

/// A thread adds its takes to the shared count when it has this many.
const FLUSH_AT: u32 = 64;

thread_local! {
    /// This thread's takes not added to the shared count yet.
    static TAKES: [Cell<u32>; LOCKS] = const { [const { Cell::new(0) }; LOCKS] };
}

/// Locks `mutex` (which is `which`), counted with the switch on.
pub(crate) fn lock<T>(which: Lock, mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    if !crate::delivery_log::on() {
        return mutex.lock().unwrap_or_else(|e| e.into_inner());
    }
    let counts = &COUNTS[which as usize];
    TAKES.with(|takes| {
        let mine = &takes[which as usize];
        mine.set(mine.get() + 1);
        if mine.get() >= FLUSH_AT {
            counts[0].fetch_add(u64::from(mine.replace(0)), Relaxed);
        }
    });
    match mutex.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            let started = Instant::now();
            let guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
            waited(which, started.elapsed().as_nanos() as u64);
            guard
        }
    }
}

/// A take of `which` waited `ns` for the lock.
fn waited(which: Lock, ns: u64) {
    let counts = &COUNTS[which as usize];
    counts[1].fetch_add(1, Relaxed);
    counts[2].fetch_add(ns, Relaxed);
    counts[3].fetch_max(ns, Relaxed);
}

/// The line for the `frames` frames since the last, if the switch is on.
/// (A thread's last takes, under 64, come with a later line.)
pub(crate) fn line(frames: u64) -> Option<String> {
    if !crate::delivery_log::on() {
        return None;
    }
    let taken: [[u64; 4]; LOCKS] = std::array::from_fn(|l| std::array::from_fn(|i| COUNTS[l][i].swap(0, Relaxed)));
    Some(text(&taken, frames))
}

fn text(taken: &[[u64; 4]; LOCKS], frames: u64) -> String {
    let f = frames.max(1) as f64;
    let locks: Vec<String> = taken
        .iter()
        .zip(NAMES)
        .map(|(&[takes, waited, ns, longest], name)| {
            format!("{name} {:.0} takes, {:.0} waited {:.2} ms, longest {:.1} ms", takes as f64 / f, waited as f64 / f, ns as f64 / 1e6 / f, longest as f64 / 1e6)
        })
        .collect();
    format!("mip locks (per frame): {}", locks.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_has_each_locks_takes_and_waits_a_frame() {
        let taken = [[41_200, 3_700, 84_000_000, 2_100_000], [613_000, 29_000, 190_000_000, 700_000]];
        assert_eq!(
            text(&taken, 100),
            "mip locks (per frame): handles 412 takes, 37 waited 0.84 ms, longest 2.1 ms; registry 6130 takes, 290 waited 1.90 ms, longest 0.7 ms"
        );
    }

    /// A take that finds the lock held is timed; the lock is the same lock.
    #[test]
    fn a_take_that_waits_is_counted_with_its_wait() {
        let before = [COUNTS[0][1].load(Relaxed), COUNTS[0][2].load(Relaxed)];
        waited(Lock::Handles, 3_000_000);
        assert!(COUNTS[0][1].load(Relaxed) > before[0] && COUNTS[0][2].load(Relaxed) >= before[1] + 3_000_000);
        let mutex = Mutex::new(5);
        *lock(Lock::Registry, &mutex) += 1;
        assert_eq!(*lock(Lock::Registry, &mutex), 6);
    }
}
