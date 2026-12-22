//! mac (`VICTORY_DSTORAGE_STATS=1`, off by default): what the title's
//! enqueues cost it, a line every 5 s for each thread that enqueued.
//!
//! In a pause of the world (a review of 22 December) the title takes a
//! reservation for about 2,500 reads and one thread of its own puts them
//! into our queue for 1.3 s, half a millisecond a read, while hardly a read
//! of ours is open. Every enqueue takes the scheduler's lock, which the
//! workers take to start and to finish every read, and waits where its
//! queue is full. This tells the two apart, by the thread that enqueues:
//! how many enqueues, the time in them in all, the 95th percentile and the
//! longest, and of the whole the wait for locks and the wait for room in a
//! full queue. The same line with and without `VICTORY_DSTORAGE_STAGE`, so
//! that the two are compared alike.
//!
//! The cost when on: three or four readings of the clock an enqueue and a
//! lock of its own at its end. Off: one load an enqueue.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How often the lines are said.
const EVERY: Duration = Duration::from_secs(5);
/// What an enqueue took, counted by half powers of two of microseconds.
const BINS: usize = 40;

#[derive(Clone)]
struct Thread {
    count: u32,
    total: Duration,
    locks: Duration,
    full: Duration,
    /// Enqueues that waited for room.
    waited: u32,
    longest: Duration,
    took: [u32; BINS],
}

impl Default for Thread {
    fn default() -> Self {
        Self { count: 0, total: Duration::ZERO, locks: Duration::ZERO, full: Duration::ZERO, waited: 0, longest: Duration::ZERO, took: [0; BINS] }
    }
}

/// The bin of a time: `floor(2 * log2(us + 1))`, the last one for all longer.
fn bin(took: Duration) -> usize {
    let us = took.as_micros() as u64 + 1;
    let whole = us.ilog2() as usize;
    // (The upper half of an octave: at or above 2^whole * sqrt(2).)
    let half = usize::from((us as f64) >= (1u64 << whole) as f64 * std::f64::consts::SQRT_2);
    (2 * whole + half).min(BINS - 1)
}

/// The upper edge of a bin, in microseconds.
fn edge(bin: usize) -> f64 {
    2f64.powf((bin + 1) as f64 / 2.) - 1.
}

impl Thread {
    fn add(&mut self, total: Duration, locks: Duration, full: Duration) {
        self.count += 1;
        self.total += total;
        self.locks += locks;
        self.full += full;
        self.waited += u32::from(!full.is_zero());
        self.longest = self.longest.max(total);
        self.took[bin(total)] += 1;
    }

    /// The 95th percentile of what an enqueue took (us; a bin's upper edge).
    fn p95(&self) -> f64 {
        let rank = (u64::from(self.count) * 95).div_ceil(100).max(1);
        let mut seen = 0u64;
        let at = self.took.iter().position(|n| {
            seen += u64::from(*n);
            seen >= rank
        });
        edge(at.unwrap_or(BINS - 1))
    }

    fn line(&self, thread: u32, window: Duration) -> String {
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        format!(
            "dstorage enqueue: thread {thread}: in {:.1} s {} enqueues took {:.1} ms in all ({:.1} us each, 95% within {:.0} us, the longest {:.2} ms); of that the wait for locks {:.1} ms, the wait for room in a full queue {:.1} ms ({} enqueues waited)",
            window.as_secs_f64(),
            self.count,
            ms(self.total),
            self.total.as_secs_f64() * 1e6 / f64::from(self.count.max(1)),
            self.p95(),
            ms(self.longest),
            ms(self.locks),
            ms(self.full),
            self.waited
        )
    }
}

static THREADS: Mutex<Option<(Instant, HashMap<u32, Thread>)>> = Mutex::new(None);

/// One enqueue being timed; what it took is counted when it is dropped
/// (every way out of the enqueue).
pub(super) struct Timed {
    began: Instant,
    locks: Duration,
    full: Duration,
}

/// Starts timing an enqueue; `None` unless the statistics are on.
pub(super) fn begin() -> Option<Timed> {
    super::stats::on().then(|| Timed { began: Instant::now(), locks: Duration::ZERO, full: Duration::ZERO })
}

impl Timed {
    /// A lock asked for at `since` has been got.
    pub(super) fn locked(&mut self, since: Instant) {
        self.locks += since.elapsed();
    }

    /// A wait for room that began at `since` is over.
    pub(super) fn waited(&mut self, since: Instant) {
        self.full += since.elapsed();
    }
}

impl Drop for Timed {
    fn drop(&mut self) {
        let total = self.began.elapsed();
        // SAFETY: no arguments.
        let thread = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        let lines = {
            let mut threads = THREADS.lock().unwrap_or_else(|e| e.into_inner());
            let (since, by_thread) = threads.get_or_insert_with(|| (Instant::now(), HashMap::new()));
            by_thread.entry(thread).or_default().add(total, self.locks, self.full);
            let window = since.elapsed();
            (window >= EVERY).then(|| {
                *since = Instant::now();
                let mut lines: Vec<(u32, Thread)> = by_thread.drain().collect();
                lines.sort_by_key(|(thread, _)| *thread);
                (window, lines)
            })
        };
        // (Said outside the lock.)
        if let Some((window, lines)) = lines {
            for (thread, counted) in lines {
                tracing::info!("{}", counted.line(thread, window));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_counted_by_half_powers_of_two() {
        let us = Duration::from_micros;
        assert_eq!((bin(us(0)), bin(us(1)), bin(us(2)), bin(us(3))), (0, 2, 3, 4));
        assert_eq!(bin(us(500)), 17);
        assert_eq!(bin(Duration::from_secs(100)), BINS - 1);
        // A time is under its bin's upper edge and at or above the edge below.
        for micros in [1u64, 7, 90, 500, 1_300, 40_000] {
            let b = bin(us(micros));
            assert!((micros as f64) <= edge(b) && (micros as f64) > edge(b - 1) - 1e-9, "{micros} in {b}");
        }
    }

    /// The line: the whole, the share of the locks and of a full queue.
    #[test]
    fn the_line_tells_locks_from_a_full_queue() {
        let (us, ms) = (Duration::from_micros, Duration::from_millis);
        let mut thread = Thread::default();
        for _ in 0..99 {
            thread.add(us(500), us(400), Duration::ZERO);
        }
        thread.add(ms(30), us(100), ms(29));
        assert_eq!(
            thread.line(7, Duration::from_secs(5)),
            "dstorage enqueue: thread 7: in 5.0 s 100 enqueues took 79.5 ms in all (795.0 us each, 95% within 511 us, the longest 30.00 ms); of that the wait for locks 39.7 ms, the wait for room in a full queue 29.0 ms (1 enqueues waited)"
        );
    }
}
